//! rabies: the status line at the bottom of a turn. It says what the turn is doing, such
//! as waiting for the model, writing, or running a command, and for how long, and it stays
//! at the bottom while output scrolls above it: what a turn prints goes through [`print`],
//! which lifts the line, prints, and puts it back, as indicatif's `suspend` does for any
//! progress bar.
//!
//! Text printed under the line must end at a line break, since redrawing the line clears
//! the row the cursor is on; the streamed reply holds a partial line back while the
//! status line is up ([`super::streaming_buffer::MarkdownBuffer::set_whole_lines`]).
//!
//! During an interactive turn the input box sits under the line and takes keys
//! ([`super::typing`]); it comes down and stops reading with the line for a prompt.

use std::cell::{Cell, RefCell};
use std::io::IsTerminal;
use std::time::Duration;

use super::typing::KeyReader;
use crossterm::event::Event;
use tokio::sync::mpsc::UnboundedReceiver;

use goose::conversation::message::ToolNameParts;
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressState, ProgressStyle};
use rmcp::model::CallToolRequestParams;
use serde_json::Value;

const TICK: Duration = Duration::from_millis(100);

/// rabies: synchronized output (DEC private mode 2026). A terminal that supports it shows
/// what is written between these as one update, so a redraw of the line and the box under
/// it never shows half done; one that doesn't ignores them, and the host
/// ([`crate::host`]) writes each update whole anyway.
/// <https://gist.github.com/christianparpart/d8a62cc1ab659194337d73e399004036>
const SYNC_BEGIN: &str = "\x1b[?2026h";
const SYNC_END: &str = "\x1b[?2026l";

/// Set while [`print`] wraps a whole lift, print and redraw in one update. The mode does
/// not nest, so the draw target's own marks would end it early.
static WRAPPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// indicatif's terminal, each redraw marked as one synchronized update: the first write
/// after a flush opens it, the flush closes it.
#[derive(Debug)]
struct SyncedTerm {
    term: console::Term,
    open: std::sync::atomic::AtomicBool,
}

impl SyncedTerm {
    fn stderr() -> Self {
        Self {
            term: console::Term::buffered_stderr(),
            open: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn begin(&self) -> std::io::Result<()> {
        use std::sync::atomic::Ordering::SeqCst;
        if !WRAPPED.load(SeqCst) && !self.open.swap(true, SeqCst) {
            self.term.write_str(SYNC_BEGIN)?;
        }
        Ok(())
    }
}

impl indicatif::TermLike for SyncedTerm {
    fn width(&self) -> u16 {
        self.term.size().1
    }

    fn height(&self) -> u16 {
        self.term.size().0
    }

    fn move_cursor_up(&self, n: usize) -> std::io::Result<()> {
        self.begin()?;
        self.term.move_cursor_up(n)
    }

    fn move_cursor_down(&self, n: usize) -> std::io::Result<()> {
        self.begin()?;
        self.term.move_cursor_down(n)
    }

    fn move_cursor_right(&self, n: usize) -> std::io::Result<()> {
        self.begin()?;
        self.term.move_cursor_right(n)
    }

    fn move_cursor_left(&self, n: usize) -> std::io::Result<()> {
        self.begin()?;
        self.term.move_cursor_left(n)
    }

    fn write_line(&self, s: &str) -> std::io::Result<()> {
        self.begin()?;
        self.term.write_line(s)
    }

    fn write_str(&self, s: &str) -> std::io::Result<()> {
        self.begin()?;
        self.term.write_str(s)
    }

    fn clear_line(&self) -> std::io::Result<()> {
        self.begin()?;
        self.term.clear_line()
    }

    fn flush(&self) -> std::io::Result<()> {
        if self.open.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.term.write_str(SYNC_END)?;
        }
        self.term.flush()
    }
}

/// Where the line and the box are drawn, at most 20 times a second, as indicatif's own
/// stderr target draws.
fn target() -> ProgressDrawTarget {
    ProgressDrawTarget::term_like_with_hz(Box::new(SyncedTerm::stderr()), 20)
}

/// One synchronized update around [`print`]'s lift, print and redraw, closed even if the
/// printing panics.
struct Wrapped;

impl Wrapped {
    fn open() -> Self {
        use std::io::Write;
        let mut err = std::io::stderr();
        let _ = err.write_all(SYNC_BEGIN.as_bytes());
        let _ = err.flush();
        WRAPPED.store(true, std::sync::atomic::Ordering::SeqCst);
        Self
    }
}

impl Drop for Wrapped {
    fn drop(&mut self) {
        use std::io::Write;
        // What was printed goes before the update ends.
        let _ = std::io::stdout().flush();
        WRAPPED.store(false, std::sync::atomic::Ordering::SeqCst);
        let mut err = std::io::stderr();
        let _ = err.write_all(SYNC_END.as_bytes());
        let _ = err.flush();
    }
}
/// The longest command or path the line quotes.
const SUBJECT_CHARS: usize = 60;

struct Status {
    bars: MultiProgress,
    line: ProgressBar,
    /// The input box under the line, and what reads the keys typed into it.
    typing: Option<(ProgressBar, KeyReader)>,
    /// rabies: the task list, pinned between the line and the input box while a task on
    /// it is open ([`show_tasks`]).
    tasks: Option<ProgressBar>,
}

thread_local! {
    static STATUS: RefCell<Option<Status>> = const { RefCell::new(None) };
    /// Set while [`print`] runs, when the line must not be touched: its bars are locked.
    static PRINTING: Cell<bool> = const { Cell::new(false) };
    /// What [`set`] was asked to say while [`print`] ran.
    static DEFERRED: RefCell<Option<String>> = const { RefCell::new(None) };
    /// What [`show_input`] was asked to show while [`print`] ran.
    static DEFERRED_INPUT: RefCell<Option<String>> = const { RefCell::new(None) };
    /// Whether [`show_tasks`] was asked for while [`print`] ran.
    static DEFERRED_TASKS: Cell<bool> = const { Cell::new(false) };
}

fn line_style(interrupt: &'static str) -> ProgressStyle {
    ProgressStyle::with_template("  {spinner:.dim} {msg}{took:.dim}")
        .expect("the status template parses")
        .tick_chars("⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏ ")
        .with_key(
            "took",
            move |state: &ProgressState, out: &mut dyn std::fmt::Write| {
                let secs = state.elapsed().as_secs();
                let took = match secs {
                    0..60 => format!("{secs}s"),
                    _ => format!("{}m {:02}s", secs / 60, secs % 60),
                };
                let _ = write!(out, " · {took} · {interrupt} to interrupt");
            },
        )
}

/// Puts the status line up saying `doing`, or changes what it says if it is up. Only on
/// a terminal.
pub fn begin(doing: &str) {
    if !std::io::stderr().is_terminal() {
        return;
    }
    let up = STATUS.with(|status| status.borrow().is_some());
    if up {
        set(doing);
        return;
    }
    let bars = MultiProgress::with_draw_target(target());
    let line = bars.add(
        ProgressBar::new_spinner()
            .with_style(line_style("ctrl+c"))
            .with_message(doing.to_string()),
    );
    line.enable_steady_tick(TICK);
    STATUS.with(|status| {
        *status.borrow_mut() = Some(Status {
            bars,
            line,
            typing: None,
            tasks: None,
        })
    });
    show_tasks();
}

/// Changes what the line says, if it is up.
pub fn set(doing: &str) {
    if PRINTING.with(Cell::get) {
        DEFERRED.with(|deferred| *deferred.borrow_mut() = Some(doing.to_string()));
        return;
    }
    STATUS.with(|status| {
        if let Some(status) = status.borrow().as_ref() {
            status.line.set_message(doing.to_string());
        }
    });
}

/// Whether the line is up.
pub fn is_up() -> bool {
    STATUS.with(|status| status.borrow().is_some())
}

/// Runs `f`, which prints, with the line lifted out of its way.
pub fn print<R>(f: impl FnOnce() -> R) -> R {
    let bars = STATUS.with(|status| status.borrow().as_ref().map(|s| s.bars.clone()));
    let Some(bars) = bars.filter(|_| !PRINTING.with(Cell::get)) else {
        return f();
    };
    PRINTING.with(|printing| printing.set(true));
    let result = {
        let _update = Wrapped::open();
        bars.suspend(f)
    };
    PRINTING.with(|printing| printing.set(false));
    if let Some(doing) = DEFERRED.with(|deferred| deferred.borrow_mut().take()) {
        set(&doing);
    }
    if let Some(input) = DEFERRED_INPUT.with(|deferred| deferred.borrow_mut().take()) {
        show_input(input);
    }
    if DEFERRED_TASKS.with(|deferred| deferred.replace(false)) {
        show_tasks();
    }
    result
}

/// Takes the line down for a prompt, which owns the screen and the keys until [`resume`].
pub fn pause() {
    STATUS.with(|status| {
        if let Some(status) = status.borrow().as_ref() {
            if let Some((_, keys)) = &status.typing {
                keys.pause();
            }
            let _ = status.bars.clear();
            status.bars.set_draw_target(ProgressDrawTarget::hidden());
        }
    });
}

/// Puts the line back after [`pause`].
pub fn resume() {
    STATUS.with(|status| {
        if let Some(status) = status.borrow().as_ref() {
            status.bars.set_draw_target(target());
            status.line.tick();
            if let Some((_, keys)) = &status.typing {
                keys.resume();
            }
        }
    });
}

/// Puts the line up for a turn and takes it down when dropped, however the turn ends.
/// With `typing`, the input box stays up under the line, and the keys typed into it
/// arrive on the receiver; on a terminal only.
#[must_use]
pub fn turn(doing: &str, typing: bool) -> (Turn, Option<UnboundedReceiver<Event>>) {
    begin(doing);
    let keys = STATUS.with(|status| {
        let mut status = status.borrow_mut();
        let status = status
            .as_mut()
            .filter(|status| typing && status.typing.is_none())?;
        let (reader, keys) = KeyReader::start()?;
        let input = status.bars.add(
            ProgressBar::new_spinner()
                .with_style(ProgressStyle::with_template("{msg}").expect("{msg} parses")),
        );
        status.line.set_style(line_style("esc"));
        status.typing = Some((input, reader));
        Some(keys)
    });
    (Turn, keys)
}

/// Shows `text` in the input box, if it is up.
pub fn show_input(text: String) {
    if PRINTING.with(Cell::get) {
        DEFERRED_INPUT.with(|deferred| *deferred.borrow_mut() = Some(text));
        return;
    }
    STATUS.with(|status| {
        if let Some((input, _)) = status.borrow().as_ref().and_then(|s| s.typing.as_ref()) {
            input.set_message(text);
        }
    });
}

/// rabies: pins the task list ([`super::output::pinned_task_rows`]) under the line, above
/// the input box, as Claude Code keeps its list above the prompt; it comes down once no
/// task is open. Only while the line is up: between turns the prompt pins it.
pub fn show_tasks() {
    if PRINTING.with(Cell::get) {
        DEFERRED_TASKS.with(|deferred| deferred.set(true));
        return;
    }
    let rows = super::output::pinned_task_rows();
    STATUS.with(|status| {
        let mut status = status.borrow_mut();
        let Some(status) = status.as_mut() else {
            return;
        };
        match (rows.is_empty(), status.tasks.take()) {
            (true, Some(bar)) => {
                bar.finish_and_clear();
                status.bars.remove(&bar);
            }
            (true, None) => {}
            (false, Some(bar)) => {
                bar.set_message(rows.join("\n"));
                status.tasks = Some(bar);
            }
            (false, None) => {
                let bar = ProgressBar::new_spinner()
                    .with_style(ProgressStyle::with_template("{msg}").expect("{msg} parses"))
                    .with_message(rows.join("\n"));
                status.tasks = Some(status.bars.insert_after(&status.line, bar));
            }
        }
    });
}

pub struct Turn;

impl Drop for Turn {
    fn drop(&mut self) {
        end();
    }
}

/// Takes the line down for good at the end of a turn.
pub fn end() {
    if let Some(status) = STATUS.with(|status| status.borrow_mut().take()) {
        if let Some((input, keys)) = status.typing {
            drop(keys);
            input.finish_and_clear();
        }
        if let Some(tasks) = status.tasks {
            tasks.finish_and_clear();
        }
        status.line.finish_and_clear();
        let _ = status.bars.clear();
    }
}

/// Adds `bar`, such as the last lines of a running command, just above the line. Without
/// a line up, it gets bars of its own.
pub fn add_above(bar: ProgressBar) -> (MultiProgress, ProgressBar) {
    STATUS.with(|status| match status.borrow().as_ref() {
        Some(status) => {
            let bar = status.bars.insert_before(&status.line, bar);
            (status.bars.clone(), bar)
        }
        None => {
            let bars = MultiProgress::new();
            let bar = bars.add(bar);
            (bars, bar)
        }
    })
}

/// What running `call` is, for the line: the command a shell runs, the file an edit
/// changes, and so on.
pub fn doing_tool(call: &CallToolRequestParams) -> String {
    let arg = |key: &str| {
        call.arguments
            .as_ref()
            .and_then(|args| args.get(key))
            .and_then(Value::as_str)
            .map(subject)
    };
    let name = ToolNameParts::from(call.name.as_ref()).tool_name;
    match (name, arg("command"), arg("path")) {
        ("shell", Some(command), _) => format!("Running {command}"),
        ("edit", _, Some(path)) => format!("Editing {path}"),
        ("write", _, Some(path)) => format!("Writing {path}"),
        ("tree", _, path) => format!("Listing {}", path.as_deref().unwrap_or(".")),
        ("read_image", _, Some(path)) => format!("Looking at {path}"),
        ("excerpt", _, _) => {
            let op = arg("op").unwrap_or_else(|| "outline".to_string());
            let target = arg("target").or_else(|| arg("path"));
            match target {
                Some(target) => format!("Reading {target} ({op})"),
                None => format!("Reading the code ({op})"),
            }
        }
        ("splice", _, _) => "Editing files".to_string(),
        ("subagent" | "delegate", _, _) => "Running a subagent".to_string(),
        ("present_plan", _, _) => "Presenting the plan".to_string(),
        ("task_create", _, _) => "Adding tasks to the task list".to_string(),
        ("task_get", _, _) => "Reading a task".to_string(),
        ("task_update", _, _) => {
            let id = call
                .arguments
                .as_ref()
                .and_then(|args| args.get("task_id"))
                .and_then(Value::as_u64);
            let task = id.map_or_else(|| "a task".to_string(), |id| format!("task #{id}"));
            match arg("status").as_deref() {
                Some("in_progress") => format!("Starting {task}"),
                Some("completed") => format!("Completing {task}"),
                Some("deleted") => format!("Deleting {task}"),
                _ => format!("Updating {task}"),
            }
        }
        (other, _, _) => format!("Running {other}"),
    }
}

/// `text`'s first line, cut to fit the line.
pub(super) fn subject(text: &str) -> String {
    let first = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let more = text.trim().lines().count() > 1;
    let mut cut: String = first.trim().chars().take(SUBJECT_CHARS).collect();
    if more || first.trim().chars().count() > SUBJECT_CHARS {
        cut.push('…');
    }
    cut
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, args: Value) -> CallToolRequestParams {
        CallToolRequestParams::new(name.to_string())
            .with_arguments(args.as_object().unwrap().clone())
    }

    #[test]
    fn says_what_a_tool_call_does() {
        let shell = call("shell", json!({"command": "cargo test\n  -p goose"}));
        assert_eq!(doing_tool(&shell), "Running cargo test…");
        let edit = call(
            "edit",
            json!({"path": "src/lib.rs", "before": "a", "after": "b"}),
        );
        assert_eq!(doing_tool(&edit), "Editing src/lib.rs");
        let show = call("excerpt", json!({"op": "show", "target": "fn plan"}));
        assert_eq!(doing_tool(&show), "Reading fn plan (show)");
        let other = call("fetch", json!({}));
        assert_eq!(doing_tool(&other), "Running fetch");
        let done = call("task_update", json!({"task_id": 2, "status": "completed"}));
        assert_eq!(doing_tool(&done), "Completing task #2");
        let edit = call("task_update", json!({"task_id": 2, "subject": "x"}));
        assert_eq!(doing_tool(&edit), "Updating task #2");
        let add = call("task_create", json!({"tasks": [{"subject": "x"}]}));
        assert_eq!(doing_tool(&add), "Adding tasks to the task list");
    }

    #[test]
    fn a_long_command_is_cut() {
        let long = "x".repeat(SUBJECT_CHARS + 10);
        let said = subject(&long);
        assert_eq!(said.chars().count(), SUBJECT_CHARS + 1);
        assert!(said.ends_with('…'));
    }

    #[test]
    fn off_a_terminal_nothing_is_up_and_printing_just_runs() {
        // Tests run with stderr captured, so the line never goes up.
        begin("Waiting for the model");
        assert!(!is_up() || std::io::stderr().is_terminal());
        assert_eq!(print(|| 7), 7);
        end();
        assert!(!is_up());
    }
}
