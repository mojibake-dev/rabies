//! The startup bat, shown beside the session info. Its eyes are red.
//!
//! The session prints it once, at rest. When rabies hosts the session ([`crate::host`]),
//! the host makes it flap: it sees every byte the session writes, so it knows where the
//! bat has scrolled to, and it redraws the bat there until the bat scrolls off the top of
//! the screen.
//!
//! The four poses are the top-left bat of an open-use GIF posted to r/IndieGaming
//! (<https://www.reddit.com/r/IndieGaming/comments/qef5ay/>), transcribed cell for cell.
//! The GIF holds each pose for about 60 ms.

use std::time::Duration;

use console::style;

const ROWS: usize = 4;
/// The widest pose, so every row pads to it and the column beside stays straight.
const WIDTH: usize = 7;
/// The screen column of the bat's left edge.
#[cfg(unix)]
const LEFT: u16 = 2;

/// Wings up, level, tucked, spread.
const POSES: [[&str; ROWS]; 4] = [
    [r"_    __", r"`\,,/.'", r#"  "-'"#, ""],
    ["", r"\_,,_/.", r#" `"-`'"#, ""],
    ["", "  ,,", r#" ,"-\"#, r" |, |;"],
    ["", "  ,,", r#".'"-`."#, r"\    /"],
];
pub(crate) const POSE_COUNT: usize = POSES.len();
/// Wings level: the pose the session prints and the bat settles in.
pub(crate) const REST: usize = 1;
pub(crate) const POSE_TIME: Duration = Duration::from_millis(60);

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
pub(crate) fn lines(index: usize, info: &[String]) -> Vec<String> {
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

/// Prints the bat at rest with `info` beside it, each line cut to the terminal's width:
/// a line that wrapped would run under the bat, and the host would no longer see it.
pub fn show(info: &[String]) {
    let cols = usize::from(console::Term::stdout().size().1);
    for line in lines(REST, info) {
        println!("{}", console::truncate_str(&line, cols - 1, "\u{2026}"));
    }
}

/// Whether `screen` shows pose `index` with its top row on screen row `top`.
#[cfg(unix)]
pub(crate) fn shown_at(screen: &vt100::Screen, top: u16, index: usize) -> bool {
    POSES[index].iter().zip(top..).all(|(row, screen_row)| {
        format!("{row:<WIDTH$}")
            .chars()
            .zip(LEFT..)
            .all(|(want, col)| {
                screen
                    .cell(screen_row, col)
                    .is_some_and(|cell| cell.contents().chars().next().unwrap_or(' ') == want)
            })
    })
}

/// The screen row of the resting bat's top, if `screen` shows one.
#[cfg(unix)]
pub(crate) fn find(screen: &vt100::Screen) -> Option<u16> {
    (0..screen.size().0.get()).find(|&top| shown_at(screen, top, REST))
}

/// Draws pose `index` with its top row on screen row `top`. It moves the cursor and
/// resets its colors; the host puts both back.
#[cfg(unix)]
pub(crate) fn draw(top: u16, index: usize) -> String {
    pose(index)
        .iter()
        .zip(top..)
        .map(|(row, screen_row)| format!("\x1b[{};{}H{row}", screen_row + 1, LEFT + 1))
        .collect()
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

    #[cfg(unix)]
    #[test]
    fn the_printed_bat_is_found_and_every_drawn_pose_is_recognized() {
        let info = ["a".to_string(), "b".to_string(), "c".to_string()];
        let mut parser = vt100::Parser::default();
        parser.process(b"prompt\r\n\r\n");
        for line in lines(REST, &info) {
            parser.process(format!("{line}\r\n").as_bytes());
        }
        assert_eq!(find(parser.screen()), Some(2));
        for index in 0..POSE_COUNT {
            parser.process(draw(2, index).as_bytes());
            assert!(shown_at(parser.screen(), 2, index));
            assert!(!shown_at(parser.screen(), 1, index));
            assert_eq!(
                parser
                    .screen()
                    .contents()
                    .lines()
                    .nth(3)
                    .map(|l| l.ends_with(" a")),
                Some(true)
            );
        }
    }
}
