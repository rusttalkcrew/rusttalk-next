//! Stored files: upload, download, save, and plain words for what went wrong.

use std::{
    collections::{HashMap, VecDeque},
    fs,
    future::Future,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result};
use eframe::egui;
use reqwest::StatusCode;
use rusttalk_core::{
    client::{
        Attachment, BlobRef, FileClient, KeyClient, MessageBody, MessageError, Progress,
        RateLimited, UploadRejected, decode_frames, decode_thumbnail,
    },
    messages::fit_file_name,
};
use tokio::{
    sync::Semaphore,
    task::{self, JoinSet},
};
use url::Url;
use zeroize::Zeroizing;

use sha2::Digest as _;

use super::{Command, Ctx, Draft, Fetch, Queued, State, Update, directory::frame_image};
use crate::{
    link_cards::{Card, FILE_NAME, MAX_CARD_BYTES, MEDIA_TYPE, Made},
    server::Id,
    sticker_files::{Inline, Kind},
};
use rusttalk_core::client::prepare_file;
use std::time::{Duration, Instant};

/// At most this many downloads run at once per server; the others wait their turn.
/// Mostly thumbnails: on a slow route a screenful needs several at once.
const DOWNLOADS: usize = 10;

/// File transfers running in tasks of their own, so this server's chat, presence and
/// voice go on meanwhile. Only the loop changes these, and what the tasks feed into
/// (`ImageOriginals`, sent messages); a task just hands back its result.
pub(super) struct Jobs {
    tasks: JoinSet<Done>,
    downloads: Arc<Semaphore>,
    /// Downloads running or waiting their turn, to ask again after a reconnect.
    fetching: HashMap<task::Id, Download>,
    /// Messages with files uploading, by `lane`, with the ones sent after them.
    lanes: HashMap<Id, Lane>,
    /// Files being made ready to offer live (`photo_details::live_copy`), by task:
    /// the channel and the file, to ask again after a reconnect.
    preparing: HashMap<task::Id, (Id, PathBuf)>,
    /// Saves, set once the file is being written.
    writing: HashMap<task::Id, Arc<AtomicBool>>,
    /// Uploads that finished while the connection was down, still holding their lane;
    /// `next` hands them back once it is up.
    parked: VecDeque<(task::Id, Option<Done>)>,
}

/// A download to ask for again. Not a `Command`: some commands (a screen to share)
/// can't be shared between threads on Windows, and `State` is borrowed across awaits.
pub(super) enum Download {
    Image(BlobRef, Fetch),
    LinkCard(BlobRef),
    StickerFile(BlobRef, Kind),
    Save(BlobRef, PathBuf),
}

impl From<Download> for Command {
    fn from(download: Download) -> Self {
        match download {
            Download::Image(file, fetch) => Command::Image(file, fetch),
            Download::LinkCard(file) => Command::LinkCard(file),
            Download::StickerFile(file, kind) => Command::StickerFile(file, kind),
            Download::Save(file, path) => Command::Save(file, path),
        }
    }
}

enum Done {
    /// A picture's original to keep, when it should be.
    Fetched(Option<Original>),
    Uploaded(Box<Upload>),
    /// A file for a channel's shared files, uploaded but not shared yet.
    Stored(Result<Attachment>),
    /// A file ready to offer live, or the problem to show.
    Live(Result<crate::photo_details::LiveCopy, String>),
}

/// The message body with its uploaded files, and what to remove after sending; `None`
/// when an upload failed (removed again, and the failure shown).
pub(super) type Upload = (MessageBody, Option<Vec<Attachment>>);

/// Asked for while its lane was busy: it goes once the lane is free. Not a `Command`,
/// for the same reason as `Download`.
pub(super) enum Waiting {
    Send(Box<Draft>),
    Share(Id, Vec<PathBuf>),
}

impl From<Waiting> for Command {
    fn from(waiting: Waiting) -> Self {
        match waiting {
            Waiting::Send(draft) => Command::Send(*draft),
            Waiting::Share(channel, paths) => Command::ShareFiles(channel, paths),
        }
    }
}

struct Lane {
    task: task::Id,
    work: Work,
    /// Asked for after this one: they wait, so they can't arrive (or show their
    /// progress) before it.
    waiting: VecDeque<Waiting>,
}

/// What a lane's task is uploading.
enum Work {
    Message {
        draft: Box<Draft>,
        target: Target,
        /// Counts the message as sending until it is done with.
        sent: Queued,
    },
    /// Files for a channel's shared files, one at a time: `path` now, then `rest`.
    Share {
        path: PathBuf,
        rest: VecDeque<PathBuf>,
    },
}

/// A lane's upload finished, or failed to.
pub(super) enum Finished {
    Message(Box<Message>),
    Share(Box<Stored>),
    /// A file to offer live in this channel, or the problem to show.
    Live(Id, Result<crate::photo_details::LiveCopy, String>),
}

/// A message whose files finished uploading, or failed to.
pub(super) struct Message {
    pub draft: Draft,
    pub target: Target,
    /// `None` when the upload task itself stopped (a bug): nothing was sent.
    pub upload: Option<Upload>,
    /// To run now, in the order they were asked for.
    pub waiting: VecDeque<Waiting>,
    pub _sent: Queued,
}

/// A file for a channel's shared files, uploaded or not; sharing it is up to the loop.
pub(super) struct Stored {
    pub channel: Id,
    /// `None` when the upload task itself stopped (a bug).
    pub file: Option<Result<Attachment>>,
    /// The files still to share after this one.
    pub rest: VecDeque<PathBuf>,
    pub waiting: VecDeque<Waiting>,
}

impl Default for Jobs {
    fn default() -> Self {
        Self {
            tasks: JoinSet::new(),
            downloads: Arc::new(Semaphore::new(DOWNLOADS)),
            fetching: HashMap::new(),
            lanes: HashMap::new(),
            preparing: HashMap::new(),
            writing: HashMap::new(),
            parked: VecDeque::new(),
        }
    }
}

impl Jobs {
    /// Run a download once there is room for it; `again` asks for it once more.
    pub(super) fn download(
        &mut self,
        again: Download,
        work: impl Future<Output = Option<Original>> + Send + 'static,
    ) -> task::Id {
        let downloads = self.downloads.clone();
        let task = self.tasks.spawn(async move {
            let _turn = downloads.acquire_owned().await;
            Done::Fetched(work.await)
        });
        self.fetching.insert(task.id(), again);
        task.id()
    }

    /// A download saved to a file: `work` sets the flag it gets once it writes the
    /// file, after which it is never asked again (see `stop`).
    pub(super) fn save<F>(&mut self, again: Download, work: impl FnOnce(Arc<AtomicBool>) -> F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let writing = Arc::new(AtomicBool::new(false));
        let work = work(writing.clone());
        let task = self.download(again, async move {
            work.await;
            None
        });
        self.writing.insert(task, writing);
    }

    /// The draft back when it can go now; kept to go after the upload ahead of it in
    /// its lane otherwise.
    pub(super) fn wait(&mut self, draft: Draft) -> Option<Draft> {
        match self.lanes.get_mut(&lane(&draft)) {
            Some(busy) => {
                busy.waiting.push_back(Waiting::Send(Box::new(draft)));
                None
            }
            None => Some(draft),
        }
    }

    /// The files back when they can be shared now; kept to go after the upload ahead
    /// of them in the channel otherwise.
    pub(super) fn wait_share(&mut self, channel: Id, paths: Vec<PathBuf>) -> Option<Vec<PathBuf>> {
        match self.lanes.get_mut(&channel) {
            Some(busy) => {
                busy.waiting.push_back(Waiting::Share(channel, paths));
                None
            }
            None => Some(paths),
        }
    }

    /// Upload a message's files; `next` hands it back to send. Uploads take no turn
    /// from downloads: one per lane at most, and a message never waits behind them.
    pub(super) fn upload(
        &mut self,
        draft: Draft,
        sent: Queued,
        target: Target,
        work: impl Future<Output = Upload> + Send + 'static,
    ) {
        let task = self
            .tasks
            .spawn(async move { Done::Uploaded(Box::new(work.await)) });
        let lane = self::lane(&draft);
        let work = Work::Message {
            draft: Box::new(draft),
            target,
            sent,
        };
        self.lanes.insert(
            lane,
            Lane {
                task: task.id(),
                work,
                waiting: VecDeque::new(),
            },
        );
    }

    /// Upload `path` for the channel's shared files, with `rest` and `waiting` to go
    /// after it; `next` hands it back to share. It takes the channel's lane, as a
    /// message's files do: both show their progress in the same place.
    pub(super) fn store(
        &mut self,
        channel: Id,
        (path, rest): (PathBuf, VecDeque<PathBuf>),
        waiting: VecDeque<Waiting>,
        work: impl Future<Output = Result<Attachment>> + Send + 'static,
    ) {
        let task = self.tasks.spawn(async move { Done::Stored(work.await) });
        self.lanes.insert(
            channel,
            Lane {
                task: task.id(),
                work: Work::Share { path, rest },
                waiting,
            },
        );
    }

    /// Make a file ready to offer live off the loop, which goes on meanwhile; `next`
    /// hands it back to offer.
    pub(super) fn prepare_live(&mut self, channel: Id, path: PathBuf) {
        let name = file_name(&path);
        let original = path.clone();
        let task = self.tasks.spawn(async move {
            let live = task::spawn_blocking(move || crate::photo_details::live_copy(path, &name));
            Done::Live(live.await.unwrap_or_else(|error| Err(error.to_string())))
        });
        self.preparing.insert(task.id(), (channel, original));
    }

    pub(super) fn busy(&self) -> bool {
        !self.tasks.is_empty() || !self.parked.is_empty()
    }

    /// Whether a transfer is still running, for `next_offline`.
    pub(super) fn running(&self) -> bool {
        !self.tasks.is_empty()
    }

    /// The next finished upload; `None` for a finished download, whose picture
    /// original (if any) goes into `originals` here, on the loop.
    pub(super) async fn next(&mut self, originals: &mut ImageOriginals) -> Option<Finished> {
        let (task, done) = match self.parked.pop_front() {
            Some(parked) => parked,
            None => self.join().await?,
        };
        self.finish(task, done, originals)
    }

    /// While the connection is down: an upload that failed comes back, as it can't go
    /// anyway. A finished download is done with; an upload that finished waits for the
    /// connection, keeping its lane so what was sent after it still waits.
    pub(super) async fn next_offline(
        &mut self,
        originals: &mut ImageOriginals,
    ) -> Option<Finished> {
        loop {
            let (task, done) = self.join().await?;
            if self.fetching.contains_key(&task) || !uploaded(&done) {
                if let Some(finished) = self.finish(task, done, originals) {
                    return Some(finished);
                }
            } else {
                self.parked.push_back((task, done));
            }
        }
    }

    async fn join(&mut self) -> Option<(task::Id, Option<Done>)> {
        Some(match self.tasks.join_next_with_id().await? {
            Ok((task, done)) => (task, Some(done)),
            Err(error) => {
                tracing::error!(%error, "a file transfer stopped");
                (error.id(), None)
            }
        })
    }

    fn finish(
        &mut self,
        task: task::Id,
        done: Option<Done>,
        originals: &mut ImageOriginals,
    ) -> Option<Finished> {
        if self.fetching.remove(&task).is_some() {
            self.writing.remove(&task);
            if let Some(Done::Fetched(Some(original))) = done {
                originals.remember(original);
            }
            return None;
        }
        if let Some((channel, path)) = self.preparing.remove(&task) {
            let live = match done {
                Some(Done::Live(live)) => live,
                _ => Err(t!("files.open_failed", name = file_name(&path))),
            };
            return Some(Finished::Live(channel, live));
        }
        let lane = (self.lanes.iter())
            .find(|(_, lane)| lane.task == task)
            .map(|(lane, _)| *lane)?;
        let Lane { work, waiting, .. } = self.lanes.remove(&lane)?;
        Some(match work {
            Work::Message {
                draft,
                target,
                sent,
            } => Finished::Message(Box::new(Message {
                draft: *draft,
                target,
                upload: match done {
                    Some(Done::Uploaded(upload)) => Some(*upload),
                    _ => None,
                },
                waiting,
                _sent: sent,
            })),
            Work::Share { rest, .. } => Finished::Share(Box::new(Stored {
                channel: lane,
                file: match done {
                    Some(Done::Stored(file)) => Some(file),
                    _ => None,
                },
                rest,
                waiting,
            })),
        })
    }

    /// Stop every transfer, with the commands to ask for them again: each upload still
    /// running first, then the ones that waited for it. Uploads that already finished
    /// are kept, with their lanes, to go over the next connection: asking for them again
    /// would store their files twice.
    pub(super) fn stop(&mut self) -> Vec<Command> {
        // A download that finished is done with, even when nobody took its result yet:
        // saving it again could overwrite changes made to the saved file since.
        while let Some(done) = self.tasks.try_join_next_with_id() {
            let (task, done) = match done {
                Ok((task, done)) => (task, Some(done)),
                Err(error) => (error.id(), None),
            };
            // A failed upload is asked again, as one still running is.
            if self.fetching.remove(&task).is_none() && uploaded(&done) {
                self.parked.push_back((task, done));
            }
        }
        // Dropping the old set aborts its tasks.
        let Self {
            fetching,
            lanes,
            preparing,
            writing,
            parked,
            ..
        } = std::mem::take(self);
        let (kept, lanes): (HashMap<_, _>, HashMap<_, _>) = (lanes.into_iter())
            .partition(|(_, lane)| parked.iter().any(|(task, _)| *task == lane.task));
        // A live file made ready meanwhile waits for the connection too.
        let (ready, preparing): (HashMap<_, _>, HashMap<_, _>) = (preparing.into_iter())
            .partition(|(task, _)| parked.iter().any(|(parked, _)| parked == task));
        (self.lanes, self.parked, self.preparing) = (kept, parked, ready);
        // A save whose file is being written has a single owner: that write.
        let mut again: Vec<Command> = (fetching.into_iter())
            .filter(|(task, _)| !writing.get(task).is_some_and(|w| w.load(Ordering::Relaxed)))
            .map(|(_, download)| Command::from(download))
            .collect();
        again.extend(
            (preparing.into_values()).map(|(channel, path)| Command::SendLive(channel, path)),
        );
        for (lane, Lane { work, waiting, .. }) in lanes {
            again.push(match work {
                Work::Message {
                    mut draft, sent, ..
                } => {
                    draft.queued = sent;
                    Command::Send(*draft)
                }
                // The file uploading now is shared from the start again, then the rest.
                Work::Share { path, rest } => {
                    Command::ShareFiles(lane, std::iter::once(path).chain(rest).collect())
                }
            });
            again.extend(waiting.into_iter().map(Command::from));
        }
        again
    }
}

/// Whether a task's upload finished, to go over the next connection.
fn uploaded(done: &Option<Done>) -> bool {
    match done {
        Some(Done::Uploaded(upload)) => upload.1.is_some(),
        Some(Done::Stored(file)) => file.is_ok(),
        // A live file made ready: offered once connected, not copied again.
        Some(Done::Live(live)) => live.is_ok(),
        _ => false,
    }
}

/// Messages in the same channel, or to the same person, go out in the order sent.
fn lane(draft: &Draft) -> Id {
    draft.peer.unwrap_or(draft.channel)
}

/// Channel, message ID, whether it is a page, whether it is a forum post.
pub(super) type Target = (Id, Id, bool, bool);

/// Files to upload with a message: picked files, a link preview, other servers' emoji.
pub(super) type Uploads = (Vec<PathBuf>, Option<Arc<Made>>, Vec<Inline>);

/// Upload the files into `body`; with what to remove after sending (a preview that
/// didn't make it), or `None` when an upload failed.
/// A link preview that fails to upload is left out, without failing the message.
/// Files already in `body` are kept ones (see `Draft::keep`): never removed here.
pub(super) async fn upload_all(
    ctx: &Ctx,
    url: &Url,
    client: &FileClient,
    // With the server's stored files per message.
    (channel, max): (Id, usize),
    body: &mut MessageBody,
    (files, preview, inline): Uploads,
) -> Option<Vec<Attachment>> {
    let kept = body.attachments.len();
    if let Some(first) = files.first() {
        let label = match files.len() {
            1 => file_name(first),
            count => t!("files.count", count = count),
        };
        let count = files.len() as f32;
        let shown = {
            let (ctx, url) = (ctx.clone(), url.clone());
            move |done: f32| {
                let what = Some((label.clone(), done / count));
                ctx.send(Update::Uploading(url.clone(), channel, what));
            }
        };
        shown(0.0);
        let uploaded = upload(client, &channel, files, &mut body.attachments, shown).await;
        ctx.send(Update::Uploading(url.clone(), channel, None));
        if let Err(error) = uploaded {
            tracing::warn!(error = %format_args!("{error:#}"), "uploading a file failed");
            discard(client, &body.attachments[kept..]).await;
            ctx.send(Update::Failed(upload_problem(&error)));
            return None;
        }
    }
    // A preview that didn't make it is removed only after the message went out.
    let mut leftover = Vec::new();
    if let Some(made) = preview.filter(|_| body.attachments.len() < max) {
        match upload_preview(client, &channel, made).await {
            Preview::Sent(attachment) => body.attachments.push(attachment),
            Preview::Left(prepared) => leftover.extend(prepared),
        }
    }
    // Emoji and stickers from other servers go along as small files of their own type.
    for picture in inline
        .iter()
        .take(max.saturating_sub(body.attachments.len()))
    {
        match upload_inline(client, &channel, picture).await {
            Ok(attachment) => body.attachments.push(attachment),
            Err(error) => {
                tracing::warn!(error = %format_args!("{error:#}"), "uploading an emoji file failed");
                discard(client, &body.attachments[kept..]).await;
                at_most(CLEANUP, discard(client, &leftover)).await;
                ctx.send(Update::Failed(upload_problem(&error)));
                return None;
            }
        }
    }
    Some(leftover)
}

/// Send the message with its uploaded files (those after the `kept` ones); `false`
/// when it didn't go. A DM the other person re-keyed just now is sent once more.
#[allow(clippy::too_many_arguments)]
pub(super) async fn post(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    state: &mut State,
    (channel, id, page, forum_post): Target,
    // The person a DM is with.
    peer: Option<Id>,
    mut body: MessageBody,
    (kept, mut leftover): (usize, Vec<Attachment>),
) -> Result<bool> {
    // Its files may have uploaded over an earlier connection, which saw this DM as
    // private: this one must too, or the message (and its files' keys) stays here.
    if let Some(peer) = peer
        && !super::dm_safe(ctx, url, client, state, &channel, &peer).await
    {
        let files = client.file_client();
        discard(&files, &body.attachments[kept..]).await;
        at_most(CLEANUP, discard(&files, &leftover)).await;
        return Ok(false);
    }
    let mut pacing = Pacing::default();
    let mut posted = loop {
        let posted = post_once(client, &channel, id, page, &body).await;
        let Some(wait) = pacing.wait(&posted) else {
            break posted;
        };
        ctx.send(Update::SlowDown(url.clone(), channel, true));
        tracing::info!(?wait, "message rate limited; sending again shortly");
        tokio::time::sleep(wait).await;
    };
    if pacing.tries > 0 {
        ctx.send(Update::SlowDown(url.clone(), channel, false));
    }
    // The other person re-keyed the DM just now: wait for the new key (they wrap it
    // for us after a short random pause) and send once more, whatever this was
    // (text, sticker, file or friend message).
    // The new key gets the same check as the first send's.
    if let Some(peer) = peer
        && posted.as_ref().is_err_and(conflict)
    {
        super::dm_key(client, super::dm_scope(channel)).await;
        if !super::dm_safe(ctx, url, client, state, &channel, &peer).await {
            let files = client.file_client();
            discard(&files, &body.attachments[kept..]).await;
            at_most(CLEANUP, discard(&files, &leftover)).await;
            return Ok(false);
        }
        posted = post_once(client, &channel, id, page, &body).await;
    }
    let (record, posted_body) = match posted {
        Ok(record) => {
            let opened = client.open_message(&channel, &record).await?;
            (record, opened)
        }
        Err(error) if forum_post => {
            // A lost response can hide a successful commit. Verify the original
            // ID on this device before treating a retry as delivered.
            let record = match client.message(&channel, &id).await {
                Ok(record)
                    if record.person == *ctx.identity.certificate.person_id()
                        && record.sender_device
                            == ctx.identity.certificate.signing_key().to_bytes() =>
                {
                    record
                }
                result => {
                    // When offline we cannot tell whether the record references
                    // the preview. Let unreferenced uploads expire in that case.
                    if result.is_err_and(|e| gone(&e)) {
                        leftover.extend(body.attachments.drain(kept..));
                    }
                    at_most(CLEANUP, discard(&client.file_client(), &leftover)).await;
                    return Err(error);
                }
            };
            let opened = client.open_message(&channel, &record).await?;
            leftover.extend(
                body.attachments
                    .drain(kept..)
                    .filter(|a| !opened.attachments.contains(a)),
            );
            (record, opened)
        }
        Err(error) => {
            let files = client.file_client();
            discard(&files, &body.attachments[kept..]).await;
            at_most(CLEANUP, discard(&files, &leftover)).await;
            return Err(error);
        }
    };
    state.sent(ctx, url, channel, &record, &posted_body);
    at_most(CLEANUP, discard(&client.file_client(), &leftover)).await;
    Ok(true)
}

/// How often, and how long at most, a message waits when the server asks to slow down.
/// It waits on this server's loop, so later messages keep their order; events still
/// get their turn between messages. A longer wait gives the message back instead.
const SLOW_DOWN_TRIES: u32 = 5;
const SLOW_DOWN_WAIT: Duration = Duration::from_secs(10);

/// A message's tries while the server asks it to slow down.
#[derive(Default)]
pub(super) struct Pacing {
    tries: u32,
}

impl Pacing {
    /// How long to wait before sending again after `result`; `None` to stop here.
    pub(super) fn wait<T>(&mut self, result: &Result<T>) -> Option<Duration> {
        let limited = result.as_ref().err()?.downcast_ref::<RateLimited>()?;
        (self.tries < SLOW_DOWN_TRIES && limited.0 <= SLOW_DOWN_WAIT).then(|| {
            self.tries += 1;
            limited.0
        })
    }
}

async fn post_once(
    client: &mut KeyClient<'_>,
    channel: &Id,
    id: Id,
    page: bool,
    body: &MessageBody,
) -> Result<rusttalk_core::client::MessageRecord> {
    match page {
        true => client.post_page(channel, id, body).await,
        false => client.post_message(channel, id, body).await,
    }
}

/// Upload another server's emoji or sticker as a small file (no thumbnail) on this one.
async fn upload_inline(client: &FileClient, channel: &Id, picture: &Inline) -> Result<Attachment> {
    let (attachment, _) = prepare_file(
        &picture.file_name(),
        picture.kind.media_type(),
        &picture.bytes,
        &[],
    )?;
    client
        .upload_prepared(channel, &attachment, &picture.bytes, None, None)
        .await?;
    Ok(attachment)
}

/// How long removing a preview that didn't make it may hold up this server's loop.
const CLEANUP: std::time::Duration = std::time::Duration::from_secs(5);

/// Run `work`, giving up after `limit`.
async fn at_most(limit: std::time::Duration, work: impl Future<Output = ()>) {
    if tokio::time::timeout(limit, work).await.is_err() {
        tracing::info!("removing an unsent link preview took too long");
    }
}

/// Upload a link preview within what is left of its time. Otherwise the message goes
/// without it; the error holds the prepared file (when there was one) to remove,
/// since part of it, or all of it with a lost answer, may be stored.
async fn upload_preview(client: &FileClient, channel: &Id, made: Arc<Made>) -> Preview {
    let Some(json) = preview_file(&made) else {
        return Preview::Left(None);
    };
    let prepare = {
        let (json, made) = (json.clone(), made.clone());
        // The thumbnail decodes the page's picture: with limits, off the async workers.
        async move {
            tokio::task::spawn_blocking(move || {
                prepare_file(
                    FILE_NAME,
                    MEDIA_TYPE,
                    &json,
                    made.picture.as_deref().unwrap_or_default(),
                )
            })
            .await
            .ok()?
            .ok()
        }
    };
    let upload = |attachment: Attachment, thumbnail: Option<Vec<u8>>| {
        let json = &json;
        async move {
            client
                .upload_prepared(channel, &attachment, json, thumbnail.as_deref(), None)
                .await
        }
    };
    within(made.deadline, prepare, upload).await
}

/// How a link preview's upload went.
enum Preview {
    Sent(Attachment),
    /// Left out; the prepared file, if it got that far, is removed after sending.
    Left(Option<Attachment>),
}

/// Prepare and upload under one deadline: the uploaded file, or the prepared one (if
/// it got that far) to remove after a failure or when time ran out.
async fn within<F>(
    deadline: Instant,
    prepare: impl Future<Output = Option<(Attachment, Option<Vec<u8>>)>>,
    upload: impl FnOnce(Attachment, Option<Vec<u8>>) -> F,
) -> Preview
where
    F: Future<Output = Result<()>>,
{
    let mut prepared = None;
    let work = async {
        let (attachment, thumbnail) = prepare.await?;
        prepared = Some(attachment.clone());
        match upload(attachment.clone(), thumbnail).await {
            Ok(()) => Some(attachment),
            Err(error) => {
                tracing::info!(error = %format_args!("{error:#}"), "uploading a link preview failed");
                None
            }
        }
    };
    let left = deadline.saturating_duration_since(Instant::now());
    match tokio::time::timeout(left, work).await {
        Ok(Some(attachment)) => Preview::Sent(attachment),
        Ok(None) => Preview::Left(prepared),
        Err(_) => {
            tracing::info!("uploading a link preview took too long");
            Preview::Left(prepared)
        }
    }
}

/// The preview's file, unless it is too big or its time is up.
fn preview_file(made: &Made) -> Option<Vec<u8>> {
    let json = made.card.encode();
    (json.len() <= MAX_CARD_BYTES as usize && Instant::now() < made.deadline).then_some(json)
}

/// Delete a message, then its stored files.
pub(super) async fn delete(
    ctx: &Ctx,
    url: &Url,
    client: &KeyClient<'_>,
    state: &mut State,
    (channel, id, sender): (Id, Id, Id),
    files: Vec<Id>,
) -> Result<()> {
    match client.delete_message(&channel, &id).await {
        // Already gone there counts as deleted, so a DM delete can finish.
        Err(error) if !gone(&error) => {
            ctx.send(Update::NotDeleted(url.clone(), channel, id));
            return Err(error);
        }
        _ => state.deleted(ctx, url, channel, id),
    }
    for file in files {
        if let Err(error) = client.delete_message_file(&file, &sender).await
            && !gone(&error)
        {
            tracing::warn!(error = %format_args!("{error:#}"), "deleting a stored file failed");
        }
    }
    Ok(())
}

/// Download and read a link preview file, refusing anything too big to be one.
pub(super) async fn link_card(ctx: &Ctx, client: &FileClient, file: BlobRef) {
    let id = file.id;
    let card = async {
        anyhow::ensure!(file.size <= MAX_CARD_BYTES, "link preview too big");
        let bytes = client.download_file(&file, None).await?;
        Card::decode(&bytes).context("unreadable link preview")
    };
    let card = card.await.map_err(|error| {
        tracing::info!(error = %format_args!("{error:#}"), "loading a link preview failed");
        gone(&error)
    });
    ctx.send(Update::LinkCard(id, card));
}

/// Download another server's emoji or sticker file, refuse anything an app could not have
/// made, and decode it.
pub(super) async fn sticker_file(ctx: &Ctx, client: &FileClient, file: BlobRef, kind: Kind) {
    let id = file.id;
    let picture = async {
        anyhow::ensure!(
            file.size as usize <= rusttalk_core::keys::IMAGE_PLAINTEXT,
            "emoji file too big"
        );
        let bytes = client.download_file(&file, None).await?;
        tokio::task::spawn_blocking(move || {
            let frames = crate::sticker_files::decode(&bytes, kind)?;
            Ok(crate::server::Picture::new(
                sha2::Sha256::digest(&bytes).into(),
                frames.into_iter().map(frame_image).collect(),
                Arc::new(bytes),
            ))
        })
        .await?
    };
    let picture = picture.await.map_err(|error: anyhow::Error| {
        tracing::info!(error = %format_args!("{error:#}"), "loading an emoji file failed");
        gone(&error)
    });
    ctx.send(Update::StickerFile(id, picture));
}

/// Decoded memory one picture may use: in the viewer, and playing small in the chat.
const FULL_BUDGET: usize = 64 * 1024 * 1024;
const INLINE_BUDGET: usize = 24 * 1024 * 1024;

/// Keep recent inline originals to decode at full size without downloading twice.
const ORIGINALS_BUDGET: usize = 8 * crate::files::MIB as usize;
const ORIGINALS_COUNT: usize = 8;
type ImageBytes = Arc<Zeroizing<Vec<u8>>>;

/// A downloaded original to keep: the `ImageOriginals::generation` it was asked in.
pub(super) type Original = (u64, BlobRef, ImageBytes);

/// What a picture download needs from `ImageOriginals`, taken on the loop.
pub(super) struct Cached {
    generation: u64,
    bytes: Option<ImageBytes>,
}

#[derive(Default)]
pub(super) struct ImageOriginals {
    list: VecDeque<(BlobRef, ImageBytes)>,
    /// Counts `clear`s, so a download asked for before one can't put its original back.
    generation: u64,
}

impl ImageOriginals {
    pub(super) fn clear(&mut self) {
        self.list.clear();
        self.generation += 1;
    }

    /// The original already here for this fetch, if any.
    pub(super) fn lookup(&self, file: &BlobRef, fetch: Fetch) -> Cached {
        let bytes = (fetch != Fetch::Thumbnail)
            .then(|| self.list.iter().find(|(blob, _)| blob == file))
            .flatten()
            .map(|(_, bytes)| Arc::clone(bytes));
        Cached {
            generation: self.generation,
            bytes,
        }
    }

    fn remember(&mut self, (generation, file, bytes): Original) {
        if generation != self.generation {
            return;
        }
        self.list.push_back((file, bytes));
        while self.list.len() > ORIGINALS_COUNT
            || self
                .list
                .iter()
                .map(|(_, bytes)| bytes.len())
                .sum::<usize>()
                > ORIGINALS_BUDGET
        {
            self.list.pop_front();
        }
    }
}

/// Download and decode a picture as asked; with its original to keep, if it should be.
pub(super) async fn image(
    ctx: &Ctx,
    url: &Url,
    client: &FileClient,
    cached: Cached,
    file: BlobRef,
    fetch: Fetch,
) -> Option<Original> {
    let (frames, keep) =
        match image_frames(cached.bytes, fetch, client.download_file(&file, None)).await {
            Ok((frames, keep)) => (Ok(frames), keep),
            Err(error) => {
                tracing::warn!(error = %format_args!("{error:#}"), "loading a picture failed");
                (Err(gone(&error)), None)
            }
        };
    let original = keep.map(|bytes| (cached.generation, file.clone(), bytes));
    ctx.send(Update::Image(url.clone(), file, fetch, frames));
    original
}

/// Decode `cached`, or else what `download` brings; with the downloaded bytes when
/// they should be kept for a later full-size view.
async fn image_frames(
    cached: Option<ImageBytes>,
    fetch: Fetch,
    download: impl Future<Output = Result<Vec<u8>>>,
) -> Result<(Vec<(egui::ColorImage, u32)>, Option<ImageBytes>)> {
    let remember = fetch == Fetch::Inline && cached.is_none();
    let bytes = match cached {
        Some(bytes) => bytes,
        None => Arc::new(Zeroizing::new(download.await?)),
    };
    let keep = (remember && bytes.len() <= ORIGINALS_BUDGET).then(|| Arc::clone(&bytes));
    // Received pictures are hostile: decode with limits, off the async workers.
    let frames = tokio::task::spawn_blocking(move || -> Result<_> {
        Ok(match fetch {
            Fetch::Thumbnail => vec![still(decode_thumbnail(&bytes)?)],
            Fetch::Full => decode_frames(&bytes, None, FULL_BUDGET)?
                .into_iter()
                .map(frame_image)
                .collect(),
            Fetch::Copy => decode_frames(&bytes, None, FULL_BUDGET)?
                .into_iter()
                .take(1)
                .map(frame_image)
                .collect(),
            Fetch::Inline => {
                decode_frames(&bytes, Some(crate::files::THUMBNAIL as u32), INLINE_BUDGET)?
                    .into_iter()
                    .map(frame_image)
                    .collect()
            }
        })
    })
    .await??;
    Ok((frames, keep))
}

fn still(image: image::DynamicImage) -> (egui::ColorImage, u32) {
    let image = image.into_rgba8();
    let size = [image.width() as usize, image.height() as usize];
    (
        egui::ColorImage::from_rgba_unmultiplied(size, image.as_raw()),
        0,
    )
}

/// Download a file and save it here; `writing` is set once the file is written.
pub(super) async fn save(
    ctx: &Ctx,
    client: &FileClient,
    file: BlobRef,
    path: PathBuf,
    writing: Arc<AtomicBool>,
) {
    let id = file.id;
    let failed = |error: anyhow::Error| {
        tracing::warn!(error = %format_args!("{error:#}"), "saving a file failed");
        gone(&error)
    };
    let shown = ctx.clone();
    let progress = Arc::new(move |done: u64, total: u64| {
        shown.send(Update::SaveProgress(id, done as f32 / total.max(1) as f32));
    });
    let bytes = match client.download_file(&file, Some(progress)).await {
        Ok(bytes) => bytes,
        Err(error) => return ctx.send(Update::Saved(id, Err(failed(error)))),
    };
    // The write owns the file from here and says how it went, also when this task is
    // stopped meanwhile.
    writing.store(true, Ordering::Relaxed);
    let ctx = ctx.clone();
    let _ = tokio::task::spawn_blocking(move || {
        ctx.send(Update::Saved(id, save_file(&path, &bytes).map_err(failed)));
    })
    .await;
}

/// The largest file that still fits the server's 32 MiB blob limit with its
/// 16-byte tag per 64 KiB chunk.
pub const MAX_FILE: u64 = 32 * 1024 * 1024 - 8 * 1024;
const _: () = assert!(MAX_FILE + MAX_FILE.div_ceil(64 * 1024) * 16 <= 32 * 1024 * 1024);

/// Encrypt and upload each file, adding it to `out` so a failure can remove the earlier ones.
async fn upload(
    client: &FileClient,
    channel: &Id,
    files: Vec<PathBuf>,
    out: &mut Vec<Attachment>,
    shown: impl Fn(f32) + Clone + Send + Sync + 'static,
) -> Result<()> {
    for (at, path) in files.into_iter().enumerate() {
        let name = file_name(&path);
        let media_type = media_type(&path);
        let bytes = read(path).await?;
        let shown = shown.clone();
        let progress = Arc::new(move |done: u64, total: u64| {
            shown(at as f32 + done as f32 / total.max(1) as f32);
        });
        out.push(
            client
                .upload_file(channel, &name, media_type, &bytes, Some(progress))
                .await?,
        );
    }
    Ok(())
}

/// A file to upload, refusing one bigger than the server's blob limit; photos lose
/// their details (see `photo_details`).
async fn read(path: PathBuf) -> Result<Vec<u8>> {
    tokio::task::spawn_blocking(move || {
        let file = fs::File::open(&path)?;
        let size = file.metadata()?.len();
        if size > MAX_FILE {
            return Err(StoredFileTooLarge(size, file_name(&path)).into());
        }
        let mut bytes = Vec::new();
        file.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_FILE {
            return Err(StoredFileTooLarge(bytes.len() as u64, file_name(&path)).into());
        }
        // Before encryption: photo details come off here, unless they are kept.
        Ok(crate::photo_details::prepare(bytes, &file_name(&path))?)
    })
    .await?
}

/// Load a channel's shared files; when that fails, say so and show none.
pub(super) async fn shared(ctx: &Ctx, url: &Url, client: &mut KeyClient<'_>, channel: Id) {
    let list = client.shared_files(&channel).await.unwrap_or_else(|error| {
        tracing::warn!(error = %format_args!("{error:#}"), "loading shared files failed");
        ctx.send(Update::Failed(t!("files.shared_failed").into()));
        Vec::new()
    });
    ctx.send(Update::SharedFiles(url.clone(), channel, list));
}

/// Upload files into a channel's shared files one at a time, then load the list again.
/// They go without thumbnails: a thumbnail would expire while its file stays.
/// Each file is read, encrypted and uploaded in a task of its own (see `Jobs::store`),
/// so this server's chat and voice go on meanwhile; `stored` shares it, on the loop.
/// Returns what waited for the channel, to run now, once nothing is left to share.
pub(super) async fn share(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    jobs: &mut Jobs,
    channel: Id,
    (mut paths, waiting): (VecDeque<PathBuf>, VecDeque<Waiting>),
) -> VecDeque<Waiting> {
    let Some(path) = paths.pop_front() else {
        ctx.send(Update::Uploading(url.clone(), channel, None));
        shared(ctx, url, client, channel).await;
        return waiting;
    };
    let work = {
        let (ctx, url, blobs, path) =
            (ctx.clone(), url.clone(), client.file_client(), path.clone());
        async move { store(&ctx, &url, &blobs, channel, path).await }
    };
    jobs.store(channel, (path, paths), waiting, work);
    VecDeque::new()
}

/// Read, encrypt and upload one file for the shared files, showing how far it got.
async fn store(
    ctx: &Ctx,
    url: &Url,
    client: &FileClient,
    channel: Id,
    path: PathBuf,
) -> Result<Attachment> {
    let name = file_name(&path);
    let shown: Progress = {
        let (ctx, url, name) = (ctx.clone(), url.clone(), name.clone());
        Arc::new(move |done: u64, total: u64| {
            let what = Some((name.clone(), done as f32 / total.max(1) as f32));
            ctx.send(Update::Uploading(url.clone(), channel, what));
        })
    };
    shown(0, 1);
    let bytes = read(path.clone()).await?;
    let (file, _) = prepare_file(&name, media_type(&path), &bytes, &[])?;
    client
        .upload_prepared(&channel, &file, &bytes, None, Some(shown))
        .await?;
    Ok(file)
}

/// A file for the shared files finished uploading: share it, then go on with the next
/// one. After a failure, shown here, the rest isn't shared. Returns what `share` does.
pub(super) async fn stored(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    jobs: &mut Jobs,
    Stored {
        channel,
        file,
        rest,
        waiting,
    }: Stored,
) -> VecDeque<Waiting> {
    let shared = match file {
        Some(Ok(file)) => share_stored(client, channel, &file).await,
        Some(Err(error)) => Err(error),
        None => Err(anyhow::anyhow!("the upload task stopped")),
    };
    let rest = match shared {
        Ok(()) => rest,
        Err(error) => {
            tracing::warn!(error = %format_args!("{error:#}"), "sharing a file failed");
            ctx.send(Update::Failed(upload_problem(&error)));
            VecDeque::new()
        }
    };
    share(ctx, url, client, jobs, channel, (rest, waiting)).await
}

/// Add an uploaded file to the channel's shared files, or remove it again.
async fn share_stored(client: &mut KeyClient<'_>, channel: Id, file: &Attachment) -> Result<()> {
    // Asked to slow down: wait as for a message, rather than throw the upload away.
    let mut pacing = Pacing::default();
    let mut shared = loop {
        let shared = client.share_file(&channel, file).await;
        let Some(wait) = pacing.wait(&shared) else {
            break shared;
        };
        tracing::info!(?wait, "sharing a file rate limited; trying again shortly");
        tokio::time::sleep(wait).await;
    };
    // The channel just got a new key: take it and try once more.
    if code(shared.as_ref().err()) == Some("epoch_changed") && client.sync_now().await.is_ok() {
        shared = client.share_file(&channel, file).await;
    }
    if let Err(error) = shared {
        discard(&client.file_client(), std::slice::from_ref(file)).await;
        return Err(error);
    }
    Ok(())
}

/// Remove a shared file, then load the list again.
pub(super) async fn unshare(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    (channel, id, uploader): (Id, Id, Id),
) {
    if let Err(error) = client.delete_message_file(&id, &uploader).await
        && !gone(&error)
    {
        tracing::warn!(error = %format_args!("{error:#}"), "removing a shared file failed");
        ctx.send(Update::Failed(t!("files.remove_failed").into()));
    }
    shared(ctx, url, client, channel).await;
}

/// Remove uploaded files that will not be sent after all.
async fn discard(client: &FileClient, files: &[Attachment]) {
    for file in files {
        for blob in std::iter::once(&file.file).chain(&file.thumbnail) {
            if let Err(error) = client.delete_file(&blob.id).await {
                tracing::warn!(error = %format_args!("{error:#}"), "removing an unsent file failed");
            }
        }
    }
}

pub fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || t!("files.unnamed").into(),
        |name| fit_file_name(&name.to_string_lossy()),
    )
}

/// Only a hint for the receiver; images are recognised by their contents.
fn media_type(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("pdf") => "application/pdf",
        _ => "application/octet-stream",
    }
}

/// The server answered 409, as for a message sent in an epoch that just ended.
pub(super) fn conflict(error: &anyhow::Error) -> bool {
    status(error) == Some(StatusCode::CONFLICT)
}

fn status(error: &anyhow::Error) -> Option<StatusCode> {
    error
        .downcast_ref::<UploadRejected>()
        .map(|rejected| rejected.status)
        .or_else(|| {
            error
                .downcast_ref::<reqwest::Error>()
                .and_then(reqwest::Error::status)
        })
}

/// The server no longer has this file: it expired or was deleted.
pub(super) fn gone(error: &anyhow::Error) -> bool {
    status(error) == Some(StatusCode::NOT_FOUND)
}

/// The API's error code for a refused upload or share.
fn code(error: Option<&anyhow::Error>) -> Option<&str> {
    error?
        .downcast_ref::<UploadRejected>()
        .map(|r| r.code.as_str())
}

#[derive(Debug)]
struct StoredFileTooLarge(u64, String);

impl std::fmt::Display for StoredFileTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "stored file exceeds client limit ({} bytes)", self.0)
    }
}

impl std::error::Error for StoredFileTooLarge {}

pub(super) fn upload_problem(error: &anyhow::Error) -> String {
    if let Some(StoredFileTooLarge(size, name)) = error.downcast_ref::<StoredFileTooLarge>() {
        return crate::files::too_big(name, *size);
    }
    if let Some(unremovable) = error.downcast_ref::<crate::photo_details::Unremovable>() {
        return unremovable.to_string();
    }
    if error.downcast_ref::<MessageError>() == Some(&MessageError::ServerUpdateRequired) {
        return t!("net.rotation_update").into();
    }
    if error.is::<RateLimited>() {
        return t!("net.slow_down").into();
    }
    match (status(error), code(Some(error))) {
        (_, Some("shared_limit")) => t!("files.err_shared_limit"),
        (_, Some("file_too_large")) => t!("files.err_too_large"),
        (_, Some("file_member_quota")) => t!("files.err_member_quota"),
        (_, Some("file_server_quota")) => t!("files.err_server_quota"),
        (_, Some("new_member_rules")) => t!("new_members.refused"),
        (Some(StatusCode::PAYLOAD_TOO_LARGE), _) => {
            t!("files.err_no_room")
        }
        (Some(StatusCode::SERVICE_UNAVAILABLE), _) => {
            t!("files.err_busy")
        }
        (Some(StatusCode::FORBIDDEN), _) => t!("files.err_forbidden"),
        _ => t!("files.err_failed"),
    }
    .into()
}

/// Write next to the target first, so a failed download leaves no partial file.
fn save_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let folder = path.parent().context("no folder to save in")?;
    let mut file = tempfile::NamedTempFile::new_in(folder)?;
    file.write_all(bytes)?;
    file.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_the_server_slowed_down_is_sent_again_after_retry_after() {
        let limited = |seconds| Err::<(), _>(RateLimited(Duration::from_secs(seconds)).into());
        let mut pacing = Pacing::default();
        // Kept and sent again after the server's Retry-After, a few times.
        for _ in 0..SLOW_DOWN_TRIES {
            assert_eq!(pacing.wait(&limited(2)), Some(Duration::from_secs(2)));
        }
        // Then it goes back to the composer, as when the server keeps refusing.
        assert_eq!(pacing.wait(&limited(2)), None);

        // A long wait (such as a new DM an hour) gives it back at once; it isn't held up.
        let long = SLOW_DOWN_WAIT.as_secs() + 1;
        assert_eq!(Pacing::default().wait(&limited(long)), None);
        // Sent, or refused for another reason: nothing to wait for.
        assert_eq!(Pacing::default().wait(&Ok(())), None);
        let other = Err::<(), _>(anyhow::anyhow!("offline"));
        assert_eq!(Pacing::default().wait(&other), None);
    }

    fn prepared() -> Option<(Attachment, Option<Vec<u8>>)> {
        let (attachment, thumbnail) = prepare_file(FILE_NAME, MEDIA_TYPE, b"{}", b"").unwrap();
        Some((attachment, thumbnail))
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn downloads_run_a_few_at_a_time_off_the_loop() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (running, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let mut jobs = Jobs::default();
        for _ in 0..DOWNLOADS * 3 {
            let (running, most) = (running.clone(), most.clone());
            let again = Download::LinkCard(BlobRef::for_tests([1; 32]));
            jobs.download(again, async move {
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                running.fetch_sub(1, Ordering::SeqCst);
                None
            });
        }
        let mut originals = ImageOriginals::default();
        while jobs.busy() {
            let next = jobs.next(&mut originals).await;
            assert!(next.is_none(), "a download hands nothing back");
        }
        assert_eq!(most.load(Ordering::SeqCst), DOWNLOADS);
        assert!(
            jobs.stop().is_empty(),
            "finished downloads aren't asked again"
        );
    }

    fn draft(channel: u8, text: &str) -> Draft {
        Draft {
            forum_post: false,
            id: [0; 32],
            channel: [channel; 32],
            peer: None,
            text: text.into(),
            reply_to: None,
            edit_of: None,
            revision: 0,
            files: Vec::new(),
            sensitive: false,
            keep: Vec::new(),
            sticker: None,
            friend: None,
            poke: false,
            poll: None,
            voice_request: None,
            preview: None,
            inline: Vec::new(),
            queued: Queued::default(),
        }
    }

    fn target(draft: &Draft) -> Target {
        (draft.channel, draft.id, false, false)
    }

    fn texts(commands: &[Command]) -> Vec<&str> {
        (commands.iter())
            .map(|command| match command {
                Command::Send(draft) => draft.text.as_str(),
                // Shares are named by their first file.
                Command::ShareFiles(_, paths) => paths[0].to_str().unwrap(),
                _ => "download",
            })
            .collect()
    }

    fn message(finished: Finished) -> Message {
        match finished {
            Finished::Message(message) => *message,
            Finished::Share(_) | Finished::Live(..) => panic!("not a message came back"),
        }
    }

    fn waiting(waiting: VecDeque<Waiting>) -> Vec<Command> {
        waiting.into_iter().map(Command::from).collect()
    }

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    /// What's stored in `Jobs` lives in `State`, borrowed across the loop's awaits: it
    /// must stay `Send` and `Sync`, on Windows too (no handles in it).
    #[test]
    fn jobs_can_be_shared_between_threads() {
        fn shareable<T: Send + Sync>() {}
        shareable::<Jobs>();
    }

    /// A message sent while files are being shared to its channel waits for them, so
    /// it doesn't take over their progress; a share waits for a message's files too.
    /// Live files are made ready off the loop and handed back; a reconnect asks
    /// for the ones still being made ready again.
    #[tokio::test]
    async fn live_files_are_made_ready_off_the_loop() {
        // Kept details would offer even a missing file as it is.
        let _keep = crate::photo_details::KEEP_TEST.lock().await;
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("notes.txt");
        std::fs::write(&path, b"notes").unwrap();
        let mut jobs = Jobs::default();
        jobs.prepare_live([5; 32], path.clone());
        let mut originals = ImageOriginals::default();
        let Some(Finished::Live(channel, Ok(live))) = jobs.next(&mut originals).await else {
            panic!("the live file wasn't handed back");
        };
        assert_eq!(channel, [5; 32]);
        assert_eq!(std::fs::read(&live.path).unwrap(), b"notes");
        assert!(!jobs.busy());
        // One that can't be made ready (yet) is asked for again; one made ready
        // waits for the connection with the parked uploads.
        let gone = data.path().join("gone.txt");
        jobs.prepare_live([6; 32], gone.clone());
        let again = jobs.stop();
        assert!(
            matches!(again.as_slice(), [Command::SendLive(channel, again)] if *channel == [6; 32] && *again == gone)
        );
        jobs.prepare_live([7; 32], path.clone());
        // Made ready while the connection is down: it waits, kept through a stop.
        assert!(jobs.next_offline(&mut originals).await.is_none());
        assert!(jobs.stop().is_empty(), "not copied again");
        let Some(Finished::Live(channel, Ok(_))) = jobs.next(&mut originals).await else {
            panic!("the ready live file wasn't handed back once connected");
        };
        assert_eq!(channel, [7; 32]);
    }

    #[tokio::test]
    async fn a_share_and_chat_uploads_in_one_channel_go_in_order() {
        let mut jobs = Jobs::default();
        let mut originals = ImageOriginals::default();
        let (done, stored) = tokio::sync::oneshot::channel::<()>();
        let file = prepared().unwrap().0;
        let start = (PathBuf::from("a"), paths(&["b"]).into());
        jobs.store([4; 32], start, VecDeque::new(), {
            let file = file.clone();
            async move {
                stored.await.unwrap();
                Ok(file)
            }
        });
        assert!(
            jobs.wait(draft(4, "after")).is_none(),
            "the share goes first"
        );
        let later = jobs.wait_share([4; 32], paths(&["c"]));
        assert!(later.is_none(), "so does a share asked for before");
        assert!(jobs.wait(draft(4, "last")).is_none());
        assert!(jobs.wait(draft(5, "elsewhere")).is_some());
        assert_eq!(jobs.wait_share([6; 32], paths(&["x"])), Some(paths(&["x"])));
        done.send(()).unwrap();
        let Some(Finished::Share(stored)) = jobs.next(&mut originals).await else {
            panic!("the share is back");
        };
        assert_eq!(stored.channel, [4; 32]);
        assert!(stored.file.unwrap().unwrap() == file, "the stored file");
        assert_eq!(stored.rest, paths(&["b"]), "the next file to share");
        let after = waiting(stored.waiting);
        assert_eq!(texts(&after), ["after", "c", "last"]);
        assert!(!jobs.busy());

        // A message's files go first the other way round as well.
        let picture = draft(4, "picture");
        let (done, uploaded) = tokio::sync::oneshot::channel::<()>();
        jobs.upload(
            picture.clone(),
            Queued::default(),
            target(&picture),
            async {
                uploaded.await.unwrap();
                (MessageBody::default(), Some(Vec::new()))
            },
        );
        assert!(jobs.wait_share([4; 32], paths(&["d"])).is_none());
        done.send(()).unwrap();
        let finished = message(jobs.next(&mut originals).await.unwrap());
        assert_eq!(texts(&waiting(finished.waiting)), ["d"]);
    }

    /// A dropped event stream leaves an upload running, and the next connection picks up
    /// what it finished. Only a new route stops it, to be asked again.
    #[tokio::test]
    async fn an_upload_outlives_a_dropped_connection() {
        use super::super::{End, stops_transfers};
        let mut jobs = Jobs::default();
        let mut originals = ImageOriginals::default();
        let picture = draft(3, "picture");
        let (done, uploaded) = tokio::sync::oneshot::channel::<()>();
        jobs.upload(
            picture.clone(),
            Queued::default(),
            target(&picture),
            async {
                uploaded.await.unwrap();
                (MessageBody::default(), Some(Vec::new()))
            },
        );
        for end in [End::Error, End::Closed(None)] {
            assert!(!stops_transfers(&end));
        }
        done.send(()).unwrap();
        let finished = message(jobs.next(&mut originals).await.expect("the upload is back"));
        assert!(finished.upload.is_some(), "it finished");

        jobs.upload(
            picture.clone(),
            Queued::default(),
            target(&picture),
            std::future::pending(),
        );
        assert!(stops_transfers(&End::RouteChanged));
        assert_eq!(texts(&jobs.stop()), ["picture"]);
    }

    /// A save that finished while the connection was down isn't asked again when the
    /// route changes: that could overwrite the saved file changed since.
    #[tokio::test]
    async fn a_finished_download_is_not_asked_again() {
        let mut jobs = Jobs::default();
        let file = BlobRef::for_tests([1; 32]);
        jobs.download(Download::Save(file, PathBuf::from("saved")), async { None });
        // Let it finish, without taking its result.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(jobs.stop().is_empty());
    }

    /// A save that started writing its file is never asked again: the write goes on
    /// after its task stops. One that hasn't is.
    #[tokio::test]
    async fn a_save_that_is_writing_is_not_asked_again() {
        let mut jobs = Jobs::default();
        let file = |id| Download::Save(BlobRef::for_tests([id; 32]), PathBuf::from("saved"));
        jobs.save(file(1), |writing| async move {
            writing.store(true, Ordering::Relaxed);
            std::future::pending::<()>().await;
        });
        jobs.save(file(2), |_| std::future::pending());
        tokio::time::sleep(Duration::from_millis(20)).await;
        let again = jobs.stop();
        assert_eq!(again.len(), 1);
        assert!(matches!(&again[0], Command::Save(file, _) if file.id == [2; 32]));
    }

    /// An upload that finished before a route change goes over the next connection,
    /// with its lane, instead of uploading its files again.
    #[tokio::test]
    async fn a_finished_upload_outlives_a_route_change() {
        let mut jobs = Jobs::default();
        let picture = draft(5, "picture");
        jobs.upload(
            picture.clone(),
            Queued::default(),
            target(&picture),
            async { (MessageBody::default(), Some(Vec::new())) },
        );
        assert!(jobs.wait(draft(5, "after")).is_none());
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(jobs.stop().is_empty(), "nothing to upload again");
        assert!(jobs.wait(draft(5, "later")).is_none(), "its lane is held");
        let finished = message(jobs.next(&mut ImageOriginals::default()).await.unwrap());
        assert!(finished.upload.is_some());
        assert_eq!(texts(&waiting(finished.waiting)), ["after", "later"]);

        // One that failed is asked again, as if still running.
        jobs.upload(
            picture.clone(),
            Queued::default(),
            target(&picture),
            async { (MessageBody::default(), None) },
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(texts(&jobs.stop()), ["picture"]);
        assert!(!jobs.busy());
    }

    /// A shared file that failed to upload while the connection is down comes back at
    /// once, freeing its channel.
    #[tokio::test]
    async fn offline_hands_back_a_failed_share() {
        let mut jobs = Jobs::default();
        let start = (PathBuf::from("a"), VecDeque::new());
        jobs.store([6; 32], start, VecDeque::new(), async {
            Err(anyhow::anyhow!("stalled"))
        });
        let back = jobs.next_offline(&mut ImageOriginals::default()).await;
        assert!(
            matches!(back, Some(Finished::Share(stored)) if matches!(stored.file, Some(Err(_))))
        );
        assert!(!jobs.busy());
    }

    /// While the connection is down, a failed upload comes back at once with what
    /// waited behind it; a finished one waits for the connection, keeping its lane.
    #[tokio::test]
    async fn offline_hands_back_failed_uploads_and_keeps_finished_ones() {
        let mut jobs = Jobs::default();
        let mut originals = ImageOriginals::default();
        let (good, bad) = (draft(1, "good"), draft(2, "bad"));
        jobs.upload(good.clone(), Queued::default(), target(&good), async {
            (MessageBody::default(), Some(Vec::new()))
        });
        let (fail, failed) = tokio::sync::oneshot::channel::<()>();
        jobs.upload(bad.clone(), Queued::default(), target(&bad), async {
            failed.await.unwrap();
            (MessageBody::default(), None)
        });
        assert!(jobs.wait(draft(2, "after bad")).is_none());
        // The good upload finishes first and is kept.
        // Let it finish, without taking its result.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let first = jobs.next_offline(&mut originals);
        let waited = tokio::time::timeout(Duration::from_millis(50), first).await;
        assert!(waited.is_err(), "nothing failed yet");
        fail.send(()).unwrap();
        let back = jobs
            .next_offline(&mut originals)
            .await
            .expect("the failed upload");
        let back = message(back);
        assert_eq!(back.draft.text, "bad");
        assert_eq!(texts(&waiting(back.waiting)), ["after bad"]);
        assert!(!jobs.running() && jobs.busy(), "the good one is kept");
        assert!(
            jobs.wait(draft(1, "after good")).is_none(),
            "its lane is held"
        );
        let kept = message(jobs.next(&mut originals).await.expect("the good upload"));
        assert_eq!(kept.draft.text, "good");
        assert!(kept.upload.is_some());
        assert_eq!(texts(&waiting(kept.waiting)), ["after good"]);
        assert!(!jobs.busy());
    }

    /// A share stopped by a dropped connection comes back as one to ask for again,
    /// from the file it was uploading, with what waited for it after.
    #[tokio::test]
    async fn stopping_hands_back_a_share_from_its_current_file() {
        let mut jobs = Jobs::default();
        let start = (PathBuf::from("b"), paths(&["c", "d"]).into());
        jobs.store([8; 32], start, VecDeque::new(), std::future::pending());
        assert!(jobs.wait(draft(8, "after")).is_none());
        let again = jobs.stop();
        assert_eq!(texts(&again), ["b", "after"]);
        let Some(Command::ShareFiles(channel, files)) = again.into_iter().next() else {
            panic!("a share to ask for again");
        };
        assert_eq!((channel, files), ([8; 32], paths(&["b", "c", "d"])));
        assert!(!jobs.busy(), "the task is gone");
    }

    #[tokio::test]
    async fn a_stopped_share_task_still_frees_its_channel() {
        let mut jobs = Jobs::default();
        let start = (PathBuf::from("a"), VecDeque::new());
        jobs.store([9; 32], start, VecDeque::new(), async {
            panic!("synthetic upload failure")
        });
        let Some(Finished::Share(stored)) = jobs.next(&mut ImageOriginals::default()).await else {
            panic!("the share is back");
        };
        assert!(stored.file.is_none());
        assert!(jobs.wait_share([9; 32], paths(&["b"])).is_some());
    }

    /// Text, picture, text in one channel: the second text waits for the picture.
    #[tokio::test]
    async fn a_message_sent_after_an_upload_waits_for_it() {
        let mut jobs = Jobs::default();
        let mut originals = ImageOriginals::default();
        assert!(
            jobs.wait(draft(1, "before")).is_some(),
            "nothing to wait for"
        );
        let (done, uploaded) = tokio::sync::oneshot::channel::<()>();
        let picture = draft(1, "picture");
        jobs.upload(
            picture.clone(),
            Queued::default(),
            target(&picture),
            async move {
                uploaded.await.unwrap();
                (MessageBody::default(), Some(Vec::new()))
            },
        );
        assert!(jobs.wait(draft(1, "after")).is_none(), "same channel waits");
        assert!(jobs.wait(draft(1, "later")).is_none());
        let other = jobs.wait(draft(2, "elsewhere"));
        assert_eq!(other.map(|d| d.text).as_deref(), Some("elsewhere"));
        done.send(()).unwrap();
        let finished = message(jobs.next(&mut originals).await.expect("the upload is back"));
        assert_eq!(finished.draft.text, "picture");
        assert!(finished.upload.is_some());
        let waiting = waiting(finished.waiting);
        assert_eq!(
            texts(&waiting),
            ["after", "later"],
            "in the order they were sent"
        );
        assert!(
            jobs.wait(draft(1, "now")).is_some(),
            "the channel is free again"
        );
        assert!(!jobs.busy());
    }

    #[tokio::test]
    async fn a_failed_upload_gives_its_messages_back() {
        let mut jobs = Jobs::default();
        let picture = draft(7, "picture");
        jobs.upload(
            picture.clone(),
            Queued::default(),
            target(&picture),
            async { panic!("synthetic upload failure") },
        );
        assert!(jobs.wait(draft(7, "after")).is_none());
        let finished = message(
            (jobs.next(&mut ImageOriginals::default()).await).expect("the lane comes back"),
        );
        assert_eq!(finished.draft.text, "picture");
        assert!(finished.upload.is_none());
        assert_eq!(finished.waiting.len(), 1);
        assert!(!jobs.busy());
    }

    /// A dropped connection stops the transfers; they are asked again, in order.
    #[tokio::test]
    async fn stopping_hands_back_every_transfer_in_order() {
        let mut jobs = Jobs::default();
        let picture = draft(3, "picture");
        jobs.upload(
            picture.clone(),
            Queued::default(),
            target(&picture),
            std::future::pending(),
        );
        assert!(jobs.wait(draft(3, "after")).is_none());
        assert!(jobs.wait(draft(3, "later")).is_none());
        let again = Download::Save(BlobRef::for_tests([2; 32]), PathBuf::from("x"));
        jobs.download(again, std::future::pending());
        let again = jobs.stop();
        assert_eq!(texts(&again), ["download", "picture", "after", "later"]);
        assert!(!jobs.busy(), "the tasks are gone");
        assert!(
            jobs.wait(draft(3, "next")).is_some(),
            "nothing waits any more"
        );
    }

    #[test]
    fn clearing_originals_stops_a_running_download_from_keeping_one() {
        let mut originals = ImageOriginals::default();
        let file = BlobRef::for_tests([1; 32]);
        let asked = originals.lookup(&file, Fetch::Inline);
        originals.clear();
        originals.remember((
            asked.generation,
            file.clone(),
            Arc::new(Zeroizing::new(vec![0])),
        ));
        assert!(originals.lookup(&file, Fetch::Full).bytes.is_none());
    }

    #[tokio::test]
    async fn animated_original_is_downloaded_once_for_inline_and_full() {
        let mut gif = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut gif);
            for (color, millis) in [([255, 0, 0, 255], 60), ([0, 255, 0, 255], 120)] {
                let frame = image::RgbaImage::from_pixel(640, 280, image::Rgba(color));
                encoder
                    .encode_frame(image::Frame::from_parts(
                        frame,
                        0,
                        0,
                        image::Delay::from_numer_denom_ms(millis, 1),
                    ))
                    .unwrap();
            }
        }
        let (file, _) = prepare_file("Synthetic.gif", "image/gif", &gif, &[]).unwrap();
        let downloads = std::cell::Cell::new(0);
        let download = || async {
            downloads.set(downloads.get() + 1);
            Ok(gif.clone())
        };
        let mut originals = ImageOriginals::default();
        let asked = originals.lookup(&file.file, Fetch::Inline);
        let (inline, keep) = image_frames(asked.bytes, Fetch::Inline, download())
            .await
            .unwrap();
        originals.remember((asked.generation, file.file.clone(), keep.expect("kept")));
        assert_eq!(downloads.get(), 1);
        let cached = originals.lookup(&file.file, Fetch::Full).bytes;
        let (full, keep) = image_frames(cached, Fetch::Full, download()).await.unwrap();
        assert!(keep.is_none(), "kept once");
        assert_eq!(downloads.get(), 1, "the original was already authenticated");
        assert_eq!(inline.len(), 2);
        assert_eq!(full.len(), 2);
        for ((inline, inline_ms), (original, original_ms)) in inline.iter().zip(&full) {
            assert_eq!(inline.size, [320, 140]);
            assert_eq!(original.size, [640, 280]);
            assert_eq!(inline_ms, original_ms);
        }
        assert_eq!([full[0].1, full[1].1], [60, 120]);
        eprintln!(
            "inline_downloads=1 full_upgrade_downloads=0 inline_decodes=1 full_decodes=1 frames_per_decode=2"
        );

        let mut other = file.file.clone();
        other.size += 1;
        assert!(
            originals.lookup(&other, Fetch::Full).bytes.is_none(),
            "matching the ID alone does not authenticate another reference"
        );
        assert!(
            originals
                .lookup(&file.file, Fetch::Thumbnail)
                .bytes
                .is_none(),
            "a thumbnail is its own file"
        );
        originals.clear();
        assert!(
            originals.lookup(&file.file, Fetch::Full).bytes.is_none(),
            "discarded originals require a new fetch"
        );
    }

    #[test]
    fn a_stalled_preview_upload_and_cleanup_end_on_time() {
        let started = Instant::now();
        let deadline = started + std::time::Duration::from_millis(200);
        let result = runtime().block_on(async {
            let result = within(deadline, async { prepared() }, |_, _| {
                std::future::pending::<Result<()>>()
            })
            .await;
            // The DELETEs stall too; removing gives up on its own limit.
            at_most(
                std::time::Duration::from_millis(100),
                std::future::pending(),
            )
            .await;
            result
        });
        let elapsed = started.elapsed();
        assert!(
            matches!(result, Preview::Left(Some(_))),
            "the prepared IDs are kept for removal"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(1000),
            "{elapsed:?}"
        );
        let stalled_prepare = runtime().block_on(within(
            Instant::now() + std::time::Duration::from_millis(50),
            std::future::pending(),
            |_, _| async { Ok(()) },
        ));
        assert!(
            matches!(stalled_prepare, Preview::Left(None)),
            "preparing counts toward the deadline"
        );
    }

    #[test]
    fn a_stored_preview_whose_answer_was_lost_is_removed() {
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        let result = runtime().block_on(within(deadline, async { prepared() }, |_, _| async {
            anyhow::bail!("connection closed before the answer")
        }));
        let Preview::Left(Some(attachment)) = result else {
            panic!("the prepared file must come back for removal");
        };
        assert_eq!(attachment.media_type, MEDIA_TYPE);
        let ok = runtime().block_on(within(deadline, async { prepared() }, |_, _| async {
            Ok(())
        }));
        assert!(matches!(ok, Preview::Sent(_)));
    }

    #[test]
    fn a_late_or_oversized_preview_is_left_out() {
        let made = |deadline, url: String| Made {
            card: Card {
                url,
                title: "t".into(),
                description: String::new(),
                site: String::new(),
            },
            picture: None,
            deadline,
        };
        let later = Instant::now() + std::time::Duration::from_secs(5);
        assert!(preview_file(&made(later, "https://example.org/".into())).is_some());
        assert!(preview_file(&made(Instant::now(), "https://example.org/".into())).is_none());
        let long = format!("https://example.org/{}", "a".repeat(5000));
        assert!(preview_file(&made(later, long)).is_none());
    }

    #[tokio::test]
    async fn stored_file_size_failure_names_size_and_client_limit() {
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(177 * crate::files::MIB).unwrap();
        let error = read(file.path().to_owned()).await.unwrap_err();
        assert_eq!(
            upload_problem(&error),
            crate::files::too_big(&file_name(file.path()), 177 * crate::files::MIB)
        );
        file.as_file().set_len(MAX_FILE).unwrap();
        assert_eq!(
            read(file.path().to_owned()).await.unwrap().len() as u64,
            MAX_FILE
        );
        file.as_file().set_len(MAX_FILE + 1).unwrap();
        assert!(
            read(file.path().to_owned())
                .await
                .unwrap_err()
                .is::<StoredFileTooLarge>()
        );
        std::fs::write(file.path(), b"synthetic control").unwrap();
        assert_eq!(
            read(file.path().to_owned()).await.unwrap(),
            b"synthetic control"
        );
    }

    #[test]
    fn upload_problems_name_the_limit_that_was_hit() {
        let rejected = |status, code: &str| {
            anyhow::Error::from(UploadRejected {
                status,
                code: code.into(),
            })
        };
        let full = StatusCode::PAYLOAD_TOO_LARGE;
        assert_eq!(
            upload_problem(&rejected(full, "file_too_large")),
            "This file exceeds this server's upload limit."
        );
        assert_eq!(
            upload_problem(&rejected(full, "file_member_quota")),
            "You reached your storage limit."
        );
        assert_eq!(
            upload_problem(&rejected(full, "file_server_quota")),
            "This server is full."
        );
        assert_eq!(
            upload_problem(&rejected(
                StatusCode::SERVICE_UNAVAILABLE,
                "file_upload_busy"
            )),
            "Too many uploads right now. Try again in a moment."
        );
        // A photo whose details couldn't be removed names itself and the way out.
        let photo = anyhow::Error::from(crate::photo_details::Unremovable("IMG_1.HEIC".into()));
        assert!(upload_problem(&photo).contains("IMG_1.HEIC"));
        assert!(upload_problem(&photo).contains("Keep"));
        // Still asked to slow down after waiting a few times, such as when sharing files.
        let limited = anyhow::Error::from(RateLimited(Duration::from_secs(1)));
        assert_eq!(
            upload_problem(&limited),
            "Slow down a little, then try again."
        );
    }
}
