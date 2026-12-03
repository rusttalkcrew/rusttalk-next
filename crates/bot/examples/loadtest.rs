//! Stepped voice load test: bots join one voice channel through a member invite, some send
//! a tone, every bot checks that it hears one, and each leaves the server again at the end.
//! A member who can hand out keys must be online, and automatic lockdown must allow the joins.
//!
//! cargo run --release -p rusttalk-bot --example loadtest -- --steps 10,20,30 --join-every 10

use std::{
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::Parser;
use reqwest::Method;
use rusttalk_bot::voice::{hear_tone_with_events, send_tone, source};
use rusttalk_core::{
    auth::{InviteLink, Session, decode},
    client::{
        KeyClient, Server, Step, invite_name,
        voice::{RoomEvent, VoiceRoom},
    },
    identity::DeviceIdentity,
    keys::{Kind, Metadata, Scope},
};
use tokio::{
    sync::watch,
    task::JoinSet,
    time::{interval, sleep, timeout},
};

const TONE_HZ: u32 = 440;
const KEY_WAIT: Duration = Duration::from_secs(30);
const CHECK_EVERY: Duration = Duration::from_secs(15);
const CHECK_FOR: Duration = Duration::from_secs(5);
const CLEANUP_FOR: Duration = Duration::from_secs(10);

#[derive(Parser)]
#[command(about = "Stepped voice load test against a RustTalk server")]
struct Args {
    /// File holding a member invite with one use per bot, plus one for the scout.
    #[arg(long, default_value = ".dev/loadtest-invite.txt")]
    invite_file: PathBuf,
    /// Name of the voice channel to join.
    #[arg(long, default_value = "Load test")]
    channel_name: String,
    /// Bot counts to hold at, ascending.
    #[arg(long, value_delimiter = ',', default_value = "5,10,25,50")]
    steps: Vec<usize>,
    /// Seconds to hold at each step.
    #[arg(long, default_value_t = 90)]
    hold: u64,
    /// Seconds between two joins.
    #[arg(long, default_value_t = 2.0)]
    join_every: f64,
    /// Every n-th bot sends a tone; all of them listen.
    #[arg(long, default_value_t = 1)]
    speak_every: usize,
    #[arg(long, default_value = ".dev/loadtest-bots")]
    data_dir: PathBuf,
}

impl Args {
    /// Checks the arguments and returns the pause between two joins.
    fn validate(&self) -> Result<Duration> {
        ensure!(!self.steps.is_empty(), "--steps needs at least one count");
        ensure!(
            self.steps[0] > 0 && self.steps.windows(2).all(|w| w[0] < w[1]),
            "--steps must be positive and ascending"
        );
        ensure!(self.speak_every > 0, "--speak-every must be at least 1");
        Duration::try_from_secs_f64(self.join_every)
            .context("--join-every must be a non-negative number of seconds")
    }
}

#[derive(Default)]
struct Stats {
    /// Bots that got into the call, counted once each.
    joined: AtomicU64,
    /// Bots in the call right now.
    active: AtomicU64,
    /// Bots in the call whose last check heard a tone.
    hearing: AtomicU64,
    /// Bots that never got into the call.
    failed_join: AtomicU64,
    /// Bots that dropped out of the call with an error.
    dropped: AtomicU64,
    reconnects: AtomicU64,
    disconnects: AtomicU64,
    /// Bots whose membership could not be removed.
    cleanup_failed: AtomicU64,
}

/// Keeps `active` and `hearing` right on every way out of the call.
struct InCall<'a> {
    stats: &'a Stats,
    hearing: bool,
}

impl<'a> InCall<'a> {
    fn new(stats: &'a Stats) -> Self {
        stats.joined.fetch_add(1, Relaxed);
        stats.active.fetch_add(1, Relaxed);
        Self {
            stats,
            hearing: false,
        }
    }

    fn heard(&mut self, heard: bool) {
        match (self.hearing, heard) {
            (false, true) => self.stats.hearing.fetch_add(1, Relaxed),
            (true, false) => self.stats.hearing.fetch_sub(1, Relaxed),
            _ => 0,
        };
        self.hearing = heard;
    }
}

impl Drop for InCall<'_> {
    fn drop(&mut self) {
        self.heard(false);
        self.stats.active.fetch_sub(1, Relaxed);
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    rusttalk_core::pinned_tls::install_crypto_provider();
    match run(Args::parse()).await {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("load test failed: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(args: Args) -> Result<bool> {
    let join_every = args.validate()?;
    let invite = std::fs::read_to_string(&args.invite_file)
        .with_context(|| format!("read {}", args.invite_file.display()))?
        .trim()
        .to_owned();
    let (stop_tx, stop) = watch::channel(false);
    let stop_tx = Arc::new(stop_tx);
    let on_ctrl_c = stop_tx.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("Ctrl-C: stopping and cleaning up");
            on_ctrl_c.send_replace(true);
        }
    });

    let stats = Arc::new(Stats::default());
    let channel = find_channel(&invite, &args, &stats).await?;
    println!("voice channel {:?} found", args.channel_name);

    let mut bots = JoinSet::new();
    let started = Instant::now();
    let mut ok = true;
    let mut n = 0;
    'steps: for &step in &args.steps {
        while n < step {
            if *stop.borrow() {
                break 'steps;
            }
            n += 1;
            let (invite, bot_stats, bot_stop, dir) = (
                invite.clone(),
                stats.clone(),
                stop.clone(),
                args.data_dir.clone(),
            );
            let speaks = (n - 1) % args.speak_every == 0;
            bots.spawn(async move {
                bot(n, &invite, channel, speaks, &dir, &bot_stats, bot_stop).await;
            });
            let mut wake = stop.clone();
            tokio::select! {
                () = sleep(join_every) => (),
                () = until_stopped(&mut wake) => break 'steps,
            }
            let failed = stats.failed_join.load(Relaxed) + stats.dropped.load(Relaxed);
            if failed > (*args.steps.last().unwrap_or(&0) as u64 / 5).max(3) {
                eprintln!("too many failed bots, stopping");
                ok = false;
                break 'steps;
            }
        }
        // With one sender, that sender has nobody to hear.
        let senders = step.div_ceil(args.speak_every);
        let should_hear = (if senders > 1 { step } else { step - 1 }) as u64;
        let wait = Instant::now() + KEY_WAIT + CHECK_EVERY + CHECK_FOR;
        while (stats.active.load(Relaxed) < step as u64
            || stats.hearing.load(Relaxed) < should_hear)
            && Instant::now() < wait
            && !*stop.borrow()
        {
            sleep(Duration::from_millis(500)).await;
        }
        ok &= check_step(&format!("STEP {step}"), step, should_hear, started, &stats);
        let end = Instant::now() + Duration::from_secs(args.hold);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let mut wake = stop.clone();
            tokio::select! {
                () = sleep(CHECK_EVERY.min(left)) => {
                    ok &= check_step("  hold", step, should_hear, started, &stats);
                }
                () = until_stopped(&mut wake) => break 'steps,
            }
        }
    }
    if *stop.borrow() {
        ok = false;
        eprintln!("stopped early");
    }
    println!("leaving");
    stop_tx.send_replace(true);
    while bots.join_next().await.is_some() {}
    report("DONE", started, &stats);
    let failures = stats.failed_join.load(Relaxed)
        + stats.dropped.load(Relaxed)
        + stats.cleanup_failed.load(Relaxed);
    if stats.cleanup_failed.load(Relaxed) > 0 {
        eprintln!("some bots are still members; remove them in the server's member list");
    }
    Ok(ok && failures == 0)
}

/// Reports a step and whether every bot is still in the call and hearing a tone.
fn check_step(label: &str, step: usize, should_hear: u64, started: Instant, s: &Stats) -> bool {
    let (active, hearing) = (s.active.load(Relaxed), s.hearing.load(Relaxed));
    let complete = active >= step as u64 && hearing >= should_hear;
    if complete {
        report(&format!("{label} ok"), started, s);
    } else {
        report(
            &format!(
                "{label} INCOMPLETE ({active}/{step} in call, {hearing}/{should_hear} hearing)"
            ),
            started,
            s,
        );
    }
    complete
}

fn report(label: &str, started: Instant, s: &Stats) {
    println!(
        "[{:>5}s] {label}: in_call={} hearing={} joined={} failed_join={} dropped={} reconnects={} disconnects={} cleanup_failed={}",
        started.elapsed().as_secs(),
        s.active.load(Relaxed),
        s.hearing.load(Relaxed),
        s.joined.load(Relaxed),
        s.failed_join.load(Relaxed),
        s.dropped.load(Relaxed),
        s.reconnects.load(Relaxed),
        s.disconnects.load(Relaxed),
        s.cleanup_failed.load(Relaxed),
    );
}

/// Connects and signs in with the invite. With `check`, owner invites are refused before
/// they are used; the scout checks once because the preview endpoint is rate limited per IP.
async fn sign_in(
    invite: &str,
    dir: &Path,
    name: &str,
    check: bool,
) -> Result<(Server, DeviceIdentity, Session)> {
    let link = InviteLink::parse(invite)?;
    let server = Server::connect(
        link.server.address.clone(),
        link.server.tls_fingerprint,
        Some(&link.server),
        dir,
    )
    .await?;
    if check {
        invite_name(&server, &link).await.context(
            "not a usable member invite (expired, used up, revoked, or an owner invite)",
        )?;
    }
    let (_, device) = DeviceIdentity::create(name)?;
    let session = server
        .sign_in(&device, Some(&link.code))
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok((server, device, session))
}

/// Leaves the server, with the newest session token when there is a key client.
async fn leave_server(
    server: &Server,
    session: &Session,
    keys: Option<&KeyClient<'_>>,
) -> Result<()> {
    let request = match keys {
        Some(keys) => keys.request(Method::DELETE, "/v1/me/membership"),
        None => server
            .request(Method::DELETE, "/v1/me/membership")
            .bearer_auth(&session.token),
    };
    timeout(CLEANUP_FOR, request.send())
        .await
        .context("leaving the server timed out")??
        .error_for_status()?;
    Ok(())
}

/// One step of the key flow: runs a queued key sync to completion, as the app does.
async fn key_step(keys: &mut KeyClient<'_>, step: Result<Option<Step>>) -> Result<()> {
    match step? {
        Some(Step::Sync) => keys.sync_queued().await,
        // A failed wrap or rotation turn is tried again later; it doesn't end the bot.
        Some(Step::Wrap) => {
            if let Err(error) = keys.sync().await {
                eprintln!("wrapping keys failed: {error:#}");
            }
            Ok(())
        }
        Some(Step::Update(_)) => Ok(()),
        None => Err(anyhow!("event stream closed")),
    }
}

async fn wait_for_key(keys: &mut KeyClient<'_>, scope: Scope) -> Result<()> {
    timeout(KEY_WAIT, async {
        while keys.current_key(scope).is_err() {
            let step = keys.next_step().await;
            key_step(keys, step).await?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("waiting for channel key")?
}

fn refresh_at(keys: &KeyClient<'_>) -> Instant {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let left = (keys.expires_at().max(0) as u64).saturating_sub(now);
    Instant::now() + Duration::from_secs(left.saturating_sub(left / 3 + 1))
}

/// A scout joins, finds the channel by name and leaves the server again.
async fn find_channel(invite: &str, args: &Args, stats: &Stats) -> Result<[u8; 32]> {
    let (server, device, session) =
        sign_in(invite, &args.data_dir.join("scout"), "Loadtest scout", true).await?;
    let mut keys = KeyClient::connect(&server, &device, &session).await;
    let found = match keys.as_mut() {
        Ok(keys) => lookup(keys, &args.channel_name).await,
        Err(error) => Err(anyhow!("{error:#}")),
    };
    if let Err(cleanup) = leave_server(&server, &session, keys.as_ref().ok()).await {
        stats.cleanup_failed.fetch_add(1, Relaxed);
        eprintln!("scout: leaving failed: {cleanup:#}");
    }
    found
}

async fn lookup(keys: &mut KeyClient<'_>, name: &str) -> Result<[u8; 32]> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let catalog: serde_json::Value = keys
            .request(Method::GET, "/v1/catalog")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let channels = catalog["channels"].as_array().context("no channels")?;
        for entry in channels.iter().filter(|c| c["kind"] == "voice") {
            let (Some(id), Some(ct)) = (entry["id"].as_str(), entry["name_ct"].as_str()) else {
                continue;
            };
            let id: [u8; 32] = decode(id)?;
            if let Ok(plain) = keys.decrypt_metadata(Metadata::ChannelName, &id, ct)
                && plain == name.as_bytes()
            {
                return Ok(id);
            }
        }
        if Instant::now() > deadline {
            bail!("no voice channel named {name:?} readable");
        }
        if let Ok(step) = timeout(Duration::from_secs(2), keys.next_step()).await {
            key_step(keys, step).await?;
        }
    }
}

async fn bot(
    n: usize,
    invite: &str,
    channel: [u8; 32],
    speaks: bool,
    dir: &Path,
    stats: &Stats,
    stop: watch::Receiver<bool>,
) {
    let (server, device, session) = match sign_in(
        invite,
        &dir.join(format!("bot{n}")),
        &format!("Loadtest {n}"),
        false,
    )
    .await
    {
        Ok(signed_in) => signed_in,
        Err(error) => {
            stats.failed_join.fetch_add(1, Relaxed);
            eprintln!("bot {n}: {error:#}");
            return;
        }
    };
    let mut keys = KeyClient::connect(&server, &device, &session).await;
    let mut joined = false;
    let result = match keys.as_mut() {
        Ok(keys) => in_call(keys, channel, speaks, stats, stop, &mut joined).await,
        Err(error) => Err(anyhow!("{error:#}")),
    };
    if let Err(error) = result {
        if joined {
            stats.dropped.fetch_add(1, Relaxed);
        } else {
            stats.failed_join.fetch_add(1, Relaxed);
        }
        eprintln!("bot {n}: {error:#}");
    }
    if let Err(error) = leave_server(&server, &session, keys.as_ref().ok()).await {
        stats.cleanup_failed.fetch_add(1, Relaxed);
        eprintln!("bot {n}: leaving failed: {error:#}");
    }
}

async fn in_call(
    keys: &mut KeyClient<'_>,
    channel: [u8; 32],
    speaks: bool,
    stats: &Stats,
    mut stop: watch::Receiver<bool>,
    joined: &mut bool,
) -> Result<()> {
    let scope = Scope {
        kind: Kind::Channel,
        id: channel,
    };
    tokio::select! {
        result = wait_for_key(keys, scope) => result?,
        _ = until_stopped(&mut stop) => return Ok(()),
    }
    let mut room = keys.join_voice(&channel).await?;
    let result = call(keys, &mut room, speaks, stats, &mut stop, joined).await;
    let _ = timeout(CLEANUP_FOR, room.leave()).await;
    result
}

async fn call(
    keys: &mut KeyClient<'_>,
    room: &mut VoiceRoom,
    speaks: bool,
    stats: &Stats,
    stop: &mut watch::Receiver<bool>,
    joined: &mut bool,
) -> Result<()> {
    let mut tone = None;
    if speaks {
        let mic = source();
        room.publish_audio(mic.clone()).await?;
        tone = Some(tokio::spawn(send_tone(mic, || TONE_HZ)));
    }
    let mut guard = InCall::new(stats);
    *joined = true;
    let mut check = interval(CHECK_EVERY);
    let mut refresh = refresh_at(keys);
    let outcome = loop {
        tokio::select! {
            _ = until_stopped(stop) => break Ok(()),
            _ = check.tick() => {
                let mut gone = None;
                let heard = timeout(
                    CHECK_FOR,
                    hear_tone_with_events(room, None, TONE_HZ, |event| {
                        count_room_event(&event, stats);
                        if let RoomEvent::Disconnected { reason } = event {
                            gone = Some(format!("{reason:?}"));
                            bail!("disconnected");
                        }
                        Ok(())
                    }),
                )
                .await;
                guard.heard(matches!(heard, Ok(Ok(()))));
                if let Some(reason) = gone {
                    break Err(anyhow!("LiveKit disconnected: {reason}"));
                }
            }
            event = room.next_event() => match event {
                Some(event @ RoomEvent::Disconnected { .. }) => {
                    count_room_event(&event, stats);
                    break Err(anyhow!("LiveKit disconnected"));
                }
                Some(event) => count_room_event(&event, stats),
                None => break Err(anyhow!("LiveKit event stream closed")),
            },
            step = keys.next_step() => {
                if let Err(error) = key_step(keys, step).await {
                    break Err(error);
                }
                // A rotation can land before this device's wrap; the tone check shows it.
                let _ = room.sync_key(keys);
            }
            () = tokio::time::sleep_until(refresh.into()) => {
                if let Err(error) = keys.refresh().await {
                    break Err(error.context("session refresh"));
                }
                refresh = refresh_at(keys);
            }
        }
    };
    if let Some(tone) = tone {
        tone.abort();
    }
    drop(guard);
    outcome
}

fn count_room_event(event: &RoomEvent, stats: &Stats) {
    match event {
        RoomEvent::Reconnecting => {
            stats.reconnects.fetch_add(1, Relaxed);
        }
        RoomEvent::Disconnected { .. } => {
            stats.disconnects.fetch_add(1, Relaxed);
        }
        _ => (),
    }
}

async fn until_stopped(stop: &mut watch::Receiver<bool>) {
    loop {
        let stopped = *stop.borrow_and_update();
        if stopped || stop.changed().await.is_err() {
            return;
        }
    }
}
