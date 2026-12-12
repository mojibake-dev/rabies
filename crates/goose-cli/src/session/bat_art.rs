//! The startup bat, shown beside the session info. In a terminal it flaps; anywhere else it
//! is drawn once, at rest. Its eyes are red.
//!
//! An interactive session keeps it flapping while it stays where it was drawn: the thread
//! redraws it at its screen position, which holds only until the screen scrolls. So it
//! settles for good when the first input is sent, when the input grows past one row, or
//! when the window is resized, and it only starts when there is room below for the input
//! box without scrolling.
//!
//! The four poses are the top-left bat of an open-use GIF posted to r/IndieGaming
//! (<https://www.reddit.com/r/IndieGaming/comments/qef5ay/>), transcribed cell for cell.
//! The GIF holds each pose for about 60 ms.

use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use console::{style, Term};

const ROWS: usize = 4;
/// The widest pose, so every row pads to it and the column beside stays straight.
const WIDTH: usize = 7;

/// Wings up, level, tucked, spread.
const POSES: [[&str; ROWS]; 4] = [
    [r"_    __", r"`\,,/.'", r#"  "-'"#, ""],
    ["", r"\_,,_/.", r#" `"-`'"#, ""],
    ["", "  ,,", r#" ,"-\"#, r" |, |;"],
    ["", "  ,,", r#".'"-`."#, r"\    /"],
];
/// Wings level: the pose it settles in.
const REST: usize = 1;
const POSE_TIME: Duration = Duration::from_millis(60);
const FLAPS: usize = 3;

/// One pose's rows, padded before styling so the escape codes don't throw off the column
/// beside it.
fn pose(index: usize) -> [String; ROWS] {
    POSES[index].map(|row| {
        format!("{row:<WIDTH$}")
            .chars()
            .map(|c| match c {
                '"' => style(c).red().bold().to_string(),
                _ => c.to_string(),
            })
            .collect()
    })
}

/// The printed lines for one pose: the bat, with `info` beside its lower rows.
fn lines(index: usize, info: &[String]) -> Vec<String> {
    pose(index)
        .iter()
        .enumerate()
        .map(|(row, bat)| {
            let beside = row
                .checked_sub(1)
                .and_then(|i| info.get(i))
                .map_or("", String::as_str);
            format!("  {bat}   {beside}").trim_end().to_string()
        })
        .collect()
}

/// The poses to draw, in order: the flaps, then the rest pose.
fn frames() -> impl Iterator<Item = usize> {
    (0..FLAPS * POSES.len())
        .map(|n| n % POSES.len())
        .chain([REST])
}

/// Where the bat was drawn: its top row and the terminal's size then.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Anchor {
    top: u16,
    size: (u16, u16),
}

static ANCHOR: Mutex<Option<Anchor>> = Mutex::new(None);
static FLAPPING: Mutex<Option<(Arc<AtomicBool>, JoinHandle<()>)>> = Mutex::new(None);

/// Draws the bat with `info` beside it: a few flaps first when stdout is a terminal.
pub fn show(info: &[String]) {
    let term = Term::stdout();
    let animate = std::io::stdout().is_terminal()
        && std::env::var("TERM").map_or(true, |term| term != "dumb");
    if !animate {
        for line in lines(REST, info) {
            println!("{line}");
        }
        return;
    }
    for (n, index) in frames().enumerate() {
        if n > 0 {
            std::thread::sleep(POSE_TIME);
            let _ = term.move_cursor_up(ROWS);
        }
        for line in lines(index, info) {
            let _ = term.clear_line();
            let _ = term.write_line(&line);
        }
    }
    if let (Ok((_, row)), Ok(size)) = (crossterm::cursor::position(), crossterm::terminal::size()) {
        *ANCHOR.lock().unwrap() = row.checked_sub(ROWS as u16).map(|top| Anchor { top, size });
    }
}

/// Keeps the bat flapping while the prompt waits, when nothing has scrolled it since it
/// was drawn and the input box (`box_rows` from the cursor down) fits below. Call once,
/// with the cursor where the input starts.
pub fn keep_flapping(box_rows: u16) {
    let Some(anchor) = ANCHOR.lock().unwrap().take() else {
        return;
    };
    let (Ok((_, row)), Ok(size)) = (crossterm::cursor::position(), crossterm::terminal::size())
    else {
        return;
    };
    // At the bottom row, a newline scrolls; a cursor above it means nothing has yet.
    if size != anchor.size || row + box_rows + 1 >= size.1 {
        return;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let thread = std::thread::spawn(move || {
        for index in (0..POSES.len()).cycle() {
            std::thread::sleep(POSE_TIME);
            let resized = crossterm::terminal::size().map_or(true, |now| now != anchor.size);
            if flag.load(Ordering::Relaxed) || resized {
                if !resized {
                    draw_at(anchor.top, REST);
                }
                return;
            }
            draw_at(anchor.top, index);
        }
    });
    *FLAPPING.lock().unwrap() = Some((stop, thread));
}

/// Draws one pose over the bat's rows, in one write that leaves the cursor and its colors
/// where they were (DECSC/DECRC), so the input line is never disturbed.
fn draw_at(top: u16, index: usize) {
    let mut frame = String::from("\x1b7");
    for (i, row) in pose(index).iter().enumerate() {
        frame.push_str(&format!("\x1b[{};3H{row}", usize::from(top) + i + 1));
    }
    frame.push_str("\x1b8");
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(frame.as_bytes());
    let _ = out.flush();
}

/// Settles the bat at rest and stops the thread; after this nothing draws over the screen.
pub fn settle() {
    if let Some((stop, thread)) = FLAPPING.lock().unwrap().take() {
        stop.store(true, Ordering::Relaxed);
        let _ = thread.join();
    }
}

/// Settles the bat once the input could push the screen: a second row, by a newline or
/// by wrapping. Called on every keystroke, so it only flags the thread.
pub fn watch_input(line: &str) {
    let cols = usize::from(crossterm::terminal::size().map_or(80, |(cols, _)| cols));
    if line.contains('\n') || console::measure_text_width(line) + 4 >= cols {
        if let Some((stop, _)) = FLAPPING.lock().unwrap().as_ref() {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_pose_fits_the_column() {
        for pose in POSES {
            assert!(pose.iter().all(|row| row.chars().count() <= WIDTH));
        }
    }

    #[test]
    fn the_flaps_cycle_through_every_pose_and_settle_at_rest() {
        let frames: Vec<usize> = frames().collect();
        assert_eq!(frames.len(), FLAPS * POSES.len() + 1);
        assert!(frames.iter().all(|&pose| pose < POSES.len()));
        assert_eq!(&frames[..POSES.len()], &[0, 1, 2, 3]);
        assert_eq!(frames.last(), Some(&REST));
    }

    #[test]
    fn info_sits_beside_the_lower_rows() {
        let info = ["one".to_string(), "two".to_string(), "three".to_string()];
        let lines = lines(REST, &info);
        assert_eq!(lines.len(), ROWS);
        assert_eq!(lines[0], "");
        for (line, text) in lines[1..].iter().zip(&info) {
            assert_eq!(
                console::strip_ansi_codes(line).get(2 + WIDTH + 3..),
                Some(text.as_str())
            );
        }
    }
}
