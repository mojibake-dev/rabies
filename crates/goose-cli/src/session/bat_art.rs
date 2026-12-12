//! The startup bat, shown beside the session info. In a terminal it flaps a few times and
//! settles; anywhere else it is drawn once, at rest. Its eyes are red.
//!
//! The four poses are the top-left bat of an open-use GIF posted to r/IndieGaming
//! (<https://www.reddit.com/r/IndieGaming/comments/qef5ay/>), transcribed cell for cell.
//! The GIF holds each pose for about 60 ms.

use std::io::IsTerminal;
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
