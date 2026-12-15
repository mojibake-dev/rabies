//! rabies: the lists `/mode` and `/effort` open when given nothing, as `/model` does:
//! the current choice first, picked with the arrows.
//!
//! `/effort` follows Claude Code's: the levels the model supports, `auto` to send none
//! and let the model decide, and ultra mode, which Claude Code toggles in the same place
//! (its ultracode). Ultra is a mode, not a level: it does not change how hard the model
//! thinks, only whether Lyssa splits big work across subagents.

use goose::config::GooseMode;
use oi_kit_providers::model::ModelConfig;
use oi_kit_providers::thinking::ThinkingEffort;

/// What `/effort` was asked to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EffortPick {
    /// Send no level: the model's own default. Clears the saved level.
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
        ThinkingEffort::Max => "the deepest thinking; this session only",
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
    let mut rows: Vec<(EffortPick, String, String)> = vec![(
        EffortPick::Auto,
        "auto".to_string(),
        mark(
            "the model's own default; clears the saved level",
            current.is_none(),
        ),
    )];
    rows.extend(levels.iter().map(|level| {
        (
            EffortPick::Level(*level),
            level.to_string(),
            mark(level_hint(*level), current == Some(*level)),
        )
    }));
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
    let initial = current.map_or(EffortPick::Auto, EffortPick::Level);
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

#[cfg(test)]
mod tests {
    use super::*;
    use ThinkingEffort::*;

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
