//! Network work for joined servers. It runs on a tokio runtime off the UI thread:
//! the UI sends each server task a `Command` and drains `Update`s every frame.
//! Never log names, message text or invite links here.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use eframe::egui;
use futures_util::{StreamExt, stream};
use livekit::prelude::Participant;
use reqwest::{Method, StatusCode};
use rusttalk_core::{
    auth::{
        Fingerprint, InviteCode, InviteLink, KnownServer, PROTOCOL_VERSION, ProtocolError, Session,
        decode, encode,
    },
    camera::CameraOptions,
    client::{
        BlobRef, DmPin, Event, FriendSignal, KeyClient, MessageBody, MessageError, MessageRecord,
        Server as Api, Step, Verified, invite_name,
        voice::{DataLiveFiles, LiveFileEvent, NativeVideoSource, RoomEvent, VoiceRoster},
    },
    identity::{DeviceIdentity, fingerprint},
    messages::{LEGACY_MAX_ATTACHMENTS, PollPart},
    presence::{Presence, PresenceEvent, Status as Choice, Update as Pushed},
};
use serde_json::Value;
use tokio::{
    runtime::Runtime,
    sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    task::JoinSet,
};
use url::Url;

use crate::{
    audio::Audio,
    device_sync::{DeviceSync, Edit, Synced},
    screen::{self, Video},
    server::{Body, CallState, Directory, Id, Msg, Peer, Picture, Stats, Status},
    share::App,
};

mod admin;
mod backfill;
mod calendar;
mod control;
pub mod diagram;
mod directory;
mod files;
mod find;
pub mod guestbook;
mod phone;
mod recent;
pub mod reports;
mod retry;
pub mod terminal;
mod voice;

pub use admin::{
    Admin, AdminUpdate, AuditEntry, Ban, Delisted, ImportItem, Invite, PublicListing, ReportAction,
    TakeDown, Takedown, TakenDown,
};
pub use calendar::Change;
pub use control::{ControlView, Ended};
use directory::{directory, get};
pub(crate) use directory::{frame_image, picture};
pub use files::{MAX_FILE, file_name};
pub use find::{Listed, PAGE_SIZE, ReportReason};
use voice::{
    Live, Next, Transfer, leave_voice, next_voice, on_voice, room_changed, screen_changed,
    send_room, share_screen, stop_finished_shares, stop_lost_video, voice_command, voice_only,
    voice_stats,
};

pub(crate) const PAGE: u32 = 50;

/// What to make of a downloaded picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fetch {
    /// The small PNG sent along with the file.
    Thumbnail,
    /// Every frame at full size, for the viewer.
    Full,
    /// Every frame shrunk to thumbnail size, to play in the chat.
    Inline,
    /// The first frame at full size, for the clipboard.
    Copy,
}

/// Messages handed to the network that it hasn't sent or given back yet, so a
/// phone can wait for them before its process ends (`wait_for_sends`).
static SENDING: AtomicUsize = AtomicUsize::new(0);

/// Counts a message from `Server::send` until the network is done with it, or
/// until it is dropped unsent anywhere. Copies of a draft don't count.
#[derive(Default)]
pub struct Queued(bool);

impl Queued {
    /// Count a message being handed to the network.
    pub fn count(command: &mut Command) {
        if let Command::Send(draft) = command {
            SENDING.fetch_add(1, Ordering::Relaxed);
            draft.queued = Self(true);
        }
    }
}

impl Clone for Queued {
    fn clone(&self) -> Self {
        Self(false)
    }
}

impl Drop for Queued {
    fn drop(&mut self) {
        if self.0 {
            SENDING.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// Decode a banner picture (#813) the way pictures from servers are.
pub fn banner_picture(bytes: &[u8]) -> Option<crate::server::Picture> {
    directory::decoded(rusttalk_core::keys::Metadata::BannerPicture, bytes)
}

/// Wait, at most `limit`, until no message is on its way; how many still are.
#[cfg(target_os = "android")]
pub fn wait_for_sends(limit: Duration) -> usize {
    let end = std::time::Instant::now() + limit;
    loop {
        let left = SENDING.load(Ordering::Relaxed);
        if left == 0 || std::time::Instant::now() >= end {
            return left;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Android: a file saying that messages were still on their way when the app had
/// to end. It holds no message text: nothing a person wrote is kept on the device.
#[cfg(target_os = "android")]
const UNSENT: &str = "unsent";

#[cfg(target_os = "android")]
pub fn note_unsent(data: &Path) {
    if let Err(error) = std::fs::write(data.join(UNSENT), b"") {
        tracing::warn!(%error, "note unsent messages");
    }
}

/// The note, if the last run left one; deleted once its notice was shown.
#[cfg(target_os = "android")]
pub fn unsent_note(data: &Path) -> Option<PathBuf> {
    Some(data.join(UNSENT)).filter(|note| note.exists())
}

// A draft is big and rare next to the other commands, which are small.
#[allow(clippy::large_enum_variant)]
pub enum Command {
    /// Load the newest page and follow live messages.
    Open(Id),
    CheckVoiceDestination {
        request: Id,
        channel: Id,
    },
    Backfill(backfill::Request),
    /// Load the page before a message: channel, oldest loaded message.
    Older(Id, Id),
    Send(Draft),
    /// Forget the friend messages to this person still waiting here: something newer
    /// was said (a cancel, a block). Taken also while offline, so a cancel made then
    /// never lets the old request out on reconnect.
    DropFriend(Id),
    /// Channel, message, and the IDs of its stored files to remove too.
    Delete(Id, Id, Id, Vec<Id>),
    /// Check that a deleted DM copy (channel, message) is really gone here.
    CheckGone(Id, Id),
    /// Report a message, and the edit of it that is shown, to the moderators.
    Report(Box<reports::Outgoing>),
    /// Who a report of this message (channel, message, from a DM, sender) would go to.
    ReportRecipients {
        channel: Id,
        message: Id,
        dm: bool,
        sender: Id,
    },
    /// Download and decode a picture, as a thumbnail, the full image or a small looping copy.
    Image(BlobRef, Fetch),
    /// Download and read a link preview file.
    LinkCard(BlobRef),
    /// Download, check and decode another server's emoji or sticker file.
    StickerFile(BlobRef, crate::sticker_files::Kind),
    /// Download a file and save it here.
    Save(BlobRef, PathBuf),
    /// Load a channel's shared files.
    SharedFiles(Id),
    /// Upload files into a channel's shared files.
    ShareFiles(Id, Vec<PathBuf>),
    /// Remove a shared file: channel, file and who shared it.
    Unshare(Id, Id, Id),
    /// Receive an offered file into this path.
    AcceptFile(Id, PathBuf),
    /// Stop our offer, or our download, of a live file.
    CancelFile(Id),
    CreateChannel {
        /// `None` creates a category named `new_category` first.
        category: Option<Id>,
        new_category: String,
        kind: crate::server::ChannelKind,
        name: String,
    },
    CreateCategory(String),
    RenameChannel {
        id: Id,
        name: String,
        topic: Option<String>,
        /// Voice channels only.
        audio_kbps: Option<u32>,
        /// Voice channels only: 0 lifts the limit.
        member_limit: Option<u32>,
        /// Text channels only: 0 turns slow mode off.
        slow_mode_secs: Option<u32>,
        /// Text, forum and page channels only: mark or unmark as NSFW.
        nsfw: Option<bool>,
    },
    RenameCategory(Id, String),
    DeleteChannel(Id),
    DeleteCategory(Id),
    /// Turn focus mode on for this many seconds from now; 0 turns it off.
    SetFocus(Id, i64),
    /// Save a new order: categories, each with its channels, as this person sees them.
    Reorder(Vec<(Id, Vec<Id>)>),
    SetServerName(String),
    SetDisplayName(String),
    /// Set this person's bio here; empty clears it.
    SetBio(String),
    /// Set this person's custom status here; an empty one clears it.
    SetCustomStatus(crate::profile::CustomStatus),
    /// Show my local time here as this UTC offset in minutes, or stop (`None`).
    SetLocalTime(Option<i16>),
    /// Store my generated banner here, or `None` for the default from my key.
    SetBanner(Option<crate::banner::Banner>),
    /// Store my banner picture here (#813), or delete it with `None`.
    SetBannerPicture(Option<Arc<Vec<u8>>>),
    /// Who may write in my guestbook here (#786).
    SetGuestbookMode(rusttalk_core::guestbook::Mode),
    /// Load a member's banner picture, by the key in `BannerPicture::Loading`, as a card,
    /// the Settings preview or the editor shows it (#825).
    LoadBannerPicture([u8; 32]),
    /// Load the notes of this person's guestbook I may see.
    LoadGuestbook(Id),
    /// Change this person's guestbook: my note, or theirs if it's mine.
    Guestbook(Id, guestbook::Change),
    /// Set this person's picture (PNG, JPEG or GIF bytes).
    SetAvatar(Vec<u8>),
    /// Online, away or invisible.
    SetStatus(Choice),
    /// This device had no input for a while (true), or is used again.
    SetIdle(bool),
    /// Leave this person out of others' member lists while they appear offline.
    SetHideOffline(bool),
    /// Leave this server for good, on the server too.
    Leave,
    /// Offer a file live to whoever is online in a text channel or DM.
    SendLive(Id, PathBuf),
    OpenDm(Id),
    /// Make an invite link: uses and lifetime in seconds.
    Invite(u32, u32),
    Admin(Admin),
    /// Suggest, add, approve or delete an event.
    Calendar(Change),
    JoinVoice(Id),
    LeaveVoice,
    /// Ring the others in the call: we asked someone to join it.
    Ring,
    SyncVoiceStatus,
    ShareApp(App),
    /// Stop sharing an app, by its ID.
    StopApp(String),
    /// Call a phone and bridge it into the voice room, as an app of ours.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    PhoneCall(Box<crate::phone::call::Dial>),
    /// Share a screen or window, or open the system picker (Linux), with the sound of
    /// these apps (or all system audio) as part of the stream.
    ShareScreen(screen::Target, screen::Options, Vec<App>),
    /// Change what sound the screen share carries.
    StreamAudio(Vec<App>),
    StopScreen,
    /// Pick another screen or window while sharing, keeping the quality; no reconnect.
    ChangeScreen(screen::Target, bool),
    /// Start or stop receiving a screen or camera, by track.
    Watch(String, bool),
    Listen(String, bool),
    PhoneConsent(rusttalk_core::client::voice::phone::Call, bool),
    /// Publish a running camera, replacing an earlier one.
    ShareCamera(NativeVideoSource, CameraOptions),
    StopCamera,
    /// Ask to control a shared screen, by track.
    RequestControl(String),
    /// Stop asking for, or controlling, a shared screen.
    ReleaseControl,
    /// Allow (`true`) or deny this request to control our screen.
    AnswerControl(rusttalk_core::control::Nonce, bool),
    /// Take control of our screen back.
    StopControl,
    /// Input for the screen we control.
    ControlInput(Vec<rusttalk_core::control::Input>),
    /// Share our terminal in the call; its output is read from here.
    ShareTerminal(crate::terminal::Shared),
    StopTerminal,
    /// Watch the terminal this device (LiveKit identity) shares, or stop watching.
    WatchTerminal(Option<String>),
    /// Allow (`true`) or deny this device's request to type in our terminal.
    AnswerTyping(String, bool),
    /// Take typing in our terminal back from this device.
    RevokeTyping(String),
    /// Ask to type in the terminal we watch, or stop asking or typing.
    AskToType,
    StopTyping,
    /// Bytes typed into the terminal we watch.
    TypeInTerminal(Vec<u8>),
    /// Start a diagram session in the call with this diagram.
    StartDiagram(Box<rusttalk_core::diagram::Doc>),
    StopDiagram,
    /// Follow the diagram this device (LiveKit identity) hosts, or stop following.
    JoinDiagram(Option<String>),
    /// Allow (`true`) or deny this device's request to edit our diagram.
    AnswerEdit(String, bool),
    /// Take editing our diagram back from this device.
    RevokeEdit(String),
    /// Ask to edit the diagram we follow, or stop asking or editing.
    AskToEdit,
    StopEditing,
    /// Edits to our diagram, or to the one we may edit, already shown in the window.
    EditDiagram(Vec<rusttalk_core::diagram::Op>),
}

/// A message to send, and what goes back to the composer when sending fails.
#[derive(Clone)]
pub struct Draft {
    /// Owned by a forum submission, including its optional poll.
    pub forum_post: bool,
    /// Random; a DM sends the same ID to every shared server.
    pub id: Id,
    /// Unused for a DM, which this server's DM channel with `peer` gets.
    pub channel: Id,
    /// The other person, for a DM.
    pub peer: Option<Id>,
    pub text: String,
    /// The message replied to: person and ID.
    pub reply_to: Option<(Id, Id)>,
    pub edit_of: Option<Id>,
    /// An edit's revision (see `server::revision_id`); unused otherwise.
    pub revision: u64,
    /// Uploaded first, then sent with the message.
    pub files: Vec<PathBuf>,
    /// Mark the pictures and videos among `files` as sensitive (see `sensitive`).
    pub sensitive: bool,
    /// Files already stored in this channel, sent again with the message: a page
    /// keeps its pictures when it is saved as a new message.
    pub keep: Vec<rusttalk_core::client::Attachment>,
    /// A server sticker to send; `text` is its name.
    pub sticker: Option<Id>,
    /// A friend request or answer, sent with nothing else.
    pub friend: Option<(FriendSignal, u64)>,
    /// A poke: `text` is its note, sent with nothing else.
    pub poke: bool,
    /// A poll (`text` is its question), a vote or a poll's end, sent with nothing else.
    // Boxed: a poll is rare and would make every command larger.
    pub poll: Option<Box<PollPart>>,
    /// A request to join a voice channel or its answer, sent with nothing else.
    pub voice_request: Option<rusttalk_core::messages::VoiceRequest>,
    /// A link preview made while sending, uploaded as a hidden file (see `link_cards`).
    pub preview: Option<std::sync::Arc<crate::link_cards::Made>>,
    /// Emoji and stickers of other servers, uploaded as small files (see `sticker_files`).
    pub inline: Vec<crate::sticker_files::Inline>,
    /// Set by `Server::send`.
    pub queued: Queued,
}

pub struct LiveOffer {
    pub id: Id,
    /// Who offers it; `None` for our own offer.
    pub from: Option<Id>,
    pub name: String,
    pub size: u64,
    /// Offered in a text channel or DM, rather than in the call.
    pub chat: bool,
}

pub struct Preview {
    pub server: KnownServer,
    /// The invite to join with; `None` when it expired but the server lets anyone join.
    pub invite: Option<InviteCode>,
    /// The server name from the invite, when the invite carries one.
    pub name: Option<String>,
    /// This profile has connected to this address before.
    pub known: bool,
    /// The server lets people join without an invite.
    pub open: bool,
    /// This person is a member there already (say, from another device): sign in, ask no name.
    pub member: bool,
}

/// How this device gets in the first time.
pub enum Admission {
    Invite(InviteCode),
    /// The server lets anyone join.
    Open,
    /// Already a member, from another device: members sign in without an invite.
    Member,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Compatibility {
    ServerTooOld,
    #[default]
    Supported,
    AppTooOld,
}

impl Compatibility {
    fn for_protocol(protocol: Option<u32>) -> Self {
        const MIN_SUPPORTED_PROTOCOL: u32 = 1;
        match protocol.unwrap_or(1) {
            n if n < MIN_SUPPORTED_PROTOCOL => Self::ServerTooOld,
            n if n > PROTOCOL_VERSION => Self::AppTooOld,
            _ => Self::Supported,
        }
    }
}

pub enum Update {
    ExternalPhones(
        Url,
        Id,
        Vec<(
            rusttalk_core::client::voice::phone::Call,
            String,
            crate::phone::ConsentStatus,
        )>,
    ),
    RetryDmBackfill,
    VoiceDestination(Url, Id, bool),
    Preview(Result<Box<Preview>, String>),
    /// A page of directory results, by page number.
    Found(u32, Result<Vec<Listed>, String>),
    /// A server picked from the directory, checked; errors show in the directory.
    Listed(Result<Box<Preview>, String>),
    /// How sending a report on a listed server went.
    Reported(Result<(), String>),
    Status(Url, Status),
    /// The connection to this server ended, also when it reconnects at once on a new
    /// network route: who is in which room is stale until the next one reloads it.
    ConnectionEnded(Url),
    Cached(Url, Box<Directory>, Vec<(Id, Vec<Msg>)>),
    Inaccessible(Url, HashSet<Id>),
    ResetHistory(Url, Vec<(Id, Vec<Msg>)>),
    Compatibility(Url, Compatibility),
    /// Stored files per message the server takes.
    MaxFiles(Url, usize),
    ChannelOrderUnavailable(Url),
    Directory(Url, Box<Directory>),
    /// How a change to the events went.
    Calendar(Url, Result<(), String>),
    Messages {
        server: Url,
        channel: Id,
        items: Vec<Msg>,
        older: bool,
        /// For page loads: whether history is exhausted and the oldest wire ID.
        page: Option<(bool, Option<Id>)>,
    },
    Deleted(Url, Id, Id),
    /// Deleting a message failed: server, channel and message, to show it again.
    NotDeleted(Url, Id, Id),
    /// A deleted DM copy is missing: server, DM channel and message.
    CopyGone(Url, Id, Id),
    /// Loading a page of a channel failed; `true` when its cursor is gone from the server.
    PageFailed(Url, Id, bool),
    /// A new message in any readable channel or DM, for unread marks and notifications.
    Arrived(Url, Id, Msg),
    /// The newest message per channel after (re)connecting: time, ID and whether it is
    /// mine (only in a DM, where it orders the list).
    Latest(Url, Vec<(Id, i64, Id, bool)>),
    /// This person left the server; remove it here too.
    Left(Url),
    /// A member came online, went away or offline.
    Presence(Url, Id, Presence),
    /// My status choice changed on this server, picked on this or another device.
    Chosen(Url, Choice),
    Notice(Url, Id, Msg),
    DmReady(Url, Id),
    /// A new invite: its ID (to revoke it) and link.
    Invite(Url, String, String),
    Admin(Url, AdminUpdate),
    /// A message report went out, or why it didn't.
    MessageReported(Result<(), String>),
    /// Who a report of this message would go to.
    ReportRecipients(Url, Id, Result<reports::Recipients, String>),
    /// The call in a voice channel changed state; `None` when it ended.
    Call(Url, Id, Option<CallState>),
    /// Whether this device may talk in the call, as LiveKit currently grants it.
    CanTalk(Url, Id, bool),
    /// A watched device republished video with a new transport track ID.
    VideoReplaced(Url, Id, String, String),
    /// A moderator moved this person's call from one voice channel to another.
    VoiceMoved(Url, Id, Id),
    /// This device may not share its screen or camera in the call.
    NoVideo(Url, Id),
    /// Everyone in one voice channel.
    Room(Url, Id, Vec<Peer>, Option<crate::sounds::Snapshot>),
    CallVideoStopped(Url, Id, livekit::prelude::TrackSid),
    /// This person rang the call in this channel: they asked someone to join it.
    CallRang(Url, Id, Id),
    /// Sharing this app on its own stopped or never started.
    AppStopped(String),
    /// How the phone call is going.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Phone(u64, crate::phone::call::Event),
    SharedAudioStopped(Url, Id),
    /// What the screen share's sound is now, after a change or a failure.
    StreamAudio(Vec<App>),
    /// This device's screen share went live (`true`), or stopped or never started.
    Sharing(bool),
    /// A switch of the shared screen worked (`true`) or kept the old one.
    ScreenSwitched(bool),
    /// This device's camera stopped publishing or never started.
    CameraStopped,
    /// Remote control in the call changed.
    Control(ControlView),
    /// Asking for, or controlling, this screen (track ID) ended, and why.
    ControlEnded(String, Ended),
    /// What to show of the terminal we watch.
    Terminal(rusttalk_core::terminal::Feed),
    /// Our terminal share couldn't start.
    TerminalStopped,
    /// Who asks to type in our terminal, and who may.
    TerminalGuests(terminal::Guests),
    /// What to show of the diagram we host or follow.
    Diagram(rusttalk_core::diagram::Feed),
    /// Our diagram session couldn't start, or ended without us.
    DiagramStopped,
    /// Who asks to edit our diagram, and who may.
    DiagramGuests(diagram::Guests),
    Stats(Url, Stats),
    /// A file upload in a channel started or went on (what to show, and how far), or ended.
    Uploading(Url, Id, Option<(String, f32)>),
    /// The server asked to slow down: a message to this channel waits (`true`) or went.
    SlowDown(Url, Id, bool),
    /// A channel's shared files, newest first; empty when loading them failed.
    SharedFiles(Url, Id, Vec<rusttalk_core::client::SharedFile>),
    /// The notes of a person's guestbook I may see; `None` when loading failed.
    Guestbook(Url, Id, Option<Vec<guestbook::Note>>),
    /// These guestbooks had notes under a space key that has now arrived: load them again.
    GuestbookKeys(Url, Vec<Id>),
    /// These writer devices were revoked: drop their notes from the loaded guestbooks.
    GuestbookRevoked(Url, Vec<(Id, Id)>),
    /// Whether the server took my note for that owner's guestbook.
    GuestbookWritten(Url, Id, bool),
    /// How far saving a stored file got (0 to 1), by blob ID.
    SaveProgress(Id, f32),
    /// A picture's frames with their delays in ms, by blob ID, or why not: `true` when it
    /// expired or was deleted.
    Image(
        Url,
        BlobRef,
        Fetch,
        Result<Vec<(egui::ColorImage, u32)>, bool>,
    ),
    /// A link preview file by blob ID, or why not: `true` when it expired or was deleted.
    LinkCard(Id, Result<crate::link_cards::Card, bool>),
    /// An emoji or sticker file by blob ID, or why not: `true` when it expired or was deleted.
    StickerFile(Id, Result<Picture, bool>),
    /// A file by blob ID was saved, or why not: `true` when it expired or was deleted.
    Saved(Id, Result<(), bool>),
    /// A file offered in the voice room, by someone else or by us.
    LiveOffer(LiveOffer),
    /// Someone started (`true`) or stopped receiving our live file.
    LiveReceiver(Id, Id, bool),
    /// How receiving a live file goes.
    LiveProgress(Id, LiveFileEvent),
    /// The joined servers and synced settings after a device sync.
    Synced(Box<Synced>),
    /// Sending this message failed; put it back in the composer.
    Unsent(Url, Draft),
    /// A server has the friend message with this ID to this person.
    FriendSent(Id, Id),
    /// Slow mode refused a message in this channel: the seconds to wait.
    SlowMode(Url, Id, u64),
    ForumSent(Url, Id, Id),
    Failed(String),
}

pub struct Net {
    stores: std::cell::RefCell<HashMap<Url, Arc<recent::Store>>>,
    completed_dm_copies: Arc<tokio::sync::Mutex<backfill::Completed>>,
    runtime: Option<Runtime>,
    ctx: Ctx,
    pub updates: mpsc::Receiver<Update>,
}

#[derive(Clone)]
struct Ctx {
    updates: mpsc::Sender<Update>,
    egui: egui::Context,
    identity: Arc<DeviceIdentity>,
    data: Arc<Path>,
    audio: Audio,
    video: Video,
    sync: Arc<DeviceSync>,
}

impl Ctx {
    fn send(&self, update: Update) {
        if self.updates.send(update).is_ok() {
            self.egui.request_repaint();
        }
    }
}

impl Net {
    pub fn new(
        egui: egui::Context,
        identity: Arc<DeviceIdentity>,
        data: PathBuf,
        audio: Audio,
        video: Video,
    ) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("rusttalk-net")
            .enable_all()
            .build()
            .context("start network runtime")?;
        let (updates, receiver) = mpsc::channel();
        let sync = Arc::new(DeviceSync::open(&data)?);
        Ok(Self {
            stores: Default::default(),
            runtime: Some(runtime),
            completed_dm_copies: Default::default(),
            ctx: Ctx {
                updates,
                egui,
                identity,
                data: data.into(),
                audio,
                video,
                sync,
            },
            updates: receiver,
        })
    }

    /// Servers this profile joined earlier, to reconnect at start.
    pub fn joined(&self) -> Vec<KnownServer> {
        self.ctx.sync.servers()
    }

    /// Friends as last synced.
    pub fn contacts(&self) -> std::collections::BTreeMap<String, serde_json::Value> {
        self.ctx.sync.contacts()
    }

    /// This person's deleted DM messages as last saved, at start.
    pub fn dm_deleted(&self) -> crate::dm::Tombstones {
        self.ctx.sync.dm_deleted()
    }

    /// Check an invite's server and read its name, without joining yet. With `probe`
    /// (not joined here yet), also check whether this person is a member already.
    pub fn preview(&self, link: InviteLink, probe: bool) {
        let ctx = self.ctx.clone();
        self.spawn(async move {
            let update = preview(&ctx, &link, probe).await.map(Box::new);
            ctx.send(Update::Preview(update));
        });
    }

    /// Check a server typed in by address, without joining yet; `probe` as for `preview`.
    pub fn check_address(&self, address: Url, probe: bool) {
        let ctx = self.ctx.clone();
        self.spawn(async move {
            let update = find::address(&ctx, address, probe).await.map(Box::new);
            ctx.send(Update::Preview(update));
        });
    }

    /// Search the server directory. Only called while the person has "Find servers" open.
    pub fn search(&self, index: Url, pin: Option<Fingerprint>, query: String, page: u32) {
        let ctx = self.ctx.clone();
        self.spawn(async move {
            let found = find::search(&index, pin, &query, page).await;
            ctx.send(Update::Found(page, found));
        });
    }

    /// Report a listed server to the directory it came from.
    pub fn report_listed(
        &self,
        index: Url,
        pin: Option<Fingerprint>,
        server: [u8; 32],
        reason: ReportReason,
        note: String,
    ) {
        let ctx = self.ctx.clone();
        self.spawn(async move {
            let sent = find::report(&index, pin, &server, reason, &note).await;
            ctx.send(Update::Reported(sent));
        });
    }

    /// Check a server picked from the directory, without joining yet.
    pub fn check_listed(&self, listed: Listed, probe: bool) {
        let ctx = self.ctx.clone();
        self.spawn(async move {
            let update = find::preview(&ctx, listed, probe).await.map(Box::new);
            ctx.send(Update::Listed(update));
        });
    }

    /// Connect to a server (joining with `admission` the first time) and keep it connected.
    pub fn start(
        &self,
        server: KnownServer,
        admission: Option<Admission>,
        display_name: Option<String>,
    ) -> UnboundedSender<Command> {
        let (commands, receiver) = unbounded_channel();
        let ctx = self.ctx.clone();
        self.forget(&server.address);
        let store = Arc::new(recent::Store::new(&ctx.data, &ctx.identity, &server));
        self.stores
            .borrow_mut()
            .insert(server.address.clone(), store.clone());
        self.spawn(run(ctx, server, admission, display_name, receiver, store));
        commands
    }

    pub fn forget(&self, url: &Url) {
        if let Some(store) = self.stores.borrow_mut().remove(url) {
            store.remove();
        }
    }

    pub fn remove_device(&self, record: &rusttalk_core::identity::Revocation) -> Result<()> {
        rusttalk_core::client::revocations::Revocations::in_profile(&self.ctx.data)
            .remove_other_device(&self.ctx.identity.certificate, record)?;
        self.sync(Vec::new());
        Ok(())
    }

    /// Publish local edits to this person's other devices.
    pub fn sync(&self, edits: Vec<Edit>) {
        let ctx = self.ctx.clone();
        self.spawn(async move { sync(&ctx, edits).await });
    }

    pub fn set_avatar(&self, bytes: Vec<u8>, servers: Vec<UnboundedSender<Command>>) {
        let ctx = self.ctx.clone();
        self.spawn(async move {
            if let Err(error) = ctx
                .sync
                .select_avatar(&ctx.data, ctx.identity.certificate.person_id(), &bytes)
                .await
            {
                tracing::warn!(%error, "saving account picture failed");
                ctx.send(Update::Failed(t!("net.picture_failed").into()));
                return;
            }
            sync(&ctx, Vec::new()).await;
            for server in servers {
                let _ = server.send(Command::SetAvatar(bytes.clone()));
            }
        });
    }

    /// Leave a server on all devices. Its connection stays until the leave is published there.
    pub fn leave(&self, address: Url, commands: UnboundedSender<Command>) {
        let ctx = self.ctx.clone();
        self.spawn(async move {
            sync(&ctx, vec![Edit::Leave(address)]).await;
            drop(commands);
        });
    }

    /// Finish cancellation before sign-out removes files these tasks can write.
    pub fn stop_for_sign_out(&mut self) {
        drop(self.runtime.take());
    }

    /// The network runtime, for LiveKit objects created off it (camera sources).
    pub fn handle(&self) -> tokio::runtime::Handle {
        self.runtime
            .as_ref()
            .expect("runtime until drop")
            .handle()
            .clone()
    }

    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        if let Some(runtime) = &self.runtime {
            runtime.spawn(task);
        }
    }
}

impl Drop for Net {
    fn drop(&mut self) {
        // Never wait for network tasks on the UI thread.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
        // History waits up to a second before it is written; keep what arrived last.
        for store in self.stores.get_mut().values() {
            store.flush();
        }
    }
}

async fn preview(ctx: &Ctx, link: &InviteLink, probe: bool) -> Result<Preview, String> {
    let known = Api::pinned(&ctx.data, &link.server.address).map_err(|error| {
        tracing::error!(error = %format_args!("{error:#}"), "reading server pins failed");
        t!("net.saved_servers_failed").to_owned()
    })?;
    let trusted = known.as_ref().unwrap_or(&link.server);
    let api = Api::probe(
        link.server.address.clone(),
        link.server.tls_fingerprint,
        Some(trusted),
    )
    .await
    .map_err(|error| explain(&error, known.is_some()))?;
    if api.known_server() != &link.server {
        tracing::warn!("invite pins differ from the server");
        return Err(mismatch(known.is_some()));
    }
    let open = open_joining(&api).await;
    let mut invite = Some(link.code);
    let name = match &link.link_key {
        // Owner invites from the server console carry no name.
        None => None,
        Some(_) => match invite_name(&api, link).await {
            Ok(name) => name.map(|name| String::from_utf8_lossy(&name).into_owned()),
            // A used-up invite still names the server, which may let anyone join.
            Err(error) if open => {
                tracing::info!(error = %format_args!("{error:#}"), "invite spent, server is open");
                invite = None;
                None
            }
            Err(error) => {
                tracing::warn!(error = %format_args!("{error:#}"), "invite preview failed");
                return Err(t!("net.invite_expired").into());
            }
        },
    };
    let member = probe && member(ctx, &api).await;
    tracing::info!(server = %fingerprint(&link.server.server_id), known = known.is_some(), open, member, "invite checked");
    Ok(Preview {
        server: link.server.clone(),
        invite,
        name,
        known: known.is_some(),
        open,
        member,
    })
}

/// Whether this person is a member of the server already, by signing in without an invite,
/// which only members may. A restored device has no other way to know, and a member
/// rejoining by invite must not be asked for a name again. The connection that follows
/// signs in afresh, which replaces this session.
async fn member(ctx: &Ctx, api: &Api) -> bool {
    match api.sign_in(&ctx.identity, None).await {
        Ok(reply) if reply.status().is_success() => true,
        Ok(reply) => {
            tracing::info!(status = %reply.status(), "not a member yet");
            false
        }
        Err(error) => {
            tracing::warn!(error = %format_args!("{error:#}"), "checking membership failed");
            false
        }
    }
}

/// Whether the server lets anyone join; `false` when it can't tell.
async fn open_joining(api: &Api) -> bool {
    match api.info().await {
        Ok(info) => info.open_joining,
        Err(error) => {
            tracing::warn!(error = %format_args!("{error:#}"), "reading open joining failed");
            false
        }
    }
}

fn explain(error: &anyhow::Error, known: bool) -> String {
    if pin_changed(error) {
        tracing::error!(error = %format_args!("{error:#}"), "server pins differ");
        mismatch(known)
    } else {
        tracing::warn!(error = %format_args!("{error:#}"), "server unreachable");
        t!("net.unreachable").into()
    }
}

fn mismatch(known: bool) -> String {
    if known {
        t!("net.server_changed").into()
    } else {
        t!("net.invite_mismatch").into()
    }
}

fn pin_changed(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<ProtocolError>(),
        Some(
            ProtocolError::ServerIdChanged | ProtocolError::TlsChanged | ProtocolError::ServerProof
        )
    ) || rusttalk_core::pinned_tls::is_pin_mismatch(error.as_ref())
}

#[derive(Default)]
struct State {
    cache: Option<Arc<recent::Store>>,
    /// Provenance for loaded history, including older pages outside the startup cache.
    sources: HashMap<Id, HashSet<recent::Source>>,
    dm_backfill: bool,
    /// Stored files per message the server takes (`ServerInfo::max_files`).
    max_files: usize,
    /// Channels the UI has opened, which get live messages.
    loaded: HashSet<Id>,
    /// Records that waited for a channel key, retried after key work.
    // True when this record arrived live, so only those asks may ring after key recovery.
    waiting: HashMap<Id, HashMap<Id, bool>>,
    last: Option<Directory>,
    guestbooks: guestbook::Tracked,
    /// What `last` was built from, so a notice can refetch only the part it changed.
    raw: Option<directory::Sources>,
    order_unavailable: bool,
    /// Whether `last` was built with the space key.
    named: bool,
    /// Space key epochs that server, category or channel names in `last` wait for.
    waiting_epochs: HashSet<i64>,
    /// Whether this server advertised an uninitialized, empty own avatar eligible for default repair.
    avatar_uninitialized: bool,
    /// A picture selected while this server was still waiting for the space key.
    pending_avatar: Option<Vec<u8>>,
    display_name: Option<String>,
    notices: u64,
    server_id: Id,
    /// Who the server says is in each voice channel.
    rooms: HashMap<Id, VoiceRoster>,
    /// Voice channels whose roster changed since the warm-up asked for every roster.
    rooms_touched: HashSet<Id>,
    /// Messages deleted since the warm-up asked for each channel's newest.
    deleted_meanwhile: HashSet<Id>,
    /// The API session was replaced while serving (voice recovery): warm-up still running
    /// belongs to the old one.
    session_replaced: bool,
    voice: Option<Live>,
    /// A voice join still connecting.
    joining: Option<voice::Joining>,
    /// Live files in the call and in chats, by transfer ID.
    transfers: HashMap<Id, Transfer>,
    /// Live files in text channels and DMs, by channel: our offers, and accepting others'.
    chat_files: HashMap<Id, DataLiveFiles>,
    /// Decoded pictures in the last directory, by hash.
    pictures: HashMap<[u8; 32], Picture>,
    /// The last directory still needs its pictures step: fetching the missing ones and
    /// pruning the disk cache to what it lists.
    pictures_pending: bool,
    /// Banner pictures a card, the Settings preview or the editor asked for, by
    /// `picture_key`: the pictures step loads only these (#825).
    banners: HashSet<[u8; 32]>,
    /// Loading left for when the serve loop is idle.
    warmup: VecDeque<Warmup>,
    image_originals: files::ImageOriginals,
    /// Uploads and downloads of stored files, off this server's loop.
    jobs: files::Jobs,
    /// The DM pins `dm_pins` last saved, to save again when they change.
    pins_saved: HashMap<Id, DmPin>,
    /// `dm_pins` couldn't be read: it is left as it is, and DMs here stay blocked.
    pins_lost: bool,
    /// Who each voice participant (LiveKit identity) is, as last known from the API: the
    /// call's people and their videos still show while the API connection is down.
    identities: voice::Identities,
    /// DMs the server relabelled, already warned about.
    relabelled: HashSet<Id>,
    parked: Parked,
    /// The voice room LiveKit last removed this device from, and when: a move notice for
    /// it may arrive just after.
    removed_from: Option<(Id, std::time::Instant)>,
}

/// At most this many requests to one server at a time while loading, so a slow reply
/// doesn't hold up the rest and a big server isn't flooded.
const PARALLEL: usize = 8;

/// Run `requests` at most [`PARALLEL`] at a time, results in the order they finish.
// The futures are built before streaming them: a stream mapping with a borrowing closure
// trips rustc's higher-ranked `Send` check for the spawned server task.
async fn bounded<F: Future>(requests: Vec<F>) -> Vec<F::Output> {
    stream::iter(requests)
        .buffer_unordered(PARALLEL)
        .collect()
        .await
}

/// Loading after (re)connecting that starts once no command or event is ready, and runs
/// in a task of its own, so a click, send or call join isn't queued behind it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Warmup {
    /// Who is in each voice channel.
    Rooms,
    /// What came in while away, for unread marks.
    Latest,
}

enum Failure {
    Retry,
    Stop(String),
}

enum End {
    Quit,
    Closed(Option<String>),
    RouteChanged,
    Error,
}

async fn run(
    ctx: Ctx,
    server: KnownServer,
    mut admission: Option<Admission>,
    display_name: Option<String>,
    mut commands: UnboundedReceiver<Command>,
    store: Arc<recent::Store>,
) {
    let url = server.address.clone();
    let mut state = State {
        cache: Some(store),
        display_name,
        server_id: server.server_id,
        rooms: HashMap::new(),
        voice: None,
        max_files: LEGACY_MAX_ATTACHMENTS,
        ..State::default()
    };
    let records = rusttalk_core::client::revocations::Revocations::in_profile(&ctx.data);
    let mut removals = records.changes();
    let mut route_rx = rusttalk_core::route::subscribe();
    if revoked(&ctx, &url, &state, &records) {
        return;
    }
    if admission.is_none()
        && let Err(error) = state.restore(&ctx, &url, &records)
    {
        tracing::warn!(%error, "could not restore recent server view");
    }
    let mut backoff = Backoff::default();
    // Verified once, then reused: each verification spends one of the server's rate-limited challenges.
    let mut api = None;
    let mut api_generation = 0u64;
    // Keys and certificates the last connection checked, so a reconnect needn't redo it all.
    let mut verified = Verified::default();
    // Commands that came while connecting, for when it is done. Not in `State`: some
    // hold Windows handles, and `State` is borrowed across awaits so must stay `Sync`.
    let mut queued = VecDeque::new();
    // Transfers the last connection stopped, asked again on the next one.
    let mut retries = retry::Retries::default();
    // Until when a dropped session shows as reconnecting, keeping what is asked meanwhile.
    let mut grace = None;
    // The session a dropped connection had, to reconnect with.
    let mut kept: Option<Kept> = None;
    // Once an attempt fails, or the session dropped over RECONNECT_GRACE ago, stay Offline
    // until recovery.
    ctx.send(Update::Status(url.clone(), Status::Connecting));
    loop {
        let route_snap = route_rx.borrow_and_update().clone();
        if !route_snap.status.is_active() || api_generation != route_snap.generation {
            // A new route must not inherit transfers: they are asked again once it is up.
            for command in retries.stopped(state.jobs.stop()) {
                refuse(&ctx, &url, command);
            }
            kept = None;
        }
        if !route_snap.status.is_active() {
            api = None;
            if let Some(channel) = voice::close(&ctx, &mut state) {
                ctx.send(Update::Call(url.clone(), channel, None));
            }
            state.chat_files.clear();
            state.transfers.clear();
            grace = None;
            for command in std::mem::take(&mut queued) {
                refuse(&ctx, &url, command);
            }
            ctx.send(Update::Status(url.clone(), Status::Offline));
            let wait_route = async {
                let _ = route_rx.changed().await;
            };
            if offline(
                &ctx,
                &url,
                &mut state,
                &mut commands,
                &mut removals,
                wait_route,
                None,
                Some(&mut grace),
            )
            .await
            .is_none()
            {
                return;
            }
            backoff.reset();
            continue;
        }
        if api_generation != route_snap.generation {
            api = None;
            api_generation = route_snap.generation;
        }
        enum ConnectStep<T> {
            RouteChanged,
            Done(T),
        }
        let expected_generation = route_snap.generation;
        retries.requeue(&mut queued);
        let reuse = (kept.as_ref())
            .and_then(|kept| kept.usable(now()))
            .filter(|_| api.is_some() && admission.is_none());
        let reusing = reuse.is_some();
        let features = (state.dm_backfill, state.max_files);
        let connecting = {
            let (ctx, server, api, admission, route_rx, verified) = (
                &ctx,
                &server,
                &mut api,
                &mut admission,
                &mut route_rx,
                &verified,
            );
            async move {
                let attempt = async {
                    let (api, session, features) = match reuse {
                        Some(session) => (api.as_ref().expect("checked"), session, features),
                        None => session(ctx, server, api, admission.as_ref()).await?,
                    };
                    if admission.take().is_some() {
                        tracing::info!(server = %fingerprint(&server.server_id), "joined server");
                        let joined = vec![Edit::Join(api.known_server().clone())];
                        if let Err(error) = ctx.sync.edit(&ctx.data, joined).await {
                            tracing::error!(error = %format_args!("{error:#}"), "saving joined server failed");
                        }
                    }
                    let pins = load_pins(&ctx.data, &server.server_id);
                    let client = KeyClient::connect_after(
                        api,
                        &ctx.identity,
                        &session,
                        pins.clone(),
                        verified,
                    )
                    .await;
                    Ok::<_, Failure>((client, pins, features))
                };
                tokio::select! {
                    biased;
                    _ = route_rx.changed() => ConnectStep::RouteChanged,
                    res = attempt => ConnectStep::Done(res),
                }
            }
        };
        let Some(step) = offline(
            &ctx,
            &url,
            &mut state,
            &mut commands,
            &mut removals,
            connecting,
            Some(&mut queued),
            Some(&mut grace),
        )
        .await
        else {
            return;
        };
        let connected = match step {
            ConnectStep::RouteChanged => {
                tracing::info!("network route changed while connecting; cancelling attempt");
                api = None;
                if let Some(channel) = voice::close(&ctx, &mut state) {
                    ctx.send(Update::Call(url.clone(), channel, None));
                }
                state.chat_files.clear();
                state.transfers.clear();
                backoff.reset();
                continue;
            }
            ConnectStep::Done(connected) => connected,
        };
        let mut route_changed = false;
        // The event stream failed, so the API connection may have too.
        let mut dropped = false;
        let mut stopped = Vec::new();
        match connected {
            Ok((connected, pins, (dm_backfill, max_files))) => {
                state.dm_backfill = dm_backfill;
                state.max_files = max_files;
                state.pins_lost = pins.is_none();
                state.pins_saved = pins.unwrap_or_default();
                match connected {
                    Ok(mut client) => {
                        // What the session is kept as depends on how it ends.
                        let previous = kept.take().filter(|_| reusing);
                        state.order_unavailable = false;
                        tracing::info!(server = %fingerprint(&server.server_id), "connected to server");
                        let mut resumed = false;
                        let end = serve(
                            &ctx,
                            &url,
                            &mut client,
                            &mut state,
                            &mut commands,
                            &mut queued,
                            &mut removals,
                            &mut route_rx,
                            expected_generation,
                            &mut resumed,
                        )
                        .await;
                        backoff.after_session(resumed);
                        let had = Kept::after(previous, client.sync_peer().1, &end, resumed);
                        if resumed {
                            grace = None;
                        }
                        state.identities.get(&client, &state.server_id);
                        // A join needs the API connection to finish, so it ends with it.
                        if let Some(mut joining) = state.joining.take() {
                            ctx.send(Update::Call(url.clone(), joining.channel, None));
                            // Shares need telling they failed; the rest only mattered in the call.
                            for command in joining.take_deferred() {
                                if !voice_only(&command) {
                                    refuse(&ctx, &url, command);
                                }
                            }
                        }
                        // Transfers outlive a dropped connection: they have a connection of
                        // their own, and what they finish is picked up once it is back. A
                        // new route must not inherit them, so they stop and are asked again.
                        if stops_transfers(&end) {
                            stopped = state.jobs.stop();
                        }
                        ctx.sync.set_peer(&url, None);
                        match end {
                            End::Quit => return,
                            // What this connection verified is kept only when it reconnects.
                            End::RouteChanged => {
                                verified = client.verified();
                                api = None;
                                if let Some(channel) = voice::close(&ctx, &mut state) {
                                    ctx.send(Update::Call(url.clone(), channel, None));
                                }
                                state.chat_files.clear();
                                state.transfers.clear();
                                route_changed = true;
                            }
                            End::Closed(Some(reason))
                                if matches!(reason.as_str(), "kicked" | "banned" | "revoked") =>
                            {
                                tracing::info!(%reason, "server ended membership");
                                let text = match reason.as_str() {
                                    "kicked" => t!("net.kicked"),
                                    "banned" => t!("net.banned"),
                                    _ => t!("net.device_revoked"),
                                };
                                voice::close(&ctx, &mut state);
                                state.store().remove();
                                ctx.send(Update::Status(url, Status::Stopped(text.into())));
                                return;
                            }
                            End::Closed(reason) => {
                                tracing::info!(
                                    reason = reason.as_deref().unwrap_or("none"),
                                    "event stream closed"
                                );
                                verified = client.verified();
                                dropped = true;
                            }
                            End::Error => {
                                verified = client.verified();
                                dropped = true;
                            }
                        }
                        if dropped {
                            kept = had;
                        }
                        // It was online: show it as reconnecting for a while, not offline.
                        if dropped && resumed {
                            grace = Some(tokio::time::Instant::now() + RECONNECT_GRACE);
                            ctx.send(Update::Status(url.clone(), Status::Reconnecting));
                        }
                    }
                    Err(error) => {
                        tracing::warn!(error = %format_args!("{error:#}"), "opening the event stream failed");
                        if reusing && let Some(reused) = &mut kept {
                            reused.failed(&error);
                        }
                    }
                }
            }
            Err(Failure::Stop(text)) => {
                voice::close(&ctx, &mut state);
                state.store().remove();
                ctx.send(Update::Status(url, Status::Stopped(text)));
                return;
            }
            Err(Failure::Retry) => {}
        }
        // Verified once is kept, but a request mustn't wait on a dead connection.
        if dropped
            && let Some(verified_api) = &mut api
            && let Err(error) = verified_api.fresh_connections()
        {
            tracing::warn!(error = %format_args!("{error:#}"), "new API connection failed");
            api = None;
        }
        // Transfers tried too often can't be done now.
        for command in retries.ended(stopped, &mut queued) {
            refuse(&ctx, &url, command);
        }
        // Nor what was asked while connecting, once the server has been away a while.
        if grace.is_some_and(|until| tokio::time::Instant::now() >= until) {
            grace = None;
        }
        if grace.is_none() {
            for command in std::mem::take(&mut queued) {
                refuse(&ctx, &url, command);
            }
        }
        if revoked(&ctx, &url, &state, &records) {
            return;
        }
        ctx.send(Update::ConnectionEnded(url.clone()));
        if route_changed {
            backoff.reset();
            continue;
        }
        if grace.is_none() {
            ctx.send(Update::Status(url.clone(), Status::Offline));
        }
        let wait = async {
            tokio::select! {
                _ = tokio::time::sleep(backoff.next_wait(random_u16())) => false,
                _ = route_rx.changed() => true,
            }
        };
        let keep = if grace.is_some() {
            Some(&mut queued)
        } else {
            None
        };
        let Some(woke_for_route) = offline(
            &ctx,
            &url,
            &mut state,
            &mut commands,
            &mut removals,
            wait,
            keep,
            Some(&mut grace),
        )
        .await
        else {
            return;
        };
        if woke_for_route {
            api = None;
            backoff.reset();
        }
    }
}

/// The session a dropped connection had. Reconnecting with it, rather than signing in
/// again, keeps file transfers still running on its token working: a sign-in ends the
/// device's earlier sessions on the server.
struct Kept {
    session: Session,
    failures: u32,
}

/// Reconnects tried with a kept session before signing in again anyway.
const KEPT_TRIES: u32 = 3;

impl Kept {
    /// The session to reconnect with, while it is well before its refresh is due.
    fn usable(&self, now: i64) -> Option<Session> {
        (self.failures < KEPT_TRIES && self.session.expires_at - 600 > now)
            .then(|| self.session.clone())
    }

    /// What to keep after a session that ended with `end`. One the server ended is
    /// dead. One whose state never loaded counts as a failed try, so a session that keeps
    /// failing that way is given up.
    fn after(previous: Option<Kept>, session: &Session, end: &End, resumed: bool) -> Option<Kept> {
        if let End::Closed(Some(reason)) = end
            && matches!(reason.as_str(), "session_replaced" | "token_expired")
        {
            return None;
        }
        let failures = match resumed {
            true => 0,
            false => previous.map_or(0, |kept| kept.failures) + 1,
        };
        Some(Kept {
            session: session.clone(),
            failures,
        })
    }

    /// A reconnect with it failed: one the server turned away ends it at once.
    fn failed(&mut self, error: &anyhow::Error) {
        let refused = error.chain().any(|cause| {
            (cause.downcast_ref::<reqwest::Error>())
                .and_then(reqwest::Error::status)
                .is_some_and(|status| status == StatusCode::UNAUTHORIZED)
                || rusttalk_core::pinned_tls::is_unauthorized(cause)
        });
        self.failures = if refused {
            KEPT_TRIES
        } else {
            self.failures + 1
        };
    }
}

/// How long a dropped server shows as reconnecting, and keeps what is asked meanwhile,
/// before it shows as offline. Long enough for a Wi-Fi blip or a server restart.
const RECONNECT_GRACE: Duration = Duration::from_secs(10);

/// Only a new network route stops transfers: a dropped event stream leaves them running
/// on their own connection, and one that is truly dead ends as stalled.
fn stops_transfers(end: &End) -> bool {
    matches!(end, End::RouteChanged)
}

/// Reconnect waits double from 1 s up to this, so a restart or Wi-Fi blip recovers in
/// seconds. Under ~16 sign-ins a minute, half the server's 32 challenges per address.
const RECONNECT_CAP_SECS: u64 = 10;

/// How long to stay offline before the next reconnect attempt. Reset after a session
/// that loaded the server state, or a network route change.
struct Backoff {
    secs: u64,
}

impl Default for Backoff {
    fn default() -> Self {
        Self { secs: 1 }
    }
}

impl Backoff {
    fn reset(&mut self) {
        *self = Self::default();
    }

    /// Start over only if the session got as far as loading the server state. A server
    /// whose event stream opens but whose state fails to load keeps backing off, rather
    /// than costing a full sign-in every second.
    fn after_session(&mut self, resumed: bool) {
        if resumed {
            self.reset();
        }
    }

    /// The wait before this attempt; the next one is twice as long, up to the cap.
    fn next_wait(&mut self, random: u16) -> Duration {
        let wait = reconnect_wait(self.secs, random);
        self.secs = next_reconnect_delay(self.secs);
        wait
    }
}

fn next_reconnect_delay(delay: u64) -> u64 {
    (delay * 2).min(RECONNECT_CAP_SECS)
}

/// Between half and all of `delay`, so clients a server restart dropped together
/// don't all come back in the same instant.
fn reconnect_wait(delay: u64, random: u16) -> Duration {
    let half = Duration::from_secs(delay) / 2;
    half + half * u32::from(random) / u32::from(u16::MAX)
}

fn random_u16() -> u16 {
    let mut bytes = [0; 2];
    // Without randomness, waiting half is still a valid wait.
    let _ = rusttalk_core::identity::random_bytes(&mut bytes);
    u16::from_le_bytes(bytes)
}

fn revoked(
    ctx: &Ctx,
    url: &Url,
    state: &State,
    records: &rusttalk_core::client::revocations::Revocations,
) -> bool {
    let cert = &ctx.identity.certificate;
    if records
        .check(cert.person_id(), cert.signing_key().as_bytes())
        .is_ok()
    {
        return false;
    }
    state.store().remove();
    ctx.send(Update::Status(
        url.clone(),
        Status::Stopped(t!("net.device_revoked").into()),
    ));
    true
}

/// Wait for `until` without the API connection. The voice room outlives it, so the call
/// keeps going: remote control and leaving work now (the other side may still be online),
/// and other room events wait for the connection. Other commands wait in `queued` while
/// connecting, and are refused otherwise. `None` when the window closed.
#[allow(clippy::too_many_arguments)]
async fn offline<T>(
    ctx: &Ctx,
    url: &Url,
    state: &mut State,
    commands: &mut UnboundedReceiver<Command>,
    removals: &mut tokio::sync::watch::Receiver<()>,
    until: impl Future<Output = T>,
    mut queued: Option<&mut VecDeque<Command>>,
    // Given while the connection is down: when its grace period ends, what was kept is
    // turned down and the server shows as offline. Transfers that fail meanwhile are
    // handed back too.
    mut grace: Option<&mut Option<tokio::time::Instant>>,
) -> Option<T> {
    tokio::pin!(until);
    // A capture that ends by itself (its window closed) still stops sharing, and control.
    let mut finished = tokio::time::interval(Duration::from_secs(2));
    let down = grace.is_some();
    loop {
        let deadline = grace.as_deref().copied().flatten();
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline.unwrap_or_else(tokio::time::Instant::now)), if deadline.is_some() => {
                if let Some(grace) = grace.as_deref_mut() {
                    *grace = None;
                }
                for command in queued.take().into_iter().flat_map(std::mem::take) {
                    refuse(ctx, url, command);
                }
                ctx.send(Update::Status(url.clone(), Status::Offline));
            }
            Some(failed) = state.jobs.next_offline(&mut state.image_originals), if down && state.jobs.running() => {
                let waiting = match failed {
                    files::Finished::Message(message) => {
                        let files::Message { draft, upload, waiting, .. } = *message;
                        ctx.send(Update::Unsent(url.clone(), draft));
                        if upload.is_none() {
                            ctx.send(Update::Failed(t!("admin.failed").into()));
                        }
                        waiting
                    }
                    // The files after it in the share aren't shared either, as online.
                    files::Finished::Share(stored) => {
                        let error = match stored.file {
                            Some(Err(error)) => error,
                            _ => anyhow::anyhow!("the upload task stopped"),
                        };
                        tracing::warn!(error = %format_args!("{error:#}"), "sharing a file failed");
                        ctx.send(Update::Uploading(url.clone(), stored.channel, None));
                        ctx.send(Update::Failed(files::upload_problem(&error)));
                        stored.waiting
                    }
                    // Only a problem comes back here; a ready file waits (`uploaded`).
                    files::Finished::Live(_, live) => {
                        if let Err(problem) = live {
                            ctx.send(Update::Failed(problem));
                        }
                        VecDeque::new()
                    }
                };
                // What waited behind it goes first once connected, or is turned down.
                let waiting: Vec<Command> = waiting.into_iter().map(Command::from).collect();
                match queued.as_deref_mut() {
                    Some(queued) => waiting.into_iter().rev().for_each(|next| queued.push_front(next)),
                    None => waiting.into_iter().for_each(|next| refuse(ctx, url, next)),
                }
            }
            _ = removals.changed() => {
                let records = rusttalk_core::client::revocations::Revocations::in_profile(&ctx.data);
                if revoked(ctx,url,state,&records) { return None; }
                state.revalidate(ctx, url, &records, None);
            }
            command = commands.recv() => match command? {
                command if voice_only(&command) => {
                    if let Some(queued) = queued.as_deref_mut() {
                        cancel_queued(queued, &command);
                    }
                    match voice_command(ctx, url, state, command).await {
                        Ok(Some(channel)) => voice::roster(ctx, url, None, state, channel),
                        Ok(None) => {}
                        Err(error) => {
                            tracing::warn!(error = %format_args!("{error:#}"), "voice request failed");
                        }
                    }
                }
                Command::DropFriend(person) => {
                    state.parked.drop_person(&person);
                    if let Some(queued) = queued.as_deref_mut() {
                        queued.push_back(Command::DropFriend(person));
                        drop_cancelled_friends(queued);
                    }
                }
                command @ Command::JoinVoice(_) => {
                    if let Some(channel) = voice::close(ctx, state) {
                        ctx.send(Update::Call(url.clone(), channel, None));
                    }
                    match queued.as_deref_mut() {
                        Some(queued) => queued.push_back(command),
                        None => refuse(ctx, url, command),
                    }
                }
                command => match queued.as_deref_mut() {
                    Some(queued) => queued.push_back(command),
                    None => refuse(ctx, url, command),
                },
            },
            done = &mut until => return Some(done),
            next = next_voice(&mut state.voice) => voice_next(ctx, url, None, state, next).await,
            _ = finished.tick(), if state.voice.is_some() => {
                stop_finished_shares(ctx, url, None, state).await;
                if state.voice.as_ref().and_then(|live| live.recovery)
                    .is_some_and(|(due, _)| std::time::Instant::now().saturating_duration_since(due) >= Duration::from_secs(180))
                    && let Some(channel) = voice::close(ctx, state) {
                    ctx.send(Update::Call(url.clone(), channel, None));
                    ctx.send(Update::Failed(t!("voice.recovery_failed").into()));
                }
            }
        }
    }
}

/// Leaving or stopping while connecting also drops the join or share still waiting for
/// the connection, so it doesn't start again once connected.
fn cancel_queued(queued: &mut VecDeque<Command>, command: &Command) {
    queued.retain(|queued| match (command, queued) {
        (
            Command::LeaveVoice,
            Command::JoinVoice(_)
            | Command::ShareScreen(..)
            | Command::ShareCamera(..)
            | Command::ShareApp(_),
        ) => false,
        (Command::StopScreen, Command::ShareScreen(..)) => false,
        (Command::StopCamera, Command::ShareCamera(..)) => false,
        (Command::StopApp(id), Command::ShareApp(app)) => app.id != *id,
        _ => true,
    });
}

/// Turn down a command that needs the API connection, which is down.
fn refuse(ctx: &Ctx, url: &Url, command: Command) {
    match command {
        // The status and hiding are sent again once connected, when they differ.
        // So is a pending bio.
        Command::CheckVoiceDestination { request, .. } => {
            ctx.send(Update::VoiceDestination(url.clone(), request, false))
        }
        Command::SetStatus(_)
        // Sent again after connecting while idle.
        | Command::SetIdle(_)
        | Command::SetHideOffline(_)
        | Command::SetBio(_)
        | Command::SetCustomStatus(_)
        | Command::SetLocalTime(_)
        | Command::SetBanner(_)
        | Command::SetBannerPicture(_)
        | Command::SetGuestbookMode(_)
        // Asked again once connected (`Server::banner_picture`).
        | Command::LoadBannerPicture(_)
        | Command::CheckGone(..)
        | Command::DropFriend(_)
        | Command::Backfill(_) => {}
        Command::ShareApp(app) => {
            ctx.send(Update::AppStopped(app.id));
            ctx.send(Update::Failed(t!("admin.offline").into()));
        }
        Command::ShareScreen(..) => {
            ctx.send(Update::Sharing(false));
            ctx.send(Update::Failed(t!("admin.offline").into()));
        }
        Command::ShareCamera(..) => {
            ctx.send(Update::CameraStopped);
            ctx.send(Update::Failed(t!("admin.offline").into()));
        }
        Command::Admin(_) => {
            ctx.send(Update::Admin(
                url.clone(),
                AdminUpdate::Failed(t!("admin.offline").into()),
            ));
        }
        // The report dialog waits for this answer.
        Command::ReportRecipients { message, .. } => ctx.send(Update::ReportRecipients(
            url.clone(),
            message,
            Err(t!("admin.offline").into()),
        )),
        Command::Calendar(_) => ctx.send(Update::Calendar(
            url.clone(),
            Err(t!("admin.offline").into()),
        )),
        Command::Send(mut draft) => {
            let _sent = std::mem::take(&mut draft.queued);
            ctx.send(Update::Unsent(url.clone(), draft));
            ctx.send(Update::Failed(t!("admin.offline").into()));
        }
        Command::Delete(channel, id, ..) => {
            ctx.send(Update::NotDeleted(url.clone(), channel, id));
            ctx.send(Update::Failed(t!("admin.offline").into()));
        }
        Command::Image(file, fetch) => {
            ctx.send(Update::Image(url.clone(), file, fetch, Err(false)))
        }
        Command::Save(file, _) => ctx.send(Update::Saved(file.id, Err(false))),
        Command::SharedFiles(channel) => {
            ctx.send(Update::SharedFiles(url.clone(), channel, Vec::new()));
            ctx.send(Update::Failed(t!("admin.offline").into()));
        }
        Command::LoadGuestbook(owner) => ctx.send(Update::Guestbook(url.clone(), owner, None)),
        Command::Guestbook(owner, change) => {
            if matches!(change, guestbook::Change::Write(_)) {
                ctx.send(Update::GuestbookWritten(url.clone(), owner, false));
            }
            ctx.send(Update::Failed(t!("admin.offline").into()));
        }
        // A share the connection stopped may still show its progress.
        Command::ShareFiles(channel, _) => {
            ctx.send(Update::Uploading(url.clone(), channel, None));
            ctx.send(Update::Failed(t!("admin.offline").into()));
        }
        Command::AcceptFile(id, _) => {
            let reason = t!("admin.offline").into();
            ctx.send(Update::LiveProgress(id, LiveFileEvent::Failed { reason }));
        }
        command => {
            if let Command::JoinVoice(channel) = command {
                ctx.send(Update::Call(url.clone(), channel, None));
            }
            ctx.send(Update::Failed(t!("admin.offline").into()));
        }
    }
}

async fn session<'a>(
    ctx: &Ctx,
    server: &KnownServer,
    api: &'a mut Option<Api>,
    admission: Option<&Admission>,
) -> Result<(&'a Api, Session, (bool, usize)), Failure> {
    let stop_or_retry = |error: anyhow::Error| {
        if pin_changed(&error) {
            tracing::error!(error = %format_args!("{error:#}"), "server pins differ");
            Failure::Stop(t!("net.server_changed").into())
        } else {
            tracing::warn!(error = %format_args!("{error:#}"), "server unreachable");
            Failure::Retry
        }
    };
    if api.is_none() {
        let verified = Api::connect(
            server.address.clone(),
            server.tls_fingerprint,
            Some(server),
            &ctx.data,
        )
        .await
        .map_err(stop_or_retry)?;
        *api = Some(verified);
    }
    let api = api.as_mut().expect("set above");
    let mut dm_backfill = false;
    let mut max_files = LEGACY_MAX_ATTACHMENTS;
    let protocol = match api.info().await {
        Ok(info) => {
            dm_backfill = info.dm_backfill;
            max_files = info.max_files();
            // Sign-in sends this device's PQ tail only where the server stores it.
            api.hybrid_wraps = info.hybrid_wraps;
            Some(info.protocol)
        }
        Err(error) if pin_changed(&error) => return Err(stop_or_retry(error)),
        Err(error)
            if error
                .downcast_ref::<reqwest::Error>()
                .and_then(reqwest::Error::status)
                == Some(StatusCode::NOT_FOUND) =>
        {
            api.hybrid_wraps = false;
            Some(None)
        }
        Err(error) => {
            // A server that took PQ wraps before is no old server on a hiccup: without the
            // flag, every device pinned there would get no keys all session. Try again.
            let records = rusttalk_core::client::revocations::Revocations::in_profile(&ctx.data);
            if records.hybrid_seen(&server.server_id).unwrap_or(true) {
                return Err(stop_or_retry(error));
            }
            tracing::warn!(error = %format_args!("{error:#}"), "reading server version failed");
            // Only a server-info that says so gets the tail.
            api.hybrid_wraps = false;
            None
        }
    };
    ctx.send(Update::MaxFiles(server.address.clone(), max_files));
    if let Some(protocol) = protocol {
        let compatibility = Compatibility::for_protocol(protocol);
        ctx.send(Update::Compatibility(server.address.clone(), compatibility));
        if compatibility == Compatibility::AppTooOld {
            tracing::warn!(?protocol, "server requires a newer protocol");
            return Err(Failure::Stop(t!("net.needs_newer").into()));
        }
    }
    let reply = match admission {
        Some(Admission::Open) => api.join_open(&ctx.identity).await,
        Some(Admission::Invite(code)) => api.sign_in(&ctx.identity, Some(code)).await,
        Some(Admission::Member) | None => api.sign_in(&ctx.identity, None).await,
    }
    .map_err(stop_or_retry)?;
    let status = reply.status();
    if status.is_success() {
        let session = reply
            .json()
            .await
            .map_err(|error| stop_or_retry(error.without_url().into()))?;
        // Refresh only at sign-in. Missing server info keeps this session on v2 envelopes.
        api.protocol = protocol.flatten().unwrap_or(1);
        return Ok((api, session, (dm_backfill, max_files)));
    }
    let body = reply.json::<Value>().await.unwrap_or_default();
    let code = body["error"].as_str().unwrap_or_default().to_owned();
    tracing::warn!(%status, code, "sign-in refused");
    Err(match code.as_str() {
        "server_locked" => Failure::Stop(match body["message"].as_str() {
            Some(message) => t!("net.locked_with_message", message = message),
            None => t!("net.locked").into(),
        }),
        "invite_required" if matches!(admission, None | Some(Admission::Member)) => {
            Failure::Stop(t!("net.not_member").into())
        }
        "invite_required" | "invalid_invite" | "invite_not_found" => {
            Failure::Stop(t!("net.invite_expired").into())
        }
        "person_banned" | "ip_banned" => Failure::Stop(t!("net.banned").into()),
        "open_joining_disabled" => Failure::Stop(t!("net.needs_invite").into()),
        "member_cap_reached" => Failure::Stop(t!("net.full").into()),
        "open_join_limit" => Failure::Stop(t!("net.join_limit").into()),
        "client_update_required" => {
            ctx.send(Update::Compatibility(
                server.address.clone(),
                Compatibility::AppTooOld,
            ));
            Failure::Stop(t!("net.needs_newer").into())
        }
        "device_revoked" => Failure::Stop(t!("net.device_revoked").into()),
        "device_limit" => Failure::Stop(t!("net.device_limit").into()),
        _ if status.is_server_error()
            || status == StatusCode::TOO_MANY_REQUESTS
            || status == StatusCode::UNAUTHORIZED =>
        {
            Failure::Retry
        }
        _ => Failure::Stop(t!("net.sign_in_failed").into()),
    })
}

#[allow(clippy::too_many_arguments)]
async fn serve(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    state: &mut State,
    commands: &mut UnboundedReceiver<Command>,
    queued: &mut VecDeque<Command>,
    removals: &mut tokio::sync::watch::Receiver<()>,
    route_rx: &mut tokio::sync::watch::Receiver<rusttalk_core::route::RouteSnapshot>,
    expected_generation: u64,
    resumed: &mut bool,
) -> End {
    {
        let current = route_rx.borrow();
        if route_rx.has_changed().unwrap_or(false)
            || current.generation != expected_generation
            || !current.status.is_active()
        {
            tracing::info!("network route changed before resume; closing server session");
            return End::RouteChanged;
        }
    }
    // Key wraps for other devices wait on a timer in `next_step` below, not in the loop.
    client.defer_wraps();
    let loaded = tokio::select! {
        biased;
        _ = route_rx.changed() => {
            tracing::info!("network route changed during resume; closing server session");
            return End::RouteChanged;
        }
        res = resume(ctx, url, client, state, true) => res,
    };
    if let Err(error) = loaded {
        tracing::warn!(error = %format_args!("{error:#}"), "loading server state failed");
        return End::Error;
    }
    *resumed = true;
    apply_keys(ctx, url, client, state);
    voice::name_audio(ctx, client, state);
    // `resume` already showed the server online without reading commands, so a Cancel
    // or Block made meanwhile still has to drop its waiting request before it goes out.
    while let Ok(command) = commands.try_recv() {
        queued.push_back(command);
    }
    drop_cancelled_friends(queued);
    // What was asked while connecting. Never drain commands over a stale route.
    while let Some(command) = queued.pop_front() {
        if route_rx.has_changed().unwrap_or(false)
            || route_rx.borrow().generation != expected_generation
            || !route_rx.borrow().status.is_active()
        {
            queued.push_front(command);
            tracing::info!("network route changed while draining queued commands");
            return End::RouteChanged;
        }
        run_command(ctx, url, client, state, command).await;
    }
    // Only now, with every queued cancel applied, send what still waits.
    send_parked(ctx, url, client, state).await;
    let mut stats = tokio::time::interval(Duration::from_secs(2));
    let retry_every = Duration::from_secs(30);
    let mut avatar_retry =
        tokio::time::interval_at(tokio::time::Instant::now() + retry_every, retry_every);
    avatar_retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Expired live offers go, with their temporary copies, even when no new one comes.
    let mut prune_offers = tokio::time::interval(Duration::from_secs(60));
    prune_offers.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Warm-up requests running beside the loop; dropped with this session.
    let mut warming = JoinSet::new();
    loop {
        // Refresh ten minutes before the 12-hour token expires.
        let refresh = Duration::from_secs((client.expires_at() - 600 - now()).max(0) as u64);
        // A DM epoch that isn't trusted yet is tried again then, also without an event.
        let rekey = client.next_rekey();
        let rekey_due = async move {
            match rekey {
                Some(at) => tokio::time::sleep_until(at.into()).await,
                None => std::future::pending().await,
            }
        };
        // A failed friend message is tried again after its wait, also on a quiet server.
        let friend_retry = state.parked.next_retry();
        let friend_due = async move {
            match friend_retry {
                Some(at) => tokio::time::sleep_until(at.into()).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            _ = route_rx.changed() => {
                tracing::info!("network route changed; closing server session to reconnect");
                return End::RouteChanged;
            }
            _ = removals.changed() => {
                let records = rusttalk_core::client::revocations::Revocations::in_profile(&ctx.data);
                if revoked(ctx,url,state,&records) { return End::Quit; }
                state.revalidate(ctx, url, &records, None);
                if let Err(error) = client.sync().await {
                    tracing::warn!(%error, "could not rotate after device removal");
                    apply_keys(ctx, url, client, state);
                    continue;
                }
                state.revalidate(ctx, url, &records, Some(client));
                apply_keys(ctx, url, client, state);
                save_pins(ctx, url, client, state);
                if let Err(error) = reload_names(ctx, url, client, state).await {
                    tracing::warn!(%error, "reloading names after key sync failed");
                }
                reload_loaded(ctx, url, client, state).await;
            }
            // `next_step`, not `next_update`: other arms win every 2 s in a call, and the
            // key sync it asks for runs here, where that can't cancel it.
            event = client.next_step() => match event {
                Ok(Some(Step::Sync)) => {
                    if let Err(error) = client.sync_queued().await {
                        apply_keys(ctx, url, client, state);
                        tracing::warn!(error = %format_args!("{error:#}"), "key sync for new events failed");
                        return End::Error;
                    }
                    send_parked(ctx, url, client, state).await;
                }
                // Only wraps for other devices and this device's rotation turns wait on
                // this: a failure is tried again later, and keys it learned apply right away.
                Ok(Some(Step::Wrap)) => {
                    let synced = client.sync().await;
                    apply_keys(ctx, url, client, state);
                    match synced {
                        Ok(()) => {
                            save_pins(ctx, url, client, state);
                            if let Err(error) = reload_names(ctx, url, client, state).await {
                                tracing::warn!(%error, "reloading names after wrapping keys failed");
                            }
                            if let Err(error) = retry_messages(ctx, url, client, state).await {
                                tracing::warn!(%error, "retrying messages after wrapping keys failed");
                            }
                        }
                        Err(error) => {
                            tracing::warn!(error = %format_args!("{error:#}"), "wrapping keys failed; trying again later");
                        }
                    }
                }
                Ok(Some(Step::Update(Pushed::Presence(PresenceEvent::PresenceChanged { person_id, status, chosen })))) => {
                    directory::presence_changed(state, &person_id, status);
                    // Picked here or on another of my devices.
                    if let Some(choice) = chosen {
                        directory::status_changed(state, choice);
                        ctx.send(Update::Chosen(url.clone(), choice));
                    }
                    match decode(&person_id) {
                        Ok(person) => ctx.send(Update::Presence(url.clone(), person, status)),
                        Err(error) => tracing::warn!(%error, "presence for a bad person ID"),
                    }
                }
                Ok(Some(Step::Update(Pushed::Event(event)))) => {
                    if let Err(error) = on_event(ctx, url, client, state, event).await {
                        tracing::warn!(error = %format_args!("{error:#}"), "handling a server event failed");
                    }
                    apply_keys(ctx, url, client, state);
                    send_parked(ctx, url, client, state).await;
                }
                Ok(None) => return End::Closed(client.close_reason.clone()),
                Err(error) => {
                    apply_keys(ctx, url, client, state);
                    tracing::warn!(error = %format_args!("{error:#}"), "event stream failed");
                    return End::Error;
                }
            },
            command = commands.recv() => {
                let Some(command) = command else {
                    return End::Quit;
                };
                run_command(ctx, url, client, state, command).await;
            }
            () = rekey_due => {
                match client.sync().await {
                    Ok(()) => {
                        apply_keys(ctx, url, client, state);
                        save_pins(ctx, url, client, state);
                        if let Err(error) = reload_names(ctx, url, client, state).await {
                            tracing::warn!(%error, "reloading names after key sync failed");
                        }
                        if let Err(error) = retry_messages(ctx, url, client, state).await {
                            tracing::warn!(%error, "retrying messages after re-key failed");
                        }
                        send_parked(ctx, url, client, state).await;
                    },
                    Err(error) => {
                        tracing::warn!(error = %format_args!("{error:#}"), "DM key recovery failed");
                        // Wait before the next try, so a fast failure can't spin.
                        client.rekey_failed();
                    }
                }
            }
            () = friend_due => send_parked(ctx, url, client, state).await,
            () = tokio::time::sleep(refresh) => {
                if let Err(error) = client.refresh().await {
                    tracing::warn!(error = %format_args!("{error:#}"), "token refresh failed");
                    return End::Error;
                }
                tracing::info!("session refreshed");
                if let Err(error) = resume(ctx, url, client, state, false).await {
                    tracing::warn!(error = %format_args!("{error:#}"), "reloading after refresh failed");
                }
            }
            _ = prune_offers.tick(), if state.chat_files.values().any(|files| files.has_live_offers()) => {
                for files in state.chat_files.values_mut() {
                    files.prune_live_offers();
                }
            }
            _ = avatar_retry.tick(), if state.avatar_uninitialized && client.has_space_key() => {
                repair_default_avatar(ctx, client, state).await;
            }
            next = next_voice(&mut state.voice) => voice_next(ctx, url, Some(client), state, next).await,
            joined = voice::next_join(&mut state.joining) => {
                let Some(mut joining) = state.joining.take() else { continue };
                if let Err(error) = voice::finish_call(ctx, url, client, state, joining.channel, joined).await {
                    report(ctx, error);
                }
                for command in joining.take_deferred() {
                    run_command(ctx, url, client, state, command).await;
                }
            }
            Some(done) = state.jobs.next(&mut state.image_originals), if state.jobs.busy() => uploaded(ctx, url, client, state, done).await,
            _ = stats.tick(), if state.voice.is_some() => {
                if !recover_voice(ctx, url, client, state, commands, removals, queued).await {
                    return End::Quit;
                }
                if std::mem::take(&mut state.session_replaced) {
                    // Dropping the old set stops its tasks; the warm-up starts over, also
                    // a pictures step that was running.
                    warming = JoinSet::new();
                    state.pictures_pending = true;
                }
                if state.voice.as_ref().is_some_and(|live| live.transport_closed) {
                    stop_finished_shares(ctx, url, Some(client), state).await;
                    continue;
                }
                voice::sync_voice_status(ctx, state).await;
                if let Some(live) = &mut state.voice {
                    voice::sync_video_watches(live).await;
                }
                stop_finished_shares(ctx, url, Some(client), state).await;
                voice::name_audio(ctx, client, state);
                voice_stats(ctx, url, client, state).await;
            }
            Some(done) = warming.join_next(), if !warming.is_empty() => match done {
                Ok(done) => warmed(ctx, url, client, state, &mut warming, done).await,
                Err(error) => tracing::warn!(%error, "a warm-up task failed"),
            },
            // Last, so anything else that is ready goes first.
            () = std::future::ready(()), if warming.is_empty() && (!state.warmup.is_empty() || state.pictures_pending) => {
                start_warmup(client, state, &mut warming);
            }
        }
    }
}

enum RecoveryWait<T> {
    Done(T),
    /// Explicit leave or channel switch preempted recovery.
    Cancel,
    /// Local device was revoked or the window closed; `serve` must quit.
    Quit,
}

/// Wait for one recovery step while letting self-revocation, window close, or explicit
/// leave/switch preempt it; routine commands are queued and peer revocations are deferred.
async fn await_recovery_step<T>(
    commands: &mut UnboundedReceiver<Command>,
    removals: &mut tokio::sync::watch::Receiver<()>,
    queued: &mut VecDeque<Command>,
    saw_removal: &mut bool,
    is_self_revoked: impl Fn() -> bool,
    step: impl Future<Output = T>,
) -> RecoveryWait<T> {
    tokio::pin!(step);
    loop {
        tokio::select! {
            biased;
            _ = removals.changed() => {
                if is_self_revoked() {
                    return RecoveryWait::Quit;
                }
                *saw_removal = true;
            }
            command = commands.recv() => match command {
                None => return RecoveryWait::Quit,
                Some(command @ (Command::LeaveVoice | Command::JoinVoice(_))) => {
                    if matches!(command, Command::LeaveVoice) {
                        cancel_queued(queued, &command);
                    }
                    queued.push_back(command);
                    return RecoveryWait::Cancel;
                }
                Some(command) => {
                    if voice_only(&command) {
                        cancel_queued(queued, &command);
                    }
                    queued.push_back(command);
                }
            },
            result = &mut step => return RecoveryWait::Done(result),
        }
    }
}

/// Fresh authorization replaces a media connection that exhausted SDK recovery.
/// Returns `false` when the device was revoked or the window closed, so `serve` quits.
async fn recover_voice(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    state: &mut State,
    commands: &mut UnboundedReceiver<Command>,
    removals: &mut tokio::sync::watch::Receiver<()>,
    queued: &mut VecDeque<Command>,
) -> bool {
    let Some(live) = &mut state.voice else {
        return true;
    };
    let Some((due, attempt)) = live.recovery else {
        return true;
    };
    if due > std::time::Instant::now() {
        return true;
    }
    let channel = live.channel;
    let is_self_revoked = || {
        let records = rusttalk_core::client::revocations::Revocations::in_profile(&ctx.data);
        let cert = &ctx.identity.certificate;
        records
            .check(cert.person_id(), cert.signing_key().as_bytes())
            .is_err()
    };
    let mut saw_removal = false;
    // Close the old SDK worker before minting a replacement identity's token.
    live.transport_closed = true;
    control::leave(live);
    ctx.audio.stop_listening();
    ctx.audio.end_phone();
    live.phone_consents.clear();
    live.phone_announcement = None;
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        live.phone = None;
    }
    ctx.send(Update::ExternalPhones(url.clone(), channel, Vec::new()));
    ctx.audio.clear_voice_tracks();
    for sid in &live.watched {
        ctx.video.remove_track(sid);
    }
    let closed = await_recovery_step(
        commands,
        removals,
        queued,
        &mut saw_removal,
        is_self_revoked,
        tokio::time::timeout(Duration::from_secs(5), live.room.disconnect()),
    )
    .await;
    let closed = match closed {
        RecoveryWait::Done(result) => result,
        RecoveryWait::Quit => {
            let records = rusttalk_core::client::revocations::Revocations::in_profile(&ctx.data);
            let _ = revoked(ctx, url, state, &records);
            voice::close(ctx, state);
            ctx.send(Update::Call(url.clone(), channel, None));
            return false;
        }
        RecoveryWait::Cancel => {
            if saw_removal {
                let records =
                    rusttalk_core::client::revocations::Revocations::in_profile(&ctx.data);
                if revoked(ctx, url, state, &records) {
                    voice::close(ctx, state);
                    ctx.send(Update::Call(url.clone(), channel, None));
                    return false;
                }
                state.revalidate(ctx, url, &records, Some(client));
            }
            if let Some(left) = voice::close(ctx, state) {
                ctx.send(Update::Call(url.clone(), left, None));
                voice::send_room(ctx, url, client, state, left);
            }
            for command in std::mem::take(queued) {
                run_command(ctx, url, client, state, command).await;
            }
            return true;
        }
    };
    if saw_removal {
        saw_removal = false;
        let records = rusttalk_core::client::revocations::Revocations::in_profile(&ctx.data);
        if revoked(ctx, url, state, &records) {
            voice::close(ctx, state);
            ctx.send(Update::Call(url.clone(), channel, None));
            return false;
        }
        state.revalidate(ctx, url, &records, Some(client));
    }
    if !matches!(closed, Ok(Ok(()))) {
        tracing::warn!("old media transport is still closing or failed");
        if closed.is_err()
            && let Some(delay) = voice::recovery_delay(attempt)
        {
            if let Some(live) = &mut state.voice {
                live.recovery = Some((std::time::Instant::now() + delay, attempt + 1));
            }
        } else {
            voice::close(ctx, state);
            ctx.send(Update::Call(url.clone(), channel, None));
            ctx.send(Update::Failed(t!("voice.recovery_failed").into()));
        }
        for command in std::mem::take(queued) {
            run_command(ctx, url, client, state, command).await;
        }
        return true;
    }
    if let Some(live) = &mut state.voice {
        live.phone_withdrawals = Default::default();
        live.phone_acknowledgements.clear();
        live.guest = Default::default();
        live.control = Default::default();
        live.terminal = None;
        live.viewing = None;
        live.diagram = None;
        live.diagram_view = None;
        ctx.send(Update::Control(live.control.clone()));
        ctx.send(Update::TerminalStopped);
        ctx.send(Update::TerminalGuests(Default::default()));
        ctx.send(Update::Terminal(rusttalk_core::terminal::Feed::Ended));
        ctx.send(Update::DiagramStopped);
        ctx.send(Update::DiagramGuests(Default::default()));
        ctx.send(Update::Diagram(rusttalk_core::diagram::Feed::Ended));
        ctx.send(Update::ExternalPhones(url.clone(), channel, Vec::new()));
    }
    ctx.audio.pause_phone_withdrawal(false);
    let joined = offline(
        ctx,
        url,
        state,
        commands,
        removals,
        tokio::time::timeout(Duration::from_secs(15), async {
            client.reconnect().await?;
            client.join_voice(&channel).await
        }),
        Some(queued),
        None,
    )
    .await;
    if joined.is_none() {
        voice::close(ctx, state);
        ctx.send(Update::Call(url.clone(), channel, None));
        return false;
    }
    let (api, session) = client.sync_peer();
    ctx.sync.set_peer(url, Some((api.clone(), session.clone())));
    // Events between the two sessions were missed: load rosters and unread marks again.
    state.session_replaced = true;
    state.warmup = VecDeque::from([Warmup::Rooms, Warmup::Latest]);
    // An explicit leave or switch received during authorization wins.
    let wanted = state
        .voice
        .as_ref()
        .is_some_and(|live| live.channel == channel)
        && !queued
            .iter()
            .any(|command| matches!(command, Command::JoinVoice(_)));
    let result = match joined {
        Some(Ok(result)) => result,
        _ => Err(anyhow::anyhow!("voice recovery timed out")),
    };
    if !wanted {
        if let Ok(room) = result {
            voice::leave_room(room).await;
        }
        // The new session may have brought keys; the full reload below is skipped.
        if let Err(error) = reload_names(ctx, url, client, state).await {
            tracing::warn!(%error, "reloading names after key sync failed");
        }
        for command in std::mem::take(queued) {
            run_command(ctx, url, client, state, command).await;
        }
        return true;
    }
    let result = match result {
        Ok(room) => {
            let live = state.voice.as_mut().expect("checked above");
            let old = std::mem::replace(&mut live.room, room);
            drop(old);
            let restored = await_recovery_step(
                commands,
                removals,
                queued,
                &mut saw_removal,
                is_self_revoked,
                tokio::time::timeout(
                    Duration::from_secs(15),
                    voice::restore_media(ctx, url, live),
                ),
            )
            .await;
            match restored {
                RecoveryWait::Done(Ok(result)) => result,
                RecoveryWait::Done(Err(_)) => Err(anyhow::anyhow!("restoring media timed out")),
                RecoveryWait::Quit => {
                    let records =
                        rusttalk_core::client::revocations::Revocations::in_profile(&ctx.data);
                    let _ = revoked(ctx, url, state, &records);
                    voice::close(ctx, state);
                    ctx.send(Update::Call(url.clone(), channel, None));
                    return false;
                }
                RecoveryWait::Cancel => {
                    if saw_removal {
                        let records =
                            rusttalk_core::client::revocations::Revocations::in_profile(&ctx.data);
                        if revoked(ctx, url, state, &records) {
                            voice::close(ctx, state);
                            ctx.send(Update::Call(url.clone(), channel, None));
                            return false;
                        }
                        state.revalidate(ctx, url, &records, Some(client));
                    }
                    if let Some(left) = voice::close(ctx, state) {
                        ctx.send(Update::Call(url.clone(), left, None));
                        voice::send_room(ctx, url, client, state, left);
                    }
                    if let Err(error) = reload_names(ctx, url, client, state).await {
                        tracing::warn!(%error, "reloading names after key sync failed");
                    }
                    for command in std::mem::take(queued) {
                        run_command(ctx, url, client, state, command).await;
                    }
                    return true;
                }
            }
        }
        Err(error) => Err(error),
    };
    if saw_removal {
        let records = rusttalk_core::client::revocations::Revocations::in_profile(&ctx.data);
        if revoked(ctx, url, state, &records) {
            voice::close(ctx, state);
            ctx.send(Update::Call(url.clone(), channel, None));
            return false;
        }
        state.revalidate(ctx, url, &records, Some(client));
    }
    match result {
        Ok(()) => {
            // Replacing the event socket can miss notices; reload authoritative state.
            if let Err(error) = resume(ctx, url, client, state, false).await {
                tracing::warn!(%error, "reloading state after media recovery failed");
            }
            apply_keys(ctx, url, client, state);
            voice::sync_voice_status(ctx, state).await;
            if let Some(live) = &state.voice {
                ctx.send(Update::CanTalk(
                    url.clone(),
                    channel,
                    live.room.can_publish() && live.room.has_microphone(),
                ));
                if !(live.room.can_use_camera() && live.room.can_share_screen()) {
                    ctx.send(Update::NoVideo(url.clone(), channel));
                }
                if !live.room.can_share_audio() {
                    ctx.send(Update::SharedAudioStopped(url.clone(), channel));
                }
            }
            ctx.send(Update::Call(
                url.clone(),
                channel,
                Some(crate::server::CallState::Connected),
            ));
            if let Err(error) = voice::room_changed(ctx, url, client, state, channel).await {
                tracing::warn!(%error, "refreshing recovered call roster failed");
                voice::send_room(ctx, url, client, state, channel);
            }
        }
        Err(error) => {
            tracing::warn!(%error, attempt, "recovering voice failed");
            if let Err(error) = reload_names(ctx, url, client, state).await {
                tracing::warn!(%error, "reloading names after key sync failed");
            }
            let denied = error
                .downcast_ref::<reqwest::Error>()
                .and_then(reqwest::Error::status)
                .is_some_and(|status| matches!(status.as_u16(), 401 | 403 | 404));
            if denied || voice::recovery_delay(attempt).is_none() {
                voice::close(ctx, state);
                ctx.send(Update::Call(url.clone(), channel, None));
                ctx.send(Update::Failed(
                    if denied {
                        t!("voice.recovery_denied")
                    } else {
                        t!("voice.recovery_failed")
                    }
                    .into(),
                ));
            } else if let Some(live) = &mut state.voice {
                if !live.transport_closed {
                    live.transport_closed = true;
                    let _ =
                        tokio::time::timeout(Duration::from_secs(5), live.room.disconnect()).await;
                }
                live.recovery = Some((
                    std::time::Instant::now()
                        + voice::recovery_delay(attempt).expect("checked above"),
                    attempt + 1,
                ));
            }
        }
    }
    for command in std::mem::take(queued) {
        run_command(ctx, url, client, state, command).await;
    }
    true
}

/// Apply any newly verified epoch keys to the call and waiting calendar records.
fn apply_keys(ctx: &Ctx, url: &Url, client: &KeyClient<'_>, state: &mut State) {
    voice::sync_voice_key(ctx, client, state);
    if let Some(live) = &state.voice {
        voice::send_room(ctx, url, client, state, live.channel);
    }
    if let Some(dir) = &mut state.last
        && let Some(calendar) = &mut dir.calendar
        && calendar::retry(
            calendar,
            |epoch| client.key(client.space(), epoch).is_some(),
            |record| client.open_event(record),
            |id, record| client.open_answer(id, record),
        )
    {
        ctx.send(Update::Directory(url.clone(), Box::new(dir.clone())));
    }
    if !state.guestbooks.waiting.is_empty() && client.has_space_key() {
        let owners = state.guestbooks.waiting.drain().collect();
        ctx.send(Update::GuestbookKeys(url.clone(), owners));
    }
}

/// Send a message; it goes back to the composer when it didn't go.
#[allow(clippy::too_many_arguments)]
async fn send(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    state: &mut State,
    draft: Draft,
    target: files::Target,
    peer: Option<Id>,
    body: MessageBody,
    leftover: (usize, Vec<rusttalk_core::client::Attachment>),
) -> Result<()> {
    let sent = files::post(ctx, url, client, state, target, peer, body, leftover).await;
    if let Err(error) = &sent
        && let Some(wait) = error.downcast_ref::<rusttalk_core::client::SlowMode>()
    {
        ctx.send(Update::SlowMode(url.clone(), target.0, wait.0));
    }
    // A friend message has no composer to go back to: it waits here for the DM's
    // key, or after a failed send tries again a little later, with the same ID.
    if let Some(peer) = draft.peer.filter(|_| draft.friend.is_some()) {
        match &sent {
            Ok(true) => ctx.send(Update::FriendSent(peer, draft.id)),
            // Refused on purpose (the DM isn't private): the app's outbox tries again
            // on the next connection.
            Ok(false) => {}
            Err(error) => {
                // A lost reply can hide a successful commit: check this device's
                // message with the same ID before sending it again.
                if let Ok(record) = client.message(&target.0, &draft.id).await
                    && record.person == *ctx.identity.certificate.person_id()
                    && record.sender_device == ctx.identity.certificate.signing_key().to_bytes()
                {
                    ctx.send(Update::FriendSent(peer, draft.id));
                    return Ok(());
                }
                tracing::info!(error = %format_args!("{error:#}"), "friend message waits to be sent again");
                let keyed = client.current_key(dm_scope(target.0)).is_ok();
                let retry = keyed.then(|| std::time::Instant::now() + FRIEND_RETRY);
                state.parked.park(target.0, peer, draft, retry);
                return Ok(());
            }
        }
        return sent.map(|_| ());
    }
    if matches!(sent, Ok(true)) && draft.forum_post {
        ctx.send(Update::ForumSent(url.clone(), target.0, draft.id));
    } else if !matches!(sent, Ok(true)) {
        ctx.send(Update::Unsent(url.clone(), draft));
    }
    sent.map(|_| ())
}

/// A message's files, or a file to share, finished uploading: send or share it, then
/// run what waited for it.
async fn uploaded(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    state: &mut State,
    done: files::Finished,
) {
    let files::Message {
        draft,
        target,
        upload,
        waiting,
        _sent,
    } = match done {
        files::Finished::Message(message) => *message,
        files::Finished::Live(channel, live) => {
            match live {
                Ok(live) => {
                    // The offer owns the copy: it goes when the offer fails or ends.
                    let hold = live.copy.map(std::sync::Arc::new);
                    let offered =
                        voice::offer_chat_file(ctx, url, client, state, channel, live.path, hold);
                    if let Err(error) = offered.await {
                        report(ctx, error);
                    }
                }
                Err(problem) => ctx.send(Update::Failed(problem)),
            }
            return;
        }
        files::Finished::Share(stored) => {
            let waiting = files::stored(ctx, url, client, &mut state.jobs, *stored).await;
            for next in waiting {
                run_command(ctx, url, client, state, next.into()).await;
            }
            return;
        }
    };
    match upload {
        Some((body, Some(leftover))) => {
            let (peer, kept) = (draft.peer, draft.keep.len());
            let sent = send(
                ctx,
                url,
                client,
                state,
                draft,
                target,
                peer,
                body,
                (kept, leftover),
            );
            if let Err(error) = sent.await {
                report(ctx, error);
            }
        }
        // The upload already said what went wrong.
        Some((_, None)) => ctx.send(Update::Unsent(url.clone(), draft)),
        None => {
            ctx.send(Update::Unsent(url.clone(), draft));
            ctx.send(Update::Failed(t!("admin.failed").into()));
        }
    }
    for next in waiting {
        run_command(ctx, url, client, state, next.into()).await;
    }
}

async fn run_command(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    state: &mut State,
    command: Command,
) {
    if let Some(joining) = &mut state.joining
        && voice::waits_for_call(&command)
    {
        joining.defer(command);
        return;
    }
    if let Err(error) = on_command(ctx, url, client, state, command).await {
        report(ctx, error);
    }
}

fn report(ctx: &Ctx, error: anyhow::Error) {
    tracing::warn!(error = %format_args!("{error:#}"), "server request failed");
    let full = error.is::<rusttalk_core::client::voice::ChannelFull>();
    if let Some(wait) = error.downcast_ref::<rusttalk_core::client::SlowMode>() {
        let text = t!("slow_mode.wait", seconds = wait.0);
        ctx.send(Update::Failed(text));
        return;
    }
    // Rate limits, and starting too many new DMs in an hour.
    let limited = error.is::<rusttalk_core::client::RateLimited>()
        || (error.downcast_ref::<reqwest::Error>())
            .is_some_and(|error| error.status() == Some(StatusCode::TOO_MANY_REQUESTS));
    let timed_out = error.is::<rusttalk_core::client::voice::TimedOut>();
    let text = match error.downcast_ref::<MessageError>() {
        Some(MessageError::ServerUpdateRequired) => t!("net.rotation_update"),
        Some(MessageError::TextLimit) => t!("net.text_limit"),
        _ if full => t!("call.channel_full"),
        _ if timed_out => t!("timeout.voice_refused"),
        _ if limited => t!("net.slow_down"),
        _ if error.is::<crate::home::new_members::Refused>() => t!("new_members.refused"),
        _ => t!("admin.failed"),
    };
    ctx.send(Update::Failed(text.into()));
}

/// A voice room event or finished screen pick. Without `client` the API connection is
/// down; the call goes on with the people last known.
async fn voice_next(
    ctx: &Ctx,
    url: &Url,
    client: Option<&KeyClient<'_>>,
    state: &mut State,
    next: Next,
) {
    match next {
        Next::Event(Some(RoomEvent::DataReceived {
            payload,
            participant: Some(participant),
            topic,
            ..
        })) => {
            if topic.as_deref() == Some(rusttalk_core::client::voice::ring::TOPIC) {
                voice::ring_received(ctx, url, client, state, &participant, &payload);
            } else if topic.as_deref() == Some(rusttalk_core::client::voice::terminal::TOPIC) {
                voice::terminal_received(ctx, client, state, &participant, &payload).await;
            } else if topic.as_deref() == Some(rusttalk_core::client::voice::diagram::TOPIC) {
                voice::diagram_received(ctx, client, state, &participant, &payload).await;
            } else {
                voice::control_received(ctx, client, state, &participant, &payload).await;
            }
        }
        Next::Flush => {
            if let Some(live) = &mut state.voice {
                terminal::flush(live).await;
            }
        }
        Next::DiagramFlush => {
            if let Some(live) = &mut state.voice {
                diagram::flush(live).await;
            }
        }
        Next::Event(event) => {
            if let Some(RoomEvent::ParticipantPermissionChanged {
                participant: Participant::Local(_),
                permission,
            }) = &event
                && let Some(live) = &mut state.voice
            {
                let denied = live
                    .room
                    .stop_denied_shared_audio(permission.as_ref())
                    .await;
                if denied {
                    live.stop_audio_captures();
                    ctx.audio.end_phone();
                    ctx.send(Update::SharedAudioStopped(url.clone(), live.channel));
                }
                if let Err(error) = live
                    .room
                    .sync_microphone(permission.as_ref(), ctx.audio.source(), || {
                        ctx.audio.muted() || ctx.audio.deafened()
                    })
                    .await
                {
                    tracing::warn!(error = %format_args!("{error:#}"), "updating microphone publication failed");
                }
                // Permission can return before microphone publication succeeds.
                ctx.send(Update::CanTalk(
                    url.clone(),
                    live.channel,
                    live.room.can_publish() && live.room.has_microphone(),
                ));
                if denied {
                    let channel = live.channel;
                    voice::roster(ctx, url, client, state, channel);
                }
                stop_lost_video(ctx, url, client, state, None).await;
            } else if let Some(RoomEvent::LocalTrackUnpublished { publication, .. }) = &event
                && state
                    .voice
                    .as_ref()
                    .is_some_and(|live| live.recovery.is_none())
            {
                // SDK restart unpublishes before republishing. The capture is still wanted;
                // explicit stops and permission changes have their own paths above.
                stop_lost_video(ctx, url, client, state, Some(publication.sid())).await;
            }
            on_voice(ctx, url, client, state, event).await;
        }
        Next::Capture(capture) => match client {
            Some(client) => share_screen(ctx, url, client, state, capture).await,
            // Like a new share while offline: publishing needs the API.
            None => {
                if let Some(live) = &mut state.voice {
                    live.starting = None;
                }
                ctx.send(Update::Sharing(false));
                ctx.send(Update::Failed(t!("admin.offline").into()));
            }
        },
        Next::Swap(capture) => screen_changed(ctx, state, capture),
        Next::App(app, stream, started) => {
            voice::app_started(ctx, url, client, state, app, stream, started).await;
        }
    }
}

/// Whether a move notice from `from` is for this device: its own call there, or the room
/// LiveKit just removed it from (the server sends the notice right after the removal), so a
/// notice can't start a call on an idle device.
fn move_applies(
    call: Option<Id>,
    removed: Option<(Id, std::time::Instant)>,
    from: Id,
    now: std::time::Instant,
) -> bool {
    call == Some(from)
        || removed.is_some_and(|(channel, at)| {
            channel == from && now.duration_since(at) < std::time::Duration::from_secs(10)
        })
}

/// Reload what the UI shows after (re)connecting, since events may have been missed.
/// `synced` says the client's keys were just synced while connecting.
async fn resume(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    state: &mut State,
    mut synced: bool,
) -> Result<()> {
    let (api, session) = client.sync_peer();
    ctx.sync.set_peer(url, Some((api.clone(), session.clone())));
    // Off this server's startup path: a slow peer must not stall it. Removals the run
    // learns still reach every server through `removals` and the `changes` loop below.
    if !ctx.sync.is_current(url) {
        sync_later(ctx);
    }
    let records = rusttalk_core::client::revocations::Revocations::in_profile(&ctx.data);
    let mut changes = records.changes();
    loop {
        if revoked(ctx, url, state, &records) {
            anyhow::bail!("device revoked");
        }
        state.revalidate(ctx, url, &records, Some(client));
        // A removal learned from another server (or device sync itself) takes
        // effect even while the directory request is stalled.
        let barrier = changes.clone();
        // A removal device sync learns restarts this loop, which then syncs the keys again,
        // so the keys need no second sync right after connecting.
        let fresh = std::mem::take(&mut synced);
        tokio::select! {
            biased;
            _ = changes.changed() => continue,
            result = async {
                if !fresh {
                    client.sync().await?;
                }
                // A revocation this server holds must reach the others even when the
                // device sync above was skipped, also one the sync while connecting found.
                if client.take_own_revocations_changed() {
                    sync_later(ctx);
                }
                state.revalidate(ctx, url, &records, Some(client));
                directory(ctx, url, client, state).await?;
                if !barrier.has_changed()? {
                    reload_pages(ctx, url, client, state).await;
                }
                Ok::<_, anyhow::Error>(())
            } => {
                result?;
                if !changes.has_changed()? { return Ok(()); }
                changes.borrow_and_update();
            }
        }
    }
}

async fn reload_pages(ctx: &Ctx, url: &Url, client: &mut KeyClient<'_>, state: &mut State) {
    ctx.send(Update::Status(url.clone(), Status::Online));
    reload_loaded(ctx, url, client, state).await;
    set_display_name(ctx, client, state).await;
    publish_selected_avatar(ctx, client, state).await;
    repair_default_avatar(ctx, client, state).await;
    apply_keys(ctx, url, client, state);
    state.warmup = VecDeque::from([Warmup::Rooms, Warmup::Latest]);
}

/// Warm-up whose requests ran in a task of their own, for [`warmed`] to take in.
enum Warmed {
    /// Each voice channel's roster.
    Rooms(Vec<(Id, Result<VoiceRoster>)>),
    /// Each channel's newest record, with the DM peer it must come from.
    Latest(Vec<(Id, Option<Id>, Result<Vec<MessageRecord>>)>),
    Pictures(Result<directory::FoundPictures>),
    Decoded(Result<directory::Decoded>),
    Saved(Result<()>),
}

/// Start the next warm-up step in `tasks`, so commands and events go on while it loads.
/// One step at a time, so a big server isn't asked more at once than before.
fn start_warmup(client: &KeyClient<'_>, state: &mut State, tasks: &mut JoinSet<Warmed>) {
    let files = client.file_client();
    match state.warmup.pop_front() {
        // Who is in every voice channel.
        Some(Warmup::Rooms) => {
            let voice: Vec<_> = (state.last.iter())
                .flat_map(|dir| &dir.categories)
                .flat_map(|category| &category.channels)
                .filter(|channel| channel.voice)
                .map(|channel| channel.id)
                .collect();
            state.rooms_touched.clear();
            tasks.spawn(async move {
                let files = &files;
                Warmed::Rooms(
                    bounded(
                        (voice.into_iter())
                            .map(|channel| async move {
                                (channel, files.voice_participants(&channel).await)
                            })
                            .collect(),
                    )
                    .await,
                )
            });
        }
        // The newest message from someone else in every channel and DM, so what came in
        // while away shows as unread. In a DM my own newest message counts too, for the
        // order.
        // shortcut: one request per channel on each (re)connect; in a channel the newest
        // record may be an edit, which then also counts as new.
        Some(Warmup::Latest) => {
            let Some(dir) = &state.last else {
                return;
            };
            // A DM's newest record counts only once it opens and comes from its pinned
            // peer: the server could put anything there.
            let channels: Vec<_> = (dir.categories.iter())
                .flat_map(|category| &category.channels)
                .map(|channel| (channel.id, None))
                .chain(dir.dms.iter().map(|dm| (dm.channel, Some(dm.peer))))
                .collect();
            state.deleted_meanwhile.clear();
            tasks.spawn(async move {
                let files = &files;
                Warmed::Latest(
                    bounded(
                        (channels.into_iter())
                            .map(|(channel, peer)| async move {
                                let limit = if peer.is_some() { PAGE } else { 1 };
                                (
                                    channel,
                                    peer,
                                    files.message_page(&channel, None, limit).await,
                                )
                            })
                            .collect(),
                    )
                    .await,
                )
            });
        }
        None => match directory::start_pictures(client, state) {
            Ok(Some(found)) => {
                tasks.spawn(async move { Warmed::Pictures(found.await) });
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(error = %format_args!("{error:#}"), "loading pictures failed");
            }
        },
    }
}

/// Take in a warm-up step [`start_warmup`] ran.
async fn warmed(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    state: &mut State,
    tasks: &mut JoinSet<Warmed>,
    done: Warmed,
) {
    match done {
        Warmed::Rooms(rosters) => {
            for channel in take_rosters(state, rosters) {
                voice::send_room(ctx, url, client, state, channel);
            }
        }
        Warmed::Latest(pages) => {
            let me = *client.identity.certificate.person_id();
            let mut found = Vec::new();
            for (channel, peer, page) in pages {
                let records = match page {
                    Ok(records) => records,
                    Err(error) => {
                        tracing::warn!(error = %format_args!("{error:#}"), "loading the newest message failed");
                        continue;
                    }
                };
                match peer {
                    None => {
                        if let Some(record) = records.first().filter(|record| record.person != me) {
                            found.push((channel, record.at, record.id, false));
                        }
                    }
                    // shortcut: opening, and reading back past what isn't shown, still
                    // runs here, as it needs the keys.
                    Some(peer) => {
                        let gone = &state.deleted_meanwhile;
                        if let Some((at, id, mine)) =
                            newest_shown(client, &channel, peer, records, gone).await
                        {
                            found.push((channel, at, id, mine));
                        }
                    }
                }
            }
            // Unread marks only move forward, so a live message meanwhile stays newer.
            ctx.send(Update::Latest(url.clone(), found));
        }
        Warmed::Pictures(Ok(found)) => {
            let decode = directory::open_pictures(client, found);
            tasks.spawn(async move { Warmed::Decoded(decode.await) });
        }
        Warmed::Decoded(Ok(decoded)) => {
            match directory::finish_pictures(ctx, url, client, state, decoded).await {
                Ok(Some(save)) => {
                    tasks.spawn(async move { Warmed::Saved(save.await) });
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(error = %format_args!("{error:#}"), "loading pictures failed");
                }
            }
        }
        Warmed::Saved(Ok(())) => {}
        Warmed::Pictures(Err(error)) | Warmed::Decoded(Err(error)) | Warmed::Saved(Err(error)) => {
            tracing::warn!(error = %format_args!("{error:#}"), "loading pictures failed");
        }
    }
}

/// Keep the warm-up's rosters but for rooms a notice changed meanwhile, which are newer.
/// Returns the rooms to show again.
fn take_rosters(state: &mut State, rosters: Vec<(Id, Result<VoiceRoster>)>) -> Vec<Id> {
    let mut shown = Vec::new();
    for (channel, roster) in rosters {
        match roster {
            Ok(_) if state.rooms_touched.contains(&channel) => {}
            Ok(people) => {
                state.rooms.insert(channel, people);
                shown.push(channel);
            }
            Err(error) => {
                tracing::warn!(error = %format_args!("{error:#}"), "loading voice presence failed");
            }
        }
    }
    shown
}

/// Records a DM is read back over at startup for one shown in the chat.
const LOOK_BACK: usize = 20 * PAGE as usize;

/// A DM's history on one server, read from the newest record back.
trait History {
    /// The page before the record `before`, newest first.
    async fn older(&mut self, before: &Id) -> Result<Vec<MessageRecord>>;
    /// Whether the record is shown in the chat (as `Msg::moves_dm`).
    async fn shown(&mut self, record: &MessageRecord) -> bool;
}

struct Dm<'a, 'b> {
    client: &'a mut KeyClient<'b>,
    channel: Id,
}

impl History for Dm<'_, '_> {
    async fn older(&mut self, before: &Id) -> Result<Vec<MessageRecord>> {
        self.client
            .message_page(&self.channel, Some(before), PAGE)
            .await
    }

    async fn shown(&mut self, record: &MessageRecord) -> bool {
        (self.client.open_message(&self.channel, record).await).is_ok_and(|body| {
            body.key_link.is_none()
                && body.edit_of.is_none()
                && !body.poke
                && body.voice_request.is_none()
                && (body.poll.as_ref()).is_none_or(|part| matches!(part, PollPart::Open(_)))
        })
    }
}

async fn newest_shown(
    client: &mut KeyClient<'_>,
    channel: &Id,
    peer: Id,
    records: Vec<MessageRecord>,
    gone: &HashSet<Id>,
) -> Option<(i64, Id, bool)> {
    let me = *client.identity.certificate.person_id();
    let mut history = Dm {
        client,
        channel: *channel,
    };
    newest_in(&mut history, me, peer, records, gone).await
}

/// The newest record shown in the chat, by either of us: time, ID and whether it is
/// mine. `records` is the newest page; older ones are read until one counts, the history
/// starts or `LOOK_BACK` records were read. Those in `gone` were deleted since the
/// pages were read.
async fn newest_in(
    history: &mut impl History,
    me: Id,
    peer: Id,
    mut records: Vec<MessageRecord>,
    gone: &HashSet<Id>,
) -> Option<(i64, Id, bool)> {
    let mut read = 0;
    loop {
        for record in &records {
            let mine = record.person == me;
            if record.backfilled || !(mine || record.person == peer) || gone.contains(&record.id) {
                continue;
            }
            if history.shown(record).await {
                return Some((record.at, record.id, mine));
            }
        }
        read += records.len();
        let oldest = records.last()?.id;
        if records.len() < PAGE as usize || read >= LOOK_BACK {
            return None;
        }
        records = match history.older(&oldest).await {
            Ok(records) => records,
            Err(error) => {
                tracing::warn!(error = %format_args!("{error:#}"), "loading older DM messages failed");
                return None;
            }
        };
    }
}

/// Merge with this person's other devices and show the result.
async fn sync(ctx: &Ctx, edits: Vec<Edit>) {
    if let Err(error) = sync_devices(ctx, edits).await {
        tracing::error!(error = %format_args!("{error:#}"), "device sync failed");
    }
}

/// `sync` without waiting for it; concurrent requests coalesce in `DeviceSync::run`.
fn sync_later(ctx: &Ctx) {
    let ctx = ctx.clone();
    tokio::spawn(async move { sync(&ctx, Vec::new()).await });
}

async fn sync_devices(ctx: &Ctx, edits: Vec<Edit>) -> Result<()> {
    ctx.sync
        .run(&ctx.data, &ctx.identity, edits, |synced| {
            for address in &synced.conflicts {
                let server = address.host_str().unwrap_or(t!("net.a_server"));
                ctx.send(Update::Failed(t!("net.sync_conflict", server = server)));
            }
            ctx.send(Update::Synced(Box::new(synced)));
        })
        .await
}

async fn on_event(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    state: &mut State,
    event: Event,
) -> Result<()> {
    if matches!(
        event,
        Event::KeysNeeded(_)
            | Event::MemberChanged { .. }
            | Event::ChannelChanged { .. }
            | Event::RotateNeeded { .. }
    ) && !event.keeps_access()
    {
        let records = rusttalk_core::client::revocations::Revocations::in_profile(&ctx.data);
        state.revalidate(ctx, url, &records, Some(client));
    }
    // Sync in the background: awaiting it would stall this server's events on every server.
    if client.take_own_revocations_changed() {
        sync_later(ctx);
    }
    match event {
        Event::MessageCreated {
            channel,
            id,
            record,
        } => {
            let (channel, id) = (decode(&channel)?, decode(&id)?);
            let record = client.created(&channel, &id, record).await?;
            if state.loaded.contains(&channel) {
                let (msg, cached) = open(client, state, &channel, &record, true).await?;
                if let Some(record) = cached {
                    state.remember(channel, vec![record], false);
                }
                let Some(msg) = msg else {
                    return Ok(());
                };
                ctx.send(Update::Arrived(url.clone(), channel, msg.clone()));
                send_messages(ctx, url, channel, vec![msg], false, None);
                return Ok(());
            }
            // Not opened: decrypt only for the unread mark and notification, keeping no state.
            let body = client.open_message(&channel, &record).await;
            if let Err(error) = &body {
                if error.downcast_ref::<MessageError>() == Some(&MessageError::MissingKey) {
                    state.waiting.entry(channel).or_default().insert(id, true);
                }
                tracing::warn!(error = %format_args!("{error:#}"), "message could not be opened");
            }
            let msg = match &body {
                Ok(body) if body.key_link.is_some() => return Ok(()),
                Ok(body) => to_msg(&record, body),
                Err(_) => unreadable(&record),
            };
            ctx.send(Update::Arrived(url.clone(), channel, msg));
            let me = *client.identity.certificate.person_id();
            // Live file offers arrive as messages in the voice channel.
            if let Some(live) = state.voice.as_mut().filter(|live| live.channel == channel)
                && record.person != me
                && let Ok(Some(file)) = body.map(|body| body.live)
            {
                let channel = live.channel;
                let transfer = Transfer {
                    channel,
                    offer: Some(record.clone()),
                    ..Transfer::default()
                };
                state.transfers.insert(file.id, transfer);
                ctx.send(Update::LiveOffer(LiveOffer {
                    id: file.id,
                    from: Some(record.person),
                    name: file.name,
                    size: file.size,
                    chat: false,
                }));
            }
        }
        Event::MessageDeleted { channel, id } => {
            let (channel, id) = (decode(&channel)?, decode(&id)?);
            state.deleted(ctx, url, channel, id);
        }
        Event::Resync => resume(ctx, url, client, state, false).await?,
        Event::MemberChanged {
            ref person,
            profile: Some(ref profile),
            ..
        } => {
            // Another device may have changed the name, bio or picture it syncs.
            // The notice carries the profile, so the directory needs no finished sync.
            if person == &encode(ctx.identity.certificate.person_id()) {
                sync_later(ctx);
            }
            directory::profile(ctx, url, client, state, person, profile).await?;
        }
        Event::MemberChanged { ref person, .. }
            if person == &encode(ctx.identity.certificate.person_id()) =>
        {
            sync_later(ctx);
            directory(ctx, url, client, state).await?;
        }
        Event::ChannelChanged { part: Some(part) } if part != rusttalk_core::keys::Part::Other => {
            directory::reload(ctx, url, client, state, part).await?;
        }
        Event::MemberChanged { .. } | Event::ChannelChanged { .. } | Event::DmCreated { .. } => {
            directory(ctx, url, client, state).await?;
        }
        Event::KeysNeeded(_) => {
            // Key work may have re-keyed a DM.
            save_pins(ctx, url, client, state);
            reload_names(ctx, url, client, state).await?;
            retry_messages(ctx, url, client, state).await?;
            set_display_name(ctx, client, state).await;
            publish_selected_avatar(ctx, client, state).await;
            repair_default_avatar(ctx, client, state).await;
        }
        Event::VoiceChanged {
            channel,
            people,
            unknown,
        } => {
            let channel = decode(&channel)?;
            // Newer servers send the roster along; older ones are asked for it.
            match VoiceRoster::from_notice(people.as_deref(), unknown)? {
                Some(roster) => {
                    state.rooms_touched.insert(channel);
                    state.rooms.insert(channel, roster);
                    voice::send_room(ctx, url, client, state, channel);
                }
                None => room_changed(ctx, url, client, state, channel).await?,
            }
        }
        Event::VoiceMoved { from, to, .. } => {
            let (from, to) = (decode(&from)?, decode(&to)?);
            let call = state.voice.as_ref().map(|live| live.channel);
            let removed = state.removed_from.take();
            if move_applies(call, removed, from, std::time::Instant::now()) {
                ctx.send(Update::VoiceMoved(url.clone(), from, to));
            } else {
                tracing::warn!("ignored a voice move for a call this device is not in");
            }
        }
        Event::LiveFileAccepted { .. } => voice::live_file_accepted(ctx, client, state, &event)?,
        Event::RotateNeeded { .. } => {}
    }
    Ok(())
}

/// Names stay unreadable until their keys arrive, which can be after the first load:
/// reload once the space key or a key a name waits for is here. An older epoch can come
/// before the current one, so each waiting epoch counts on its own (#834).
async fn reload_names(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    state: &mut State,
) -> Result<()> {
    let space = client.space();
    let arrived = |epoch| client.key(space, epoch).is_some();
    if (!state.named && client.has_space_key()) || names_unlocked(&state.waiting_epochs, arrived) {
        directory(ctx, url, client, state).await?;
    }
    Ok(())
}

/// Whether a key arrived for one of the epochs names wait for.
fn names_unlocked(waiting: &HashSet<i64>, held: impl Fn(i64) -> bool) -> bool {
    waiting.iter().any(|&epoch| held(epoch))
}

async fn retry_messages(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    state: &mut State,
) -> Result<()> {
    for (channel, ids) in std::mem::take(&mut state.waiting) {
        if !state
            .last
            .as_ref()
            .is_some_and(|dir| recent::visible(dir, &channel))
        {
            continue;
        }
        let mut items = Vec::new();
        for (id, live) in ids {
            // The message may have been deleted meanwhile.
            let Ok(record) = client.message(&channel, &id).await else {
                continue;
            };
            let (msg, cached) = open(client, state, &channel, &record, live).await?;
            if let Some(record) = cached {
                state.remember(channel, vec![record], false);
            }
            if live
                && let Some(msg) = &msg
                && matches!(msg.body, Body::VoiceRequest(_))
            {
                ctx.send(Update::Arrived(url.clone(), channel, msg.clone()));
            }
            items.extend(msg);
        }
        send_messages(ctx, url, channel, items, false, None);
    }
    Ok(())
}

async fn on_command(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    state: &mut State,
    command: Command,
) -> Result<()> {
    match command {
        Command::CheckVoiceDestination { request, channel } => {
            let result = client.voice_participants(&channel).await;
            ctx.send(Update::VoiceDestination(
                url.clone(),
                request,
                result.is_ok(),
            ));
            result?;
        }
        Command::Open(channel) => {
            state.loaded.insert(channel);
            page(ctx, url, client, state, channel, None).await;
        }
        Command::Older(channel, before) => {
            page(ctx, url, client, state, channel, Some(before)).await;
        }
        Command::DropFriend(person) => state.parked.drop_person(&person),
        Command::Send(draft) => {
            // A newer friend message replaces one still waiting here.
            if let Some(peer) = draft.peer.filter(|_| draft.friend.is_some()) {
                state.parked.drop_person(&peer);
            }
            // Sent after a message whose files are still uploading: it waits for it.
            let Some(mut draft) = state.jobs.wait(draft) else {
                return Ok(());
            };
            let sent = std::mem::take(&mut draft.queued);
            let channel = match draft.peer {
                Some(peer) => dm_channel(ctx, url, client, state, peer).await,
                None => Ok(draft.channel),
            };
            let channel = match channel {
                Ok(channel) => channel,
                Err(error) => {
                    // No DM channel to send on yet: a friend message goes back in
                    // the queue and tries again, instead of waiting for a reconnect.
                    if let Some(peer) = draft.peer.filter(|_| draft.friend.is_some()) {
                        let retry = Some(std::time::Instant::now() + FRIEND_RETRY);
                        state.parked.park(draft.channel, peer, draft, retry);
                    } else {
                        ctx.send(Update::Unsent(url.clone(), draft));
                    }
                    return Err(error);
                }
            };
            // A DM just made (a first friend request, say) can get a new key from
            // the other side at once; until its envelope is here, sending fails. Wait
            // for it a moment, syncing.
            if draft.peer.is_some() && client.current_key(dm_scope(channel)).is_err() {
                dm_key(client, dm_scope(channel)).await;
            }
            if let Some(peer) = draft.peer
                && !dm_safe(ctx, url, client, state, &channel, &peer).await
            {
                ctx.send(Update::Unsent(url.clone(), draft));
                return Ok(());
            }
            let mut body = MessageBody {
                text: draft.text.clone(),
                // Edits carry their revision there; current apps ignore it on edits.
                reply_to: match draft.edit_of {
                    Some(_) => Some(crate::server::revision_id(draft.revision)),
                    None => draft.reply_to.map(|(_, id)| id),
                },
                quoted_author: draft
                    .reply_to
                    .filter(|_| draft.edit_of.is_none())
                    .map(|(person, _)| person),
                edit_of: draft.edit_of,
                attachments: draft.keep.clone(),
                live: None,
                sticker: draft.sticker,
                friend: draft.friend.map(|(signal, _)| signal),
                friend_sent: draft.friend.map_or(0, |(_, sent)| sent),
                key_link: None,
                poke: draft.poke,
                poll: draft.poll.as_deref().cloned(),
                voice_request: draft.voice_request,
            };
            if draft.peer.is_some()
                && let Some(dir) = &state.last
            {
                // Emoji of other servers carry their pictures as files and keep their tokens.
                let kept: Vec<&str> = (draft.inline.iter())
                    .filter(|picture| picture.kind == crate::sticker_files::Kind::Emoji)
                    .map(|picture| picture.name.as_str())
                    .collect();
                crate::emoji::for_replica_keeping(
                    &mut body.text,
                    &mut body.sticker,
                    &dir.emoji,
                    &kept,
                );
            }
            // A page version names its stored files, so the server keeps them (see `post_page`).
            let page = (state.last.iter())
                .flat_map(|dir| &dir.categories)
                .flat_map(|category| &category.channels)
                .any(|known| known.id == channel && known.page);
            let target = (channel, draft.id, page, draft.forum_post);
            let kept = body.attachments.len();
            if draft.files.is_empty() && draft.preview.is_none() && draft.inline.is_empty() {
                let peer = draft.peer;
                return send(
                    ctx,
                    url,
                    client,
                    state,
                    draft,
                    target,
                    peer,
                    body,
                    (kept, Vec::new()),
                )
                .await;
            }
            let uploads = (
                draft.files.clone(),
                draft.preview.clone(),
                draft.inline.clone(),
            );
            let (ctx, url, blobs) = (ctx.clone(), url.clone(), client.file_client());
            let max = state.max_files;
            // The picked files come first after the kept ones.
            let marked = if draft.sensitive {
                draft.files.len()
            } else {
                0
            };
            state.jobs.upload(draft, sent, target, async move {
                let mut body = body;
                let leftover =
                    files::upload_all(&ctx, &url, &blobs, (channel, max), &mut body, uploads).await;
                for file in body.attachments.iter_mut().skip(kept).take(marked) {
                    if crate::files::media_kind(file).is_some() {
                        file.mark_sensitive();
                    }
                }
                (body, leftover)
            });
        }
        Command::CheckGone(channel, id) => {
            // The server's word that it deleted it isn't enough; it must be missing.
            if let Err(error) = client.message(&channel, &id).await
                && files::gone(&error)
            {
                ctx.send(Update::CopyGone(url.clone(), channel, id));
            }
        }
        Command::Delete(channel, id, sender, blobs) => {
            files::delete(ctx, url, client, state, (channel, id, sender), blobs).await?;
        }
        Command::Image(file, fetch) => {
            let again = files::Download::Image(file.clone(), fetch);
            let (ctx, url, blobs) = (ctx.clone(), url.clone(), client.file_client());
            let cached = state.image_originals.lookup(&file, fetch);
            (state.jobs).download(again, async move {
                files::image(&ctx, &url, &blobs, cached, file, fetch).await
            });
        }
        Command::LinkCard(file) => {
            let again = files::Download::LinkCard(file.clone());
            let (ctx, blobs) = (ctx.clone(), client.file_client());
            (state.jobs).download(again, async move {
                files::link_card(&ctx, &blobs, file).await;
                None
            });
        }
        Command::StickerFile(file, kind) => {
            let again = files::Download::StickerFile(file.clone(), kind);
            let (ctx, blobs) = (ctx.clone(), client.file_client());
            (state.jobs).download(again, async move {
                files::sticker_file(&ctx, &blobs, file, kind).await;
                None
            });
        }
        Command::Save(file, path) => {
            let again = files::Download::Save(file.clone(), path.clone());
            let (ctx, blobs) = (ctx.clone(), client.file_client());
            (state.jobs).save(again, |writing| async move {
                files::save(&ctx, &blobs, file, path, writing).await;
            });
        }
        Command::SharedFiles(channel) => files::shared(ctx, url, client, channel).await,
        Command::ShareFiles(channel, paths) => {
            // After a message or share whose files are still uploading here: it waits.
            let Some(paths) = state.jobs.wait_share(channel, paths) else {
                return Ok(());
            };
            // Nothing waits for it yet, so nothing comes back to run.
            let start = (paths.into(), VecDeque::new());
            files::share(ctx, url, client, &mut state.jobs, channel, start).await;
        }
        Command::Unshare(channel, id, uploader) => {
            files::unshare(ctx, url, client, (channel, id, uploader)).await;
        }
        Command::SendLive(channel, path) => {
            if let Err(error) = rusttalk_core::route::allow_realtime_media("Live file transfers") {
                ctx.send(Update::Failed(crate::route::media_error(&error)));
                return Ok(());
            }
            // Snapshotted (a photo without its details) off the loop; offered from
            // `uploaded` once ready.
            state.jobs.prepare_live(channel, path);
        }
        Command::AcceptFile(id, path) if state.transfers.get(&id).is_some_and(|t| t.chat) => {
            if let Err(error) = rusttalk_core::route::allow_realtime_media("Live file transfers") {
                ctx.send(Update::Failed(crate::route::media_error(&error)));
                return Ok(());
            }
            voice::accept_chat_file(ctx, client, state, id, path).await?;
        }
        Command::AcceptFile(id, path) => {
            if let Err(error) = rusttalk_core::route::allow_realtime_media("Live file transfers") {
                ctx.send(Update::Failed(crate::route::media_error(&error)));
                return Ok(());
            }
            voice::accept_file(ctx, client, state, id, path).await?;
        }
        Command::CreateChannel {
            category,
            new_category,
            kind,
            name,
        } => {
            let category = match category {
                Some(id) => id,
                None => client.create_category(new_category.as_bytes()).await?,
            };
            client
                .create_channel(&category, kind.wire(), name.as_bytes(), b"")
                .await?;
            directory(ctx, url, client, state).await?;
        }
        Command::CreateCategory(name) => {
            client.create_category(name.as_bytes()).await?;
        }
        Command::RenameChannel {
            id,
            name,
            topic,
            audio_kbps,
            member_limit,
            slow_mode_secs,
            nsfw,
        } => {
            let topic = topic.as_deref();
            let (limit, slow) = (member_limit, slow_mode_secs);
            directory::rename_channel(client, &id, &name, topic, audio_kbps, limit, slow, nsfw)
                .await?;
        }
        Command::RenameCategory(id, name) => {
            directory::rename_category(client, &id, &name).await?;
        }
        Command::DeleteChannel(id) => {
            // The setting is encrypted, so only a client can tell that its channel is gone:
            // put notices back in the first text channel instead of hiding them for good.
            let was_notices = state.last.as_ref().is_some_and(|dir| {
                dir.perms.manage_server
                    && dir.system_messages == crate::server::SystemMessages::Channel(id)
            });
            client
                .request(Method::DELETE, &format!("/v1/channels/{}", encode(&id)))
                .send()
                .await?
                .error_for_status()?;
            if was_notices
                && let Err(error) =
                    admin::save_system_messages(client, crate::server::SystemMessages::First).await
            {
                tracing::warn!(%error, "moving system messages off a deleted channel failed");
            }
            directory(ctx, url, client, state).await?;
        }
        Command::DeleteCategory(id) => {
            let reply = client
                .request(Method::DELETE, &format!("/v1/categories/{}", encode(&id)))
                .send()
                .await?;
            if reply.status() == StatusCode::CONFLICT {
                tracing::warn!(category = %encode(&id), "category still contains channels");
                ctx.send(Update::Failed(t!("net.category_not_empty").into()));
                return Ok(());
            }
            reply.error_for_status()?;
            directory(ctx, url, client, state).await?;
        }
        Command::Reorder(order) => {
            if !state.order_unavailable {
                match directory::save_order(client, &order).await {
                    Ok(true) => return Ok(()),
                    Ok(false) => {
                        tracing::info!("server does not support channel ordering");
                        state.order_unavailable = true;
                        ctx.send(Update::ChannelOrderUnavailable(url.clone()));
                        ctx.send(Update::Failed(t!("net.reorder_unsupported").into()));
                    }
                    Err(error) => {
                        // Back to the server's order before the error shows.
                        directory(ctx, url, client, state).await?;
                        return Err(error);
                    }
                }
            }
            if let Some(dir) = &state.last {
                ctx.send(Update::Directory(url.clone(), Box::new(dir.clone())));
            }
        }
        Command::SetFocus(id, seconds) => {
            client
                .request(Method::PUT, &format!("/v1/channels/{}/focus", encode(&id)))
                .json(&serde_json::json!({ "seconds": seconds }))
                .send()
                .await?
                .error_for_status()?;
        }
        Command::SetServerName(name) => {
            client.set_server_name(name.as_bytes()).await?;
        }
        Command::SetDisplayName(name) => {
            state.display_name = Some(name);
            set_display_name(ctx, client, state).await;
        }
        // Without the space key yet, the bio waits: it stays pending and is sent on a later load.
        Command::SetBio(bio) if client.has_space_key() => {
            if let Err(error) = client.set_bio(&bio).await {
                tracing::warn!(error = %format_args!("{error:#}"), "setting bio failed");
                ctx.send(Update::Failed(t!("net.bio_failed").into()));
            }
        }
        Command::SetBio(_) => {}
        Command::SetCustomStatus(status) if client.has_space_key() => {
            if let Err(error) = client
                .set_custom_status(status.sealed_text().as_deref())
                .await
            {
                tracing::warn!(error = %format_args!("{error:#}"), "setting status failed");
                ctx.send(Update::Failed(t!("net.status_failed").into()));
            }
        }
        Command::SetCustomStatus(_) => {}
        Command::SetLocalTime(offset) if client.has_space_key() => {
            let sealed = offset.map(crate::profile::sealed_offset);
            if let Err(error) = client.set_local_time(sealed.as_deref()).await {
                tracing::warn!(error = %format_args!("{error:#}"), "setting local time failed");
                ctx.send(Update::Failed(t!("net.local_time_failed").into()));
            }
        }
        Command::SetLocalTime(_) => {}
        Command::SetBanner(banner) if client.has_space_key() => {
            let sealed = banner.map(|banner| banner.sealed());
            if let Err(error) = client.set_banner(sealed.as_deref()).await {
                tracing::warn!(error = %format_args!("{error:#}"), "setting banner failed");
                ctx.send(Update::Failed(t!("net.banner_failed").into()));
            }
        }
        Command::SetBanner(_) => {}
        Command::SetBannerPicture(picture) if client.has_space_key() => {
            let result = match &picture {
                Some(bytes) => client.set_banner_picture(bytes).await,
                None => client.clear_banner_picture().await,
            };
            if let Err(error) = result {
                tracing::warn!(error = %format_args!("{error:#}"), "setting banner picture failed");
                ctx.send(Update::Failed(t!("net.banner_picture_failed").into()));
            }
        }
        Command::SetBannerPicture(_) => {}
        Command::SetGuestbookMode(mode) => {
            if let Err(error) = client.set_guestbook_mode(mode).await {
                tracing::warn!(error = %format_args!("{error:#}"), "setting guestbook mode failed");
                ctx.send(Update::Failed(t!("guestbook.failed").into()));
            }
        }
        Command::LoadBannerPicture(key) => {
            // A pictures step loads it; one already loaded stays, and isn't fetched again.
            if !state.pictures.contains_key(&key) && state.banners.insert(key) {
                state.pictures_pending = true;
            }
        }
        Command::LoadGuestbook(owner) => {
            guestbook::load(ctx, url, client, &mut state.guestbooks, owner).await
        }
        Command::Guestbook(owner, change) => {
            guestbook::change(ctx, url, client, owner, change).await;
        }
        Command::SetAvatar(bytes) => {
            state.pending_avatar = Some(bytes);
            publish_selected_avatar(ctx, client, state).await;
        }
        Command::SetStatus(choice) => {
            client.set_status(choice).await?;
            directory::status_changed(state, choice);
        }
        Command::SetIdle(idle) => client.set_idle(idle).await?,
        Command::SetHideOffline(hide) => client.set_hide_offline(hide).await?,
        Command::Leave => {
            let reply = client
                .request(Method::DELETE, "/v1/me/membership")
                .send()
                .await?;
            if reply.status() == StatusCode::CONFLICT {
                ctx.send(Update::Failed(t!("net.owner_leave").into()));
                return Ok(());
            }
            reply.error_for_status()?;
            tracing::info!(server = %fingerprint(&state.server_id), "left server");
            ctx.send(Update::Left(url.clone()));
        }
        Command::Backfill(request) => request.run(ctx, url, client, state).await,
        Command::OpenDm(peer) => {
            let channel = dm_channel(ctx, url, client, state, peer).await?;
            ctx.send(Update::DmReady(url.clone(), channel));
        }
        Command::Invite(uses, seconds) => {
            new_member_check(state)?;
            let (id, link) = client.invite(uses, seconds).await?;
            ctx.send(Update::Invite(url.clone(), id, link.to_string()));
        }
        Command::Admin(request) => admin::run(ctx, url, client, state, request).await,
        Command::Report(report) => reports::send(ctx, url, client, state, *report).await,
        Command::ReportRecipients {
            channel,
            message,
            dm,
            sender,
        } => {
            let asked = (channel, message, dm, sender);
            reports::look_up(ctx, url, client, state, asked).await;
        }
        Command::Calendar(change) => calendar::change(ctx, url, client, change).await,
        Command::JoinVoice(channel) => {
            if let Err(error) = rusttalk_core::route::allow_realtime_media("Voice calls") {
                ctx.send(Update::Call(url.clone(), channel, None));
                ctx.send(Update::Failed(crate::route::media_error(&error)));
                return Ok(());
            }
            voice::start_call(ctx, url, client, state, channel).await?;
        }
        command if voice_only(&command) => {
            if let Some(channel) = voice_command(ctx, url, state, command).await? {
                send_room(ctx, url, client, state, channel);
            }
        }
        Command::ShareApp(app) => voice::share_app(ctx, state, app),
        Command::ShareScreen(target, options, audio) => {
            voice::pick_screen(ctx, state, target, options, audio)?;
        }
        Command::ShareCamera(source, options) => {
            voice::share_camera(ctx, url, client, state, source, options).await?;
        }
        Command::LeaveVoice
        | Command::Ring
        | Command::SyncVoiceStatus
        | Command::StopApp(_)
        | Command::StopScreen
        | Command::StreamAudio(_)
        | Command::ChangeScreen(..)
        | Command::Watch(..)
        | Command::Listen(..)
        | Command::PhoneConsent(..)
        | Command::StopCamera
        | Command::CancelFile(_)
        | Command::RequestControl(_)
        | Command::ReleaseControl
        | Command::AnswerControl(..)
        | Command::StopControl
        | Command::ControlInput(_)
        | Command::ShareTerminal(_)
        | Command::StopTerminal
        | Command::WatchTerminal(_)
        | Command::AnswerTyping(..)
        | Command::RevokeTyping(_)
        | Command::AskToType
        | Command::StopTyping
        | Command::TypeInTerminal(_)
        | Command::StartDiagram(_)
        | Command::StopDiagram
        | Command::JoinDiagram(_)
        | Command::AnswerEdit(..)
        | Command::RevokeEdit(_)
        | Command::AskToEdit
        | Command::StopEditing
        | Command::EditDiagram(_) => unreachable!("handled by voice_command"),
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        Command::PhoneCall(_) => unreachable!("handled by voice_command"),
    }
    Ok(())
}

/// Starting DMs and making invites wait while the new member rules apply here.
fn new_member_check(state: &State) -> Result<()> {
    if (state.last.as_ref()).is_some_and(|dir| crate::home::new_members::until(dir).is_some()) {
        return Err(crate::home::new_members::Refused.into());
    }
    Ok(())
}

/// This server's DM channel with a person, made when there is none yet.
async fn dm_channel(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    state: &mut State,
    peer: Id,
) -> Result<Id> {
    let existing = (state.last.iter())
        .flat_map(|dir| &dir.dms)
        .find(|dm| dm.peer == peer);
    if let Some(dm) = existing {
        return Ok(dm.channel);
    }
    new_member_check(state)?;
    // Pinned there, before any key is wrapped.
    let scope = client.create_dm(&peer).await?;
    directory(ctx, url, client, state).await?;
    Ok(scope.id)
}

/// A DM channel's key scope.
fn dm_scope(channel: Id) -> rusttalk_core::keys::Scope {
    rusttalk_core::keys::Scope {
        kind: rusttalk_core::keys::Kind::Channel,
        id: channel,
    }
}

/// Whether a message may go to this DM: only one just the two people can read,
/// pinned to this person, with a key from one of their devices. Says so when not.
/// A missing key is no reason here; sending fails on it.
async fn dm_safe(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    state: &mut State,
    channel: &Id,
    peer: &Id,
) -> bool {
    if client.current_key(dm_scope(*channel)).is_err()
        || client.dm_private(channel, peer)
        || recovered(ctx, url, client, state, channel, peer).await
    {
        return true;
    }
    tracing::warn!("not sending a DM where someone else could read it");
    let server = url.host_str().unwrap_or(t!("net.a_server"));
    ctx.send(Update::Failed(t!("net.dm_not_private", server = server)));
    false
}

/// Send the parked friend messages that are due: their DM key is here, and a failed
/// one waited its turn.
async fn send_parked(ctx: &Ctx, url: &Url, client: &mut KeyClient<'_>, state: &mut State) {
    let now = std::time::Instant::now();
    let keyed = |channel: &Id| client.current_key(dm_scope(*channel)).is_ok();
    for draft in state.parked.due(now, keyed) {
        run_command(ctx, url, client, state, Command::Send(draft)).await;
    }
}

/// How long a friend message waits after a failed send before it tries again.
const FRIEND_RETRY: Duration = Duration::from_secs(30);

/// Friend messages waiting here, one per person (the newest said): for the DM's
/// key, or until `not_before` after a failed send.
type Parked = rusttalk_core::client::FriendQueue<Draft>;

/// A cancel queued while connecting comes before the queued friend messages it
/// replaces are sent: drop those.
fn drop_cancelled_friends(queued: &mut VecDeque<Command>) {
    let dropped: Vec<(usize, Id)> = (queued.iter().enumerate())
        .filter_map(|(at, command)| match command {
            Command::DropFriend(person) => Some((at, *person)),
            _ => None,
        })
        .collect();
    let mut at = 0;
    queued.retain(|command| {
        let here = at;
        at += 1;
        !matches!(command, Command::Send(draft)
            if draft.friend.is_some()
                && dropped.iter().any(|(drop_at, person)| *drop_at > here && draft.peer == Some(*person)))
    });
}

/// Sync until this DM's current key is here, for a few seconds at most; the send
/// after it reports a key that never came. Syncs first: a key held here can be
/// stale when the other side re-keyed the DM just now.
async fn dm_key(client: &mut KeyClient<'_>, scope: rusttalk_core::keys::Scope) {
    for attempt in 0..DM_KEY_TRIES {
        if attempt > 0 {
            tokio::time::sleep(DM_KEY_WAIT).await;
        }
        if let Err(error) = client.sync().await {
            tracing::warn!(error = %format_args!("{error:#}"), "DM key sync failed");
            return;
        }
        if client.current_key(scope).is_ok() {
            return;
        }
    }
}

/// How often and how long `dm_key` waits for a DM's key: longer than the other
/// side's random pause (up to 3 s) before it wraps a new key for us.
const DM_KEY_TRIES: u32 = 10;
const DM_KEY_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

/// A DM message waits on an epoch that isn't trusted yet: try to recover it now
/// instead of at the next scheduled attempt. Whether the DM is private afterwards.
async fn recovered(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    state: &mut State,
    channel: &Id,
    peer: &Id,
) -> bool {
    client.rekey_now();
    if let Err(error) = client.sync().await {
        tracing::warn!(error = %format_args!("{error:#}"), "DM key recovery failed");
        return false;
    }
    save_pins(ctx, url, client, state);
    client.dm_private(channel, peer)
}

/// `dm_pins/<server ID>.json`: each DM channel on this server and who it is with, so
/// the server can't later relabel a DM as being with someone else.
fn pins_path(data: &Path, server_id: &Id) -> PathBuf {
    data.join("dm_pins")
        .join(format!("{}.json", hex::encode(server_id)))
}

/// A pin as saved: the person, and the newest epoch known to be the pair's, with
/// its commitment.
#[derive(serde::Serialize, serde::Deserialize)]
struct SavedPin {
    peer: String,
    #[serde(default)]
    anchor: Option<(i64, String)>,
}

/// `None` when the file is there but can't be read: trusting the next catalog again
/// would let the server relabel DMs, so they stay blocked instead.
fn load_pins(data: &Path, server_id: &Id) -> Option<HashMap<Id, DmPin>> {
    let saved: HashMap<String, SavedPin> = match crate::load_json(&pins_path(data, server_id)) {
        Ok(saved) => saved,
        Err(error) => {
            tracing::warn!(error = %format_args!("{error:#}"), "DM pins unreadable");
            return None;
        }
    };
    (saved.iter())
        .map(|(channel, pin)| {
            let peer = decode(&pin.peer).ok()?;
            let anchor = match &pin.anchor {
                Some((epoch, commitment)) => Some((*epoch, decode(commitment).ok()?)),
                None => None,
            };
            Some((decode(channel).ok()?, DmPin::With { peer, anchor }))
        })
        .collect()
}

/// Save the DM pins when they changed. Never over a file that couldn't be read.
fn save_pins(ctx: &Ctx, url: &Url, client: &mut KeyClient<'_>, state: &mut State) {
    if state.pins_lost || *client.dms() == state.pins_saved {
        return;
    }
    let path = pins_path(&ctx.data, &state.server_id);
    let pins: HashMap<String, SavedPin> = (client.dms().iter())
        .filter_map(|(channel, pin)| match pin {
            DmPin::With { peer, anchor } => Some((
                encode(channel),
                SavedPin {
                    peer: encode(peer),
                    anchor: anchor.map(|(epoch, commitment)| (epoch, encode(&commitment))),
                },
            )),
            DmPin::Blocked => None,
        })
        .collect();
    let saved = std::fs::create_dir_all(path.parent().expect("in a folder"))
        .map_err(anyhow::Error::from)
        .and_then(|()| rusttalk_core::client::save_json(&ctx.data, &path, &pins));
    match saved {
        Ok(()) => state.pins_saved = client.dms().clone(),
        // A pin that isn't kept would be trusted afresh next time: pause DMs here.
        Err(error) => {
            tracing::warn!(error = %format_args!("{error:#}"), "saving DM pins failed");
            client.pause_dms();
            state.pins_lost = true;
            let server = url.host_str().unwrap_or(t!("net.a_server"));
            ctx.send(Update::Failed(t!("net.dm_pins_unsaved", server = server)));
        }
    }
}

fn page_failed(
    ctx: &Ctx,
    url: &Url,
    state: &mut State,
    channel: Id,
    before: Option<Id>,
    error: &anyhow::Error,
) {
    tracing::warn!(error = %format_args!("{error:#}"), "loading messages failed");
    // A channel stays loading: reconnecting reloads opened channels, and paging
    // stays paused until then. A DM keeps paging its other copies.
    let status = error
        .downcast_ref::<reqwest::Error>()
        .and_then(reqwest::Error::status);
    let missing = status == Some(StatusCode::NOT_FOUND);
    if status == Some(StatusCode::FORBIDDEN) || (missing && before.is_none()) {
        state.discard_channels(ctx, url, [channel].into());
    }
    ctx.send(Update::PageFailed(url.clone(), channel, missing));
    ctx.send(Update::Failed(t!("net.messages_failed").into()));
}

/// Load one page, newest first on the wire, and send it oldest first.
async fn page(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    state: &mut State,
    channel: Id,
    before: Option<Id>,
) {
    if !state
        .last
        .as_ref()
        .is_some_and(|dir| recent::visible(dir, &channel))
    {
        return;
    }
    let changes = revocation_changes(ctx);
    let records = client.message_page(&channel, before.as_ref(), PAGE).await;
    show_page(
        ctx,
        url,
        client,
        state,
        (channel, before),
        records,
        &changes,
    )
    .await;
}

/// Reload the newest page of every opened channel after (re)connecting or a device
/// removal. Opening needs the client mutably, so only the requests run side by side;
/// one at a time, someone with many opened channels and DMs waited for each in turn.
async fn reload_loaded(ctx: &Ctx, url: &Url, client: &mut KeyClient<'_>, state: &mut State) {
    let Some(dir) = &state.last else {
        return;
    };
    let channels = (state.loaded.iter())
        .filter(|channel| recent::visible(dir, channel))
        .copied()
        .collect::<Vec<_>>();
    let changes = revocation_changes(ctx);
    let shared = &*client;
    let pages = bounded(
        (channels.into_iter())
            .map(
                |channel| async move { (channel, shared.message_page(&channel, None, PAGE).await) },
            )
            .collect(),
    )
    .await;
    for (channel, records) in pages {
        // Access lost while the others were fetched or opened.
        if !state.loaded.contains(&channel) {
            continue;
        }
        // A removal learned meanwhile wakes the removals arm, which reloads them all again.
        if !show_page(ctx, url, client, state, (channel, None), records, &changes).await {
            return;
        }
    }
}

fn revocation_changes(ctx: &Ctx) -> tokio::sync::watch::Receiver<()> {
    rusttalk_core::client::revocations::Revocations::in_profile(&ctx.data).changes()
}

/// Open a fetched page and send it; false when a device removal arrived meanwhile and
/// the page was dropped.
async fn show_page(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    state: &mut State,
    (channel, before): (Id, Option<Id>),
    records: Result<Vec<MessageRecord>>,
    changes: &tokio::sync::watch::Receiver<()>,
) -> bool {
    let records = match records {
        Ok(records) => records,
        Err(error) => {
            page_failed(ctx, url, state, channel, before, &error);
            return true;
        }
    };
    let at_start = records.len() < PAGE as usize;
    let mut items = Vec::with_capacity(records.len());
    let mut cached = Vec::new();
    for record in records.iter().rev() {
        let (msg, recent) = match open(client, state, &channel, record, false).await {
            Ok(opened) => opened,
            Err(error) => {
                page_failed(ctx, url, state, channel, before, &error);
                return true;
            }
        };
        items.extend(msg);
        cached.extend(recent);
    }
    if changes.has_changed().unwrap_or(true) {
        let revocations = rusttalk_core::client::revocations::Revocations::in_profile(&ctx.data);
        state.revalidate(ctx, url, &revocations, Some(client));
        return false;
    }
    if before.is_none() {
        state
            .sources
            .insert(channel, cached.iter().map(recent::Record::source).collect());
        state.remember(channel, cached, true);
    }
    send_messages(
        ctx,
        url,
        channel,
        items,
        before.is_some(),
        Some((at_start, records.last().map(|r| r.id))),
    );
    true
}

async fn open(
    client: &mut KeyClient<'_>,
    state: &mut State,
    channel: &Id,
    record: &MessageRecord,
    live: bool,
) -> Result<(Option<Msg>, Option<recent::Record>)> {
    // The core client can return a previously opened body. Recheck its epoch
    // against the current session even on that path.
    let scope = rusttalk_core::keys::Scope {
        kind: rusttalk_core::keys::Kind::Channel,
        id: *channel,
    };
    let body = match client.key(scope, record.epoch) {
        Some(_) => client.open_message(channel, record).await,
        None => Err(MessageError::MissingKey.into()),
    };
    Ok(match body {
        // Key work only (the client noted it); not a message to show.
        Ok(body) if body.key_link.is_some() => (None, None),
        Ok(body) => {
            state.sources.entry(*channel).or_default().insert((
                record.person,
                record.sender_device,
                Some(record.epoch),
            ));
            if let Some(file) = &body.live {
                let transfer = state.transfers.entry(file.id);
                transfer.or_insert(Transfer::chat(*channel)).offer = Some(record.clone());
            }
            (
                Some(to_msg(record, &body)),
                recent::Record::new(record, &body),
            )
        }
        Err(error) => {
            if verification_incomplete(&error) {
                return Err(error);
            }
            if error.downcast_ref::<MessageError>() == Some(&MessageError::MissingKey) {
                *state
                    .waiting
                    .entry(*channel)
                    .or_default()
                    .entry(record.id)
                    .or_default() |= live;
            }
            tracing::warn!(error = %format_args!("{error:#}"), "message could not be opened");
            (Some(unreadable(record)), None)
        }
    })
}

/// A failed fetch of verification data (such as an edit's original) leaves
/// the page incomplete. Only a definitive response can disqualify the record.
fn verification_incomplete(error: &anyhow::Error) -> bool {
    error.downcast_ref::<reqwest::Error>().is_some_and(|e| {
        e.status().is_none_or(|s| {
            s.is_server_error()
                || matches!(
                    s,
                    StatusCode::TOO_MANY_REQUESTS
                        | StatusCode::REQUEST_TIMEOUT
                        | StatusCode::UNAUTHORIZED
                )
        })
    })
}

fn unreadable(record: &MessageRecord) -> Msg {
    Msg {
        backfilled: record.backfilled,
        id: record.id,
        person: record.person,
        at: record.at,
        reply_to: None,
        quoted_author: None,
        edit_of: None,
        body: Body::Unreadable,
        files: Vec::new(),
        live: None,
        sticker: None,
        replicas: Vec::new(),
        copy_files: Vec::new(),
    }
}

fn to_msg(record: &MessageRecord, body: &MessageBody) -> Msg {
    display_message(record.id, record.person, record.at, record.backfilled, body)
}

fn display_message(id: Id, person: Id, at: i64, backfilled: bool, body: &MessageBody) -> Msg {
    Msg {
        id,
        person,
        at,
        backfilled,
        reply_to: body.reply_to,
        quoted_author: body.quoted_author,
        edit_of: body.edit_of,
        body: match body.friend {
            Some(signal) => Body::Friend(signal, body.friend_sent),
            None if body.poke => Body::Poke(body.text.clone()),
            None => match (&body.poll, body.voice_request) {
                (Some(PollPart::Open(poll)), _) => Body::Poll(body.text.clone(), poll.clone()),
                (Some(part), _) => Body::PollPart(part.clone()),
                (None, Some(request)) => Body::VoiceRequest(request),
                (None, None) => Body::Text(body.text.clone()),
            },
        },
        files: body.attachments.clone(),
        live: (body.live.as_ref()).map(|file| (file.id, file.name.clone(), file.size)),
        sticker: body.sticker,
        replicas: Vec::new(),
        copy_files: Vec::new(),
    }
}

fn send_messages(
    ctx: &Ctx,
    url: &Url,
    channel: Id,
    items: Vec<Msg>,
    older: bool,
    page: Option<(bool, Option<Id>)>,
) {
    ctx.send(Update::Messages {
        server: url.clone(),
        channel,
        items,
        older,
        page,
    });
}

/// Cache this account's decrypted own picture if present. Best-effort: never fails `directory`.
fn cache_own_avatar(ctx: &Ctx, client: &KeyClient<'_>, state: &State) {
    if !client.has_space_key() {
        return;
    }
    let person = ctx.identity.certificate.person_id();
    let candidate = state
        .last
        .as_ref()
        .and_then(|dir| dir.members.iter().find(|member| &member.person == person))
        .and_then(|member| member.avatar.as_ref())
        .map(|picture| picture.bytes.clone());
    cache_avatar_later(ctx, candidate);
}

/// In its own task: the cache waits for any device sync in progress, which must not
/// hold up the directory and so the server going online.
fn cache_avatar_later(ctx: &Ctx, candidate: Option<Arc<Vec<u8>>>) -> tokio::task::JoinHandle<()> {
    let ctx = ctx.clone();
    tokio::spawn(async move {
        let person = ctx.identity.certificate.person_id();
        let result = (ctx.sync)
            .avatar(
                &ctx.data,
                person,
                candidate.as_ref().map(|bytes| bytes.as_slice()),
            )
            .await;
        if let Err(error) = result {
            tracing::warn!(error = %format_args!("{error:#}"), "caching account picture failed");
            return;
        }
        if candidate.is_some() && ctx.sync.has_pending().await {
            sync_later(&ctx);
        }
    })
}

#[cfg(test)]
mod grace_tests {
    use super::*;

    /// A connect that ends after the grace period: what waited for it is turned down
    /// once, the server shows as offline, and the connection still goes on. A share
    /// that failed meanwhile clears its bar.
    #[test]
    fn a_connect_outlasting_the_grace_period_turns_down_what_waited() -> Result<()> {
        let data = tempfile::tempdir()?;
        let (_, device) = DeviceIdentity::create("Grace test")?;
        let egui = egui::Context::default();
        let net = Net::new(
            egui.clone(),
            Arc::new(device),
            data.path().into(),
            Audio::new(data.path())?,
            Video::new(egui),
        )?;
        let (ctx, url): (_, Url) = (net.ctx.clone(), "https://example.test/".parse()?);
        let (queued, grace, connected) = net.runtime.as_ref().context("runtime")?.block_on(async {
            let mut state = State::default();
            // A shared file whose upload fails while away.
            let start = (PathBuf::from("a"), VecDeque::new());
            let failing = async { Err(anyhow::anyhow!("stalled")) };
            state.jobs.store([7; 32], start, VecDeque::new(), failing);
            let (_asking, mut commands) = tokio::sync::mpsc::unbounded_channel();
            let (_removing, mut removals) = tokio::sync::watch::channel(());
            let card = Command::LinkCard(rusttalk_core::client::BlobRef::for_tests([1; 32]));
            let mut queued = VecDeque::from([card]);
            let mut grace = Some(tokio::time::Instant::now() + Duration::from_millis(20));
            let connect = tokio::time::sleep(Duration::from_millis(100));
            let connected = offline(
                &ctx,
                &url,
                &mut state,
                &mut commands,
                &mut removals,
                connect,
                Some(&mut queued),
                Some(&mut grace),
            )
            .await;
            (queued.len(), grace, connected.is_some())
        });
        assert_eq!((queued, grace, connected), (0, None, true));
        let updates: Vec<_> = net.updates.try_iter().collect();
        let offline = (updates.iter())
            .filter(|update| matches!(update, Update::Status(_, Status::Offline)))
            .count();
        assert_eq!(offline, 1);
        let cleared =
            (updates.iter()).any(|update| matches!(update, Update::Uploading(_, [7, ..], None)));
        assert!(cleared, "the failed share shows no more");
        Ok(())
    }
}

#[cfg(test)]
mod avatar_cache_tests {
    use super::*;

    #[test]
    fn caching_the_own_picture_does_not_wait_for_a_device_sync() -> Result<()> {
        let data = tempfile::tempdir()?;
        let (_, device) = DeviceIdentity::create("Avatar cache test")?;
        let egui = egui::Context::default();
        let net = Net::new(
            egui.clone(),
            Arc::new(device),
            data.path().into(),
            Audio::new(data.path())?,
            Video::new(egui),
        )?;
        let ctx = net.ctx.clone();
        let person = *ctx.identity.certificate.person_id();
        let picture = Arc::new(b"synthetic avatar".to_vec());
        net.runtime.as_ref().context("runtime")?.block_on(async {
            let running_sync = ctx.sync.hold().await;
            // Returns at once although a sync holds the state.
            let cached = cache_avatar_later(&ctx, Some(picture.clone()));
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(!cached.is_finished());
            drop(running_sync);
            tokio::time::timeout(Duration::from_secs(5), cached).await??;
            let saved = ctx.sync.avatar(&ctx.data, &person, None).await?;
            assert_eq!(saved.as_deref(), Some(picture.as_slice()));
            Ok(())
        })
    }
}

/// Publish an explicit selection once this server's encryption key arrives.
async fn publish_selected_avatar(ctx: &Ctx, client: &mut KeyClient<'_>, state: &mut State) {
    if !client.has_space_key() {
        return;
    }
    let Some(bytes) = state.pending_avatar.take() else {
        return;
    };
    let result = async {
        sync_devices(ctx, Vec::new()).await?;
        if ctx
            .sync
            .avatar(&ctx.data, ctx.identity.certificate.person_id(), None)
            .await?
            .as_deref()
            == Some(bytes.as_slice())
        {
            client.set_avatar(&bytes).await?;
            state.avatar_uninitialized = false;
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if let Err(error) = result {
        tracing::warn!(error = %format_args!("{error:#}"), "setting picture failed");
        ctx.send(Update::Failed(t!("net.picture_failed").into()));
    }
}

/// Fill an uninitialized membership with this account's cached default picture once
/// keys are available. Best-effort: errors are logged and never disconnect the server.
async fn repair_default_avatar(ctx: &Ctx, client: &mut KeyClient<'_>, state: &mut State) {
    if !state.avatar_uninitialized || !client.has_space_key() {
        return;
    }
    let person = ctx.identity.certificate.person_id();
    // Check locally first so accounts with no default picture cause zero network traffic.
    match ctx.sync.avatar(&ctx.data, person, None).await {
        Ok(Some(_)) => {}
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(error = %format_args!("{error:#}"), "reading cached account picture failed");
            return;
        }
    }
    // Confirm another device has not since chosen a different default or cleared it.
    if let Err(error) = sync_devices(ctx, Vec::new()).await {
        tracing::warn!(error = %format_args!("{error:#}"), "syncing account picture before repair failed");
        return;
    }
    let bytes = match ctx.sync.avatar(&ctx.data, person, None).await {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(error = %format_args!("{error:#}"), "reading cached account picture failed");
            return;
        }
    };
    match client.publish_default_avatar(&bytes).await {
        // Published (the notice updates the member list), or 412 Precondition Failed:
        // already initialized or cleared on this server.
        Ok(_) => state.avatar_uninitialized = false,
        Err(error) => {
            tracing::warn!(error = %format_args!("{error:#}"), "publishing default account picture failed");
        }
    }
}

/// Set a display name chosen before the space key arrived, once it has.
async fn set_display_name(ctx: &Ctx, client: &mut KeyClient<'_>, state: &mut State) {
    let Some(name) = &state.display_name else {
        return;
    };
    if !client.has_space_key() {
        return;
    }
    match client.set_display_name(name.as_bytes()).await {
        Ok(()) => state.display_name = None,
        Err(error) => {
            tracing::warn!(error = %format_args!("{error:#}"), "setting display name failed");
            state.display_name = None;
            ctx.send(Update::Failed(t!("net.name_failed").into()));
        }
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

#[cfg(test)]
mod protocol_tests {
    use super::*;

    #[test]
    fn warm_up_rosters_skip_rooms_a_notice_changed_meanwhile() {
        let (quiet, busy) = ([1; 32], [2; 32]);
        let mut state = State::default();
        // Someone joined and left `busy` while the warm-up asked: its roster is empty
        // again, but newer than what the warm-up brings.
        state.rooms_touched.insert(busy);
        let roster = |people: Vec<Id>| Ok(VoiceRoster { people, unknown: 0 });
        let shown = take_rosters(
            &mut state,
            vec![
                (quiet, roster(vec![[7; 32]])),
                (busy, roster(vec![[8; 32]])),
            ],
        );
        assert_eq!(shown, [quiet]);
        assert_eq!(state.rooms[&quiet].people, [[7; 32]]);
        assert!(!state.rooms.contains_key(&busy));
    }

    #[test]
    fn reconnect_waits_double_to_ten_seconds_with_jitter() {
        // The longest waits (`u16::MAX`) are the un-jittered delays.
        let mut backoff = Backoff::default();
        let longest: Vec<_> = (0..7)
            .map(|_| backoff.next_wait(u16::MAX).as_secs())
            .collect();
        assert_eq!(longest, [1, 2, 4, 8, 10, 10, 10]);

        // Jitter stays between half and all of the delay.
        assert_eq!(reconnect_wait(10, 0), Duration::from_secs(5));
        assert_eq!(reconnect_wait(10, u16::MAX), Duration::from_secs(10));
        assert_eq!(reconnect_wait(1, 0), Duration::from_millis(500));
        for random in [1, 1000, u16::MAX / 2, u16::MAX - 1] {
            let wait = reconnect_wait(4, random);
            assert!(wait > Duration::from_secs(2) && wait < Duration::from_secs(4));
        }
        let mut backoff = Backoff::default();
        for _ in 0..10 {
            let wait = backoff.next_wait(random_u16());
            assert!(wait >= Duration::from_millis(500) && wait <= Duration::from_secs(10));
        }

        // After a connect the next wait starts over at 1 s.
        backoff.reset();
        assert_eq!(backoff.next_wait(u16::MAX), Duration::from_secs(1));
        assert_eq!(backoff.next_wait(u16::MAX), Duration::from_secs(2));
    }

    #[test]
    fn a_kept_session_is_reused_until_refused_or_tried_out() {
        let session = |expires_at| Session {
            token: "t".into(),
            expires_at,
        };
        // Not when its refresh is due soon.
        assert!(
            Kept {
                session: session(1_000),
                failures: 0,
            }
            .usable(500)
            .is_none()
        );
        let mut kept = Kept {
            session: session(10_000),
            failures: 0,
        };
        // A network failure leaves it for a few more tries.
        let offline = anyhow::anyhow!("TCP connection failed");
        for _ in 1..KEPT_TRIES {
            kept.failed(&offline);
            assert!(kept.usable(0).is_some());
        }
        kept.failed(&offline);
        assert!(kept.usable(0).is_none());
        // A session whose state keeps failing to load is given up too.
        let mut kept = None;
        for _ in 0..KEPT_TRIES {
            assert!(kept.as_ref().is_none_or(|k: &Kept| k.usable(0).is_some()));
            kept = Kept::after(kept, &session(10_000), &End::Error, false);
        }
        assert!(kept.is_some_and(|k| k.usable(0).is_none()));
        // One that loaded starts its tries over; one the server ended isn't kept.
        let kept = Kept::after(None, &session(10_000), &End::Closed(None), true);
        assert!(kept.is_some_and(|k| k.failures == 0));
        // A fresh sign-in after a kept session was given up starts its own tries.
        assert!(
            Kept::after(None, &session(10_000), &End::Error, false)
                .is_some_and(|k| k.usable(0).is_some())
        );
        for reason in ["session_replaced", "token_expired"] {
            let end = End::Closed(Some(reason.into()));
            assert!(Kept::after(None, &session(10_000), &end, true).is_none());
        }
    }

    #[test]
    fn backoff_starts_over_only_after_a_session_that_resumed() {
        // The stream opens each time but loading the server state fails: waits keep growing.
        let mut backoff = Backoff::default();
        let waits: Vec<_> = (0..5)
            .map(|_| {
                backoff.after_session(false);
                backoff.next_wait(u16::MAX).as_secs()
            })
            .collect();
        assert_eq!(waits, [1, 2, 4, 8, 10]);

        // A session that resumed starts the waits over.
        backoff.after_session(true);
        assert_eq!(backoff.next_wait(u16::MAX), Duration::from_secs(1));
    }

    #[test]
    fn a_move_counts_only_for_this_devices_call_or_its_fresh_removal() {
        use std::time::{Duration, Instant};
        let (from, other) = ([1; 32], [2; 32]);
        let now = Instant::now();
        // The server removes first, so the notice can be handled right after the removal.
        assert!(move_applies(None, Some((from, now)), from, now));
        // Or before it, while the call is still there.
        assert!(move_applies(Some(from), None, from, now));
        // Not on an idle device, another call, another room's removal, or much later.
        assert!(!move_applies(None, None, from, now));
        assert!(!move_applies(Some(other), None, from, now));
        assert!(!move_applies(None, Some((other, now)), from, now));
        let later = now + Duration::from_secs(11);
        assert!(!move_applies(None, Some((from, now)), from, later));
    }

    #[test]
    fn a_friend_message_keeps_its_signed_send_time() {
        let record = MessageRecord {
            backfilled: false,
            id: [1; 32],
            epoch: 1,
            person: [2; 32],
            sender_device: [3; 32],
            at: 5,
            size: 0,
            envelope: String::new(),
        };
        let body = MessageBody {
            friend: Some(FriendSignal::Request),
            friend_sent: 9_000,
            ..MessageBody::default()
        };
        // The server's time stays for the chat; friend state uses the signed one.
        let msg = to_msg(&record, &body);
        assert!(msg.body == Body::Friend(FriendSignal::Request, 9_000) && msg.at == 5);
    }

    #[test]
    fn checks_server_protocol_against_supported_range() {
        let old_info: rusttalk_core::auth::ServerInfo =
            serde_json::from_str(r#"{"open_joining":true}"#).unwrap();
        assert_eq!(old_info.version, None);
        assert_eq!(
            Compatibility::for_protocol(old_info.protocol),
            Compatibility::Supported
        );
        assert_eq!(
            Compatibility::for_protocol(Some(1)),
            Compatibility::Supported
        );
        assert_eq!(
            Compatibility::for_protocol(Some(0)),
            Compatibility::ServerTooOld
        );
        assert_eq!(
            Compatibility::for_protocol(Some(PROTOCOL_VERSION + 1)),
            Compatibility::AppTooOld
        );
    }

    /// Joining or sharing while connecting, then leaving or stopping: once connected, the
    /// join or share must not run after all (#142).
    #[test]
    fn leaving_while_connecting_drops_the_waiting_join_and_shares() {
        let app = |id: &str| {
            Command::ShareApp(App {
                id: id.into(),
                name: "Music".into(),
            })
        };
        let mut queued = VecDeque::from([
            Command::JoinVoice([1; 32]),
            Command::Open([2; 32]),
            app("a"),
            app("b"),
        ]);
        cancel_queued(&mut queued, &Command::StopApp("a".into()));
        assert_eq!(queued.len(), 3);
        assert!(
            !queued
                .iter()
                .any(|command| matches!(command, Command::ShareApp(app) if app.id == "a"))
        );
        cancel_queued(&mut queued, &Command::LeaveVoice);
        // What reconnecting runs: only what has nothing to do with the call.
        assert_eq!(queued.len(), 1);
        assert!(matches!(queued[0], Command::Open(_)));
        cancel_queued(&mut queued, &Command::StopControl);
        assert_eq!(queued.len(), 1);
    }

    /// A DM whose records are all pokes but the `shown` ones, in pages of `PAGE`.
    struct Pokes {
        records: Vec<MessageRecord>,
        shown: Vec<Id>,
        pages: usize,
    }

    impl History for Pokes {
        async fn older(&mut self, before: &Id) -> Result<Vec<MessageRecord>> {
            self.pages += 1;
            let at = (self.records.iter()).position(|r| r.id == *before).unwrap() + 1;
            Ok(self.records[at..]
                .iter()
                .take(PAGE as usize)
                .cloned()
                .collect())
        }

        async fn shown(&mut self, record: &MessageRecord) -> bool {
            self.shown.contains(&record.id)
        }
    }

    fn records(count: usize, person: impl Fn(usize) -> Id) -> Vec<MessageRecord> {
        // Newest first, like the server.
        (0..count)
            .map(|n| {
                let mut id = [1; 32];
                id[..8].copy_from_slice(&(n as u64).to_le_bytes());
                MessageRecord {
                    backfilled: false,
                    id,
                    epoch: 0,
                    person: person(n),
                    sender_device: [0; 32],
                    at: 10_000 - n as i64,
                    size: 0,
                    envelope: String::new(),
                }
            })
            .collect()
    }

    #[tokio::test]
    async fn a_dm_at_startup_looks_back_past_pokes_to_a_message() {
        let (me, peer) = ([1; 32], [2; 32]);
        // 120 pokes, then my text: it is on the third page.
        let all = records(200, |n| if n % 2 == 0 { peer } else { me });
        let text = all[121].id;
        let mut history = Pokes {
            records: all.clone(),
            shown: vec![text],
            pages: 0,
        };
        let first = all[..PAGE as usize].to_vec();
        let found = newest_in(&mut history, me, peer, first, &HashSet::new()).await;
        assert_eq!(found, Some((all[121].at, text, true)));
        assert_eq!(history.pages, 2);

        // Only pokes: read to the start of the history, then nothing.
        let mut history = Pokes {
            records: all.clone(),
            shown: Vec::new(),
            pages: 0,
        };
        let first = all[..PAGE as usize].to_vec();
        assert_eq!(
            newest_in(&mut history, me, peer, first, &HashSet::new()).await,
            None
        );
        // The last page was full, so one more (empty) page shows the start.
        assert_eq!(history.pages, 4);

        // Records from anyone else never count, and reading stops at `LOOK_BACK`.
        let stranger = records(3000, |_| [9; 32]);
        let mut history = Pokes {
            shown: stranger.iter().map(|r| r.id).collect(),
            records: stranger.clone(),
            pages: 0,
        };
        let first = stranger[..PAGE as usize].to_vec();
        assert_eq!(
            newest_in(&mut history, me, peer, first, &HashSet::new()).await,
            None
        );
        assert_eq!(history.pages, LOOK_BACK / PAGE as usize - 1);

        // A message deleted since the page was read is passed over.
        let all = records(10, |_| peer);
        let mut history = Pokes {
            shown: all.iter().map(|r| r.id).collect(),
            records: all.clone(),
            pages: 0,
        };
        let gone = HashSet::from([all[0].id]);
        let found = newest_in(&mut history, me, peer, all.clone(), &gone).await;
        assert_eq!(found, Some((all[1].at, all[1].id, false)));
    }

    #[tokio::test]
    async fn recovery_step_queues_routine_commands_and_peer_removals_without_aborting() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (rem_tx, mut rem_rx) = tokio::sync::watch::channel(());
        let mut queued = VecDeque::new();
        let mut saw_removal = false;

        tx.send(Command::SyncVoiceStatus).unwrap();
        tx.send(Command::Open([9; 32])).unwrap();
        rem_tx.send(()).unwrap();

        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let wait = tokio::spawn(async move {
            let outcome = await_recovery_step(
                &mut rx,
                &mut rem_rx,
                &mut queued,
                &mut saw_removal,
                || false,
                async { done_rx.await.unwrap() },
            )
            .await;
            (outcome, queued, saw_removal)
        });
        tokio::task::yield_now().await;
        done_tx.send(42).unwrap();
        let (outcome, queued, saw_removal) = wait.await.unwrap();
        assert!(matches!(outcome, RecoveryWait::Done(42)));
        assert!(saw_removal);
        assert_eq!(queued.len(), 2);
        assert!(matches!(queued[0], Command::SyncVoiceStatus));
        assert!(matches!(queued[1], Command::Open(_)));
    }

    #[tokio::test]
    async fn recovery_step_preempts_on_explicit_leave_switch_self_revocation_or_close() {
        // Explicit LeaveVoice cancels recovery and drops queued shares.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_rem_tx, mut rem_rx) = tokio::sync::watch::channel(());
        let mut queued = VecDeque::from([Command::ShareApp(App {
            id: "a".into(),
            name: "Music".into(),
        })]);
        let mut saw_removal = false;
        tx.send(Command::LeaveVoice).unwrap();
        let outcome = await_recovery_step(
            &mut rx,
            &mut rem_rx,
            &mut queued,
            &mut saw_removal,
            || false,
            std::future::pending::<()>(),
        )
        .await;
        assert!(matches!(outcome, RecoveryWait::Cancel));
        assert_eq!(queued.len(), 1);
        assert!(matches!(queued[0], Command::LeaveVoice));

        // Explicit JoinVoice cancels recovery and queues the channel switch.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_rem_tx, mut rem_rx) = tokio::sync::watch::channel(());
        let mut queued = VecDeque::new();
        let mut saw_removal = false;
        tx.send(Command::JoinVoice([7; 32])).unwrap();
        let outcome = await_recovery_step(
            &mut rx,
            &mut rem_rx,
            &mut queued,
            &mut saw_removal,
            || false,
            std::future::pending::<()>(),
        )
        .await;
        assert!(matches!(outcome, RecoveryWait::Cancel));
        assert!(matches!(queued.front(), Some(Command::JoinVoice(id)) if *id == [7; 32]));

        // Self-revocation quits immediately.
        let (_tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (rem_tx, mut rem_rx) = tokio::sync::watch::channel(());
        let mut queued = VecDeque::new();
        let mut saw_removal = false;
        rem_tx.send(()).unwrap();
        let outcome = await_recovery_step(
            &mut rx,
            &mut rem_rx,
            &mut queued,
            &mut saw_removal,
            || true,
            std::future::pending::<()>(),
        )
        .await;
        assert!(matches!(outcome, RecoveryWait::Quit));

        // Closed command channel quits immediately.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_rem_tx, mut rem_rx) = tokio::sync::watch::channel(());
        drop(tx);
        let mut queued = VecDeque::new();
        let mut saw_removal = false;
        let outcome = await_recovery_step(
            &mut rx,
            &mut rem_rx,
            &mut queued,
            &mut saw_removal,
            || false,
            std::future::pending::<()>(),
        )
        .await;
        assert!(matches!(outcome, RecoveryWait::Quit));
    }
}

#[cfg(test)]
mod names_tests {
    use super::*;

    /// Names reload once a key they wait for is here, also an older epoch arriving before
    /// the current one; other keys arriving don't reload them (#834).
    #[test]
    fn names_reload_only_for_the_keys_they_wait_for() {
        let waiting = HashSet::from([1]);
        // An epoch past the stale newest one was recorded too, and its key now arrived.
        assert!(names_unlocked(&HashSet::from([3]), |epoch| epoch == 3));
        assert!(
            !names_unlocked(&waiting, |epoch| epoch == 3),
            "an unrelated key"
        );
        assert!(
            names_unlocked(&waiting, |epoch| epoch == 1),
            "the old epoch, current still missing"
        );
        assert!(!names_unlocked(&HashSet::new(), |_| true), "nothing waits");
    }
}

#[cfg(test)]
mod parked_tests {
    use super::*;
    use rusttalk_core::client::FriendSignal;

    fn friend(peer: u8, id: u8, signal: FriendSignal) -> Draft {
        Draft {
            forum_post: false,
            queued: Default::default(),
            id: [id; 32],
            channel: [0; 32],
            peer: Some([peer; 32]),
            text: String::new(),
            reply_to: None,
            edit_of: None,
            revision: 0,
            files: Vec::new(),
            sensitive: false,
            keep: Vec::new(),
            sticker: None,
            friend: Some((signal, 1)),
            poke: false,
            poll: None,
            voice_request: None,
            preview: None,
            inline: Vec::new(),
        }
    }

    /// A request waiting for the DM's key goes out once when it comes, however many
    /// key events follow; one that failed waits its turn; a cancel drops it.
    #[test]
    fn a_parked_friend_message_goes_out_once() {
        let now = std::time::Instant::now();
        let dm = [9; 32];
        let mut parked = Parked::default();
        parked.park(dm, [1; 32], friend(1, 7, FriendSignal::Request), None);
        assert!(parked.due(now, |_| false).is_empty(), "no key yet");
        let sent: usize = (0..5).map(|_| parked.due(now, |_| true).len()).sum();
        assert_eq!(sent, 1, "one delivery over repeated key events");

        // Failed with the key here: not again before its retry time.
        parked.park(
            dm,
            [1; 32],
            friend(1, 7, FriendSignal::Request),
            Some(now + FRIEND_RETRY),
        );
        assert_eq!(parked.next_retry(), Some(now + FRIEND_RETRY));
        assert!(parked.due(now, |_| true).is_empty());
        let later = parked.due(now + FRIEND_RETRY, |_| true);
        assert_eq!(later.iter().map(|d| d.id).collect::<Vec<_>>(), [[7; 32]]);

        // A newer message replaces the waiting one; a drop removes it.
        parked.park(dm, [1; 32], friend(1, 7, FriendSignal::Request), None);
        parked.park(dm, [1; 32], friend(1, 8, FriendSignal::Cancel), None);
        let left = parked.due(now, |_| true);
        assert_eq!(left.iter().map(|d| d.id).collect::<Vec<_>>(), [[8; 32]]);
        parked.park(dm, [1; 32], friend(1, 7, FriendSignal::Request), None);
        parked.drop_person(&[1; 32]);
        assert!(parked.due(now, |_| true).is_empty());
    }

    /// A cancel queued while connecting drops the friend messages queued before it.
    #[test]
    fn a_queued_cancel_drops_the_earlier_request() {
        let mut queued = VecDeque::from([
            Command::Send(friend(1, 7, FriendSignal::Request)),
            Command::Send(friend(2, 3, FriendSignal::Request)),
            Command::DropFriend([1; 32]),
            Command::Send(friend(1, 8, FriendSignal::Cancel)),
        ]);
        drop_cancelled_friends(&mut queued);
        let left: Vec<_> = queued
            .iter()
            .map(|command| match command {
                Command::Send(draft) => draft.id[0],
                Command::DropFriend(_) => 0,
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(left, [3, 0, 8]);
    }
}
