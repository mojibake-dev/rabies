//! rabies: typing while a turn runs, as in Claude Code. The input box stays at the bottom
//! under the status line ([`super::status`]), and keys go into it while the agent works.
//! Enter steers the turn: goose's steer queue puts the message in before the model's next
//! call. Esc interrupts, as Ctrl+C does. Whatever is left unsent when the turn ends goes
//! back into the prompt.

use cliclack::StringCursor;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::collections::VecDeque;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

const POLL: Duration = Duration::from_millis(50);

/// What a key did to the draft.
#[derive(Debug, PartialEq)]
pub enum Action {
    Nothing,
    Redraw,
    Send(String),
    Interrupt,
}

/// What is typed in the box during a turn, and what was sent and has not reached the
/// model yet.
#[derive(Default)]
pub struct Draft {
    text: StringCursor,
    queued: VecDeque<String>,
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

    /// Sent and not yet seen by the model, oldest first.
    pub fn queued(&self) -> impl Iterator<Item = &str> {
        self.queued.iter().map(String::as_str)
    }

    /// `text` went to the steer queue.
    pub fn queue(&mut self, text: String) {
        self.queued.push_back(text);
    }

    /// The model got the oldest queued message; it is returned for the transcript.
    pub fn delivered(&mut self) -> Option<String> {
        self.queued.pop_front()
    }

    /// What never reached the model, oldest first, and what was typed and not sent.
    pub fn into_leftovers(self) -> (Vec<String>, String) {
        (self.queued.into(), self.text.to_string())
    }

    pub fn on(&mut self, event: Event) -> Action {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => self.on_key(key),
            Event::Paste(text) => {
                let text = text.replace("\r\n", "\n").replace('\r', "\n");
                text.chars().for_each(|c| self.text.insert(c));
                Action::Redraw
            }
            Event::Resize(..) => Action::Redraw,
            _ => Action::Nothing,
        }
    }

    fn on_key(&mut self, key: KeyEvent) -> Action {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let text = &mut self.text;
        match key.code {
            KeyCode::Esc => return Action::Interrupt,
            KeyCode::Char('c') if ctrl => return Action::Interrupt,
            // Enter and Ctrl+J are the same byte here; Alt+Enter is the newline, as it is
            // at the prompt, and so is Enter after a `\`, as in Claude Code.
            KeyCode::Enter if alt => text.insert('\n'),
            KeyCode::Enter if text.split().0.ends_with('\\') => {
                text.delete_left();
                text.insert('\n');
            }
            KeyCode::Enter => {
                let typed = text.to_string();
                // A slash command runs at the prompt, so it waits for the turn to end.
                if typed.trim().is_empty() || is_command(&typed) {
                    return Action::Nothing;
                }
                text.clear();
                return Action::Send(typed);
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

    /// Stops taking keys while a prompt reads them, once the thread is between reads.
    pub fn pause(&self) {
        self.flags.paused.store(true, SeqCst);
        bracketed_paste(false);
        let deadline = Instant::now() + POLL * 4;
        while !self.flags.idle.load(SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn resume(&self) {
        bracketed_paste(true);
        self.flags.paused.store(false, SeqCst);
    }
}

impl Drop for KeyReader {
    fn drop(&mut self) {
        self.flags.stop.store(true, SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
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

/// The terminal's settings with no echo and no line editing: each key arrives as it is
/// pressed. Signals stay on.
#[cfg(unix)]
fn key_at_a_time(cooked: &Termios) -> Termios {
    let mut keys = *cooked;
    keys.c_lflag &= !(libc::ICANON | libc::ECHO);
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
    fn a_slash_command_waits_in_the_box_for_the_prompt() {
        let mut draft = Draft::new("/mode auto");
        assert_eq!(
            draft.on(key(KeyCode::Enter, KeyModifiers::NONE)),
            Action::Nothing
        );
        assert_eq!(draft.into_leftovers().1, "/mode auto");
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
}
