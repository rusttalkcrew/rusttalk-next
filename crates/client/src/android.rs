//! What winit 0.30 leaves out on Android (docs/mobile.md): typed text, the space
//! the keyboard and system bars cover, and ending with the activity.
//!
//! The on-screen keyboard doesn't send keys: it edits a text buffer that
//! GameActivity's GameTextInput keeps, and winit drops the events that say it
//! changed. `keyboard` keeps that buffer and the focused egui field in step.

#[cfg(target_os = "android")]
pub use activity::*;

use std::{
    fmt::{self, Write as _},
    time::Duration,
};

use zeroize::Zeroizing;

use crate::keyboard::Buffer;

/// GameTextInput's native text buffer (`DEFAULT_MAX_STRING_SIZE`), which never
/// shrinks. It copies at most this minus the closing NUL, but keeps reporting the
/// full length of a longer text.
const NATIVE_BUFFER: usize = 1 << 16;
/// The keyboard's buffer is capped in UTF-16 units (Java's `LengthFilter`) so its
/// modified UTF-8 (at most 3 bytes a unit) always fits the native buffer.
const MAX_TYPED: i32 = ((NATIVE_BUFFER - 1) / 3) as i32;

/// How many bytes of a reported text length GameTextInput really copied.
fn copied(length: i32) -> usize {
    usize::try_from(length).unwrap_or(0).min(NATIVE_BUFFER - 1)
}

/// Modified UTF-8 cut to whole characters: a copy cut short can end inside a
/// sequence, or between the two halves of a surrogate pair.
fn whole_chars(bytes: &[u8]) -> &[u8] {
    let mut end = bytes.len();
    if let Some(lead) = (0..end).rev().find(|&i| bytes[i] & 0xc0 != 0x80) {
        let len = match bytes[lead] {
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            _ => 1,
        };
        if end - lead < len {
            end = lead;
        }
    }
    // A high surrogate (U+D800..U+DBFF) waits for its low half.
    if end >= 3 && bytes[end - 3] == 0xed && (0xa0..=0xaf).contains(&bytes[end - 2]) {
        end -= 3;
    }
    &bytes[..end]
}

impl Buffer {
    /// From Java's modified UTF-8, with the selection in UTF-16 units as Java
    /// counts them (-1 for none: the end). Every copy of the text is wiped.
    pub fn from_java(bytes: &[u8], selection: (i32, i32)) -> Self {
        let units = Zeroizing::new(utf16_units(bytes));
        let unit = |offset: i32| usize::try_from(offset).unwrap_or(usize::MAX);
        Self::from_utf16(&units, (unit(selection.0), unit(selection.1)))
    }

    /// To Java's modified UTF-8 ending in NUL, with the selection in UTF-16 units.
    pub fn to_java(&self) -> (Zeroizing<Vec<u8>>, (i32, i32)) {
        let (units, selection) = self.to_utf16();
        // At most 3 bytes a unit, so the vector never moves.
        let mut bytes = Zeroizing::new(Vec::with_capacity(units.len() * 3 + 1));
        for &unit in units.iter() {
            push_modified_utf8(&mut bytes, unit);
        }
        bytes.push(0);
        let as_i32 = |n: usize| i32::try_from(n).unwrap_or(i32::MAX);
        (bytes, (as_i32(selection.0), as_i32(selection.1)))
    }
}

fn push_modified_utf8(bytes: &mut Vec<u8>, unit: u16) {
    // Java writes NUL as two bytes and each surrogate on its own.
    match unit {
        0x01..=0x7f => bytes.push(unit as u8),
        0x00 | 0x80..=0x7ff => bytes.extend([0xc0 | (unit >> 6) as u8, 0x80 | (unit & 0x3f) as u8]),
        _ => bytes.extend([
            0xe0 | (unit >> 12) as u8,
            0x80 | ((unit >> 6) & 0x3f) as u8,
            0x80 | (unit & 0x3f) as u8,
        ]),
    }
}

/// Modified UTF-8 to UTF-16 units; a broken sequence becomes U+FFFD.
fn utf16_units(bytes: &[u8]) -> Vec<u16> {
    let mut units = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let lead = bytes[i];
        let len = match lead {
            0x00..=0x7f => 1,
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            _ => 0,
        };
        let tail = bytes.get(i + 1..i + len.max(1)).unwrap_or_default();
        if len == 0 || tail.len() + 1 != len || tail.iter().any(|b| b & 0xc0 != 0x80) {
            units.push(0xfffd);
            i += 1;
            continue;
        }
        let first = if len == 1 { lead } else { lead & (0x7f >> len) };
        units.push(
            tail.iter()
                .fold(u16::from(first), |unit, b| unit << 6 | u16::from(b & 0x3f)),
        );
        i += len;
    }
    units
}

/// Drops winit's "Unknown android_activity input event {event:?}", which holds the
/// keyboard's text, before it is formatted or written. Other warnings stay.
pub struct NoTypedText;

const TYPED_TEXT_EVENT: &str = "Unknown android_activity input event";

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for NoTypedText {
    fn event_enabled(
        &self,
        event: &tracing::Event<'_>,
        _: tracing_subscriber::layer::Context<'_, S>,
    ) -> bool {
        if !event
            .metadata()
            .target()
            .starts_with("winit::platform_impl::android")
        {
            return true;
        }
        let mut start = MessageStart::default();
        event.record(&mut start);
        start.0 != TYPED_TEXT_EVENT
    }
}

/// The first words of an event's message; formatting stops there, so the rest
/// (here: the typed text) is never written out, not even in memory.
#[derive(Default)]
struct MessageStart(String);

impl tracing::field::Visit for MessageStart {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self, "{value:?}");
        }
    }
}

impl fmt::Write for MessageStart {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let mut end = s
            .len()
            .min(TYPED_TEXT_EVENT.len().saturating_sub(self.0.len()));
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        self.0.push_str(&s[..end]);
        match end == s.len() {
            true => Ok(()),
            false => Err(fmt::Error),
        }
    }
}

/// How often a frame reads the keyboard's buffer while the keyboard is up:
/// nothing tells the app that it changed.
const TYPING_POLL: Duration = Duration::from_millis(40);
/// While a field has focus but the keyboard is down, how often the insets are
/// read to see it come up (it can open late, or not at all with a hardware
/// keyboard, whose keys wake the app themselves).
const KEYBOARD_CHECK: Duration = Duration::from_millis(500);

/// What a frame does about the on-screen keyboard.
#[derive(Debug, PartialEq)]
pub struct KeyboardPlan {
    /// The keyboard was seen up for the focused field.
    pub shown: bool,
    /// Closed without the app hearing of it (Back): end the field's focus, so
    /// the app stops polling and a tap on the field opens the keyboard again.
    pub surrender: bool,
    /// When the next frame is due, if anything here needs one.
    pub poll: Option<Duration>,
}

/// `ime`: a field wants text. `shown`: its keyboard was seen up since it got
/// focus. `inset`: the keyboard's height now, in pixels. `settling`: insets
/// changed a moment ago and are read every frame (the keyboard slides).
pub fn keyboard_plan(ime: bool, shown: bool, inset: i32, settling: bool) -> KeyboardPlan {
    let up = ime && inset > 0;
    let shown = ime && (shown || up);
    // Only once the insets settled: a keyboard hidden and shown again (a quick
    // second tap) passes through 0 on the way.
    let surrender = shown && !up && !settling;
    let poll = if settling || up {
        Some(TYPING_POLL)
    } else if ime && !surrender {
        Some(KEYBOARD_CHECK)
    } else {
        None
    };
    KeyboardPlan {
        shown: shown && !surrender,
        surrender,
        poll,
    }
}

/// What the keyboard did besides editing its buffer, as MainActivity counts it
/// for field `owner` (a focus move): Done presses, and characters Backspace
/// deleted before the buffer's start.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Counted {
    pub owner: u64,
    pub done: i32,
    pub deleted: i32,
}

/// How much of `Counted` the focused field got so far.
#[derive(Default)]
pub struct Given {
    owner: u64,
    done: i32,
    deleted: i32,
}

/// What is new for the focused field.
#[derive(Debug, Default, PartialEq)]
pub struct New {
    /// Characters to delete before the cursor.
    pub deleted: usize,
    /// Press Enter: one Done press a frame, so each is its own submit.
    pub enter: bool,
    /// More presses wait for the next frame.
    pub more: bool,
}

impl Given {
    /// What `counted` holds that field `owner` hasn't had. Counts for an earlier
    /// field are never given to this one.
    pub fn take(&mut self, owner: u64, counted: Counted) -> New {
        if counted.owner != owner {
            return New::default();
        }
        if self.owner != owner {
            *self = Self {
                owner,
                ..Self::default()
            };
        }
        let deleted = usize::try_from(counted.deleted - self.deleted).unwrap_or(0);
        self.deleted = self.deleted.max(counted.deleted);
        let enter = counted.done > self.done;
        if enter {
            self.done += 1;
        }
        New {
            deleted,
            enter,
            more: counted.done > self.done,
        }
    }
}

#[cfg(target_os = "android")]
mod activity {
    use std::{
        ffi::{c_char, c_void},
        path::PathBuf,
        slice,
        sync::{
            LazyLock, Mutex, MutexGuard, OnceLock,
            atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, Ordering},
            mpsc,
        },
        time::{Duration, Instant},
    };

    use anyhow::{Context as _, Result};
    use eframe::{
        UserEvent,
        egui::{self, IMEPurpose, Id, SafeAreaInsets, epaint::MarginF32, text::CCursorRange},
    };
    use jni::{
        JValue, JavaVM, jni_sig, jni_str,
        objects::{JObject, JString},
    };
    use winit::{
        application::ApplicationHandler,
        event::{DeviceEvent, DeviceId, StartCause, WindowEvent},
        event_loop::{ActiveEventLoop, EventLoop},
        platform::android::{
            EventLoopBuilderExtAndroid as _,
            activity::{
                AndroidApp,
                input::{ImeOptions, InputType},
            },
        },
        window::WindowId,
    };

    use super::{
        Counted, Given, KEYBOARD_CHECK, MAX_TYPED, NATIVE_BUFFER, copied, keyboard_plan,
        whole_chars,
    };
    use crate::keyboard::{
        Bridge, Buffer, Focus, Kind, Step, cursor, forget_shared, has_shared, set_cursor, start,
        wipe_text,
    };

    /// The keyboard's action key (Done): Enter for egui.
    fn enter(events: &mut Vec<egui::Event>) {
        for pressed in [true, false] {
            events.push(egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            });
        }
    }

    /// One activity per process: `android_main` ends the process after it.
    static APP: OnceLock<AndroidApp> = OnceLock::new();
    /// The settings folder, kept for when the activity is gone.
    static DATA: OnceLock<PathBuf> = OnceLock::new();
    static KEYBOARD: LazyLock<Mutex<Keyboard>> = LazyLock::new(Mutex::default);
    /// The buffer as last read on the Java thread.
    static READ: Mutex<Option<Read>> = Mutex::new(None);
    /// System bars, display cutout and keyboard, in pixels: left, top, right, bottom.
    static INSETS: Mutex<[i32; 4]> = Mutex::new([0; 4]);
    /// The window or the keyboard changed: follow the insets for a moment.
    static INSETS_STALE: AtomicBool = AtomicBool::new(true);
    /// Back presses MainActivity passed on, not yet handled (`crate::back`).
    static BACK_PRESSES: AtomicU32 = AtomicU32::new(0);
    /// Whether MainActivity takes Back: 0 no, 1 yes, 2 not told yet.
    static BACK_ENABLED: AtomicU8 = AtomicU8::new(2);
    /// For a Back press to wake the app.
    static CTX: OnceLock<egui::Context> = OnceLock::new();
    /// The keyboard's height (its bottom inset), in pixels.
    static KEYBOARD_INSET: AtomicI32 = AtomicI32::new(0);
    /// `WindowInsetsCompat.Type`: status bars 1, navigation bars 2, caption bar 4,
    /// keyboard 8, display cutout 128.
    const COVERED: i32 = 1 | 2 | 4 | KEYBOARD_TYPE | 128;
    const KEYBOARD_TYPE: i32 = 8;
    /// `EditorInfo.IME_ACTION_DONE`, in `imeOptions`: the keyboard shows Done, which
    /// is Enter.
    const ACTION_DONE: i32 = 6;
    /// How long insets are read every frame after a change (the keyboard slides).
    const INSETS_SETTLE: Duration = Duration::from_millis(600);
    /// A start-over the Java thread hasn't confirmed by then is sent again.
    const RESTART_RETRY: Duration = Duration::from_millis(300);
    /// Frames a newly focused field gets to share its text before the buffer
    /// starts empty.
    const SHARE_WAIT: u8 = 3;
    /// How long a destroyed activity waits for messages still being sent. A new
    /// activity's window waits too, and Android calls it not responding after 5 s.
    const SEND_GRACE: Duration = Duration::from_secs(4);

    /// The buffer and what MainActivity counted, read together.
    #[derive(Clone)]
    struct Read {
        generation: u64,
        buffer: Buffer,
        counted: Counted,
    }

    struct Keyboard {
        bridge: Bridge,
        focus: Focus,
        /// Start the buffer over (with the field's text) once the field has a cursor;
        /// `on_focus` for the first start after focus moved.
        start: bool,
        on_focus: bool,
        waited: u8,
        /// Start-overs sent; the field waits until the Java thread confirmed the
        /// latest (`confirmed` false, sent at `sent`).
        generation: u64,
        confirmed: bool,
        sent: Instant,
        /// Focus moves so far, which number the focused field for MainActivity's
        /// counts, and how much of them it got.
        focus_moves: u64,
        given: Given,
        ime: bool,
        /// The keyboard was seen up for the focused field (`keyboard_plan`).
        shown: bool,
        insets_until: Instant,
        insets_next: Instant,
        /// Insets at the last frame start, to bring the field back into view.
        insets: [i32; 4],
    }

    impl Default for Keyboard {
        fn default() -> Self {
            Self {
                bridge: Bridge::default(),
                focus: Focus::default(),
                start: false,
                on_focus: false,
                waited: 0,
                generation: 0,
                confirmed: true,
                sent: Instant::now(),
                focus_moves: 0,
                given: Given::default(),
                ime: false,
                shown: false,
                insets_until: Instant::now(),
                insets_next: Instant::now(),
                insets: [0; 4],
            }
        }
    }

    impl Keyboard {
        /// Focus moved: forget the last field's text at once, keeping what the new
        /// field shared, and start its buffer over (after the Java-thread job of
        /// this frame end, which the start-over follows in the same queue).
        fn forget(&mut self, ctx: &egui::Context, focused: Option<Id>) {
            self.bridge = Bridge::default();
            *lock(&READ) = None;
            forget_shared(ctx, focused);
            self.start = true;
            self.on_focus = true;
            self.waited = 0;
            self.confirmed = true;
            self.focus_moves += 1;
        }

        /// Put the bridge's buffer into the keyboard's, as start-over `generation`.
        fn send(&mut self, app: &AndroidApp, ctx: &egui::Context, again: bool) {
            if !again {
                self.generation += 1;
            }
            self.confirmed = false;
            self.sent = Instant::now();
            let (text, selection) = self.bridge.buffer().to_java();
            let (generation, ctx) = (self.generation, ctx.clone());
            on_java_thread(app, move |input, counted| {
                // SAFETY: `input` is live on this thread; the text ends in NUL.
                unsafe { set_state(input, &text, selection) };
                read_back(input, generation, counted, &ctx);
            });
        }
    }

    fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Run eframe until the activity is destroyed. winit 0.30 ignores `onDestroy`,
    /// which then waits for `android_main` to return.
    pub fn run(options: eframe::NativeOptions, creator: eframe::AppCreator<'_>) -> Result<()> {
        let app = options.android_app.clone().context("no Android activity")?;
        if let Some(data) = app.internal_data_path() {
            let _ = DATA.set(data);
        }
        // The length cap, before any field takes focus.
        configure_keyboard(&app, Kind::Normal);
        let event_loop = EventLoop::<UserEvent>::with_user_event()
            .with_android_app(app.clone())
            .build()?;
        let eframe = eframe::create_native("RustTalk", options, creator, &event_loop);
        event_loop.run_app(&mut UntilDestroyed { eframe, app })?;
        Ok(())
    }

    struct UntilDestroyed<'a> {
        eframe: eframe::EframeWinitApplication<'a>,
        app: AndroidApp,
    }

    impl ApplicationHandler<UserEvent> for UntilDestroyed<'_> {
        fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
            self.eframe.new_events(event_loop, cause);
        }

        fn resumed(&mut self, event_loop: &ActiveEventLoop) {
            INSETS_STALE.store(true, Ordering::Relaxed);
            self.eframe.resumed(event_loop);
        }

        fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
            self.eframe.user_event(event_loop, event);
        }

        fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
            if matches!(
                event,
                WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. }
            ) {
                INSETS_STALE.store(true, Ordering::Relaxed);
            }
            self.eframe.window_event(event_loop, id, event);
        }

        fn device_event(&mut self, event_loop: &ActiveEventLoop, id: DeviceId, event: DeviceEvent) {
            self.eframe.device_event(event_loop, id, event);
        }

        fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
            self.eframe.about_to_wait(event_loop);
            // Every loop pass ends here, also the one that handled `onDestroy`.
            if destroyed(&self.app) {
                tracing::info!("Android activity destroyed");
                // The process ends next; the app's tasks don't get to finish. What
                // is still on its way gets a notice at the next start.
                if crate::net::wait_for_sends(SEND_GRACE) > 0
                    && let Some(data) = DATA.get()
                {
                    crate::net::note_unsent(data);
                }
                event_loop.exit();
            }
        }

        fn suspended(&mut self, event_loop: &ActiveEventLoop) {
            self.eframe.suspended(event_loop);
        }

        fn exiting(&mut self, event_loop: &ActiveEventLoop) {
            self.eframe.exiting(event_loop);
        }

        fn memory_warning(&mut self, event_loop: &ActiveEventLoop) {
            self.eframe.memory_warning(event_loop);
        }
    }

    /// android-activity forgets the activity once it handled `onDestroy`; the app
    /// folder is always there before (also when a new activity ends this one).
    fn destroyed(app: &AndroidApp) -> bool {
        app.internal_data_path().is_none()
    }

    #[unsafe(no_mangle)]
    extern "system" fn Java_io_github_rusttalkcrew_rusttalk_MainActivity_initializeVoice(
        env: livekit_jni::JNIEnv,
        _: livekit_jni::objects::JClass,
        context: livekit_jni::objects::JObject,
    ) -> livekit_jni::sys::jboolean {
        env.get_java_vm()
            .is_ok_and(|vm| livekit::webrtc::android::initialize_android_context(&vm, &context))
            .into()
    }

    pub fn voice_permission(request: bool) -> i32 {
        let Some(app) = APP.get() else { return -2 };
        java(app, |env, activity| {
            env.call_method(
                activity,
                jni_str!("voicePermission"),
                jni_sig!("(Z)I"),
                &[JValue::Bool(request)],
            )?
            .i()
        })
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "checking microphone permission failed");
            -2
        })
    }

    /// Screenshots, recordings and the recents thumbnail blank while `on`
    /// (`MainActivity.secureWindow`); Java is called only when it changes.
    pub fn secure_window(on: bool) {
        static SECURE: AtomicBool = AtomicBool::new(false);
        let Some(app) = APP.get() else { return };
        if SECURE.swap(on, Ordering::Relaxed) == on {
            return;
        }
        if let Err(error) = java(app, |env, activity| {
            env.call_method(
                activity,
                jni_str!("secureWindow"),
                jni_sig!("(Z)V"),
                &[JValue::Bool(on)],
            )?
            .v()
        }) {
            tracing::warn!(%error, "setting the secure window failed");
        }
    }

    pub fn communication_mode(on: bool) {
        if let Some(app) = APP.get()
            && let Err(error) = java(app, |env, activity| {
                env.call_method(
                    activity,
                    jni_str!("communicationMode"),
                    jni_sig!("(Z)V"),
                    &[JValue::Bool(on)],
                )?
                .v()
            })
        {
            tracing::warn!(%error, "setting call audio mode failed");
        }
    }

    /// What the call notification shows: an intent to the running `CallService`
    /// (this thread can't look up the app's own Java classes).
    pub fn call_notice(shown: &crate::call::notice::Shown) {
        let Some(app) = APP.get() else { return };
        if let Err(error) = java(app, |env, activity| {
            let action = env.new_string("io.github.rusttalkcrew.rusttalk.SHOW_CALL")?;
            let intent = env.new_object(
                jni_str!("android/content/Intent"),
                jni_sig!("(Ljava/lang/String;)V"),
                &[JValue::Object(&action)],
            )?;
            let class = env.new_string("io.github.rusttalkcrew.rusttalk.CallService")?;
            env.call_method(
                &intent,
                jni_str!("setClassName"),
                jni_sig!("(Landroid/content/Context;Ljava/lang/String;)Landroid/content/Intent;"),
                &[JValue::Object(activity), JValue::Object(&class)],
            )?;
            for (key, text) in [("name", &shown.name), ("server", &shown.server)] {
                let (key, text) = (env.new_string(key)?, env.new_string(text)?);
                env.call_method(
                    &intent,
                    jni_str!("putExtra"),
                    jni_sig!("(Ljava/lang/String;Ljava/lang/String;)Landroid/content/Intent;"),
                    &[JValue::Object(&key), JValue::Object(&text)],
                )?;
            }
            for (key, on) in [("muted", shown.muted), ("canMute", shown.can_mute)] {
                let key = env.new_string(key)?;
                env.call_method(
                    &intent,
                    jni_str!("putExtra"),
                    jni_sig!("(Ljava/lang/String;Z)Landroid/content/Intent;"),
                    &[JValue::Object(&key), JValue::Bool(on)],
                )?;
            }
            env.call_method(
                activity,
                jni_str!("startService"),
                jni_sig!("(Landroid/content/Intent;)Landroid/content/ComponentName;"),
                &[JValue::Object(&intent)],
            )?;
            Ok(())
        }) {
            tracing::warn!(%error, "updating the call notification failed");
        }
    }

    /// A call notification button (`CallService`), on the Java main thread, also
    /// with no window and so no frames. Returns whether the mic is off now.
    #[unsafe(no_mangle)]
    extern "system" fn Java_io_github_rusttalkcrew_rusttalk_CallService_press(
        _: *mut c_void,
        _: *mut c_void,
        button: i32,
    ) -> u8 {
        let muted = crate::call::notice::press(button);
        if let Some(ctx) = CTX.get() {
            ctx.request_repaint();
        }
        muted.into()
    }

    /// The call notification was tapped: the app shows the call.
    #[unsafe(no_mangle)]
    extern "system" fn Java_io_github_rusttalkcrew_rusttalk_CallService_openCall(
        _: *mut c_void,
        _: *mut c_void,
    ) {
        crate::call::notice::open();
        if let Some(ctx) = CTX.get() {
            ctx.request_repaint();
        }
    }

    /// MainActivity's Back callback and the Back key (which GameActivity would give
    /// winit) both end here, on the Java main thread.
    #[unsafe(no_mangle)]
    extern "system" fn Java_io_github_rusttalkcrew_rusttalk_MainActivity_backPressed(
        _: *mut c_void,
        _: *mut c_void,
    ) {
        BACK_PRESSES.fetch_add(1, Ordering::Relaxed);
        if let Some(ctx) = CTX.get() {
            ctx.request_repaint();
        }
    }

    /// Whether the app takes Back: while something is open to close. At the root
    /// Android handles it, with the predictive back animation on Android 13 and newer.
    pub fn back_enabled(on: bool) {
        if BACK_ENABLED.swap(u8::from(on), Ordering::Relaxed) == u8::from(on) {
            return;
        }
        let Some(app) = APP.get() else { return };
        if let Err(error) = java(app, |env, activity| {
            env.call_method(
                activity,
                jni_str!("backEnabled"),
                jni_sig!("(Z)V"),
                &[JValue::Bool(on)],
            )?
            .v()
        }) {
            tracing::warn!(%error, "setting Back handling failed");
        }
    }

    /// Back at the root: to the background like other apps, not finished.
    pub fn to_background() {
        if let Some(app) = APP.get()
            && let Err(error) = java(app, |env, activity| {
                env.call_method(activity, jni_str!("toBackground"), jni_sig!("()V"), &[])?
                    .v()
            })
        {
            tracing::warn!(%error, "moving to the background failed");
        }
    }

    /// Copy a decrypted file into Downloads (`MainActivity.saveToDownloads`): true
    /// for the shared Downloads, false for the app's own folder (before Android 10).
    pub fn save_to_downloads(path: &std::path::Path, media_type: &str) -> Result<bool> {
        let app = APP.get().context("no Android activity")?;
        let name = path.file_name().context("no file name")?.to_string_lossy();
        let path = path.to_str().context("path is not UTF-8")?;
        java(app, |env, activity| {
            let (path, name) = (env.new_string(path)?, env.new_string(&*name)?);
            let media_type = env.new_string(media_type)?;
            env.call_method(
                activity,
                jni_str!("saveToDownloads"),
                jni_sig!("(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Z"),
                &[
                    JValue::Object(&path),
                    JValue::Object(&name),
                    JValue::Object(&media_type),
                ],
            )?
            .z()
        })
        .context("MainActivity.saveToDownloads")
    }

    /// What the system picker offers (`MainActivity.pick`).
    #[derive(Clone, Copy)]
    pub enum Pick {
        Any = 0,
        /// The Photo Picker on Android 13 and newer.
        Pictures = 1,
        Zip = 2,
    }

    /// Wakes the thread waiting in `pick` once `MainActivity` has the answer.
    static PICKED: Mutex<Option<mpsc::Sender<()>>> = Mutex::new(None);

    #[unsafe(no_mangle)]
    extern "system" fn Java_io_github_rusttalkcrew_rusttalk_MainActivity_pickDone(
        _: *mut c_void,
        _: *mut c_void,
    ) {
        if let Some(done) = lock(&PICKED).take() {
            let _ = done.send(());
        }
    }

    /// Open the system picker and wait for it, off the UI thread (`files::Files::ask`).
    /// Returns copies of the picked files in the app's cache, each under its own name
    /// in its own `files::temp_folder`, so `files::discard` removes only that one.
    /// Empty when cancelled or on failure.
    pub fn pick(kind: Pick, multiple: bool) -> Vec<PathBuf> {
        picked(|env, activity| {
            env.call_method(
                activity,
                jni_str!("pick"),
                jni_sig!("(IZ)V"),
                &[JValue::Int(kind as i32), JValue::Bool(multiple)],
            )?
            .v()
        })
    }

    /// Take a photo with the camera app and wait for it, like `pick`
    /// (`MainActivity.takePhoto`). Asks for the camera permission first if needed.
    pub fn take_photo() -> Vec<PathBuf> {
        picked(|env, activity| {
            env.call_method(activity, jni_str!("takePhoto"), jni_sig!("()V"), &[])?
                .v()
        })
    }

    /// Start a pick with `open`, wait for `pickDone`, then copy what was picked.
    fn picked(
        open: impl FnOnce(&mut jni::Env, &JObject) -> jni::errors::Result<()>,
    ) -> Vec<PathBuf> {
        let Some(app) = APP.get() else {
            return Vec::new();
        };
        let (done, wait) = mpsc::channel();
        *lock(&PICKED) = Some(done);
        if let Err(error) = java(app, open) {
            tracing::warn!(%error, "opening the file picker failed");
            return Vec::new();
        }
        if wait.recv().is_err() {
            return Vec::new();
        }
        let count = java(app, |env, activity| {
            env.call_method(activity, jni_str!("pickedCount"), jni_sig!("()I"), &[])?
                .i()
        })
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "reading the picked files failed");
            0
        });
        (0..count)
            .filter_map(|index| copy_picked(app, index))
            .collect()
    }

    /// Copy picked file `index` into a fresh temporary folder (`MainActivity.copyPicked`).
    fn copy_picked(app: &AndroidApp, index: i32) -> Option<PathBuf> {
        let folder = match rusttalk_core::keys::random_key() {
            Ok(id) => crate::files::temp_folder(&id[..8]),
            Err(error) => {
                tracing::warn!(error = %format_args!("{error:#}"), "naming a picked file's folder failed");
                return None;
            }
        };
        if let Err(error) = std::fs::create_dir(&folder) {
            tracing::warn!(%error, "making a folder for a picked file failed");
            return None;
        }
        let name = folder
            .to_str()
            .context("the cache folder is not UTF-8")
            .and_then(|path| {
                java(app, |env, activity| {
                    let path = env.new_string(path)?;
                    let name = env
                        .call_method(
                            activity,
                            jni_str!("copyPicked"),
                            jni_sig!("(ILjava/lang/String;)Ljava/lang/String;"),
                            &[JValue::Int(index), JValue::Object(&path)],
                        )?
                        .l()?;
                    let name = env.cast_local::<JString>(name)?;
                    name.try_to_string(env)
                })
                .context("MainActivity.copyPicked")
            });
        match name {
            Ok(name) => Some(folder.join(name)),
            Err(error) => {
                tracing::warn!(error = %format_args!("{error:#}"), "copying a picked file failed");
                let _ = std::fs::remove_dir_all(&folder);
                None
            }
        }
    }

    pub fn init(app: AndroidApp) {
        let _ = APP.set(app);
    }

    /// The activity, for Java calls elsewhere (`phone_clipboard`).
    pub fn app() -> Option<&'static AndroidApp> {
        APP.get()
    }

    pub fn java<T>(
        app: &AndroidApp,
        f: impl FnOnce(&mut jni::Env, &JObject) -> jni::errors::Result<T>,
    ) -> jni::errors::Result<T> {
        // SAFETY: android-activity holds the VM for as long as `app` lives.
        let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };
        // Scopes local references to this call and turns Java exceptions into errors.
        vm.attach_current_thread(|env| {
            let raw: jni::sys::jobject = app.activity_as_ptr().cast();
            // SAFETY: android-activity keeps this global reference while `app` lives;
            // the cast doesn't own it.
            let global = unsafe { env.as_cast_raw::<JObject>(&raw)? };
            let activity = env.new_local_ref(&*global)?;
            f(env, &activity)
        })
    }

    #[repr(C)]
    struct Span {
        start: i32,
        end: i32,
    }

    /// `GameTextInputState`.
    #[repr(C)]
    struct State {
        text: *const c_char,
        length: i32,
        selection: Span,
        composing: Span,
    }

    // GameTextInput's C API, built into this library with android-activity.
    unsafe extern "C" {
        fn GameActivity_getTextInput(activity: *const c_void) -> *mut c_void;
        fn GameTextInput_getState(
            input: *mut c_void,
            callback: unsafe extern "C" fn(*mut c_void, *const State),
            context: *mut c_void,
        );
        fn GameTextInput_setState(input: *mut c_void, state: *const State);
    }

    /// Set the buffer; `text` is modified UTF-8 ending in NUL.
    ///
    /// SAFETY: `input` is GameTextInput, used on the Java thread.
    unsafe fn set_state(input: *mut c_void, text: &[u8], selection: (i32, i32)) {
        let state = State {
            text: text.as_ptr().cast(),
            length: i32::try_from(text.len() - 1).unwrap_or(0),
            selection: Span {
                start: selection.0,
                end: selection.1,
            },
            composing: Span { start: -1, end: -1 },
        };
        unsafe { GameTextInput_setState(input, &state) };
    }

    /// SAFETY: `input` is GameTextInput, used on the Java thread.
    unsafe fn read_state(input: *mut c_void) -> Option<Buffer> {
        unsafe extern "C" fn copy(context: *mut c_void, state: *const State) {
            // SAFETY: `context` is `out` below; the state is valid during this call.
            let (out, state) = unsafe { (&mut *context.cast::<Option<Buffer>>(), state.as_ref()) };
            let Some(state) = state else { return };
            // Only what GameTextInput really copied; the text is null before the
            // first state is set.
            let length = copied(state.length);
            let bytes = match state.text.is_null() || length == 0 {
                true => &[][..],
                false => {
                    whole_chars(unsafe { slice::from_raw_parts(state.text.cast::<u8>(), length) })
                }
            };
            let selection = (state.selection.start, state.selection.end);
            *out = Some(Buffer::from_java(bytes, selection));
        }
        let mut out = None;
        unsafe { GameTextInput_getState(input, copy, (&raw mut out).cast()) };
        out
    }

    /// Read the buffer for the frame that sent start-over `generation`.
    fn read_back(input: *mut c_void, generation: u64, counted: Counted, ctx: &egui::Context) {
        // SAFETY: called on the Java thread with a live `input`.
        let Some(buffer) = (unsafe { read_state(input) }) else {
            return;
        };
        let mut read = lock(&READ);
        let changed = read.as_ref().is_none_or(|old| {
            old.generation != generation || old.counted != counted || old.buffer != buffer
        });
        if changed {
            *read = Some(Read {
                generation,
                buffer,
                counted,
            });
            ctx.request_repaint();
        }
    }

    /// This activity's GameTextInput and MainActivity's counts; on the Java thread.
    fn text_input(app: &AndroidApp) -> Option<(*mut c_void, Counted)> {
        let found = java(app, |env, activity| {
            // This activity's GameActivity, unless a newer one took over.
            // (`getGameActivityNativeHandle` returns 0 for the current one.)
            let class = env.get_object_class(activity)?;
            let owner = env
                .get_static_field(
                    &class,
                    jni_str!("nativeHandleOwner"),
                    jni_sig!("Lcom/google/androidgamesdk/GameActivity;"),
                )?
                .l()?;
            if !env.is_same_object(&owner, activity)? {
                return Ok((0, Counted::default()));
            }
            let handle = env
                .get_static_field(&class, jni_str!("nativeHandle"), jni_sig!("J"))?
                .j()?;
            // MainActivity counts the Done key, which winit drops, and deletions
            // before the buffer.
            let counted = Counted {
                owner: env
                    .get_static_field(&class, jni_str!("editorOwner"), jni_sig!("J"))?
                    .j()? as u64,
                done: env
                    .get_static_field(&class, jni_str!("editorActions"), jni_sig!("I"))?
                    .i()?,
                deleted: env
                    .get_static_field(&class, jni_str!("deletedBefore"), jni_sig!("I"))?
                    .i()?,
            };
            Ok((handle, counted))
        });
        let (handle, counted) = match found {
            Ok((0, _)) => return None,
            Ok(found) => found,
            Err(error) => {
                tracing::warn!(%error, "find the keyboard's text");
                return None;
            }
        };
        // SAFETY: the live GameActivity; it is only freed on this thread.
        let input = unsafe { GameActivity_getTextInput(handle as *const c_void) };
        (!input.is_null()).then_some((input, counted))
    }

    /// Run `f` with GameTextInput and MainActivity's counts on the Java thread,
    /// where the keyboard edits the buffer.
    fn on_java_thread(app: &AndroidApp, f: impl FnOnce(*mut c_void, Counted) + Send + 'static) {
        let main = app.clone();
        app.run_on_java_main_thread(Box::new(move || {
            if let Some((input, counted)) = text_input(&main) {
                f(input, counted);
            }
        }));
    }

    /// The frame end's steps as one Java-thread job, in their order.
    fn run_steps(app: &AndroidApp, steps: Vec<Step>, moves: u64) {
        let main = app.clone();
        app.run_on_java_main_thread(Box::new(move || {
            let found = text_input(&main);
            for step in steps {
                match (step, found) {
                    (Step::Wipe, Some((input, _))) => {
                        let mut filler = vec![b'x'; NATIVE_BUFFER - 1];
                        filler.push(0);
                        // SAFETY: `input` is live on this thread; the texts end in NUL.
                        unsafe { set_state(input, &filler, (0, 0)) };
                        unsafe { set_state(input, b"\0", (0, 0)) };
                    }
                    (Step::Settings(kind), _) => {
                        if let Err(error) = apply_settings(&main, kind) {
                            tracing::warn!(%error, "set up the keyboard");
                        }
                    }
                    (Step::CountActions, _) => {
                        if let Err(error) = java(&main, |env, activity| {
                            let class = env.get_object_class(activity)?;
                            env.call_static_method(
                                &class,
                                jni_str!("editorOwner"),
                                jni_sig!("(J)V"),
                                &[JValue::Long(moves as i64)],
                            )?
                            .v()
                        }) {
                            tracing::warn!(%error, "count the keyboard's presses");
                        }
                    }
                    _ => {}
                }
            }
        }));
    }

    /// Set the keyboard type and the length cap from the start.
    fn configure_keyboard(app: &AndroidApp, kind: Kind) {
        let main = app.clone();
        app.run_on_java_main_thread(Box::new(move || {
            if let Err(error) = apply_settings(&main, kind) {
                tracing::warn!(%error, "set up the keyboard");
            }
        }));
    }

    /// The keyboard type for the field, and the length cap; on the Java thread,
    /// because setting the type clears the cap.
    fn apply_settings(app: &AndroidApp, kind: Kind) -> jni::errors::Result<()> {
        // Multi-line keeps newlines in pasted text; Done is the action key (Enter).
        let mut input = InputType::TYPE_CLASS_TEXT | InputType::TYPE_TEXT_FLAG_MULTI_LINE;
        let mut options = ImeOptions::IMG_FLAG_NO_EXTRACT_UI | ImeOptions::IME_FLAG_NO_FULLSCREEN;
        if kind != Kind::Normal {
            // No suggestions, and the keyboard must not learn it.
            input |= match kind {
                Kind::Password => InputType::TYPE_TEXT_VARIATION_PASSWORD,
                _ => InputType::TYPE_TEXT_VARIATION_VISIBLE_PASSWORD,
            } | InputType::TYPE_TEXT_FLAG_NO_SUGGESTIONS;
            options |= ImeOptions::IME_FLAG_NO_PERSONALIZED_LEARNING;
        }
        let (input, options) = (input.bits() as i32, options.bits() as i32 | ACTION_DONE);
        java(app, |env, activity| {
            env.call_method(
                activity,
                jni_str!("setImeEditorInfoFields"),
                jni_sig!("(III)V"),
                &[
                    JValue::Int(input),
                    JValue::Int(ACTION_DONE),
                    JValue::Int(options),
                ],
            )?;
            let view = env
                .get_field(
                    activity,
                    jni_str!("mSurfaceView"),
                    jni_sig!("Lcom/google/androidgamesdk/GameActivity$InputEnabledSurfaceView;"),
                )?
                .l()?;
            let connection = env
                .get_field(
                    &view,
                    jni_str!("mInputConnection"),
                    jni_sig!("Lcom/google/androidgamesdk/gametextinput/InputConnection;"),
                )?
                .l()?;
            let editable = env
                .call_method(
                    &connection,
                    jni_str!("getEditable"),
                    jni_sig!("()Landroid/text/Editable;"),
                    &[],
                )?
                .l()?;
            // GameTextInput copies at most 64 KiB but reports the full length,
            // which winit's reader trusts: keep the text short enough to fit.
            let filter = env.new_object(
                jni_str!("android/text/InputFilter$LengthFilter"),
                jni_sig!("(I)V"),
                &[JValue::Int(MAX_TYPED)],
            )?;
            let filters = env.new_object_array(1, jni_str!("android/text/InputFilter"), &filter)?;
            env.call_method(
                &editable,
                jni_str!("setFilters"),
                jni_sig!("([Landroid/text/InputFilter;)V"),
                &[JValue::Object(&filters)],
            )?;
            Ok(())
        })
    }

    /// Ask the activity for its insets on its own thread (views aren't thread
    /// safe); a change paints a new frame and keeps following them.
    fn query_insets(app: &AndroidApp, ctx: &egui::Context) {
        let (main, ctx) = (app.clone(), ctx.clone());
        app.run_on_java_main_thread(Box::new(move || {
            let insets = java(&main, |env, activity| {
                let mut read = |types: i32| -> jni::errors::Result<[i32; 4]> {
                    let insets = env
                        .call_method(
                            activity,
                            jni_str!("getWindowInsets"),
                            jni_sig!("(I)Landroidx/core/graphics/Insets;"),
                            &[JValue::Int(types)],
                        )?
                        .l()?;
                    if insets.is_null() {
                        return Ok([0; 4]);
                    }
                    let mut side = |name: &jni::strings::JNIStr| {
                        env.get_field(&insets, name, jni_sig!("I"))?.i()
                    };
                    Ok([
                        side(jni_str!("left"))?,
                        side(jni_str!("top"))?,
                        side(jni_str!("right"))?,
                        side(jni_str!("bottom"))?,
                    ])
                };
                let covered = read(COVERED)?;
                let [.., keyboard] = read(KEYBOARD_TYPE)?;
                Ok((covered, keyboard))
            });
            match insets {
                Ok((insets, keyboard)) => {
                    let mut current = lock(&INSETS);
                    let keyboard_moved =
                        KEYBOARD_INSET.swap(keyboard, Ordering::Relaxed) != keyboard;
                    if keyboard_moved || *current != insets {
                        *current = insets;
                        INSETS_STALE.store(true, Ordering::Relaxed);
                        ctx.request_repaint();
                    }
                }
                Err(error) => tracing::warn!(%error, "read window insets"),
            }
        }));
    }

    /// Before the frame: typed text, and the space the system leaves for the app.
    pub fn input(ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        let Some(app) = APP.get() else { return };
        let _ = CTX.set(ctx.clone());
        // One press a frame: each goes to what the frame before showed on top.
        if BACK_PRESSES
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .is_ok()
        {
            crate::back::press(&mut raw_input.events);
            if BACK_PRESSES.load(Ordering::Relaxed) > 0 {
                ctx.request_repaint();
            }
        }
        let mut keyboard = lock(&KEYBOARD);
        let now = Instant::now();
        if INSETS_STALE.swap(false, Ordering::Relaxed) {
            keyboard.insets_until = now + INSETS_SETTLE;
        }
        if now < keyboard.insets_until || (keyboard.ime && now >= keyboard.insets_next) {
            keyboard.insets_next = now + KEYBOARD_CHECK;
            query_insets(app, ctx);
        }
        let [left, top, right, bottom] = lock(&INSETS).map(|px| px as f32 / ctx.pixels_per_point());
        raw_input.safe_area_insets = Some(SafeAreaInsets(MarginF32 {
            left,
            right,
            top,
            bottom,
        }));

        // Focus moves are handled at the frame end (`frame_end`).
        let focused = ctx.memory(|memory| memory.focused());
        let Some(field) = focused
            .filter(|_| ctx.egui_wants_keyboard_input())
            .filter(|_| focused == keyboard.focus.focused)
        else {
            return;
        };
        let Some(cursor) = cursor(ctx, field) else {
            return;
        };
        if keyboard.start {
            // A field shares itself from its first frame with focus.
            if !has_shared(ctx, field) && keyboard.waited < SHARE_WAIT {
                keyboard.waited += 1;
                return;
            }
            let on_focus = keyboard.on_focus;
            let at = start(ctx, &mut keyboard.bridge, field, cursor, on_focus);
            if at != cursor {
                set_cursor(ctx, field, at);
            }
            keyboard.start = false;
            keyboard.on_focus = false;
            keyboard.send(app, ctx, false);
            return;
        }
        let read = lock(&READ)
            .clone()
            .filter(|read| read.generation == keyboard.generation);
        if !keyboard.confirmed {
            // Only the exact buffer that was sent confirms the start-over.
            match read {
                Some(read) if read.buffer == *keyboard.bridge.buffer() => {
                    keyboard.confirmed = true;
                }
                _ => {
                    if keyboard.sent.elapsed() >= RESTART_RETRY {
                        keyboard.send(app, ctx, true);
                    }
                    return;
                }
            }
        } else if let Some(read) = read {
            let change = keyboard
                .bridge
                .update(cursor, &read.buffer, &mut raw_input.events);
            if let Some(range) = change.cursor {
                set_cursor(ctx, field, range);
            }
            if change.restart {
                keyboard.bridge = Bridge::default();
                keyboard.start = true;
                return;
            }
            // Each press once, for the field focused when it came.
            let owner = keyboard.focus_moves;
            let new = keyboard.given.take(owner, read.counted);
            keyboard
                .bridge
                .delete_before(new.deleted, &mut raw_input.events);
            if new.enter {
                enter(&mut raw_input.events);
            }
            if new.more {
                ctx.request_repaint();
            }
        }
        let (generation, ctx) = (keyboard.generation, ctx.clone());
        on_java_thread(app, move |input, counted| {
            read_back(input, generation, counted, &ctx)
        });
    }

    /// Draw the app in the part of the screen the system bars, notch and keyboard
    /// leave free; eframe's root `Ui` covers the whole screen.
    pub fn frame(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
        let ctx = ui.ctx().clone();
        keep_field_visible(&ctx);
        ui.painter()
            .rect_filled(ctx.viewport_rect(), 0.0, ui.visuals().panel_fill);
        let free = ctx.content_rect();
        ui.scope_builder(egui::UiBuilder::new().max_rect(free), |ui| {
            ui.set_clip_rect(free);
            add(ui);
        });
        frame_end(&ctx);
    }

    /// Keep the system Back gesture off the strip where this frame's drawer takes
    /// edge drags (`ui::drawer`), and give the edge back when there is none. Sent
    /// only when it changes.
    fn exclude_left_edge(app: &AndroidApp, ctx: &egui::Context) {
        static SENT: Mutex<[i32; 4]> = Mutex::new([0; 4]);
        let ppp = ctx.pixels_per_point();
        let wanted = crate::ui::drawer::take_edge(ctx).map_or([0; 4], |edge| {
            [
                (edge.left() * ppp).floor() as i32,
                (edge.top() * ppp).ceil() as i32,
                (edge.right() * ppp).ceil() as i32,
                (edge.bottom() * ppp).floor() as i32,
            ]
        });
        let mut sent = lock(&SENT);
        if *sent == wanted {
            return;
        }
        *sent = wanted;
        let [left, top, right, bottom] = wanted;
        if let Err(error) = java(app, |env, activity| {
            env.call_method(
                activity,
                jni_str!("excludeLeftEdge"),
                jni_sig!("(IIII)V"),
                &[
                    JValue::Int(left),
                    JValue::Int(top),
                    JValue::Int(right),
                    JValue::Int(bottom),
                ],
            )?
            .v()
        }) {
            tracing::warn!(%error, "excluding the left edge from Back failed");
        }
    }

    /// Bring the focused field back into view when the keyboard covers it.
    fn keep_field_visible(ctx: &egui::Context) {
        let mut keyboard = lock(&KEYBOARD);
        let insets = *lock(&INSETS);
        if keyboard.insets != insets {
            keyboard.insets = insets;
            if let Some(field) = keyboard.focus.focused.and_then(|id| ctx.read_response(id)) {
                field.scroll_to_me(None);
            }
        }
    }

    /// At the end of the frame: wipe the typed text egui got, and tell the keyboard
    /// what the focused field is for.
    fn frame_end(ctx: &egui::Context) {
        ctx.input_mut(|input| {
            wipe_text(&mut input.events);
            wipe_text(&mut input.raw.events);
        });
        let Some(app) = APP.get() else { return };
        exclude_left_edge(app, ctx);
        let mut keyboard = lock(&KEYBOARD);
        let ime = ctx.output(|output| output.ime);
        if ime.is_some() != keyboard.ime {
            keyboard.ime = ime.is_some();
            INSETS_STALE.store(true, Ordering::Relaxed);
            if ime.is_none() {
                // winit hides only a keyboard shown implicitly, and Android counts
                // some of ours as shown on purpose.
                app.hide_soft_input(false);
            }
        }
        // Focus and the keyboard type, decided together: leaving a secret field
        // wipes the buffer before the next field's keyboard type is set.
        let focused = ctx.memory(|memory| memory.focused());
        let private = focused.is_some_and(|field| crate::ui::is_private(ctx, field));
        let kind = ime.map(|ime| match ime.purpose {
            IMEPurpose::Password => Kind::Password,
            _ if private => Kind::Private,
            _ => Kind::Normal,
        });
        let (steps, moved) = keyboard.focus.frame_end(focused, kind);
        if moved {
            keyboard.forget(ctx, focused);
        }
        if !steps.is_empty() {
            run_steps(app, steps, keyboard.focus_moves);
        }
        // Back closes the keyboard without telling the app: seeing it gone ends
        // the field's focus, so the 40 ms typing poll stops.
        let settling =
            Instant::now() < keyboard.insets_until || INSETS_STALE.load(Ordering::Relaxed);
        let plan = keyboard_plan(
            ime.is_some(),
            keyboard.shown && !moved,
            KEYBOARD_INSET.load(Ordering::Relaxed),
            settling,
        );
        keyboard.shown = plan.shown;
        if plan.surrender
            && let Some(field) = focused
        {
            ctx.memory_mut(|memory| memory.surrender_focus(field));
            ctx.request_repaint();
        }
        if let Some(poll) = plan.poll {
            ctx.request_repaint_after(poll);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt as _;

    use crate::keyboard::tests::Field;

    #[test]
    fn a_paste_over_64_kib() {
        let long = "y".repeat(70_000);
        // Whatever the length says, only what GameTextInput copied is read.
        assert_eq!(
            copied(i32::try_from(long.len()).unwrap()),
            NATIVE_BUFFER - 1
        );
        assert_eq!(copied(-1), 0);
        let buffer = Buffer::from_java(&long.as_bytes()[..copied(70_000)], (-1, -1));
        assert_eq!(buffer.text.len(), NATIVE_BUFFER - 1);
        // The keyboard keeps less than that, and the field takes all of it.
        assert!(MAX_TYPED as usize * 3 < NATIVE_BUFFER);
        let paste = "z".repeat(MAX_TYPED as usize);
        let mut field = Field::new("", true, (0, 0));
        field.keyboard(&paste, (paste.len(), paste.len()));
        assert_eq!(field.text, paste);
    }

    #[test]
    fn java_text_and_selection() {
        // "a", NUL as C0 80, 😀 as two 3-byte surrogates, then "b".
        let bytes = [b'a', 0xc0, 0x80, 0xed, 0xa0, 0xbd, 0xed, 0xb8, 0x80, b'b'];
        // UTF-16: a=0, NUL=1, 😀=2..4, b=4.
        let buffer = Buffer::from_java(&bytes, (4, 2));
        assert_eq!(&*buffer.text, "a\0😀b");
        assert_eq!(buffer.selection, (2, 3));
        let (back, selection) = buffer.to_java();
        assert_eq!(&back[..], &[&bytes[..], &[0]].concat()[..]);
        assert_eq!(selection, (2, 4));
        assert_eq!(Buffer::from_java(b"ab", (-1, -1)).selection, (2, 2));
        assert_eq!(&*Buffer::from_java(&[0xff, b'a'], (0, 0)).text, "\u{fffd}a");
    }

    #[test]
    fn a_long_selection_is_replaced_from_an_empty_buffer() {
        let text = "c".repeat(30_000);
        let mut field = Field::new(&text, true, (0, 30_000));
        assert!(field.bridge.buffer().text.is_empty());
        let (bytes, _) = field.bridge.buffer().to_java();
        assert_eq!(&bytes[..], b"\0");
        field.keyboard("short", (5, 5));
        assert_eq!(field.text, "short");
    }

    #[test]
    fn a_cut_copy_ends_on_a_whole_character() {
        // 2-byte characters cut after an odd number of bytes.
        let two = "é".repeat(40_000);
        let cut = whole_chars(&two.as_bytes()[..copied(80_000)]);
        assert_eq!(cut.len(), NATIVE_BUFFER - 2);
        // Emoji are two 3-byte surrogates in modified UTF-8; 65535 = 6 * 10922 + 3
        // ends on a high surrogate, which goes.
        let emoji = Buffer {
            text: Zeroizing::new("😀".repeat(12_000)),
            selection: (0, 0),
        }
        .to_java()
        .0;
        let cut = whole_chars(&emoji[..copied(72_000)]);
        assert_eq!(cut.len(), 65_532);
        let buffer = Buffer::from_java(cut, (0, 0));
        assert!(!buffer.text.contains('\u{fffd}'));
        assert_eq!(buffer.text.chars().count(), 10_922);
        assert_eq!(whole_chars(b"ab"), b"ab");
    }

    #[test]
    fn keyboard_closed_by_back_ends_focus_and_polling() {
        let plan = |shown, surrender, poll| KeyboardPlan {
            shown,
            surrender,
            poll,
        };
        let (typing, check) = (Some(TYPING_POLL), Some(KEYBOARD_CHECK));
        // Focus taken, keyboard still sliding in: nothing surrendered.
        assert_eq!(
            keyboard_plan(true, false, 0, true),
            plan(false, false, typing)
        );
        // Keyboard up: typing is read every 40 ms, settled or not.
        assert_eq!(
            keyboard_plan(true, false, 800, true),
            plan(true, false, typing)
        );
        assert_eq!(
            keyboard_plan(true, true, 800, false),
            plan(true, false, typing)
        );
        // Back hid it: wait for the insets to settle, then end focus and stop.
        assert_eq!(
            keyboard_plan(true, true, 0, true),
            plan(true, false, typing)
        );
        assert_eq!(keyboard_plan(true, true, 0, false), plan(false, true, None));
        // Focus but the keyboard never came up (hardware keyboard): 500 ms checks.
        assert_eq!(
            keyboard_plan(true, false, 0, false),
            plan(false, false, check)
        );
        // No field wants text: no frames, unless the insets are still moving.
        assert_eq!(
            keyboard_plan(false, true, 0, false),
            plan(false, false, None)
        );
        assert_eq!(
            keyboard_plan(false, false, 800, true),
            plan(false, false, typing)
        );
        assert_eq!(
            keyboard_plan(false, false, 800, false),
            plan(false, false, None)
        );
    }

    #[test]
    fn done_presses_go_one_a_frame_to_their_own_field() {
        let counted = |owner, done, deleted| Counted {
            owner,
            done,
            deleted,
        };
        let mut given = Given::default();
        // Counted for field 1 while field 2 has focus: never given to it.
        assert_eq!(given.take(2, counted(1, 1, 3)), New::default());
        // MainActivity starts over for field 2; two presses between polls are
        // two submits, a frame apart.
        assert_eq!(given.take(2, counted(2, 0, 0)), New::default());
        let first = given.take(2, counted(2, 2, 1));
        assert_eq!(
            first,
            New {
                deleted: 1,
                enter: true,
                more: true
            }
        );
        let second = given.take(2, counted(2, 2, 1));
        assert_eq!(
            second,
            New {
                deleted: 0,
                enter: true,
                more: false
            }
        );
        assert_eq!(given.take(2, counted(2, 2, 1)), New::default());
        // Field 3 counts from nothing again.
        assert_eq!(given.take(3, counted(3, 0, 2)).deleted, 2);
    }

    #[test]
    fn winits_input_event_dump_is_dropped_and_other_warnings_stay() {
        #[derive(Clone, Default)]
        struct Seen(std::sync::Arc<std::sync::Mutex<Vec<String>>>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Seen {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                let mut message = MessageAll::default();
                event.record(&mut message);
                self.0.lock().unwrap().push(message.0);
            }
        }
        #[derive(Default)]
        struct MessageAll(String);
        impl tracing::field::Visit for MessageAll {
            fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn fmt::Debug) {
                let _ = write!(self.0, "{value:?}");
            }
        }
        let seen = Seen::default();
        let subscriber = tracing_subscriber::registry()
            .with(NoTypedText)
            .with(seen.clone());
        tracing::subscriber::with_default(subscriber, || {
            let event = "TextEvent(TextInputState { text: \"hunter2\" })";
            tracing::warn!(target: "winit::platform_impl::android", "Unknown android_activity input event {event}");
            tracing::warn!(target: "winit::platform_impl::android", "Failed to get input events iterator: x");
            tracing::warn!(target: "egui_winit", "Unknown android_activity input event y");
        });
        let seen = seen.0.lock().unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(seen.iter().all(|line| !line.contains("hunter2")));
    }
}
