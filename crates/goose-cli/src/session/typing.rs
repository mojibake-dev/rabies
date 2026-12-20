//! rabies: typing while a turn runs, as in Claude Code
//! (<https://code.claude.com/docs/en/interactive-mode.md>). The input box stays at the
//! bottom under the status line ([`super::status`]), and keys go into it while the agent
//! works. Enter queues a message, and goose's steer queue puts it in before the model's
//! next call; a slash command queues to run once the turn ends. Esc interrupts, as Ctrl+C
//! does, and what is queued goes next. Shift+Enter or Ctrl+Enter, where the terminal
//! tells them from Enter, and Ctrl+X Ctrl+S in any terminal, send what is queued and
//! typed now: a tool in flight is stopped, keeping what it printed, and the turn goes on
//! to the message; with no tool to stop, the turn is interrupted and the message goes
//! next. A terminal tells them apart under the kitty keyboard protocol
//! (<https://sw.kovidgoyal.net/kitty/keyboard-protocol/>), which the box asks for while
//! it reads keys, or when it is set to send `\e[13;2u` for Shift+Enter.
//! Up from the first line of the box takes back what is queued into the box, one entry
//! per line, to edit or drop.

use cliclack::StringCursor;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::collections::VecDeque;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

const POLL: Duration = Duration::from_millis(50);

/// The terminal tells Shift+Enter from Enter: it speaks the kitty keyboard protocol, or a
/// Shift+Enter or Ctrl+Enter has come in.
static MODIFIED_ENTER: AtomicBool = AtomicBool::new(false);

/// The key the box names for sending now: Shift+Enter where the terminal tells it from
/// Enter, else the chord every terminal sends.
pub fn send_now_key() -> &'static str {
    if MODIFIED_ENTER.load(SeqCst) {
        "shift+enter"
    } else {
        "ctrl+x ctrl+s"
    }
}

/// Whether the terminal speaks the kitty keyboard protocol, asked once, before the key
/// thread starts: crossterm sends the protocol's query and a device attributes request,
/// which every terminal answers, so one that doesn't know the protocol costs no wait.
fn kitty_keyboard() -> bool {
    static SPEAKS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SPEAKS.get_or_init(|| {
        let speaks = crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false);
        if speaks {
            MODIFIED_ENTER.store(true, SeqCst);
        }
        speaks
    })
}

/// Turns on the protocol's first level, which tells modified keys apart and leaves the
/// rest as it was, or turns it off again (`CSI > 1 u` and `CSI < u`).
fn disambiguate(on: bool) {
    if !kitty_keyboard() {
        return;
    }
    let mut err = std::io::stderr();
    let _ = err.write_all(if on { b"\x1b[>1u" } else { b"\x1b[<u" });
    let _ = err.flush();
}

/// What a key did to the draft.
#[derive(Debug, PartialEq)]
pub enum Action {
    Nothing,
    Redraw,
    /// A message to steer the turn with.
    Send(String),
    Interrupt,
    /// Interrupt, and send what is queued and typed at once.
    SendNow,
    /// rabies: Up from the first line, with something queued: it all comes back into the
    /// box. The caller empties the steer queue, which still holds the steered ones.
    TakeBack,
    /// rabies: a command that only changes a setting, to apply now ([`is_instant`]).
    Command(String),
    /// rabies: Shift+Tab, the next mode, as at the prompt.
    CycleMode,
}

/// What is typed in the box during a turn, and what was sent and has not reached the
/// model yet.
#[derive(Default)]
pub struct Draft {
    text: StringCursor,
    queued: VecDeque<Queued>,
    /// Ctrl+X was pressed, and the next key finishes the chord.
    chord: bool,
    /// Long pastes, shown as chips in the text and in what is queued, as at the prompt.
    pastes: Vec<super::paste::Paste>,
}

struct Queued {
    text: String,
    /// In goose's steer queue, for the model to take mid-turn. Commands and what is sent
    /// now wait for the turn to end instead.
    steered: bool,
}

impl Draft {
    pub fn new(text: &str) -> Self {
        let mut draft = Self::default();
        text.chars().for_each(|c| draft.text.insert(c));
        draft
    }

    pub fn text(&self) -> &StringCursor {
        &self.text
    }

    /// Queued and not yet seen by the model, oldest first.
    pub fn queued(&self) -> impl Iterator<Item = &str> {
        self.queued.iter().map(|queued| queued.text.as_str())
    }

    /// `text` went to the steer queue.
    pub fn queue(&mut self, text: String) {
        self.queued.push_back(Queued {
            text,
            steered: true,
        });
    }

    /// `text` with its paste chips put back to what was pasted: what the model gets.
    pub fn expand(&self, text: &str) -> String {
        super::paste::expand_pastes(text, &self.pastes)
    }

    /// The model got the oldest steered message; it is returned for the transcript.
    pub fn delivered(&mut self) -> Option<String> {
        let at = self.queued.iter().position(|queued| queued.steered)?;
        self.queued.remove(at).map(|queued| queued.text)
    }

    /// The messages queued and not yet steered, which send now hands to the turn while a
    /// tool runs: they are steered now. Commands wait for the turn as before.
    pub fn unsent(&mut self) -> Vec<String> {
        let mut unsent = Vec::new();
        for queued in &mut self.queued {
            if !queued.steered && !is_command(&queued.text) {
                queued.steered = true;
                unsent.push(queued.text.clone());
            }
        }
        unsent
    }

    /// What never reached the model, in the order it was queued, and what was typed and
    /// not sent.
    pub fn into_leftovers(self) -> (Vec<String>, String) {
        let queued = self
            .queued
            .iter()
            .map(|queued| self.expand(&queued.text))
            .collect();
        (queued, self.expand(&self.text.to_string()))
    }

    /// What is typed joins the queue, unsteered, and all of it goes now.
    fn send_now(&mut self) -> Action {
        let typed = self.text.to_string();
        if !typed.trim().is_empty() {
            self.text.clear();
            self.queued.push_back(Queued {
                text: typed,
                steered: false,
            });
        }
        if self.queued.is_empty() {
            Action::Nothing
        } else {
            Action::SendNow
        }
    }

    /// What is queued and not yet delivered comes back into the box, one per line ahead
    /// of what was typed, as Up from the first line does in Claude Code. The steered ones
    /// stay in goose's steer queue until the caller clears it.
    fn take_back(&mut self) -> Action {
        let taken = self
            .queued
            .drain(..)
            .map(|queued| queued.text)
            .collect::<Vec<_>>()
            .join("\n");
        let typed = self.text.to_string();
        self.text.clear();
        self.text.extend(&taken);
        if !typed.is_empty() {
            self.text.extend("\n");
            self.text.extend(&typed);
        }
        Action::TakeBack
    }

    pub fn on(&mut self, event: Event) -> Action {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => self.on_key(key),
            Event::Paste(text) => {
                let text = text.replace("\r\n", "\n").replace('\r', "\n");
                let shown = match super::paste::paste_marker(&text, self.pastes.len() + 1) {
                    Some(marker) => {
                        self.pastes.push(super::paste::Paste {
                            marker: marker.clone(),
                            content: text,
                        });
                        marker
                    }
                    None => text,
                };
                shown.chars().for_each(|c| self.text.insert(c));
                Action::Redraw
            }
            Event::Resize(..) => Action::Redraw,
            _ => Action::Nothing,
        }
    }

    fn on_key(&mut self, key: KeyEvent) -> Action {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        // Claude Code's chords: Ctrl+X Ctrl+S sends now, in any terminal. Its Ctrl+X Enter
        // queues, which Enter does here already.
        if std::mem::take(&mut self.chord) && ctrl && key.code == KeyCode::Char('s') {
            return self.send_now();
        }
        // Backspace or Ctrl+W right after a paste chip removes the whole chip.
        if key.code == KeyCode::Backspace || (ctrl && key.code == KeyCode::Char('w')) {
            let before = self.text.split().0.to_string();
            if let Some(chip) = super::paste::chip_before(&before, &self.pastes) {
                (0..chip.chars().count()).for_each(|_| self.text.delete_left());
                return Action::Redraw;
            }
        }
        if key.code == KeyCode::Up
            && !ctrl
            && !alt
            && !self.queued.is_empty()
            && !self.text.split().0.contains('\n')
        {
            return self.take_back();
        }
        let text = &mut self.text;
        match key.code {
            KeyCode::Esc => return Action::Interrupt,
            KeyCode::BackTab => return Action::CycleMode,
            KeyCode::Char('c') if ctrl => return Action::Interrupt,
            KeyCode::Char('x') if ctrl => {
                self.chord = true;
                return Action::Nothing;
            }
            // Only where the terminal tells them from Enter (see the module docs).
            KeyCode::Enter if ctrl || shift => {
                MODIFIED_ENTER.store(true, SeqCst);
                return self.send_now();
            }
            // Enter and Ctrl+J are the same byte here; Alt+Enter is the newline, as it is
            // at the prompt, and so is Enter after a `\`, as in Claude Code.
            KeyCode::Enter if alt => text.insert('\n'),
            KeyCode::Enter if text.split().0.ends_with('\\') => {
                text.delete_left();
                text.insert('\n');
            }
            KeyCode::Enter => {
                let typed = text.to_string();
                if typed.trim().is_empty() {
                    return Action::Nothing;
                }
                text.clear();
                if !is_command(&typed) {
                    return Action::Send(typed);
                }
                if is_instant(&typed) {
                    return Action::Command(typed);
                }
                // A slash command runs at the prompt, so it waits for the turn to end.
                self.queued.push_back(Queued {
                    text: typed,
                    steered: false,
                });
            }
            KeyCode::Char('a') if ctrl => text.move_home(),
            KeyCode::Char('e') if ctrl => text.move_end(),
            KeyCode::Char('u') if ctrl => text.clear(),
            KeyCode::Char('w') if ctrl => text.delete_word_to_the_left(),
            KeyCode::Backspace if alt => text.delete_word_to_the_left(),
            KeyCode::Backspace => text.delete_left(),
            KeyCode::Delete => text.delete_right(),
            KeyCode::Left if alt || ctrl => text.move_left_by_word(),
            KeyCode::Right if alt || ctrl => text.move_right_by_word(),
            KeyCode::Left => text.move_left(),
            KeyCode::Right => text.move_right(),
            KeyCode::Up => text.move_up(),
            KeyCode::Down => text.move_down(),
            KeyCode::Home => text.move_home(),
            KeyCode::End => text.move_end(),
            KeyCode::Char(c) if !ctrl => text.insert(c),
            _ => return Action::Nothing,
        }
        Action::Redraw
    }
}

/// Whether `text` is a slash command, which only the prompt runs.
pub fn is_command(text: &str) -> bool {
    text.trim_start().starts_with('/')
}

/// rabies: the commands that only change a setting, which a turn can take at once, so
/// the mode and the effort can be steered while the agent works: `/mode <name>`, `/plan`
/// (with a task, the task goes to the model as a message) and `/effort <level>` or
/// `/effort ultra`. The rest open a list or start work, and wait for the turn to end.
pub fn is_instant(text: &str) -> bool {
    let text = text.trim();
    let (name, rest) = text
        .split_once(char::is_whitespace)
        .map_or((text, ""), |(name, rest)| (name, rest.trim()));
    match name {
        "/mode" | "/effort" => !rest.is_empty(),
        "/plan" => true,
        _ => false,
    }
}

/// What was queued, as the prompt takes it in turn: each command alone, and the messages
/// between them as one.
pub fn batches(queued: Vec<String>) -> VecDeque<String> {
    let mut batches: VecDeque<String> = VecDeque::new();
    let mut joining = false;
    for text in queued.into_iter().filter(|text| !text.trim().is_empty()) {
        let command = is_command(&text);
        match batches.back_mut() {
            Some(last) if joining && !command => {
                last.push_str("\n\n");
                last.push_str(&text);
            }
            _ => batches.push_back(text),
        }
        joining = !command;
    }
    batches
}

#[derive(Default)]
struct Flags {
    paused: AtomicBool,
    idle: AtomicBool,
    stop: AtomicBool,
}

/// Reads keys on a thread of its own while a turn runs. The terminal echoes nothing and
/// hands each key over as it is pressed, but keeps its signals, so Ctrl+C interrupts
/// through SIGINT as before. Bracketed paste is on, so a pasted line break is not Enter.
pub struct KeyReader {
    flags: Arc<Flags>,
    thread: Option<std::thread::JoinHandle<()>>,
    cooked: Termios,
}

impl KeyReader {
    pub fn start() -> Option<(Self, UnboundedReceiver<Event>)> {
        if !std::io::stdin().is_terminal() {
            return None;
        }
        let cooked = termios()?;
        set_termios(&key_at_a_time(&cooked))?;
        bracketed_paste(true);
        disambiguate(true);
        let flags = Arc::new(Flags::default());
        let (send, keys) = unbounded_channel();
        let reading = flags.clone();
        let thread = std::thread::Builder::new()
            .name("rabies-keys".to_string())
            .spawn(move || {
                while !reading.stop.load(SeqCst) {
                    if reading.paused.load(SeqCst) {
                        reading.idle.store(true, SeqCst);
                        std::thread::sleep(POLL / 2);
                        continue;
                    }
                    reading.idle.store(false, SeqCst);
                    // A pause that began after the check above waits for this flag.
                    if reading.paused.load(SeqCst) {
                        continue;
                    }
                    match crossterm::event::poll(POLL) {
                        Ok(true) if !reading.paused.load(SeqCst) => {
                            let sent = crossterm::event::read().map(|event| send.send(event));
                            if !matches!(sent, Ok(Ok(()))) {
                                break;
                            }
                        }
                        Ok(_) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
                reading.idle.store(true, SeqCst);
            });
        let Ok(thread) = thread else {
            disambiguate(false);
            set_termios(&cooked);
            bracketed_paste(false);
            return None;
        };
        let reader = Self {
            flags,
            thread: Some(thread),
            cooked,
        };
        Some((reader, keys))
    }

    /// Stops taking keys while a prompt reads them, once the thread is between reads, and
    /// gives the prompt the terminal as it was: a prompt that reads a line needs it to echo
    /// what is typed, and a prompt that reads keys sets its own mode.
    pub fn pause(&self) {
        self.flags.paused.store(true, SeqCst);
        bracketed_paste(false);
        disambiguate(false);
        let deadline = Instant::now() + POLL * 4;
        while !self.flags.idle.load(SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        set_termios(&self.cooked);
    }

    pub fn resume(&self) {
        set_termios(&key_at_a_time(&self.cooked));
        bracketed_paste(true);
        disambiguate(true);
        self.flags.paused.store(false, SeqCst);
    }
}

impl Drop for KeyReader {
    fn drop(&mut self) {
        self.flags.stop.store(true, SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        disambiguate(false);
        set_termios(&self.cooked);
        bracketed_paste(false);
    }
}

fn bracketed_paste(on: bool) {
    let mut err = std::io::stderr();
    let _ = err.write_all(if on { b"\x1b[?2004h" } else { b"\x1b[?2004l" });
    let _ = err.flush();
}

#[cfg(unix)]
type Termios = libc::termios;
#[cfg(not(unix))]
type Termios = ();

#[cfg(unix)]
fn termios() -> Option<Termios> {
    let mut termios = std::mem::MaybeUninit::uninit();
    // SAFETY: tcgetattr fills the struct when it returns 0.
    (unsafe { libc::tcgetattr(libc::STDIN_FILENO, termios.as_mut_ptr()) } == 0)
        .then(|| unsafe { termios.assume_init() })
}

#[cfg(unix)]
fn set_termios(termios: &Termios) -> Option<()> {
    // SAFETY: a termios read back from tcgetattr, or changed from one.
    (unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, termios) } == 0).then_some(())
}

/// The terminal's settings with no echo, no line editing and no flow control: each key
/// arrives as it is pressed. Signals stay on.
#[cfg(unix)]
fn key_at_a_time(cooked: &Termios) -> Termios {
    let mut keys = *cooked;
    keys.c_lflag &= !(libc::ICANON | libc::ECHO);
    // Without flow control, so Ctrl+S reaches the box instead of pausing the screen.
    keys.c_iflag &= !libc::IXON;
    keys.c_cc[libc::VMIN] = 1;
    keys.c_cc[libc::VTIME] = 0;
    keys
}

#[cfg(not(unix))]
fn termios() -> Option<Termios> {
    None
}

#[cfg(not(unix))]
fn set_termios(_: &Termios) -> Option<()> {
    None
}

#[cfg(not(unix))]
fn key_at_a_time(_: &Termios) -> Termios {}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
    }

    fn typed(draft: &mut Draft, text: &str) {
        for c in text.chars() {
            assert_eq!(
                draft.on(key(KeyCode::Char(c), KeyModifiers::NONE)),
                Action::Redraw
            );
        }
    }

    #[test]
    fn enter_sends_what_was_typed_and_empties_the_box() {
        let mut draft = Draft::new("");
        typed(&mut draft, "use blue");
        draft.on(key(KeyCode::Backspace, KeyModifiers::NONE));
        typed(&mut draft, "e");
        let enter = key(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            draft.on(enter.clone()),
            Action::Send("use blue".to_string())
        );
        assert_eq!(draft.text().to_string(), "");
        assert_eq!(draft.on(enter), Action::Nothing);
    }

    #[test]
    fn a_slash_command_queues_for_the_prompt_and_is_never_steered() {
        let mut draft = Draft::new("/rename notes");
        assert_eq!(
            draft.on(key(KeyCode::Enter, KeyModifiers::NONE)),
            Action::Redraw
        );
        assert_eq!(draft.queued().collect::<Vec<_>>(), ["/rename notes"]);
        draft.queue("steered".to_string());
        assert_eq!(draft.delivered().as_deref(), Some("steered"));
        assert_eq!(draft.delivered(), None);
        assert_eq!(
            draft.into_leftovers(),
            (vec!["/rename notes".to_string()], String::new())
        );
    }

    #[test]
    fn shift_enter_ctrl_enter_and_ctrl_x_ctrl_s_send_what_is_queued_and_typed_now() {
        let ctrl = |c| key(KeyCode::Char(c), KeyModifiers::CONTROL);
        let mut draft = Draft::new("");
        assert_eq!(draft.on(ctrl('x')), Action::Nothing);
        assert_eq!(draft.on(ctrl('s')), Action::Nothing, "nothing to send");

        draft.queue("first".to_string());
        typed(&mut draft, "second");
        assert_eq!(draft.on(ctrl('x')), Action::Nothing);
        assert_eq!(draft.on(ctrl('s')), Action::SendNow);
        assert_eq!(draft.text().to_string(), "");
        assert_eq!(draft.delivered().as_deref(), Some("first"));
        assert_eq!(draft.delivered(), None, "what is sent now is not steered");

        let mut draft = Draft::new("now");
        assert_eq!(
            draft.on(key(KeyCode::Enter, KeyModifiers::CONTROL)),
            Action::SendNow
        );
        assert_eq!(
            draft.into_leftovers(),
            (vec!["now".to_string()], String::new())
        );

        // Shift+Enter too, and from then on the box names it.
        let mut draft = Draft::new("also now");
        assert_eq!(
            draft.on(key(KeyCode::Enter, KeyModifiers::SHIFT)),
            Action::SendNow
        );
        assert_eq!(send_now_key(), "shift+enter");

        // A chord another key breaks leaves that key to do what it does.
        let mut draft = Draft::new("");
        draft.on(ctrl('x'));
        assert_eq!(
            draft.on(key(KeyCode::Char('s'), KeyModifiers::NONE)),
            Action::Redraw
        );
        assert_eq!(draft.text().to_string(), "s");
    }

    #[test]
    fn queued_messages_go_together_and_commands_alone() {
        let texts = |list: &[&str]| list.iter().map(|text| text.to_string()).collect();
        assert_eq!(
            batches(texts(&["one", "two", "/model x", "three", " ", "/plan"])),
            ["one\n\ntwo", "/model x", "three", "/plan"]
        );
        assert!(batches(Vec::new()).is_empty());
    }

    #[test]
    fn esc_and_ctrl_c_interrupt() {
        let mut draft = Draft::new("half typed");
        assert_eq!(
            draft.on(key(KeyCode::Esc, KeyModifiers::NONE)),
            Action::Interrupt
        );
        assert_eq!(
            draft.on(key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Action::Interrupt
        );
        assert_eq!(draft.into_leftovers().1, "half typed");
    }

    #[test]
    fn what_send_now_hands_a_running_turn_is_steered_and_commands_wait() {
        let ctrl = |c| key(KeyCode::Char(c), KeyModifiers::CONTROL);
        let mut draft = Draft::new("/rename notes");
        assert_eq!(
            draft.on(key(KeyCode::Enter, KeyModifiers::NONE)),
            Action::Redraw
        );
        draft.queue("first".to_string());
        typed(&mut draft, "second");
        assert_eq!(draft.on(ctrl('x')), Action::Nothing);
        assert_eq!(draft.on(ctrl('s')), Action::SendNow);
        assert_eq!(draft.unsent(), ["second".to_string()]);
        assert!(draft.unsent().is_empty(), "nothing is steered twice");
        assert_eq!(draft.delivered().as_deref(), Some("first"));
        assert_eq!(draft.delivered().as_deref(), Some("second"));
        assert_eq!(
            draft.into_leftovers(),
            (vec!["/rename notes".to_string()], String::new())
        );
    }

    #[test]
    fn enter_after_a_backslash_adds_a_line() {
        let mut draft = Draft::new("first\\");
        assert_eq!(
            draft.on(key(KeyCode::Enter, KeyModifiers::NONE)),
            Action::Redraw
        );
        typed(&mut draft, "second");
        assert_eq!(
            draft.on(key(KeyCode::Enter, KeyModifiers::NONE)),
            Action::Send("first\nsecond".to_string())
        );
    }

    #[test]
    fn settings_commands_apply_now_and_the_rest_wait_for_the_turn() {
        for instant in [
            "/mode approve",
            "/plan",
            "/plan fix the bug",
            "/effort high",
            "/effort ultra",
        ] {
            let mut draft = Draft::new(instant);
            assert_eq!(
                draft.on(key(KeyCode::Enter, KeyModifiers::NONE)),
                Action::Command(instant.to_string()),
                "{instant}"
            );
        }
        for later in ["/mode", "/effort", "/model", "/rename x", "/compact"] {
            let mut draft = Draft::new(later);
            draft.on(key(KeyCode::Enter, KeyModifiers::NONE));
            assert_eq!(draft.queued().collect::<Vec<_>>(), [later], "{later}");
        }
        let mut draft = Draft::new("");
        assert_eq!(
            draft.on(key(KeyCode::BackTab, KeyModifiers::SHIFT)),
            Action::CycleMode
        );
    }

    #[test]
    fn a_long_paste_shows_as_a_chip_and_leaves_in_full() {
        let mut draft = Draft::new("look at ");
        draft.on(Event::Paste("a\nb\nc\nd".to_string()));
        assert_eq!(
            draft.text().to_string(),
            "look at [Pasted text #1 +4 lines]"
        );
        assert_eq!(
            draft.on(key(KeyCode::Enter, KeyModifiers::NONE)),
            Action::Send("look at [Pasted text #1 +4 lines]".to_string())
        );
        assert_eq!(
            draft.expand("look at [Pasted text #1 +4 lines]"),
            "look at a\nb\nc\nd"
        );
        let mut chip = Draft::new("");
        chip.on(Event::Paste("a\nb\nc\nd".to_string()));
        chip.on(key(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(chip.text().to_string(), "", "the chip goes as one");
        draft.queue("look at [Pasted text #1 +4 lines]".to_string());
        assert_eq!(draft.into_leftovers().0, ["look at a\nb\nc\nd".to_string()]);
    }

    #[test]
    fn a_paste_keeps_its_line_breaks_and_alt_enter_adds_one() {
        let mut draft = Draft::new("first");
        draft.on(key(KeyCode::Enter, KeyModifiers::ALT));
        draft.on(Event::Paste("second\r\nthird".to_string()));
        assert_eq!(draft.text().to_string(), "first\nsecond\nthird");
    }

    #[test]
    fn queued_messages_leave_in_order_and_the_rest_is_left_over() {
        let mut draft = Draft::new("");
        draft.queue("one".to_string());
        draft.queue("two".to_string());
        assert_eq!(draft.delivered().as_deref(), Some("one"));
        typed(&mut draft, "unsent");
        assert_eq!(
            draft.into_leftovers(),
            (vec!["two".to_string()], "unsent".to_string())
        );
    }

    #[test]
    fn up_from_the_first_line_takes_back_what_is_queued() {
        let mut draft = Draft::new("");
        draft.queue("one".to_string());
        draft.queue("/compact".to_string());
        assert_eq!(draft.delivered().as_deref(), Some("one"));
        typed(&mut draft, "unsent");
        let up = key(KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(draft.on(up.clone()), Action::TakeBack);
        assert_eq!(draft.text().to_string(), "/compact\nunsent");
        assert_eq!(draft.queued().count(), 0);
        assert_eq!(draft.on(up), Action::Redraw);
    }

    #[test]
    fn up_below_the_first_line_moves_up_before_taking_anything_back() {
        let mut draft = Draft::new("");
        draft.queue("one".to_string());
        typed(&mut draft, "a");
        draft.on(key(KeyCode::Enter, KeyModifiers::ALT));
        typed(&mut draft, "b");
        let up = key(KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(draft.on(up.clone()), Action::Redraw);
        assert_eq!(draft.queued().count(), 1);
        assert_eq!(draft.on(up), Action::TakeBack);
        assert_eq!(draft.text().to_string(), "one\na\nb");
        assert_eq!(draft.queued().count(), 0);
    }
}
