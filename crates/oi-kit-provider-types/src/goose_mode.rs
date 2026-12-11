use serde::{Deserialize, Serialize};
use strum::{Display, EnumMessage, EnumString, IntoStaticStr, VariantNames};

#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    Eq,
    Hash,
    PartialEq,
    Serialize,
    Deserialize,
    Display,
    EnumMessage,
    EnumString,
    IntoStaticStr,
    VariantNames,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum GooseMode {
    #[default]
    #[strum(message = "Automatically approve tool calls")]
    Auto,
    #[serde(alias = "chat")]
    #[strum(
        to_string = "approve",
        serialize = "chat",
        message = "Ask before every tool call"
    )]
    Approve,
    #[strum(message = "Ask only for sensitive tool calls")]
    SmartApprove,
    /// Read-only investigation that ends in a plan the user approves before anything
    /// changes (lysogen).
    #[strum(message = "Read-only: investigate, then present a plan for approval")]
    Plan,
}

impl GooseMode {
    /// The next mode for a Shift+Tab style cycle through the modes a user picks between.
    pub fn next(self) -> Self {
        match self {
            GooseMode::Auto => GooseMode::Approve,
            GooseMode::Approve => GooseMode::SmartApprove,
            GooseMode::SmartApprove => GooseMode::Plan,
            GooseMode::Plan => GooseMode::Auto,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retired_chat_mode_loads_as_approve() {
        assert_eq!("chat".parse::<GooseMode>().unwrap(), GooseMode::Approve);
        assert_eq!(
            serde_json::from_str::<GooseMode>("\"chat\"").unwrap(),
            GooseMode::Approve
        );
        assert_eq!(GooseMode::Approve.to_string(), "approve");
        assert_eq!(
            GooseMode::VARIANTS,
            ["auto", "approve", "smart_approve", "plan"]
        );
    }

    #[test]
    fn next_visits_every_mode_and_returns() {
        let mut mode = GooseMode::Auto;
        let mut seen = Vec::new();
        for _ in 0..GooseMode::VARIANTS.len() {
            seen.push(mode);
            mode = mode.next();
        }
        assert_eq!(mode, GooseMode::Auto);
        assert_eq!(seen.len(), 4);
        assert!(seen.contains(&GooseMode::Plan));
    }
}
