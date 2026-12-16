//! rabies: the lists `/mode` and `/effort` open when given nothing, as `/model` does:
//! the current choice first, picked with the arrows.
//!
//! `/effort` follows Claude Code's: the levels the model supports, max the default, and
//! ultra mode, which Claude Code toggles in the same place
//! (its ultracode). Ultra is a mode, not a level: it does not change how hard the model
//! thinks, only whether Lyssa splits big work across subagents.

use goose::config::GooseMode;
use oi_kit_providers::model::ModelConfig;
use oi_kit_providers::thinking::ThinkingEffort;

/// What `/effort` was asked to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EffortPick {
    /// The default, max. Clears the saved level.
    Auto,
    Level(ThinkingEffort),
    /// Ultra mode on or off.
    Ultra(bool),
}

const MODES: [(GooseMode, &str); 4] = [
    (
        GooseMode::Auto,
        "runs tools without asking; the sandbox still guards the shell",
    ),
    (
        GooseMode::Approve,
        "asks before each tool call that changes something",
    ),
    (
        GooseMode::SmartApprove,
        "asks only for the calls a check judges risky",
    ),
    (
        GooseMode::Plan,
        "reads and plans; nothing changes until you approve (this session only)",
    ),
];

/// The mode picked, or `None` when the list was left with Esc.
pub fn pick_mode(current: GooseMode) -> Option<GooseMode> {
    let rows: Vec<(GooseMode, &str, String)> = MODES
        .iter()
        .map(|(mode, does)| {
            let hint = if *mode == current {
                format!("current; {does}")
            } else {
                does.to_string()
            };
            (*mode, super::rabies_ui::mode_label(*mode), hint)
        })
        .collect();
    cliclack::select("Which mode? Shift+Tab cycles them too")
        .items(&rows)
        .initial_value(current)
        .interact()
        .ok()
}

/// The levels the model takes, as its catalog lists them, or all of them.
pub fn effort_levels(model: &ModelConfig, provider: &str) -> Vec<ThinkingEffort> {
    model.thinking_effort_levels(provider).unwrap_or_else(|| {
        vec![
            ThinkingEffort::Off,
            ThinkingEffort::Low,
            ThinkingEffort::Medium,
            ThinkingEffort::High,
            ThinkingEffort::Max,
        ]
    })
}

/// A level the model takes: `wanted` if it does, else the highest it takes below it, else
/// its lowest, as Claude Code falls back.
pub fn fit(wanted: ThinkingEffort, levels: &[ThinkingEffort]) -> ThinkingEffort {
    levels
        .iter()
        .copied()
        .filter(|level| *level <= wanted)
        .max()
        .or_else(|| levels.iter().copied().min())
        .unwrap_or(wanted)
}

fn level_hint(level: ThinkingEffort) -> &'static str {
    match level {
        ThinkingEffort::Off => "no extended thinking",
        ThinkingEffort::Low => "quick answers, least thinking",
        ThinkingEffort::Medium => "a balance of speed and depth",
        ThinkingEffort::High => "thinks harder before acting",
        ThinkingEffort::Max => "the deepest thinking; the default",
    }
}

/// The pick, or `None` when the list was left with Esc.
pub fn pick_effort(
    levels: &[ThinkingEffort],
    current: Option<ThinkingEffort>,
    ultra: bool,
) -> Option<EffortPick> {
    let mark = |hint: &str, here: bool| {
        if here {
            format!("current; {hint}")
        } else {
            hint.to_string()
        }
    };
    let mut rows: Vec<(EffortPick, String, String)> = levels
        .iter()
        .map(|level| {
            (
                EffortPick::Level(*level),
                level.to_string(),
                mark(level_hint(*level), current == Some(*level)),
            )
        })
        .collect();
    rows.push(if ultra {
        (
            EffortPick::Ultra(false),
            "ultra: turn off".to_string(),
            "ultra mode is on; Lyssa works alone again".to_string(),
        )
    } else {
        (
            EffortPick::Ultra(true),
            "ultra: turn on".to_string(),
            "big work split across subagents with orchestrate; this session only".to_string(),
        )
    });
    let initial = EffortPick::Level(current.unwrap_or(ThinkingEffort::Max));
    cliclack::select("How hard should the model think?")
        .items(&rows)
        .initial_value(initial)
        .interact()
        .ok()
}

/// `/effort <arg>`: a level by name (Claude Code's `xhigh` is `max` here), `auto`, or
/// `ultra` (which toggles), `ultra on` or `ultra off`.
pub fn parse_effort(arg: &str, ultra: bool) -> Result<EffortPick, String> {
    let arg = arg.trim().to_lowercase();
    match arg.split_whitespace().collect::<Vec<_>>().as_slice() {
        ["auto"] | ["default"] => Ok(EffortPick::Auto),
        ["ultra"] => Ok(EffortPick::Ultra(!ultra)),
        ["ultra", "on"] => Ok(EffortPick::Ultra(true)),
        ["ultra", "off"] => Ok(EffortPick::Ultra(false)),
        [level] => level.parse().map(EffortPick::Level).map_err(|_| {
            format!("Unknown effort '{arg}'. Use auto, off, low, medium, high, max or ultra.")
        }),
        _ => Err(format!(
            "Unknown effort '{arg}'. Use auto, off, low, medium, high, max or ultra."
        )),
    }
}

/// `/autocompact <arg>`, as Claude Code's takes it
/// (<https://code.claude.com/docs/en/model-config#set-the-auto-compact-window>): `auto`
/// for the model's default (`None`), else a token count, `500k` or `1M`, or a bare number
/// from 100 to 1000 meaning thousands; at least 100K.
pub fn parse_window(arg: &str) -> Result<Option<usize>, String> {
    let arg = arg.trim().to_lowercase();
    if matches!(arg.as_str(), "auto" | "default") {
        return Ok(None);
    }
    let unknown = || {
        format!("Unknown window '{arg}'. Use auto, a token count, 500k or 1M, or 100 to 1000 for thousands.")
    };
    let (number, scale) = match arg.strip_suffix('k') {
        Some(number) => (number, 1_000.0),
        None => match arg.strip_suffix('m') {
            Some(number) => (number, 1_000_000.0),
            None => (arg.as_str(), 1.0),
        },
    };
    let number: f64 = number.trim().parse().map_err(|_| unknown())?;
    if !number.is_finite() || number <= 0.0 {
        return Err(unknown());
    }
    let tokens = if scale == 1.0 && (100.0..=1000.0).contains(&number) {
        number * 1_000.0
    } else {
        number * scale
    } as usize;
    if tokens < goose::context_mgmt::MIN_AUTO_COMPACT_WINDOW {
        return Err("The auto-compact window is at least 100K tokens.".to_string());
    }
    Ok(Some(tokens))
}

/// Tokens as `/autocompact` shows them: `400K`, `1M`, `1.5M`.
pub fn tokens_shown(tokens: usize) -> String {
    if tokens >= 1_000_000 {
        let millions = tokens as f64 / 1_000_000.0;
        format!("{}M", (millions * 10.0).round() / 10.0)
    } else {
        format!("{}K", (tokens as f64 / 1_000.0).round())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ThinkingEffort::*;

    #[test]
    fn windows_parse_as_claude_code_takes_them() {
        assert_eq!(parse_window("auto"), Ok(None));
        assert_eq!(parse_window("200000"), Ok(Some(200_000)));
        assert_eq!(parse_window("500k"), Ok(Some(500_000)));
        assert_eq!(parse_window(" 1M "), Ok(Some(1_000_000)));
        assert_eq!(parse_window("200"), Ok(Some(200_000)));
        assert_eq!(parse_window("1.5m"), Ok(Some(1_500_000)));
        assert!(parse_window("50k").is_err());
        assert!(parse_window("99").is_err());
        assert!(parse_window("lots").is_err());
        assert_eq!(tokens_shown(400_000), "400K");
        assert_eq!(tokens_shown(1_000_000), "1M");
        assert_eq!(tokens_shown(320_000), "320K");
    }

    #[test]
    fn efforts_parse_as_claude_code_names_them() {
        assert_eq!(parse_effort("high", false), Ok(EffortPick::Level(High)));
        assert_eq!(parse_effort(" XHigh ", false), Ok(EffortPick::Level(Max)));
        assert_eq!(parse_effort("auto", false), Ok(EffortPick::Auto));
        assert_eq!(parse_effort("ultra", false), Ok(EffortPick::Ultra(true)));
        assert_eq!(parse_effort("ultra", true), Ok(EffortPick::Ultra(false)));
        assert_eq!(
            parse_effort("ultra off", false),
            Ok(EffortPick::Ultra(false))
        );
        assert!(parse_effort("hard", false).is_err());
        assert!(parse_effort("high please", false).is_err());
    }

    #[test]
    fn a_level_the_model_lacks_falls_back_below_it() {
        let glm = [Low, High, Max];
        assert_eq!(fit(Medium, &glm), Low);
        assert_eq!(fit(High, &glm), High);
        assert_eq!(fit(Off, &glm), Low, "nothing below: the lowest it takes");
        assert_eq!(fit(Medium, &[Off, Low, Medium, High, Max]), Medium);
    }
}
