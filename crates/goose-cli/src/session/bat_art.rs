//! The startup bat, shown beside the session info. Its eyes are red.

use console::style;

const BAT: [&str; 3] = [
    r" ._      /\_/\      _.",
    r" | '-.._( o o )_..-' |",
    r"  \_/\_/ \_v_/ \_/\_/",
];

/// The widest row, so every row pads to it and the column beside stays straight.
const WIDTH: usize = 22;

/// The bat's rows, padded before styling so the escape codes don't throw off the column
/// beside it.
pub fn rows() -> Vec<String> {
    BAT.iter()
        .map(|row| {
            format!("{row:<WIDTH$}")
                .chars()
                .map(|c| match c {
                    'o' => style(c).red().bold().to_string(),
                    _ => c.to_string(),
                })
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bat_fits_its_column_and_has_two_eyes() {
        assert!(BAT.iter().all(|row| row.chars().count() <= WIDTH));
        assert_eq!(
            BAT.iter()
                .map(|row| row.matches('o').count())
                .sum::<usize>(),
            2
        );
        assert_eq!(rows().len(), BAT.len());
    }
}
