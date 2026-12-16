use console::Term;
#[cfg(not(windows))]
use crossterm::event::{self, Event, KeyEventKind};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
#[cfg(not(windows))]
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use std::io;
#[cfg(not(windows))]
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[cfg(any(windows, test))]
mod console_line;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(super) use windows::{discard_input, read_line};

#[cfg(not(windows))]
struct RawMode;

#[cfg(not(windows))]
impl RawMode {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        Ok(Self)
    }
}

#[cfg(not(windows))]
impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
    }
}

#[cfg(not(windows))]
fn next_key(cancel: &CancellationToken) -> io::Result<Option<KeyEvent>> {
    while !cancel.is_cancelled() && !input_closed()? {
        match event::poll(Duration::from_millis(50)) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
        if input_closed()? {
            return Ok(None);
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        if is_cancel_key(key) {
            return Ok(None);
        }
        if !cancel.is_cancelled() {
            return Ok(Some(key));
        }
    }
    Ok(None)
}

fn is_cancel_key(key: KeyEvent) -> bool {
    key.code == KeyCode::Esc
        || (matches!(key.code, KeyCode::Char('c' | 'C'))
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT))
}

#[cfg(unix)]
pub(super) fn input_closed() -> io::Result<bool> {
    let mut input = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    if unsafe { libc::poll(&mut input, 1, 0) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(input.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0)
}

#[cfg(not(unix))]
pub(super) fn input_closed() -> io::Result<bool> {
    Ok(false)
}

pub(super) fn form_text(text: &str, width: u16) -> String {
    let options = textwrap::Options::new(usize::from(width).max(4))
        .initial_indent("| ")
        .subsequent_indent("| ");
    textwrap::fill(text, options)
}

pub(super) fn output() -> Term {
    let stderr = Term::stderr();
    if stderr.is_term() {
        stderr
    } else {
        Term::stdout()
    }
}

pub(super) fn choose(
    prompt: &str,
    options: &[&str],
    selected: usize,
    shortcuts: &[char],
    cancel: &CancellationToken,
) -> io::Result<Option<usize>> {
    Ok(
        pick(prompt, options, selected, shortcuts, None, cancel)?.and_then(|picked| match picked {
            Picked::Row(index) => Some(index),
            Picked::Wrote(_) => None,
        }),
    )
}

/// rabies: what a pick from a list came to: a row, or what was typed into the row that
/// takes text.
pub(super) enum Picked {
    Row(usize),
    Wrote(String),
}

/// rabies: a list to pick a row from, as [`choose`], where the row `write_in` (an answer
/// in the user's own words) is a text field, as in Claude Code's questions: typing goes
/// into it from any row, and Enter there sends what was typed. Arrows move between rows,
/// and within the text on that row.
pub(super) fn pick(
    prompt: &str,
    options: &[&str],
    mut selected: usize,
    shortcuts: &[char],
    write_in: Option<usize>,
    cancel: &CancellationToken,
) -> io::Result<Option<Picked>> {
    let term = Term::stderr();
    if !prompt.is_empty() {
        term.write_line(&form_text(prompt, term.size().1))?;
    }
    #[cfg(windows)]
    let stdin = io::stdin().lock();
    #[cfg(windows)]
    let mut input = match windows::Input::new(&stdin)? {
        windows::Input::Console(handle, mode) => windows::ConsoleInput::enter(handle, mode)?,
        windows::Input::Pipe(handle) => {
            return Ok(windows::choose_from_pipe(
                handle, &term, options, selected, shortcuts, cancel,
            )?
            .map(Picked::Row));
        }
    };
    #[cfg(not(windows))]
    let _raw_mode = RawMode::enter()?;
    #[cfg(unix)]
    // The use-dev-tty reader honors its poll timeout when stdin is nonblocking.
    let mut stdin = super::cancellable_stdin::Input::new(io::stdin().lock(), cancel)?;
    let mut previous_rows = 0;
    let mut text = cliclack::StringCursor::default();

    let choice = loop {
        if previous_rows > 0 {
            term.clear_last_lines(previous_rows)?;
        }
        let (height, width) = term.size();
        let room = usize::from(width.saturating_sub(4));
        let keys_row = usize::from(write_in.is_some());
        let rows = usize::from(height.saturating_sub(2 + keys_row as u16)).clamp(1, options.len());
        let start = (selected + 1).saturating_sub(rows);
        for (index, label) in options.iter().enumerate().skip(start).take(rows) {
            let marker = if index == selected { "›" } else { " " };
            let shown = if Some(index) == write_in {
                written_row(&text, label, index == selected, room)
            } else {
                console::truncate_str(label, room, "…").into_owned()
            };
            term.write_str(&format!("| {marker} {shown}\r\n"))?;
        }
        previous_rows = rows;
        if write_in.is_some() {
            let keys = "\u{2191}\u{2193} to pick \u{00B7} type to answer in your own words \u{00B7} enter to send \u{00B7} esc to stop";
            let keys = console::truncate_str(keys, usize::from(width.saturating_sub(4)), "…");
            term.write_str(&format!("|   {}\r\n", console::style(keys).dim()))?;
            previous_rows += 1;
        }

        #[cfg(windows)]
        let key = input.next_key(cancel)?;
        #[cfg(not(windows))]
        let key = next_key(cancel)?;
        let Some(key) = key else {
            break None;
        };
        let writing = write_in.is_some_and(|row| row == selected);
        let typed = matches!(key.code, KeyCode::Char(_))
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Enter if writing => {
                let answer = text.to_string();
                if !answer.trim().is_empty() {
                    break Some(Picked::Wrote(answer.trim().to_string()));
                }
            }
            KeyCode::Enter => break Some(Picked::Row(selected)),
            KeyCode::Char(value) if typed && write_in.is_some() => {
                selected = write_in.unwrap_or(selected);
                text.insert(value);
            }
            KeyCode::Backspace if writing => text.delete_left(),
            KeyCode::Delete if writing => text.delete_right(),
            KeyCode::Left if writing => text.move_left(),
            KeyCode::Right if writing => text.move_right(),
            KeyCode::Home if writing => text.move_home(),
            KeyCode::End if writing => text.move_end(),
            KeyCode::Up | KeyCode::Left | KeyCode::Char('k' | 'h') => {
                selected = if shortcuts.is_empty() {
                    selected.saturating_sub(1)
                } else {
                    1 - selected
                };
            }
            KeyCode::Down | KeyCode::Right | KeyCode::Char('j' | 'l') => {
                selected = if shortcuts.is_empty() {
                    (selected + 1).min(options.len() - 1)
                } else {
                    1 - selected
                };
            }
            KeyCode::Home => selected = 0,
            KeyCode::End => selected = options.len() - 1,
            KeyCode::Char(value) => {
                if let Some(index) = shortcuts
                    .iter()
                    .position(|&shortcut| shortcut.eq_ignore_ascii_case(&value))
                {
                    break Some(Picked::Row(index));
                }
            }
            _ => {}
        }
    };
    // rabies: a list that takes text leaves only the answer given, under its question.
    if write_in.is_some() && previous_rows > 0 {
        term.clear_last_lines(previous_rows)?;
        let given = match &choice {
            Some(Picked::Wrote(text)) => Some(text.as_str()),
            Some(Picked::Row(index)) => options.get(*index).copied(),
            None => None,
        };
        if let Some(given) = given {
            let width = usize::from(term.size().1.saturating_sub(4));
            let given = console::truncate_str(given, width, "…");
            term.write_str(&format!("| \u{203A} {given}\r\n"))?;
        }
    }
    #[cfg(unix)]
    if !input_closed()? {
        stdin.discard_terminal_input()?;
        // A nonzero timeout lets the use-dev-tty reader visit its parser queue.
        discard_events(Duration::from_millis(1))?;
    }
    #[cfg(windows)]
    input.discard()?;
    Ok(choice)
}

/// rabies: the row that takes text, in `room` columns: its label until something is
/// typed, dim with the cursor before it while the row is picked; then what is typed, the
/// cursor shown on it while picked and kept in view.
fn written_row(text: &cliclack::StringCursor, label: &str, picked: bool, room: usize) -> String {
    if text.is_empty() {
        let label = console::truncate_str(label, room.saturating_sub(1), "…").into_owned();
        return if picked {
            format!(
                "{}{}",
                console::style(" ").reverse(),
                console::style(label).dim()
            )
        } else {
            label
        };
    }
    let chars: Vec<char> = text.to_string().chars().collect();
    let cursor = text.split().0.chars().count();
    let room = room.max(3);
    // The text from where the cursor stays in view, an ellipsis for what is cut before.
    let first = (cursor + 2).saturating_sub(room);
    let mut row = String::new();
    let mut shown = 0;
    if first > 0 {
        row.push('…');
        shown = 1;
    }
    for index in first + usize::from(first > 0)..=chars.len() {
        if shown >= room {
            break;
        }
        match chars.get(index) {
            Some(value) if picked && index == cursor => {
                row.push_str(&console::style(value).reverse().to_string())
            }
            Some(value) => row.push(*value),
            None if picked && index == cursor => {
                row.push_str(&console::style(" ").reverse().to_string())
            }
            None => {}
        }
        shown += 1;
    }
    row
}

pub(super) fn confirm(
    prompt: &str,
    initial: bool,
    cancel: &CancellationToken,
) -> io::Result<Option<bool>> {
    if !Term::stderr().is_term() {
        let default = if initial { "Y/n" } else { "y/N" };
        loop {
            let term = Term::stdout();
            let prompt = form_text(&format!("{prompt} [{default}]"), term.size().1);
            term.write_str(&format!("{prompt} "))?;
            term.flush()?;
            match super::read_line(cancel)?.as_deref() {
                Some("") => return Ok(Some(initial)),
                Some("y" | "Y" | "yes") => return Ok(Some(true)),
                Some("n" | "N" | "no") => return Ok(Some(false)),
                None => return Ok(None),
                _ => term.write_line("Enter yes or no.")?,
            }
        }
    }

    choose(
        prompt,
        &["Yes", "No"],
        usize::from(!initial),
        &['y', 'n'],
        cancel,
    )
    .map(|choice| choice.map(|index| index == 0))
}

#[cfg(unix)]
fn discard_events(timeout: Duration) -> io::Result<()> {
    while event::poll(timeout)? {
        event::read()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unverified_form_text_keeps_its_prefix_on_wrapped_lines() {
        let text = "First line\nA long field with Requested by: someone else";
        let rendered = form_text(text, 19);
        assert!(rendered.lines().count() > text.lines().count());
        for line in rendered.lines() {
            assert!(line.starts_with("| "), "{line:?}");
            assert!(console::measure_text_width(line) <= 19, "{line:?}");
        }
    }
}
