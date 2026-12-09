//! The text the on-screen keyboard edits, kept in step with the focused egui
//! field, for Android (`android`) and iOS (`ios::text_view`).
//!
//! The keyboard edits a text buffer of its own. The buffer holds a stretch of the
//! focused egui field around its cursor (nothing for secrets), so the keyboard can
//! delete and correct what is there; each change the keyboard makes to it becomes
//! the same change, at the same place, in the field. Moving the cursor in the field
//! starts the buffer over there.

use std::collections::VecDeque;

use eframe::egui::{
    Context, Event, Id, Key, Modifiers,
    text::{CCursor, CCursorRange},
    text_edit::TextEditState,
};
use zeroize::{Zeroize, Zeroizing};

/// Characters of the field on each side of the cursor that the buffer holds.
const CONTEXT: usize = 100;
/// The most characters a buffer starts with (at most 2 UTF-16 units each), well
/// under Android's `MAX_TYPED`; a longer selection starts with an empty buffer instead.
const MAX_SEED: usize = 1000;

/// The keyboard's buffer: its text, and the selection in characters (sorted).
#[derive(Clone, Default, PartialEq)]
pub struct Buffer {
    pub text: Zeroizing<String>,
    pub selection: (usize, usize),
}

impl Buffer {
    /// From UTF-16, with the selection in UTF-16 units as Java and UIKit count them
    /// (past the end is the end). Every copy of the text is wiped when dropped.
    pub fn from_utf16(units: &[u16], selection: (usize, usize)) -> Self {
        // Room for the longest result, so the string never moves and leaves a copy.
        let mut text = Zeroizing::new(String::with_capacity(units.len() * 3));
        let mut starts = Vec::with_capacity(units.len());
        let mut unit = 0;
        for c in char::decode_utf16(units.iter().copied()) {
            let c = c.unwrap_or(char::REPLACEMENT_CHARACTER);
            starts.push(unit);
            unit += c.len_utf16();
            text.push(c);
        }
        let at = |offset: usize| starts.partition_point(|&s| s < offset);
        let (a, b) = (at(selection.0), at(selection.1));
        Self {
            text,
            selection: (a.min(b), a.max(b)),
        }
    }

    /// This buffer after typing `text` over its selection; the same buffer, with
    /// its selection, when there is nothing to type.
    pub fn typed(&self, text: &str) -> Self {
        if text.is_empty() {
            return self.clone();
        }
        let (from, to) = self.selection;
        let mut typed = Zeroizing::new(String::with_capacity(self.text.len() + text.len()));
        typed.extend(self.text.chars().take(from));
        typed.push_str(text);
        typed.extend(self.text.chars().skip(to));
        let at = from + text.chars().count();
        Self {
            text: typed,
            selection: (at, at),
        }
    }

    /// To UTF-16, with the selection in UTF-16 units.
    pub fn to_utf16(&self) -> (Zeroizing<Vec<u16>>, (usize, usize)) {
        // Never more units than UTF-8 bytes, so the vector never moves either.
        let mut units = Zeroizing::new(Vec::with_capacity(self.text.len()));
        let mut selection = (None, None);
        for (index, c) in self.text.chars().enumerate() {
            if index == self.selection.0 {
                selection.0 = Some(units.len());
            }
            if index == self.selection.1 {
                selection.1 = Some(units.len());
            }
            let mut pair = [0; 2];
            units.extend_from_slice(c.encode_utf16(&mut pair));
        }
        let end = units.len();
        (
            units,
            (selection.0.unwrap_or(end), selection.1.unwrap_or(end)),
        )
    }
}

/// Whether the keyboard typed just a newline: its Return key, which is Enter for
/// egui. A newline inside longer text (a paste) stays text.
pub fn is_return(units: &[u16]) -> bool {
    units == [u16::from(b'\n')]
}

/// The field's text around its cursor, which the buffer starts with.
#[derive(Clone, Default, PartialEq)]
pub struct Seed {
    pub text: Zeroizing<String>,
    /// Where `text` starts in the field, in characters.
    pub start: usize,
}

impl Seed {
    /// Up to `CONTEXT` characters each side of `cursor`, at most `MAX_SEED` in
    /// all; empty for a longer selection. Never for a secret field.
    pub fn around(text: &str, cursor: (usize, usize)) -> Self {
        let len = text.chars().count();
        let (from, to) = (cursor.0.min(len), cursor.1.min(len));
        let Some(room) = MAX_SEED.checked_sub(to - from) else {
            return Self::default();
        };
        let context = CONTEXT.min(room / 2);
        let start = from.saturating_sub(context);
        let end = (to + context).min(len);
        let mut seed = Zeroizing::new(String::with_capacity((end - start) * 4));
        seed.extend(text.chars().skip(start).take(end - start));
        Self { text: seed, start }
    }
}

/// What the focused field shares with the keyboard (see `share_field`).
#[derive(Clone)]
struct SharedField {
    field: Id,
    cursor: (usize, usize),
    /// Characters in the field.
    len: usize,
    secret: bool,
    /// Empty for a secret.
    seed: Seed,
}

fn shared_id() -> Id {
    Id::unique("keyboard field")
}

/// The focused field shares its cursor and length, and unless it is `secret` its
/// text around the cursor (`ui::share_with_keyboard`). Being secret is known before
/// any text is looked at, so a secret never reaches the keyboard.
pub fn share_field(
    ctx: &Context,
    field: Id,
    text: &str,
    cursor: Option<CCursorRange>,
    secret: bool,
) {
    let Some(cursor) = cursor.map(sorted) else {
        return;
    };
    let seed = match secret {
        true => Seed::default(),
        false => Seed::around(text, cursor),
    };
    let len = text.chars().count();
    let shared = SharedField {
        field,
        cursor,
        len,
        secret,
        seed,
    };
    ctx.data_mut(|data| data.insert_temp(shared_id(), shared));
}

/// Whether `field` shared itself.
#[cfg(any(target_os = "android", target_os = "ios"))]
pub fn has_shared(ctx: &Context, field: Id) -> bool {
    ctx.data(|data| data.get_temp::<SharedField>(shared_id()))
        .is_some_and(|shared| shared.field == field)
}

/// Forget what the last field shared, unless it is `keep` (the newly focused one).
#[cfg(any(target_os = "android", target_os = "ios"))]
pub fn forget_shared(ctx: &Context, keep: Option<Id>) {
    if !keep.is_some_and(|field| has_shared(ctx, field)) {
        ctx.data_mut(|data| data.remove::<SharedField>(shared_id()));
    }
}

/// Start the buffer over for `field`, and where the field's cursor goes. A
/// normal field's buffer starts with its text around the cursor; a secret field's
/// starts empty, and on focus with the cursor at the end, as Android password
/// fields do (Backspace deletes from the end).
pub fn start(
    ctx: &Context,
    bridge: &mut Bridge,
    field: Id,
    cursor: (usize, usize),
    on_focus: bool,
) -> (usize, usize) {
    let shared = ctx
        .data(|data| data.get_temp::<SharedField>(shared_id()))
        .filter(|shared| shared.field == field);
    let (cursor, seed) = match shared {
        Some(shared) if shared.secret && on_focus => ((shared.len, shared.len), Seed::default()),
        Some(shared) if !shared.secret && shared.cursor == cursor => (cursor, shared.seed),
        _ => (cursor, Seed::default()),
    };
    bridge.start(cursor, seed);
    cursor
}

/// Turns changes of the keyboard's buffer into the same changes of the focused field.
#[derive(Default)]
pub struct Bridge {
    /// The buffer as last applied.
    last: Buffer,
    /// Where the buffer starts in the field, and how many of the field's characters
    /// it stands for (with an empty buffer: the selection its first change replaces).
    anchor: usize,
    region: usize,
    /// The field's cursor after the last change.
    expected: Option<(usize, usize)>,
}

/// What [`Bridge::update`] asks for.
#[derive(Debug, Default, PartialEq)]
pub struct Change {
    /// Put the field's cursor here before this frame's events.
    pub cursor: Option<(usize, usize)>,
    /// Start the buffer over at the field's cursor.
    pub restart: bool,
}

impl Bridge {
    /// Start the buffer over with `seed`, if it holds the cursor; empty otherwise.
    pub fn start(&mut self, cursor: (usize, usize), seed: Seed) {
        let len = seed.text.chars().count();
        *self = match seed.start <= cursor.0 && cursor.1 <= seed.start + len {
            true => Self {
                last: Buffer {
                    selection: (cursor.0 - seed.start, cursor.1 - seed.start),
                    text: seed.text,
                },
                anchor: seed.start,
                region: len,
                expected: Some(cursor),
            },
            false => Self {
                anchor: cursor.0,
                region: cursor.1 - cursor.0,
                expected: Some(cursor),
                ..Self::default()
            },
        };
    }

    /// What the keyboard's buffer should hold now.
    pub fn buffer(&self) -> &Buffer {
        &self.last
    }

    pub fn update(
        &mut self,
        cursor: (usize, usize),
        buffer: &Buffer,
        events: &mut Vec<Event>,
    ) -> Change {
        if self.expected != Some(cursor) {
            // The cursor moved in the field: a tap, a key, or the app set the text.
            return Change {
                restart: true,
                ..Change::default()
            };
        }
        if buffer.text == self.last.text {
            if buffer.selection == self.last.selection {
                return Change::default();
            }
            let at = |c: usize| self.anchor + c.min(self.region);
            let cursor = (at(buffer.selection.0), at(buffer.selection.1));
            self.last.selection = buffer.selection;
            self.expected = Some(cursor);
            return Change {
                cursor: Some(cursor),
                restart: false,
            };
        }
        let new = &*buffer.text;
        let new_len = new.chars().count();
        let (prefix, suffix) = diff(&self.last.text, new);
        let start = self.anchor + prefix;
        let end = (self.anchor + self.region)
            .saturating_sub(suffix)
            .max(start);
        let added = new_len - prefix - suffix;
        let inserted: String = new.chars().skip(prefix).take(added).collect();
        if inserted.contains('\n') {
            // Newlines are text (egui drops a lone one as `Text`); only the
            // keyboard's action key is Enter.
            events.push(Event::Paste(inserted));
        } else if !inserted.is_empty() {
            events.push(Event::Text(inserted));
        } else if start < end {
            events.push(Event::Key {
                key: Key::Delete,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            });
        }
        self.region = new_len;
        self.last.text = buffer.text.clone();
        // Where the field's cursor ends up; a different selection follows next frame.
        self.last.selection = (prefix + added, prefix + added);
        self.expected = Some((start + added, start + added));
        Change {
            cursor: Some((start, end)),
            restart: false,
        }
    }
}

impl Bridge {
    /// The keyboard deleted `count` characters before its buffer's start, where
    /// the field has text the buffer doesn't (all of it for a secret): Backspace
    /// for each. When the buffer starts at the field's cursor, it moves back with
    /// it and stays in step; otherwise the moved cursor starts it over.
    pub fn delete_before(&mut self, count: usize, events: &mut Vec<Event>) {
        let Some((from, to)) = self.expected else {
            return;
        };
        // Backspace before the field's start does nothing.
        for _ in 0..count.min(to) {
            events.push(Event::Key {
                key: Key::Backspace,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            });
        }
        if from == to && from == self.anchor {
            self.anchor -= count.min(from);
            self.expected = Some((self.anchor, self.anchor));
        }
    }

    /// Whether the field's cursor is where the last change left it, so the
    /// buffer still stands for the text around it.
    pub fn follows(&self, cursor: (usize, usize)) -> bool {
        self.expected == Some(cursor)
    }

    /// Whether the buffer still stands for the field: its cursor is where the
    /// last change left it, and the text it shared (`share_field`) is what the
    /// buffer says is there. Not so when the app changed the text itself (sending
    /// empties the draft, also with the cursor at the start).
    pub fn in_step(&self, ctx: &Context, field: Id, cursor: (usize, usize)) -> bool {
        if !self.follows(cursor) {
            return false;
        }
        let Some(shared) = ctx
            .data(|data| data.get_temp::<SharedField>(shared_id()))
            .filter(|shared| shared.field == field)
        else {
            return true;
        };
        let end = self.anchor + self.region;
        if end > shared.len || shared.cursor != cursor {
            return false;
        }
        // Where the field's shared text and the buffer overlap, they agree.
        let seed: Zeroizing<Vec<char>> = Zeroizing::new(shared.seed.text.chars().collect());
        let from = self.anchor.max(shared.seed.start);
        let to = end.min(shared.seed.start + seed.len());
        (from..to)
            .zip(self.last.text.chars().skip(from - self.anchor))
            .all(|(at, c)| seed[at - shared.seed.start] == c)
    }

    /// What `buffer` added to the buffer as last applied: typed text the field
    /// hasn't had yet.
    pub fn typed_since(&self, buffer: &Buffer) -> Zeroizing<String> {
        typed_between(&self.last, buffer)
    }
}

/// What `new` added to `old`.
fn typed_between(old: &Buffer, new: &Buffer) -> Zeroizing<String> {
    let (prefix, suffix) = diff(&old.text, &new.text);
    let added = new.text.chars().count() - prefix - suffix;
    let mut typed = Zeroizing::new(String::with_capacity(new.text.len()));
    typed.extend(new.text.chars().skip(prefix).take(added));
    typed
}

/// Characters `old` and `new` share at the start and (not overlapping) at the end.
fn diff(old: &str, new: &str) -> (usize, usize) {
    let (old_len, new_len) = (old.chars().count(), new.chars().count());
    let same = |(a, b): &(char, char)| a == b;
    let prefix = old.chars().zip(new.chars()).take_while(same).count();
    let suffix = (old
        .chars()
        .rev()
        .zip(new.chars().rev())
        .take_while(same)
        .count())
    .min(old_len.min(new_len) - prefix);
    (prefix, suffix)
}

/// Start the buffer over (`start`), keeping what the keyboard typed that the
/// field hasn't had yet. `pending` holds the keyboard's buffer just before each
/// key or paste still waiting, `live` the buffer now. What was typed before the
/// first goes into the new buffer at its cursor, and to the field as `events`;
/// each `pending` buffer is rebased onto the new one, so what was typed between
/// two of them stays between them. Returns where the field's cursor goes and
/// what the keyboard's buffer should hold.
#[expect(
    clippy::too_many_arguments,
    reason = "`start`'s, plus the keyboard's buffers"
)]
pub fn start_keeping(
    ctx: &Context,
    bridge: &mut Bridge,
    field: Id,
    cursor: (usize, usize),
    on_focus: bool,
    pending: &mut [Buffer],
    live: &Buffer,
    events: &mut Vec<Event>,
) -> ((usize, usize), Buffer) {
    let mut previous = pending.first().unwrap_or(live).clone();
    let typed = bridge.typed_since(&previous);
    let mut at = start(ctx, bridge, field, cursor, on_focus);
    if !typed.is_empty() {
        let buffer = bridge.buffer().typed(&typed);
        at = bridge.update(at, &buffer, events).cursor.unwrap_or(at);
    }
    let mut rebased = bridge.buffer().clone();
    for before in pending.iter_mut() {
        rebased = rebased.typed(&typed_between(&previous, before));
        previous = std::mem::replace(before, rebased.clone());
    }
    let keyboard = rebased.typed(&typed_between(&previous, live));
    (at, keyboard)
}

/// A key or paste egui gets as such, not as typing (iOS: Return, a Backspace
/// with nothing before the keyboard's caret, a paste).
pub enum Pending {
    Key(Key),
    Paste(Zeroizing<String>),
}

/// Keys and pastes waiting, each with the keyboard's buffer just before it.
pub type Queue = VecDeque<(Buffer, Pending)>;

/// Before a frame: what the keyboard did since the last one, as `events` for the
/// focused `field` (if it takes the keyboard's typing). Text a restart `carried`
/// goes first and alone: until egui applied it, the field's cursor isn't where
/// the bridge expects it. Otherwise the first pending key or paste, after what
/// was typed before it; what came after it waits for the next frame, after egui
/// handled it. `live` is the keyboard's buffer now. True when another frame is
/// needed.
pub fn typing(
    ctx: &Context,
    bridge: &mut Bridge,
    field: Option<Id>,
    carried: &mut Vec<Event>,
    pending: &mut Queue,
    live: impl FnOnce() -> Buffer,
    events: &mut Vec<Event>,
) -> bool {
    if !carried.is_empty() {
        events.append(carried);
        return true;
    }
    let Some((before, action)) = pending.pop_front() else {
        follow(ctx, bridge, field, &live(), events);
        return false;
    };
    follow(ctx, bridge, field, &before, events);
    match action {
        Pending::Key(key) => {
            for pressed in [true, false] {
                events.push(Event::Key {
                    key,
                    physical_key: None,
                    pressed,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                });
            }
        }
        Pending::Paste(text) => events.push(Event::Paste(text.to_string())),
    }
    true
}

/// The keyboard's `buffer` as changes of `field`. A restart (the cursor moved)
/// happens at the frame end (`restart_typing`), which keeps the edits.
fn follow(
    ctx: &Context,
    bridge: &mut Bridge,
    field: Option<Id>,
    buffer: &Buffer,
    events: &mut Vec<Event>,
) {
    let Some((field, cursor)) = field.and_then(|field| Some((field, cursor(ctx, field)?))) else {
        return;
    };
    if let Some(range) = bridge.update(cursor, buffer, events).cursor {
        set_cursor(ctx, field, range);
    }
}

/// `start_keeping` with the waiting keys and pastes, whose buffers it rebases,
/// and the field's cursor set. Returns what the keyboard's buffer should hold.
pub fn restart_typing(
    ctx: &Context,
    bridge: &mut Bridge,
    field: Id,
    on_focus: bool,
    pending: &mut Queue,
    live: &Buffer,
    carried: &mut Vec<Event>,
) -> Buffer {
    let Some(cursor) = cursor(ctx, field) else {
        return live.clone();
    };
    let mut befores: Vec<Buffer> = pending.iter().map(|(before, _)| before.clone()).collect();
    let (at, keyboard) = start_keeping(
        ctx,
        bridge,
        field,
        cursor,
        on_focus,
        &mut befores,
        live,
        carried,
    );
    for ((before, _), rebased) in pending.iter_mut().zip(befores) {
        *before = rebased;
    }
    if at != cursor {
        set_cursor(ctx, field, at);
    }
    keyboard
}

/// Wipe typed text from events egui is done with.
pub fn wipe_text(events: &mut [Event]) {
    for event in events {
        if let Event::Text(text) | Event::Paste(text) = event {
            text.zeroize();
        }
    }
}

/// The field's cursor or selection, in characters (sorted).
pub fn cursor(ctx: &Context, field: Id) -> Option<(usize, usize)> {
    let range = TextEditState::load(ctx, field)?.cursor.char_range()?;
    Some(sorted(range))
}

fn sorted(range: CCursorRange) -> (usize, usize) {
    let [a, b] = range.sorted_cursors();
    (a.index.0, b.index.0)
}

pub fn set_cursor(ctx: &Context, field: Id, (a, b): (usize, usize)) {
    if let Some(mut state) = TextEditState::load(ctx, field) {
        let range = CCursorRange::two(CCursor::new(a), CCursor::new(b));
        state.cursor.set_char_range(Some(range));
        state.store(ctx, field);
    }
}

/// What the keyboard is set up for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Normal,
    /// Recovery words: shown, but no suggestions and no learning.
    Private,
    Password,
}

/// A step of the Java-thread job at the end of a frame.
#[derive(Debug, PartialEq)]
pub enum Step {
    /// Overwrite the buffer a secret field used, then empty it.
    Wipe,
    /// Set the keyboard type (and the length cap it clears).
    Settings(Kind),
    /// Count the keyboard's Done presses (and Android's deletions before the
    /// buffer) afresh: later ones belong to the new field.
    CountActions,
}

/// Focus and keyboard type across frames. Both are decided at the end of a frame,
/// so leaving a secret field and setting up the next field's keyboard are one job
/// in that order: a keyboard that reconnects in between can't read the secret
/// with learning on.
#[derive(Default)]
pub struct Focus {
    pub focused: Option<Id>,
    kind: Option<Kind>,
    /// A secret field had focus since the buffer was last wiped.
    secret: bool,
}

impl Focus {
    /// `focused` at the end of a frame, and the kind of the field there if it
    /// wants text. The steps to run, in order, and whether focus moved.
    pub fn frame_end(&mut self, focused: Option<Id>, kind: Option<Kind>) -> (Vec<Step>, bool) {
        let mut steps = Vec::new();
        let moved = focused != self.focused;
        if moved {
            self.focused = focused;
            if std::mem::take(&mut self.secret) {
                steps.push(Step::Wipe);
            }
            steps.push(Step::CountActions);
        }
        if let Some(kind) = kind {
            self.secret |= kind != Kind::Normal;
            if self.kind != Some(kind) {
                self.kind = Some(kind);
                steps.push(Step::Settings(kind));
            }
        }
        (steps, moved)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use eframe::egui::{RawInput, TextEdit};

    const FIELD: &str = "field";

    /// A focused egui field and the bridge in front of it.
    pub struct Field {
        pub ctx: Context,
        pub text: String,
        multiline: bool,
        pub bridge: Bridge,
    }

    impl Field {
        /// The buffer starts with the field's text around the cursor, as on a phone.
        pub fn new(text: &str, multiline: bool, cursor: (usize, usize)) -> Self {
            let mut field = Self {
                ctx: Context::default(),
                text: text.to_owned(),
                multiline,
                bridge: Bridge::default(),
            };
            field
                .ctx
                .memory_mut(|memory| memory.request_focus(Id::unique(FIELD)));
            field.frame(Vec::new());
            set_cursor(&field.ctx, Id::unique(FIELD), cursor);
            field.frame(Vec::new());
            let seed = Seed::around(&field.text, field.cursor());
            field.bridge.start(field.cursor(), seed);
            field
        }

        pub fn frame(&mut self, events: Vec<Event>) {
            let input = RawInput {
                events,
                ..RawInput::default()
            };
            let (text, multiline) = (&mut self.text, self.multiline);
            let mut output = self.ctx.run_ui(input, |ui| {
                let edit = match multiline {
                    true => TextEdit::multiline(text),
                    false => TextEdit::singleline(text),
                };
                let output = edit.id(Id::unique(FIELD)).show(ui);
                if output.response.has_focus() {
                    let (text, cursor) = (output.galley.text(), output.cursor_range);
                    share_field(ui.ctx(), Id::unique(FIELD), text, cursor, false);
                }
            });
            output.textures_delta.clear();
        }

        pub fn cursor(&self) -> (usize, usize) {
            cursor(&self.ctx, Id::unique(FIELD)).unwrap()
        }

        /// The keyboard's buffer is now `text`, selection in characters.
        pub fn keyboard(&mut self, text: &str, selection: (usize, usize)) -> Change {
            let buffer = Buffer {
                text: Zeroizing::new(text.to_owned()),
                selection,
            };
            let mut events = Vec::new();
            let change = self.bridge.update(self.cursor(), &buffer, &mut events);
            if let Some(range) = change.cursor {
                set_cursor(&self.ctx, Id::unique(FIELD), range);
            }
            self.frame(events);
            change
        }
    }

    #[test]
    fn typing_into_an_empty_field() {
        let mut field = Field::new("", false, (0, 0));
        field.keyboard("h", (1, 1));
        field.keyboard("hi", (2, 2));
        assert_eq!(field.text, "hi");
        assert_eq!(field.cursor(), (2, 2));
    }

    #[test]
    fn the_buffer_starts_with_the_text_around_the_cursor() {
        let mut field = Field::new("hello world", false, (3, 3));
        assert_eq!(&*field.bridge.buffer().text, "hello world");
        assert_eq!(field.bridge.buffer().selection, (3, 3));
        // Backspace right after tapping into the word. Which "l" went is
        // ambiguous; the keyboard's cursor follows next frame.
        field.keyboard("helo world", (2, 2));
        assert_eq!(field.text, "helo world");
        field.keyboard("helo world", (2, 2));
        assert_eq!(field.cursor(), (2, 2));
    }

    #[test]
    fn composing_in_the_middle_keeps_the_text_after_it() {
        // "a|b": Japanese input composes にほん between them, then converts it.
        let mut field = Field::new("ab", false, (1, 1));
        field.keyboard("aにb", (2, 2));
        field.keyboard("aにほんb", (4, 4));
        field.keyboard("a日本b", (3, 3));
        assert_eq!(field.text, "a日本b");
        assert_eq!(field.cursor(), (3, 3));
    }

    #[test]
    fn an_emoji_before_the_change_counts_as_one_character() {
        let mut field = Field::new("😀ab", false, (2, 2));
        field.keyboard("😀axb", (3, 3));
        field.keyboard("😀axyb", (4, 4));
        assert_eq!(field.text, "😀axyb");
        assert_eq!(field.cursor(), (4, 4));
    }

    #[test]
    fn typing_replaces_the_selection() {
        let mut field = Field::new("hello world", false, (6, 11));
        field.keyboard("hello there", (11, 11));
        assert_eq!(field.text, "hello there");
        assert_eq!(field.cursor(), (11, 11));
    }

    #[test]
    fn an_empty_buffer_stands_for_the_selection() {
        let mut field = Field::new("hello world", false, (6, 11));
        field.bridge.start(field.cursor(), Seed::default());
        field.keyboard("there", (5, 5));
        assert_eq!(field.text, "hello there");
    }

    #[test]
    fn autocorrect_replaces_the_word() {
        let mut field = Field::new("", false, (0, 0));
        field.keyboard("lonly", (5, 5));
        field.keyboard("lonely ", (7, 7));
        assert_eq!(field.text, "lonely ");
    }

    #[test]
    fn deleting_across_the_composed_word() {
        let mut field = Field::new("xy", false, (1, 1));
        field.keyboard("xabcy", (4, 4));
        // The keyboard selects "bc" (its composed part) and deletes it.
        field.keyboard("xabcy", (2, 4));
        assert_eq!(field.cursor(), (2, 4));
        field.keyboard("xay", (2, 2));
        assert_eq!(field.text, "xay");
        assert_eq!(field.cursor(), (2, 2));
    }

    #[test]
    fn newlines_stay_text_even_alone() {
        let mut field = Field::new("", true, (0, 0));
        field.keyboard("a\nb", (3, 3));
        field.keyboard("a\nb\n", (4, 4));
        assert_eq!(field.text, "a\nb\n");
        let mut events = Vec::new();
        let buffer = Buffer {
            text: Zeroizing::new("a\nb\n\n".to_owned()),
            selection: (5, 5),
        };
        field.bridge.update(field.cursor(), &buffer, &mut events);
        assert!(matches!(&events[..], [Event::Paste(text)] if text == "\n"));
    }

    #[test]
    fn moving_the_cursor_in_the_field_starts_over() {
        let mut field = Field::new("abc", false, (3, 3));
        field.keyboard("abcd", (4, 4));
        set_cursor(&field.ctx, Id::unique(FIELD), (0, 0));
        assert!(field.keyboard("abcde", (5, 5)).restart);
        assert_eq!(field.text, "abcd");
    }

    #[test]
    fn seeds_stay_small() {
        let seed = Seed::around(&"a".repeat(300), (150, 150));
        assert_eq!((seed.start, seed.text.len()), (50, 200));
        // A long selection gets less context, and one past the cap none at all.
        let text = "b".repeat(5000);
        let seed = Seed::around(&text, (1000, 1990));
        assert_eq!((seed.start, seed.text.chars().count()), (995, 1000));
        assert!(Seed::around(&text, (0, 4000)) == Seed::default());
    }

    #[test]
    fn leaving_a_secret_field_wipes_before_the_next_keyboard_type() {
        let mut focus = Focus::default();
        let (password, name) = (Id::unique("password"), Id::unique("name"));
        let (steps, moved) = focus.frame_end(Some(password), Some(Kind::Password));
        assert!(moved);
        assert_eq!(steps, [Step::CountActions, Step::Settings(Kind::Password)]);
        assert_eq!(focus.frame_end(Some(password), Some(Kind::Password)).0, []);
        // One frame: focus moves to a normal field, whose type is known already.
        let steps = focus.frame_end(Some(name), Some(Kind::Normal)).0;
        let at = |step: &Step| steps.iter().position(|s| s == step).unwrap();
        assert!(at(&Step::Wipe) < at(&Step::Settings(Kind::Normal)));
        // Normal to normal wipes nothing; a secret left for nothing is wiped.
        assert!(!focus.frame_end(None, None).0.contains(&Step::Wipe));
        focus.frame_end(Some(password), Some(Kind::Password));
        assert_eq!(
            focus.frame_end(None, None).0,
            [Step::Wipe, Step::CountActions]
        );
        // Its type not known yet in the frame focus moves: the wipe still comes first.
        focus.frame_end(Some(password), Some(Kind::Password));
        assert_eq!(
            focus.frame_end(Some(name), None).0,
            [Step::Wipe, Step::CountActions]
        );
        assert_eq!(
            focus.frame_end(Some(name), Some(Kind::Normal)).0,
            [Step::Settings(Kind::Normal)]
        );
        // Recovery words are secret too.
        let words = Id::unique("words");
        focus.frame_end(Some(words), Some(Kind::Private));
        let steps = focus.frame_end(Some(name), Some(Kind::Normal)).0;
        assert_eq!(
            steps,
            [Step::Wipe, Step::CountActions, Step::Settings(Kind::Normal)]
        );
    }

    #[test]
    fn backspace_before_the_buffer_reaches_the_field() {
        // A secret field: the buffer starts empty at the end of its text.
        let mut field = Field::new("hunter2", false, (7, 7));
        field.bridge.start(field.cursor(), Seed::default());
        field.keyboard("x", (1, 1));
        // Backspace three times: the "x" goes from the buffer, then two characters
        // the keyboard never had.
        field.keyboard("", (0, 0));
        let mut events = Vec::new();
        field.bridge.delete_before(2, &mut events);
        field.frame(events);
        assert_eq!(field.text, "hunte");
        // Still in step: typing goes on at the cursor.
        assert!(!field.keyboard("r", (1, 1)).restart);
        assert_eq!(field.text, "hunter");
        assert_eq!(field.cursor(), (6, 6));
    }

    #[test]
    fn backspace_before_the_buffer_stops_at_the_fields_start() {
        let mut field = Field::new("ab", false, (2, 2));
        field.bridge.start(field.cursor(), Seed::default());
        let mut events = Vec::new();
        field.bridge.delete_before(5, &mut events);
        assert_eq!(events.len(), 2);
        field.frame(events);
        assert_eq!(field.text, "");
        assert!(!field.keyboard("c", (1, 1)).restart);
        assert_eq!(field.text, "c");
    }

    #[test]
    fn typed_text_is_wiped_from_events() {
        let mut events = vec![Event::Text("secret".into()), Event::Paste("words".into())];
        wipe_text(&mut events);
        assert!(
            matches!(&events[..], [Event::Text(a), Event::Paste(b)] if a.is_empty() && b.is_empty())
        );
    }

    #[test]
    fn utf16_with_emoji_and_surrogates() {
        // "a😀b": a=0, 😀=1..3 (a surrogate pair), b=3; UIKit counts in units.
        let units: Vec<u16> = "a😀b".encode_utf16().collect();
        let buffer = Buffer::from_utf16(&units, (3, 1));
        assert_eq!(&*buffer.text, "a😀b");
        assert_eq!(buffer.selection, (1, 2));
        let (back, selection) = buffer.to_utf16();
        assert_eq!(&back[..], &units[..]);
        assert_eq!(selection, (1, 3));
        // Past the end is the end; inside a pair is after it.
        assert_eq!(Buffer::from_utf16(&units, (9, 9)).selection, (3, 3));
        assert_eq!(Buffer::from_utf16(&units, (2, 2)).selection, (2, 2));
        // A lone surrogate becomes U+FFFD, one character.
        let lone = Buffer::from_utf16(&[0xd83d, u16::from(b'x')], (2, 2));
        assert_eq!(&*lone.text, "\u{fffd}x");
        assert_eq!(lone.selection, (2, 2));
        assert_eq!(Buffer::default().to_utf16().1, (0, 0));
    }

    #[test]
    fn kana_composed_into_kanji() {
        // Japanese input: marked text grows, then the candidate replaces it.
        let mut field = Field::new("", false, (0, 0));
        field.keyboard("か", (1, 1));
        field.keyboard("かん", (2, 2));
        field.keyboard("かんじ", (3, 3));
        field.keyboard("漢字", (2, 2));
        assert_eq!(field.text, "漢字");
        assert_eq!(field.cursor(), (2, 2));
    }

    #[test]
    fn kana_composed_into_kanji_mid_text() {
        let mut field = Field::new("今日はです", false, (3, 3));
        field.keyboard("今日はかです", (4, 4));
        field.keyboard("今日はかんです", (5, 5));
        field.keyboard("今日はかんじです", (6, 6));
        field.keyboard("今日は漢字です", (5, 5));
        assert_eq!(field.text, "今日は漢字です");
        assert_eq!(field.cursor(), (5, 5));
    }

    #[test]
    fn autocorrect_mid_text() {
        // A space after "lonly" in the middle: the keyboard corrects the word as
        // well. The diff only sees "e" and the space; the cursor follows next frame.
        let mut field = Field::new("I am lonly here", false, (10, 10));
        field.keyboard("I am lonely  here", (12, 12));
        assert_eq!(field.text, "I am lonely  here");
        field.keyboard("I am lonely  here", (12, 12));
        assert_eq!(field.cursor(), (12, 12));
        // Undoing the correction puts the typed word back.
        field.keyboard("I am lonly  here", (11, 11));
        assert_eq!(field.text, "I am lonly  here");
    }

    #[test]
    fn a_dictated_sentence_lands_at_the_cursor() {
        let mut field = Field::new("ab", false, (1, 1));
        let sentence = "this is a long dictated sentence, with punctuation. ".repeat(20);
        let typed = format!("a{sentence}b");
        let at = 1 + sentence.chars().count();
        field.keyboard(&typed, (at, at));
        assert_eq!(field.text, typed);
        assert_eq!(field.cursor(), (at, at));
    }

    #[test]
    fn the_buffer_restarts_after_send() {
        let mut field = Field::new("", false, (0, 0));
        field.keyboard("hi", (2, 2));
        // Return sent the message: the app emptied the field (egui keeps the
        // cursor in the text).
        field.text.clear();
        field.frame(Vec::new());
        assert!(
            !field
                .bridge
                .in_step(&field.ctx, Id::unique(FIELD), field.cursor())
        );
        assert!(field.keyboard("hi", (2, 2)).restart);
        assert_eq!(field.text, "");
        let seed = Seed::around(&field.text, field.cursor());
        field.bridge.start(field.cursor(), seed);
        assert!(field.bridge.buffer().text.is_empty());
        field.keyboard("N", (1, 1));
        assert_eq!(field.text, "N");
    }

    #[test]
    fn sending_with_the_cursor_at_the_start_restarts_too() {
        // "hello", the cursor moved to the start, Return: the app empties the
        // draft and the cursor stays at 0, where the bridge expects it.
        let mut field = Field::new("", false, (0, 0));
        field.keyboard("hello", (5, 5));
        field.keyboard("hello", (0, 0));
        assert_eq!(field.cursor(), (0, 0));
        assert!(field.bridge.in_step(&field.ctx, Id::unique(FIELD), (0, 0)));
        field.text.clear();
        field.frame(Vec::new());
        assert_eq!(field.cursor(), (0, 0));
        assert!(field.bridge.follows((0, 0)));
        assert!(!field.bridge.in_step(&field.ctx, Id::unique(FIELD), (0, 0)));
        // The same length but other text is out of step as well.
        let mut field = Field::new("", false, (0, 0));
        field.keyboard("hello", (5, 5));
        field.text = "jello".into();
        field.frame(Vec::new());
        assert!(!field.bridge.in_step(&field.ctx, Id::unique(FIELD), (5, 5)));
    }

    #[test]
    fn only_a_lone_newline_is_return() {
        let units = |text: &str| text.encode_utf16().collect::<Vec<_>>();
        assert!(is_return(&units("\n")));
        for text in ["", "a", "\n\n", "a\n", "\r\n", " "] {
            assert!(!is_return(&units(text)), "{text:?}");
        }
    }

    #[test]
    fn typing_over_a_buffers_selection() {
        let buffer = Buffer {
            text: Zeroizing::new("héllo world".to_owned()),
            selection: (6, 11),
        };
        let typed = buffer.typed("there");
        assert_eq!(&*typed.text, "héllo there");
        assert_eq!(typed.selection, (11, 11));
        assert_eq!(&*Buffer::default().typed("x").text, "x");
    }

    #[test]
    fn typed_since_is_only_the_text_the_field_has_not_had() {
        let mut field = Field::new("", false, (0, 0));
        field.keyboard("a", (1, 1));
        let live = |text: &str, at| Buffer {
            text: Zeroizing::new(text.to_owned()),
            selection: (at, at),
        };
        assert!(field.bridge.typed_since(&live("a", 1)).is_empty());
        assert_eq!(&*field.bridge.typed_since(&live("ab", 2)), "b");
        assert_eq!(&*field.bridge.typed_since(&live("xa", 1)), "x");
        // A deletion adds nothing.
        assert!(field.bridge.typed_since(&live("", 0)).is_empty());
        assert!(field.bridge.follows(field.cursor()));
    }

    #[test]
    fn text_typed_after_return_reaches_the_field_after_send() {
        // "a", Return, "b" before the next frame: the field gets "a" and the
        // Return; sending empties it; "b" then starts the new message.
        let mut field = Field::new("", false, (0, 0));
        field.keyboard("a", (1, 1));
        assert_eq!(field.text, "a");
        field.text.clear();
        set_cursor(&field.ctx, Id::unique(FIELD), (0, 0));
        field.frame(Vec::new());
        assert!(!field.bridge.follows(field.cursor()));
        let live = Buffer {
            text: Zeroizing::new("ab".to_owned()),
            selection: (2, 2),
        };
        let mut events = Vec::new();
        let cursor = field.cursor();
        let (at, keyboard) = start_keeping(
            &field.ctx,
            &mut field.bridge,
            Id::unique(FIELD),
            cursor,
            false,
            &mut [],
            &live,
            &mut events,
        );
        assert_eq!(&*field.bridge.buffer().text, "b");
        assert_eq!(&*keyboard.text, "b");
        set_cursor(&field.ctx, Id::unique(FIELD), at);
        field.frame(events);
        assert_eq!(field.text, "b");
        assert!(field.bridge.follows(field.cursor()));
        field.keyboard("bc", (2, 2));
        assert_eq!(field.text, "bc");
    }

    #[test]
    fn a_restart_with_nothing_typed_keeps_the_seed() {
        let mut field = Field::new("hello", false, (5, 5));
        set_cursor(&field.ctx, Id::unique(FIELD), (0, 0));
        field.frame(Vec::new());
        let live = field.bridge.buffer().clone();
        let mut events = Vec::new();
        let (at, keyboard) = start_keeping(
            &field.ctx,
            &mut field.bridge,
            Id::unique(FIELD),
            (0, 0),
            false,
            &mut [],
            &live,
            &mut events,
        );
        assert_eq!(at, (0, 0));
        assert_eq!(&*keyboard.text, "hello");
        assert!(events.is_empty());
    }

    /// A field behind iOS's keyboard: `type_` and `press` happen between frames,
    /// `frame` runs one (Enter sends: the field's text goes to `sent`).
    struct Phone {
        field: Field,
        keyboard: Buffer,
        pending: Queue,
        carried: Vec<Event>,
        sent: Vec<String>,
    }

    impl Phone {
        fn new(text: &str, cursor: (usize, usize)) -> Self {
            let field = Field::new(text, false, cursor);
            Self {
                keyboard: field.bridge.buffer().clone(),
                field,
                pending: Queue::new(),
                carried: Vec::new(),
                sent: Vec::new(),
            }
        }

        fn type_(&mut self, text: &str) {
            self.keyboard = self.keyboard.typed(text);
        }

        fn press(&mut self, action: Pending) {
            self.pending.push_back((self.keyboard.clone(), action));
        }

        fn frame(&mut self) {
            let id = Id::unique(FIELD);
            let mut events = Vec::new();
            let live = self.keyboard.clone();
            let field = &mut self.field;
            typing(
                &field.ctx,
                &mut field.bridge,
                Some(id),
                &mut self.carried,
                &mut self.pending,
                || live,
                &mut events,
            );
            let enter = events.iter().position(|event| {
                matches!(
                    event,
                    Event::Key {
                        key: Key::Enter,
                        ..
                    }
                )
            });
            if let Some(at) = enter {
                events.truncate(at);
            }
            field.frame(events);
            if enter.is_some() {
                self.sent.push(std::mem::take(&mut field.text));
                field.frame(Vec::new());
            }
            // The frame end.
            if !field.bridge.in_step(&field.ctx, id, field.cursor()) {
                self.keyboard = restart_typing(
                    &field.ctx,
                    &mut field.bridge,
                    id,
                    false,
                    &mut self.pending,
                    &self.keyboard,
                    &mut self.carried,
                );
            }
        }

        fn frames(&mut self) {
            for _ in 0..4 {
                self.frame();
            }
        }
    }

    #[test]
    fn typing_between_pastes_stays_between_them() {
        // Before the next frame, in an empty field: paste X, type a, paste Y,
        // type b.
        let mut phone = Phone::new("", (0, 0));
        phone.press(Pending::Paste(Zeroizing::new("X".into())));
        phone.type_("a");
        phone.press(Pending::Paste(Zeroizing::new("Y".into())));
        phone.type_("b");
        phone.frames();
        assert_eq!(phone.field.text, "XaYb");
        assert_eq!(&*phone.keyboard.text, "XaYb");
    }

    #[test]
    fn typing_while_carried_text_waits_keeps_its_place() {
        // "a", Return, "b" before one frame; "c", Return before the next.
        let mut phone = Phone::new("", (0, 0));
        phone.type_("a");
        phone.press(Pending::Key(Key::Enter));
        phone.type_("b");
        phone.frame();
        assert_eq!(phone.sent, ["a"]);
        phone.type_("c");
        phone.press(Pending::Key(Key::Enter));
        phone.frames();
        assert_eq!(phone.sent, ["a", "bc"]);
        assert_eq!(phone.field.text, "");
        // The same with a paste: "bcY", and nothing left over.
        let mut phone = Phone::new("", (0, 0));
        phone.type_("a");
        phone.press(Pending::Key(Key::Enter));
        phone.type_("b");
        phone.frame();
        phone.type_("c");
        phone.press(Pending::Paste(Zeroizing::new("Y".into())));
        phone.frames();
        assert_eq!(phone.field.text, "bcY");
        phone.type_("d");
        phone.frames();
        assert_eq!(phone.field.text, "bcYd");
    }

    #[test]
    fn a_restart_keeps_the_selection_and_its_text() {
        // "hello world", "world" selected, then the app selects all (a restart).
        let mut phone = Phone::new("hello world", (11, 11));
        phone.keyboard.selection = (6, 11);
        phone.frames();
        assert_eq!(phone.field.cursor(), (6, 11));
        set_cursor(&phone.field.ctx, Id::unique(FIELD), (0, 11));
        phone.field.frame(Vec::new());
        phone.frames();
        assert_eq!(phone.field.text, "hello world");
        assert_eq!(&*phone.keyboard.text, "hello world");
        assert_eq!(phone.keyboard.selection, (0, 11));
        assert_eq!(phone.field.cursor(), (0, 11));
        // Typing then replaces the selection, once.
        phone.type_("hi");
        phone.frames();
        assert_eq!(phone.field.text, "hi");
    }
}
