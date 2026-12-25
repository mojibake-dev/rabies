//! The session's status, told to the terminal: as OSC 7501, and (rabies) in the title,
//! as Claude Code tells it: the session's name after a mark that turns (◐ ◑) while the
//! session works and rests (✳) while it waits on you. OSC 0 sets the title, which a
//! terminal shows on its tab or window; VS Code shows it only when
//! `terminal.integrated.tabs.title` is `${sequence}`.
//! <https://invisible-island.net/xterm/ctlseqs/ctlseqs.html#h3-Operating-System-Commands>
//!
//! rabies: told to the machine's other agents too, while the inbox is open: the same
//! name, and busy, waiting or idle, in the session's entry in Claude Code's session list
//! ([`Listing`]), where Claude Code sessions find it.

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use goose::agents::platform_extensions::peers::{peer_name, Listing, Status};
use goose::config::Config;
use std::io::{IsTerminal, Write};
use std::sync::Mutex;
use std::time::Duration;

const MAX_MSG_BYTES: usize = 2048;

/// rabies: the title's marks, Claude Code's: these two in turn while the session works,
/// a frame apart, and the third while it doesn't.
const TURNING: [&str; 2] = ["\u{25d0}", "\u{25d1}"];
const RESTING: &str = "\u{2733}";
const FRAME: Duration = Duration::from_millis(960);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BlockedKind {
    Permission,
    Question,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ProgramStatus {
    Idle,
    Working,
    Done,
    Error,
    Blocked(BlockedKind),
    Clear,
}

struct Reporter {
    enabled: bool,
    last: Option<ProgramStatus>,
    /// rabies: the session's name, for the title ([`name`]).
    name: Option<String>,
    /// Which turning mark the title shows.
    frame: usize,
    /// Counts the times the mark has started turning; what turns it stops once the
    /// count has moved on.
    turns: u64,
    /// rabies: the session's entry in Claude Code's session list, while its inbox is
    /// open ([`list`]).
    listing: Option<Listing>,
    /// What the listing says the session is doing.
    doing: Status,
}

impl Reporter {
    /// The title as the status has it.
    fn title(&self) -> String {
        let mark = match self.last {
            Some(ProgramStatus::Clear) => return title(""),
            Some(ProgramStatus::Working) => TURNING[self.frame % TURNING.len()],
            _ => RESTING,
        };
        title(&format!("{mark} {}", named(self.name.as_deref())))
    }

    /// rabies: the listing says the title's name and what the session is doing.
    fn relist(&mut self) {
        let name = named(self.name.as_deref());
        if let Some(listing) = self.listing.as_mut() {
            listing.update(&name, self.doing);
        }
    }
}

/// rabies: Claude Code's word for what the session is doing.
fn doing(status: ProgramStatus) -> Status {
    match status {
        ProgramStatus::Working => Status::Busy,
        ProgramStatus::Blocked(_) => Status::Waiting,
        _ => Status::Idle,
    }
}

static REPORTER: Mutex<Reporter> = Mutex::new(Reporter {
    enabled: false,
    last: None,
    name: None,
    frame: 0,
    turns: 0,
    listing: None,
    doing: Status::Idle,
});

/// rabies: OSC 0, which sets the title; an empty one hands it back to the terminal.
fn title(text: &str) -> String {
    format!("\x1b]0;{text}\x07")
}

/// rabies: the session's name as its peers see it, or without one, `rabies · ` and the
/// directory, as goose's title was.
fn named(name: Option<&str>) -> String {
    peer_name(name, &std::env::current_dir().unwrap_or_default())
}

/// rabies: the name the title gives the session, or none for `rabies · ` and the
/// directory; the title changes at once.
pub fn name(name: Option<&str>) {
    let mut reporter = REPORTER.lock().unwrap();
    if reporter.name.as_deref() == name {
        return;
    }
    reporter.name = name.map(str::to_string);
    reporter.relist();
    if reporter.enabled {
        write(&reporter.title());
    }
}

/// rabies: lists the session in Claude Code's session list, with `inbox` as its address,
/// until the session stops reporting ([`disable`]); true when it is listed.
pub fn list(inbox: &std::path::Path, session_id: &str) -> bool {
    let mut reporter = REPORTER.lock().unwrap();
    let name = named(reporter.name.as_deref());
    reporter.listing = Listing::open(inbox, session_id, &name, reporter.doing);
    reporter.listing.is_some()
}

/// rabies: puts the title up again, as after a redraw; before the session reports, the
/// name alone.
pub fn show_title() {
    let reporter = REPORTER.lock().unwrap();
    if reporter.enabled {
        write(&reporter.title());
    } else if std::io::stdout().is_terminal() {
        write(&title(&named(reporter.name.as_deref())));
    }
}

/// rabies: turns the title's mark a frame at a time, until the session reports anything
/// but [`ProgramStatus::Working`] or stops reporting.
fn turn_the_mark(turn: u64) {
    let _ = std::thread::Builder::new()
        .name("title".to_string())
        .spawn(move || loop {
            std::thread::sleep(FRAME);
            let Ok(mut reporter) = REPORTER.lock() else {
                return;
            };
            if !reporter.enabled || reporter.turns != turn {
                return;
            }
            reporter.frame += 1;
            write(&reporter.title());
        });
}

fn write(text: &str) {
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

pub fn enable(text_output: bool) {
    REPORTER.lock().unwrap().enabled = text_output
        && std::io::stdout().is_terminal()
        && Config::global()
            .get_param::<bool>("GOOSE_CLI_PROGRAM_STATUS")
            .unwrap_or(true);
}

pub fn disable() {
    let mut reporter = REPORTER.lock().unwrap();
    // rabies: the title goes back to the terminal.
    if reporter.enabled && reporter.last != Some(ProgramStatus::Clear) {
        write(&title(""));
    }
    reporter.enabled = false;
    reporter.last = None;
    // rabies: the entry goes with the inbox.
    reporter.listing = None;
    reporter.doing = Status::Idle;
}

pub fn report(status: ProgramStatus, msg: Option<&str>) {
    let mut reporter = REPORTER.lock().unwrap();
    // rabies: peers hear it whether or not the terminal does.
    if reporter.doing != doing(status) {
        reporter.doing = doing(status);
        reporter.relist();
    }
    if !reporter.enabled {
        return;
    }
    let working = reporter.last == Some(ProgramStatus::Working);
    reporter.last = Some(status);
    // rabies: the title says it too; the mark turns from when the session starts
    // working until it reports anything else.
    let mut out = encode(status, msg);
    match status {
        ProgramStatus::Working if working => {}
        ProgramStatus::Working => {
            reporter.turns += 1;
            turn_the_mark(reporter.turns);
            out.push_str(&reporter.title());
        }
        _ => {
            reporter.turns += 1;
            out.push_str(&reporter.title());
        }
    }
    write(&out);
}

pub fn report_idle() {
    let last = REPORTER.lock().unwrap().last;
    if !matches!(last, Some(ProgramStatus::Done | ProgramStatus::Error)) {
        report(ProgramStatus::Idle, None);
    }
}

fn encode(status: ProgramStatus, msg: Option<&str>) -> String {
    let state = match status {
        ProgramStatus::Idle => "idle",
        ProgramStatus::Working => "working",
        ProgramStatus::Done => "done",
        ProgramStatus::Error => "error",
        ProgramStatus::Blocked(_) => "blocked",
        ProgramStatus::Clear => "clear",
    };
    let mut body = format!("state={state}");
    match status {
        ProgramStatus::Blocked(BlockedKind::Permission) => body.push_str(":kind=permission"),
        ProgramStatus::Blocked(BlockedKind::Question) => body.push_str(":kind=question"),
        _ => {}
    }
    body.push_str(":app=goose");
    if let Some(msg) = msg {
        let line: String = msg
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let line = line.trim();
        let line = line
            .get(..line.floor_char_boundary(MAX_MSG_BYTES))
            .unwrap_or_default();
        if !line.is_empty() {
            body.push_str(":msg=");
            body.push_str(&STANDARD.encode(line));
        }
    }
    format!("\x1b]7501;{body}\x1b\\")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_sanitizes_and_caps_msg() {
        assert_eq!(
            encode(
                ProgramStatus::Blocked(BlockedKind::Permission),
                Some("run\n\x1b]0;x\x07 shell")
            ),
            format!(
                "\x1b]7501;state=blocked:kind=permission:app=goose:msg={}\x1b\\",
                STANDARD.encode("run  ]0;x  shell")
            )
        );

        let long = "é".repeat(MAX_MSG_BYTES);
        let encoded = encode(ProgramStatus::Done, Some(&long));
        let msg = encoded
            .strip_prefix("\x1b]7501;state=done:app=goose:msg=")
            .and_then(|s| s.strip_suffix("\x1b\\"))
            .unwrap();
        assert_eq!(
            STANDARD.decode(msg).unwrap(),
            "é".repeat(MAX_MSG_BYTES / 2).as_bytes()
        );
    }

    fn reporter(last: Option<ProgramStatus>, name: Option<&str>, frame: usize) -> Reporter {
        Reporter {
            enabled: true,
            last,
            name: name.map(str::to_string),
            frame,
            turns: 1,
            listing: None,
            doing: Status::Idle,
        }
    }

    #[test]
    fn peers_see_the_session_busy_waiting_on_its_user_or_idle() {
        assert_eq!(doing(ProgramStatus::Working), Status::Busy);
        for kind in [BlockedKind::Permission, BlockedKind::Question] {
            assert_eq!(doing(ProgramStatus::Blocked(kind)), Status::Waiting);
        }
        for status in [
            ProgramStatus::Idle,
            ProgramStatus::Done,
            ProgramStatus::Error,
            ProgramStatus::Clear,
        ] {
            assert_eq!(doing(status), Status::Idle);
        }
    }

    #[test]
    fn the_title_names_the_session_after_a_mark_that_turns_while_it_works() {
        let named = Some("fix auth");
        let working = |frame| reporter(Some(ProgramStatus::Working), named, frame).title();
        assert_eq!(working(0), "\x1b]0;\u{25d0} fix auth\x07");
        assert_eq!(working(1), "\x1b]0;\u{25d1} fix auth\x07");
        assert_eq!(working(2), working(0));
        for status in [
            None,
            Some(ProgramStatus::Idle),
            Some(ProgramStatus::Done),
            Some(ProgramStatus::Error),
            Some(ProgramStatus::Blocked(BlockedKind::Permission)),
        ] {
            assert_eq!(
                reporter(status, named, 1).title(),
                "\x1b]0;\u{2733} fix auth\x07"
            );
        }
        // Closing hands the title back to the terminal.
        assert_eq!(
            reporter(Some(ProgramStatus::Clear), named, 0).title(),
            "\x1b]0;\x07"
        );
    }

    #[test]
    fn a_name_cannot_end_the_title_or_start_another_sequence() {
        let title = reporter(None, Some("x\x07\x1b]0;spoofed\u{202e}"), 0).title();
        assert_eq!(title, "\x1b]0;\u{2733} x]0;spoofed\x07");
    }

    #[test]
    fn an_unnamed_session_is_rabies_and_its_directory() {
        let dir = std::env::current_dir().unwrap();
        let dir = dir.file_name().unwrap().to_string_lossy();
        assert_eq!(
            reporter(None, None, 0).title(),
            format!("\x1b]0;\u{2733} rabies \u{b7} {dir}\x07")
        );
    }
}
