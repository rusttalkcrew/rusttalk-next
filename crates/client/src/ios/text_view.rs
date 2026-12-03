//! The on-screen keyboard types into a hidden `UITextView` (docs/mobile.md, iPhone).
//!
//! winit 0.30's view takes plain keys only (`UIKeyInput`): no suggestions,
//! autocorrect or spell check, and kana, pinyin and hangul keyboards typed nothing,
//! as they need marked text (`UITextInput`). So while an egui field has focus, a
//! hidden text view is the first responder instead, and UIKit's own text engine
//! does all of that. It holds the field's text around the cursor (nothing for
//! secrets), and `keyboard::Bridge` turns its changes into the same changes in the
//! field, as on Android. Everything runs on the main thread.
//!
//! Return and a Backspace with nothing before the view's caret are keys for egui,
//! and a paste is egui's `Paste`: each waits in `PENDING` with the view's text as
//! it was then, so egui gets what was typed before it, then it, and only on the
//! next frame what was typed after it.

use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::VecDeque,
    ptr::NonNull,
};

use eframe::egui::{Context, Event, IMEPurpose, Id, Key, Rect};
use objc2::{
    AnyThread as _, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyClass, AnyObject, Bool, Imp, NSObject, NSObjectProtocol, Sel},
    sel,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSRange, NSString};
use objc2_ui_kit::{
    UIColor, UIEdgeInsets, UIPasteboard, UIResponder, UIScrollView, UITextAutocapitalizationType,
    UITextAutocorrectionType, UITextInput as _, UITextInputTraits as _, UITextSmartDashesType,
    UITextSmartInsertDeleteType, UITextSmartQuotesType, UITextSpellCheckingType, UITextView,
    UIView,
};
use zeroize::Zeroizing;

use crate::keyboard::{
    Bridge, Buffer, Focus, Kind, Pending, Queue, Seed, Step, cursor, forget_shared, has_shared,
    is_return, restart_typing, typing, wipe_text,
};

/// Frames a newly focused field gets to share its text before the buffer starts
/// empty.
const SHARE_WAIT: u8 = 3;

thread_local! {
    /// The hidden text view, once the window is there, and its delegate (which the
    /// view holds weakly).
    static VIEW: OnceCell<(Retained<TextView>, Retained<Delegate>)> = const { OnceCell::new() };
    static STATE: RefCell<State> = RefCell::default();
    /// Keys and pastes egui hasn't had yet, each with the view's text just before.
    static PENDING: RefCell<Queue> = RefCell::default();
    /// The focused field is a secret: the view keeps no undo history.
    static SECRET: Cell<bool> = const { Cell::new(false) };
    /// For the view's changes to paint a frame.
    static CTX: OnceCell<Context> = const { OnceCell::new() };
}

#[derive(Default)]
struct State {
    bridge: Bridge,
    focus: Focus,
    /// Start the view's text over (with the field's text) once the field has a
    /// cursor; `on_focus` for the first start after focus moved.
    start: bool,
    on_focus: bool,
    waited: u8,
    /// What the keyboard typed after a pending key, for the restarted field.
    carried: Vec<Event>,
}

define_class!(
    // SAFETY: UITextView may be subclassed; this has no ivars and no Drop.
    #[unsafe(super(UITextView, UIScrollView, UIView, UIResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RustTalkTextView"]
    struct TextView;

    // UIKit places the candidate window (and the keyboard's other popups) at the
    // caret: that is egui's cursor, where `frame_end` put this view.
    impl TextView {
        #[unsafe(method(caretRectForPosition:))]
        fn caret_rect(&self, _position: &AnyObject) -> CGRect {
            self.caret()
        }

        #[unsafe(method(firstRectForRange:))]
        fn first_rect(&self, _range: &AnyObject) -> CGRect {
            self.caret()
        }

        /// Taps and presses on the caret are egui's: they go through to winit's
        /// view under this one.
        #[unsafe(method(pointInside:withEvent:))]
        fn point_inside(&self, _point: CGPoint, _event: Option<&AnyObject>) -> Bool {
            Bool::NO
        }

        /// Nothing can be seen or selected here, so nothing is copied out of it (a
        /// hardware keyboard's Cmd+C would copy typed recovery words).
        #[unsafe(method(canPerformAction:withSender:))]
        fn can_perform(&self, action: Sel, sender: Option<&AnyObject>) -> Bool {
            if action == sel!(copy:) || action == sel!(cut:) {
                return Bool::NO;
            }
            // SAFETY: UITextView's own method, with the same arguments.
            unsafe { msg_send![super(self), canPerformAction: action, withSender: sender] }
        }

        /// Nothing before the caret here, but the field may have more (a secret
        /// starts empty, and the view holds only some of a long text): egui
        /// deletes it.
        #[unsafe(method(deleteBackward))]
        fn delete_backward(&self) {
            if selection(self) == (0, 0) && self.markedTextRange().is_none() {
                queue(self, Pending::Key(Key::Backspace));
                return;
            }
            // SAFETY: UITextView's own method.
            unsafe { msg_send![super(self), deleteBackward] }
        }

        /// A paste is egui's `Paste` (the recovery words spread over their
        /// fields), never typing: one pasted line break would be Return. Read here,
        /// as part of the person's paste, so iOS doesn't ask first.
        #[unsafe(method(paste:))]
        fn paste(&self, _sender: Option<&AnyObject>) {
            // SAFETY: the general pasteboard, on the main thread.
            let text = unsafe { UIPasteboard::generalPasteboard().string() };
            if let Some(text) = text.filter(|text| text.length() > 0) {
                queue(self, Pending::Paste(Zeroizing::new(text.to_string())));
            }
        }

        /// No undo history for secrets: undo would bring erased words back.
        #[unsafe(method_id(undoManager))]
        fn undo_manager(&self) -> Option<Retained<AnyObject>> {
            match SECRET.get() {
                true => None,
                // SAFETY: UIResponder's own method.
                false => unsafe { msg_send![super(self), undoManager] },
            }
        }
    }
);

impl TextView {
    fn caret(&self) -> CGRect {
        let bounds = self.bounds();
        CGRect::new(bounds.origin, CGSize::new(1.0, bounds.size.height))
    }
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and this has no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RustTalkTextViewDelegate"]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    // UIKit calls these on the main thread.
    impl Delegate {
        /// Return is Enter for egui (send, or a new line), not text.
        #[unsafe(method(textView:shouldChangeTextInRange:replacementText:))]
        fn should_change(&self, view: &UITextView, _range: NSRange, text: &NSString) -> Bool {
            if is_return(&units(text)) {
                queue(view, Pending::Key(Key::Enter));
                return Bool::NO;
            }
            Bool::YES
        }

        #[unsafe(method(textViewDidChange:))]
        fn did_change(&self, _view: &UITextView) {
            repaint();
        }

        #[unsafe(method(textViewDidChangeSelection:))]
        fn did_change_selection(&self, _view: &UITextView) {
            repaint();
        }
    }
);

fn queue(view: &UITextView, action: Pending) {
    let before = read(view);
    PENDING.with_borrow_mut(|pending| pending.push_back((before, action)));
    repaint();
}

fn repaint() {
    CTX.with(|ctx| {
        if let Some(ctx) = ctx.get() {
            ctx.request_repaint();
        }
    });
}

/// The hidden text view, made once the key window is there.
fn view() -> Option<Retained<TextView>> {
    VIEW.with(|cell| {
        if let Some((view, _)) = cell.get() {
            return Some(view.clone());
        }
        let mtm = MainThreadMarker::new()?;
        let window = super::key_window()?;
        let this = TextView::alloc(mtm).set_ivars(());
        let frame = CGRect::new(CGPoint::ZERO, CGSize::new(1.0, 1.0));
        // SAFETY: UITextView's initializer.
        let view: Retained<TextView> = unsafe { msg_send![super(this), initWithFrame: frame] };
        let clear = UIColor::clearColor();
        view.setBackgroundColor(Some(&clear));
        view.setTextColor(Some(&clear));
        // SAFETY: a plain colour, on the main thread.
        unsafe { view.setTintColor(Some(&clear)) };
        view.setTextContainerInset(UIEdgeInsets {
            top: 0.0,
            left: 0.0,
            bottom: 0.0,
            right: 0.0,
        });
        let this = Delegate::alloc(mtm).set_ivars(());
        // SAFETY: NSObject's init.
        let delegate: Retained<Delegate> = unsafe { msg_send![super(this), init] };
        // SAFETY: UIKit's properties, with the types they take; the delegate stays
        // in `VIEW` for as long as the view.
        unsafe {
            let _: () = msg_send![&*view, setDelegate: &*delegate];
            // VoiceOver reads egui's fields, never this view.
            let _: () = msg_send![&*view, setIsAccessibilityElement: false];
            let _: () = msg_send![&*view, setAccessibilityElementsHidden: true];
        }
        set_traits(&view, Kind::Normal);
        window.addSubview(&view);
        forward_first_responder();
        let _ = cell.set((view.clone(), delegate));
        Some(view)
    })
}

/// winit's view becomes the first responder for `set_ime_allowed(true)` (and
/// `show_keyboard`), and resigns for `false`: once, give it methods that pass that
/// on to the text view, so the keyboard types there.
fn forward_first_responder() {
    let Some(class) = AnyClass::get(c"WinitUIView") else {
        tracing::warn!("no WinitUIView: the keyboard types into winit's view");
        return;
    };
    let become_: Responder = become_first_responder;
    let resign: Responder = resign_first_responder;
    for (selector, method) in [
        (sel!(becomeFirstResponder), become_),
        (sel!(resignFirstResponder), resign),
    ] {
        // SAFETY: `- (BOOL)method` with that signature, added to winit's own class
        // (which inherits both from UIResponder and doesn't override them).
        let added = unsafe {
            let imp = std::mem::transmute::<Responder, Imp>(method);
            objc2::ffi::class_addMethod(
                (class as *const AnyClass).cast_mut(),
                selector,
                imp,
                c"B@:".as_ptr(),
            )
        };
        if !added.as_bool() {
            tracing::warn!(?selector, "forwarding the keyboard failed");
        }
    }
}

type Responder = extern "C-unwind" fn(&AnyObject, Sel) -> Bool;

extern "C-unwind" fn become_first_responder(this: &AnyObject, _: Sel) -> Bool {
    if let Some((view, _)) = VIEW.with(|cell| cell.get().cloned()) {
        return Bool::new(view.becomeFirstResponder());
    }
    // SAFETY: UIView's own method.
    unsafe { msg_send![super(this, objc2::class!(UIView)), becomeFirstResponder] }
}

extern "C-unwind" fn resign_first_responder(this: &AnyObject, _: Sel) -> Bool {
    if let Some((view, _)) = VIEW.with(|cell| cell.get().cloned())
        && view.isFirstResponder()
    {
        return Bool::new(view.resignFirstResponder());
    }
    // SAFETY: UIView's own method.
    unsafe { msg_send![super(this, objc2::class!(UIView)), resignFirstResponder] }
}

/// Bring the keyboard back for a tap on the focused field, if it was put away.
pub fn show_keyboard() {
    if let Some(view) = view()
        && !view.isFirstResponder()
    {
        let _ = view.becomeFirstResponder();
    }
}

/// An NSString's UTF-16 units, wiped when dropped.
fn units(text: &NSString) -> Zeroizing<Vec<u16>> {
    let len = text.length();
    let mut units = Zeroizing::new(vec![0u16; len]);
    if len > 0 {
        // SAFETY: room for `len` units, the whole string.
        unsafe {
            text.getCharacters_range(NonNull::from(&mut units[..]).cast(), NSRange::new(0, len))
        };
    }
    units
}

/// The view's selection in UTF-16 units.
// `selectedRanges` replaces this from iOS 18 only; one range is all there is here.
#[expect(deprecated)]
fn selection(view: &UITextView) -> (usize, usize) {
    let range = view.selectedRange();
    (range.location, range.location.saturating_add(range.length))
}

fn read(view: &UITextView) -> Buffer {
    Buffer::from_utf16(&units(&view.text()), selection(view))
}

/// Start the view's text over, ending any composing, with no undo history.
#[expect(deprecated)]
fn write(view: &TextView, buffer: &Buffer) {
    let (units, (a, b)) = buffer.to_utf16();
    view.unmarkText();
    // SAFETY: `units.len()` units from `units`.
    let text = unsafe {
        NSString::initWithCharacters_length(
            NSString::alloc(),
            NonNull::from(&units[..]).cast(),
            units.len(),
        )
    };
    view.setText(Some(&text));
    view.setSelectedRange(NSRange::new(a, b - a));
    // SAFETY: UIResponder's undo manager (the view's own, or none), main thread.
    unsafe {
        let undo: Option<Retained<AnyObject>> = msg_send![view, undoManager];
        if let Some(undo) = undo {
            let _: () = msg_send![&*undo, removeAllActions];
        }
    }
}

/// Suggestions, autocorrect and spell check for normal fields; none of them, and
/// no learning, for recovery words and passwords. Both secrets are secure entry,
/// so third-party keyboards never see them (iOS swaps in its own).
fn set_traits(view: &TextView, kind: Kind) {
    let normal = kind == Kind::Normal;
    let (autocorrect, spelling, capitals, quotes, dashes, spacing) = match normal {
        true => (
            UITextAutocorrectionType::Yes,
            UITextSpellCheckingType::Yes,
            UITextAutocapitalizationType::Sentences,
            UITextSmartQuotesType::Default,
            UITextSmartDashesType::Default,
            UITextSmartInsertDeleteType::Default,
        ),
        false => (
            UITextAutocorrectionType::No,
            UITextSpellCheckingType::No,
            UITextAutocapitalizationType::None,
            UITextSmartQuotesType::No,
            UITextSmartDashesType::No,
            UITextSmartInsertDeleteType::No,
        ),
    };
    view.setAutocorrectionType(autocorrect);
    view.setSpellCheckingType(spelling);
    view.setAutocapitalizationType(capitals);
    view.setSmartQuotesType(quotes);
    view.setSmartDashesType(dashes);
    view.setSmartInsertDeleteType(spacing);
    let secure_changed = view.isSecureTextEntry() == normal;
    view.setSecureTextEntry(!normal);
    SECRET.set(!normal);
    if view.isFirstResponder() {
        if secure_changed {
            // Only a new first responder surely swaps a third-party keyboard and
            // its suggestions for the system's secure one (and back).
            let _ = view.resignFirstResponder();
            let _ = view.becomeFirstResponder();
        } else {
            // The keyboard is up: it reads the new traits now.
            view.reloadInputViews();
        }
    }
}

/// From `ios::input`, before egui sees the frame's input: what the keyboard typed
/// since the last frame. A pending key or paste goes after what was typed before
/// it; what came after it waits for the next frame, after egui handled it.
pub fn input(ctx: &Context, events: &mut Vec<Event>) {
    CTX.with(|cell| {
        cell.get_or_init(|| ctx.clone());
    });
    let Some(view) = view() else { return };
    STATE.with_borrow_mut(|state| {
        // Focus moves are handled at the frame end (`frame_end`).
        let focused = ctx.memory(|memory| memory.focused());
        let field = focused
            .filter(|_| ctx.egui_wants_keyboard_input())
            .filter(|_| focused == state.focus.focused);
        let more = PENDING.with_borrow_mut(|pending| {
            typing(
                ctx,
                &mut state.bridge,
                field,
                &mut state.carried,
                pending,
                || read(&view),
                events,
            )
        });
        if more {
            ctx.request_repaint();
        }
    });
}

/// From `ios::frame`, at the end of the frame: wipe the typed text egui got, set
/// the keyboard up for the focused field, and put the view at its cursor.
pub fn frame_end(ctx: &Context, offset: eframe::egui::Vec2) {
    ctx.input_mut(|input| {
        wipe_text(&mut input.events);
        wipe_text(&mut input.raw.events);
    });
    // egui runs this pass again (a tap on the focused field): only that one counts.
    if ctx.will_discard() {
        return;
    }
    let Some(view) = view() else { return };
    let ime = ctx.output(|output| output.ime);
    let focused = ctx.memory(|memory| memory.focused());
    let private = focused.is_some_and(|field| crate::ui::is_private(ctx, field));
    let kind = ime.map(|ime| match ime.purpose {
        IMEPurpose::Password => Kind::Password,
        _ if private => Kind::Private,
        _ => Kind::Normal,
    });
    STATE.with_borrow_mut(|state| {
        let (steps, moved) = state.focus.frame_end(focused, kind);
        if moved {
            // Forget the last field's text at once (also a secret's), keeping what
            // the new field shared, and start over for it.
            forget(ctx, &view, state, focused);
        }
        for step in steps {
            match step {
                Step::Settings(kind) => set_traits(&view, kind),
                // `forget` emptied the view; iOS has no action key count.
                Step::Wipe | Step::CountActions => {}
            }
        }
        restart(ctx, &view, state, focused.filter(|_| ime.is_some()));
    });
    if let Some(ime) = ime {
        place(&view, ime.cursor_rect, offset, ctx.zoom_factor());
    }
}

fn forget(ctx: &Context, view: &TextView, state: &mut State, focused: Option<Id>) {
    state.bridge = Bridge::default();
    forget_shared(ctx, focused);
    state.start = true;
    state.on_focus = true;
    state.waited = 0;
    state.carried.clear();
    PENDING.with_borrow_mut(VecDeque::clear);
    write(view, &Buffer::default());
}

/// At the frame end, before UIKit can type again: start the view over for the
/// field with focus (`field`) if focus, its cursor or its text (sending empties
/// it) changed other than through the view. Text typed that the field hasn't had
/// yet (after a pending key) is kept, in order around the pending keys.
fn restart(ctx: &Context, view: &TextView, state: &mut State, field: Option<Id>) {
    let Some(field) = field else { return };
    let Some(cursor) = cursor(ctx, field) else {
        return;
    };
    if !state.start && state.bridge.in_step(ctx, field, cursor) {
        return;
    }
    // A field shares itself from its first frame with focus. Until then the
    // (empty) view stands for its cursor, so nothing typed meanwhile is lost.
    if state.start && !has_shared(ctx, field) && state.waited < SHARE_WAIT {
        state.waited += 1;
        if !state.bridge.follows(cursor) {
            state.bridge.start(cursor, Seed::default());
            write(view, state.bridge.buffer());
        }
        ctx.request_repaint();
        return;
    }
    let live = read(view);
    let on_focus = std::mem::take(&mut state.on_focus);
    let keyboard = PENDING.with_borrow_mut(|pending| {
        restart_typing(
            ctx,
            &mut state.bridge,
            field,
            on_focus,
            pending,
            &live,
            &mut state.carried,
        )
    });
    state.start = false;
    write(view, &keyboard);
    ctx.request_repaint();
}

/// Put the view on egui's cursor (`offset`: where egui's screen starts, in egui
/// points), in the window's points.
fn place(view: &TextView, cursor: Rect, offset: eframe::egui::Vec2, zoom: f32) {
    let top = (cursor.min + offset) * zoom;
    let frame = CGRect::new(
        CGPoint::new(f64::from(top.x), f64::from(top.y)),
        CGSize::new(1.0, f64::from((cursor.height() * zoom).max(1.0))),
    );
    if view.frame() != frame {
        view.setFrame(frame);
    }
}
