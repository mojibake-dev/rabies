// Extension data management for sessions
// Provides a simple way to store extension-specific data with versioned keys

use crate::config::base::Config;
use crate::config::extensions::is_extension_available;
use crate::config::ExtensionConfig;
use crate::session::{Session, SessionManager};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

/// Extension data containing all extension states
/// Keys are in format "extension_name.version" (e.g., "todo.v0")
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ExtensionData {
    #[serde(flatten)]
    pub extension_states: HashMap<String, Value>,
}

impl ExtensionData {
    /// Create a new empty ExtensionData
    pub fn new() -> Self {
        Self {
            extension_states: HashMap::new(),
        }
    }

    /// Get extension state for a specific extension and version
    pub fn get_extension_state(&self, extension_name: &str, version: &str) -> Option<&Value> {
        let key = format!("{}.{}", extension_name, version);
        self.extension_states.get(&key)
    }

    /// Set extension state for a specific extension and version
    pub fn set_extension_state(&mut self, extension_name: &str, version: &str, state: Value) {
        let key = format!("{}.{}", extension_name, version);
        self.extension_states.insert(key, state);
    }
}

/// Helper trait for extension-specific state management
pub trait ExtensionState: Sized + Serialize + for<'de> Deserialize<'de> {
    /// The name of the extension
    const EXTENSION_NAME: &'static str;

    /// The version of the extension state format
    const VERSION: &'static str;

    /// Convert from JSON value
    fn from_value(value: &Value) -> Result<Self> {
        serde_json::from_value(value.clone()).map_err(|e| {
            anyhow::anyhow!(
                "Failed to deserialize {} state: {}",
                Self::EXTENSION_NAME,
                e
            )
        })
    }

    /// Convert to JSON value
    fn to_value(&self) -> Result<Value> {
        serde_json::to_value(self).map_err(|e| {
            anyhow::anyhow!("Failed to serialize {} state: {}", Self::EXTENSION_NAME, e)
        })
    }

    /// Get state from extension data
    fn from_extension_data(extension_data: &ExtensionData) -> Option<Self> {
        extension_data
            .get_extension_state(Self::EXTENSION_NAME, Self::VERSION)
            .and_then(|v| Self::from_value(v).ok())
    }

    /// Save state to extension data
    fn to_extension_data(&self, extension_data: &mut ExtensionData) -> Result<()> {
        let value = self.to_value()?;
        extension_data.set_extension_state(Self::EXTENSION_NAME, Self::VERSION, value);
        Ok(())
    }
}

/// TODO extension state implementation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TodoState {
    pub content: String,
}

impl ExtensionState for TodoState {
    const EXTENSION_NAME: &'static str = "todo";
    const VERSION: &'static str = "v0";
}

impl TodoState {
    /// Create a new TODO state
    pub fn new(content: String) -> Self {
        Self { content }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GoalState {
    pub goal: Option<String>,
    /// rabies: how the active goal is going, as the independent evaluator sees it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<GoalProgress>,
    /// rabies: how the last goal ended, for `/goal` with no goal active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_outcome: Option<GoalOutcome>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GoalProgress {
    pub started_at: chrono::DateTime<chrono::Utc>,
    /// The session's accumulated total tokens when the goal was set.
    pub tokens_at_start: i64,
    /// Turns the evaluator has judged so far.
    pub checks: u32,
    pub last_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GoalOutcome {
    pub condition: String,
    /// True when the evaluator judged the goal met, false when it judged it impossible.
    pub achieved: bool,
    pub reason: String,
    pub checks: u32,
    pub seconds: i64,
    pub tokens: i64,
}

impl ExtensionState for GoalState {
    const EXTENSION_NAME: &'static str = "goal";
    const VERSION: &'static str = "v0";
}

impl GoalState {
    pub fn of(session: &Session) -> Self {
        Self::from_extension_data(&session.extension_data).unwrap_or_default()
    }

    /// rabies: when the active goal was set, while one is and that is known.
    pub fn running_since(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        self.goal.as_ref()?;
        self.progress.as_ref().map(|progress| progress.started_at)
    }
}

/// rabies: the checkpoint taken before each prompt, for `/rewind`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CheckpointState {
    pub entries: Vec<Checkpoint>,
    /// The kickoff message the last checkpoint attempt was for, so a turn is
    /// checkpointed once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<String>,
    /// The snapshot taken just before the last rewind that changed files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub message_id: String,
    pub commit: String,
    pub at: chrono::DateTime<chrono::Utc>,
    pub prompt: String,
}

impl ExtensionState for CheckpointState {
    const EXTENSION_NAME: &'static str = "checkpoints";
    const VERSION: &'static str = "v0";
}

/// rabies: the side questions asked with `/btw` and their answers, the newest twenty;
/// they are asked again with a later side question and never enter the history the
/// model keeps.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BtwState {
    pub exchanges: Vec<BtwExchange>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BtwExchange {
    pub question: String,
    pub answer: String,
}

impl ExtensionState for BtwState {
    const EXTENSION_NAME: &'static str = "btw";
    const VERSION: &'static str = "v0";
}

impl BtwState {
    pub fn of(session: &Session) -> Self {
        Self::from_extension_data(&session.extension_data).unwrap_or_default()
    }
}

impl CheckpointState {
    pub fn of(session: &Session) -> Self {
        Self::from_extension_data(&session.extension_data).unwrap_or_default()
    }
}

/// rabies: the git worktree a subagent runs in (see [`crate::worktrees`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorktreeState {
    /// The top of the checkout the worktree was made from.
    pub repo: std::path::PathBuf,
    /// The worktree, which exists only while the subagent runs.
    pub path: std::path::PathBuf,
    pub branch: String,
    /// The commit the branch was made from.
    pub base: String,
}

impl ExtensionState for WorktreeState {
    const EXTENSION_NAME: &'static str = "worktree";
    const VERSION: &'static str = "v0";
}

impl WorktreeState {
    pub fn of(session: &Session) -> Option<Self> {
        Self::from_extension_data(&session.extension_data)
    }
}

/// Plan mode (rabies): the mode a session was in before it entered plan mode, so
/// approving a plan returns there instead of guessing.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlanState {
    pub return_to: Option<crate::config::GooseMode>,
    /// A plan the user edited at the approval prompt, to carry out in place of the one
    /// presented: written before the approved call runs, read by the plan tool.
    #[serde(default)]
    pub edited_plan: Option<String>,
}

impl ExtensionState for PlanState {
    const EXTENSION_NAME: &'static str = "plan";
    const VERSION: &'static str = "v0";
}

impl PlanState {
    pub fn of(session: &Session) -> Self {
        Self::from_extension_data(&session.extension_data).unwrap_or_default()
    }

    /// The mode to leave plan mode for: where the session came from, or `Approve`, the
    /// cautious choice, when that is unknown. Never plan itself.
    pub fn return_mode(&self) -> crate::config::GooseMode {
        use crate::config::GooseMode;
        match self.return_to {
            Some(mode) if mode != GooseMode::Plan => mode,
            _ => GooseMode::Approve,
        }
    }
}

/// rabies: one task on the session's task list, which the `tasks` platform extension
/// keeps (<https://code.claude.com/docs/en/agent-sdk/todo-tracking>): a step of the
/// model's work in a task with several, and where it has got to.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Task {
    pub id: u32,
    pub subject: String,
    pub description: String,
    /// The subject as what is being done while the task is in progress, shown in place
    /// of the subject then.
    pub active_form: Option<String>,
    pub status: TaskStatus,
    /// The tasks waiting for this one, and the ones it waits for.
    pub blocks: Vec<u32>,
    pub blocked_by: Vec<u32>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
}

impl TaskStatus {
    pub fn is_open(self) -> bool {
        self != Self::Completed
    }
}

impl std::fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
        })
    }
}

/// The session's task list. Ids only grow, so a deleted task's id is never given to
/// another.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TaskState {
    pub tasks: Vec<Task>,
    /// The id the next task added takes.
    pub next_id: u32,
}

impl Default for TaskState {
    fn default() -> Self {
        Self {
            tasks: Vec::new(),
            next_id: 1,
        }
    }
}

impl ExtensionState for TaskState {
    const EXTENSION_NAME: &'static str = "tasks";
    const VERSION: &'static str = "v0";
}

impl TaskState {
    pub fn of(session: &Session) -> Self {
        Self::from_extension_data(&session.extension_data).unwrap_or_default()
    }
}

/// rabies: ultra mode, which `/effort` turns on for a session, as Claude Code's
/// ultracode toggle does. While it is on, each turn reminds Lyssa to split work too broad
/// for one context across subagents with `orchestrate`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct UltraState {
    pub on: bool,
}

impl ExtensionState for UltraState {
    const EXTENSION_NAME: &'static str = "ultra";
    const VERSION: &'static str = "v0";
}

impl UltraState {
    pub fn of(session: &Session) -> Self {
        Self::from_extension_data(&session.extension_data).unwrap_or_default()
    }
}

/// Enabled extensions state implementation for storing which extensions are active
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnabledExtensionsState {
    pub extensions: Vec<ExtensionConfig>,
}

impl ExtensionState for EnabledExtensionsState {
    const EXTENSION_NAME: &'static str = "enabled_extensions";
    const VERSION: &'static str = "v0";
}

impl EnabledExtensionsState {
    pub fn new(extensions: Vec<ExtensionConfig>) -> Self {
        Self { extensions }
    }

    pub fn check_unique_keys(extensions: &[ExtensionConfig]) -> Result<()> {
        let mut keys = std::collections::HashSet::new();
        match extensions.iter().find(|config| !keys.insert(config.key())) {
            Some(config) => Err(anyhow::anyhow!(
                "extension '{}' appears twice in the selection",
                config.name()
            )),
            None => Ok(()),
        }
    }

    pub fn from_extension_data(extension_data: &ExtensionData) -> Option<Self> {
        let mut state = <Self as ExtensionState>::from_extension_data(extension_data)?;
        state.extensions.retain(is_extension_available);
        Some(state)
    }

    pub fn extensions_or_default(
        extension_data: Option<&ExtensionData>,
        config: &Config,
    ) -> Vec<ExtensionConfig> {
        extension_data
            .and_then(Self::from_extension_data)
            .map(|state| state.extensions)
            .unwrap_or_else(|| {
                crate::config::extensions::get_enabled_extensions_with_config(config)
            })
    }

    pub async fn for_session(
        session_manager: &SessionManager,
        session_id: &str,
        config: &Config,
    ) -> Vec<ExtensionConfig> {
        let session = session_manager.get_session(session_id, false).await.ok();
        Self::extensions_or_default(session.as_ref().map(|s| &s.extension_data), config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::NamedTempFile;
    use test_case::test_case;

    fn test_config() -> Config {
        let config_file = NamedTempFile::new().unwrap();
        let secrets_file = NamedTempFile::new().unwrap();
        Config::new_with_file_secrets(config_file.path(), secrets_file.path()).unwrap()
    }

    fn test_extension() -> ExtensionConfig {
        ExtensionConfig::Builtin {
            name: "developer".into(),
            description: "dev".into(),
            display_name: None,
            timeout: None,
            bundled: None,
            available_tools: vec![],
        }
    }

    fn extension_data_with(extensions: Vec<ExtensionConfig>) -> ExtensionData {
        let mut data = ExtensionData::new();
        EnabledExtensionsState::new(extensions)
            .to_extension_data(&mut data)
            .unwrap();
        data
    }

    #[test_case(
        Some(extension_data_with(vec![test_extension()])),
        Some(vec![test_extension()])
        ; "prefers_session_data"
    )]
    #[test_case(None, None ; "no_session_falls_back_to_config")]
    #[test_case(Some(ExtensionData::default()), None ; "empty_session_data_falls_back_to_config")]
    fn test_extensions_or_default(
        extension_data: Option<ExtensionData>,
        expected: Option<Vec<ExtensionConfig>>,
    ) {
        let config = test_config();
        let expected = expected.unwrap_or_else(|| {
            crate::config::extensions::get_enabled_extensions_with_config(&config)
        });
        assert_eq!(
            EnabledExtensionsState::extensions_or_default(extension_data.as_ref(), &config),
            expected,
        );
    }

    #[test]
    fn test_extension_data_basic_operations() {
        let mut extension_data = ExtensionData::new();

        // Test setting and getting extension state
        let todo_state = json!({"content": "- Task 1\n- Task 2"});
        extension_data.set_extension_state("todo", "v0", todo_state.clone());

        assert_eq!(
            extension_data.get_extension_state("todo", "v0"),
            Some(&todo_state)
        );
        assert_eq!(extension_data.get_extension_state("todo", "v1"), None);
    }

    #[test]
    fn test_multiple_extension_states() {
        let mut extension_data = ExtensionData::new();

        // Add multiple extension states
        extension_data.set_extension_state("todo", "v0", json!("TODO content"));
        extension_data.set_extension_state("memory", "v1", json!({"items": ["item1", "item2"]}));
        extension_data.set_extension_state("config", "v2", json!({"setting": true}));

        // Check all states exist
        assert_eq!(extension_data.extension_states.len(), 3);
        assert!(extension_data.get_extension_state("todo", "v0").is_some());
        assert!(extension_data.get_extension_state("memory", "v1").is_some());
        assert!(extension_data.get_extension_state("config", "v2").is_some());
    }

    #[test]
    fn test_todo_state_trait() {
        let mut extension_data = ExtensionData::new();

        // Create and save TODO state
        let todo = TodoState::new("- Task 1\n- Task 2".to_string());
        todo.to_extension_data(&mut extension_data).unwrap();

        // Retrieve TODO state
        let retrieved = TodoState::from_extension_data(&extension_data);
        assert!(retrieved.is_some());
        assert_eq!(retrieved.unwrap().content, "- Task 1\n- Task 2");
    }

    #[test]
    fn test_extension_data_serialization() {
        let mut extension_data = ExtensionData::new();
        extension_data.set_extension_state("todo", "v0", json!("TODO content"));
        extension_data.set_extension_state("memory", "v1", json!({"key": "value"}));

        // Serialize to JSON
        let json = serde_json::to_value(&extension_data).unwrap();

        // Check the structure
        assert!(json.is_object());
        assert_eq!(json.get("todo.v0"), Some(&json!("TODO content")));
        assert_eq!(json.get("memory.v1"), Some(&json!({"key": "value"})));

        // Deserialize back
        let deserialized: ExtensionData = serde_json::from_value(json).unwrap();
        assert_eq!(
            deserialized.get_extension_state("todo", "v0"),
            Some(&json!("TODO content"))
        );
        assert_eq!(
            deserialized.get_extension_state("memory", "v1"),
            Some(&json!({"key": "value"}))
        );
    }

    #[test]
    fn test_enabled_extensions_state_filters_unavailable_platform() {
        let mut extension_data = ExtensionData::new();
        let state = EnabledExtensionsState::new(vec![
            ExtensionConfig::Platform {
                name: "definitely_not_real_platform_extension".to_string(),
                description: "unknown".to_string(),
                display_name: None,
                bundled: None,
                available_tools: Vec::new(),
            },
            ExtensionConfig::Builtin {
                name: "developer".to_string(),
                description: "".to_string(),
                display_name: Some("Developer".to_string()),
                timeout: None,
                bundled: None,
                available_tools: Vec::new(),
            },
        ]);

        state.to_extension_data(&mut extension_data).unwrap();

        let loaded =
            EnabledExtensionsState::from_extension_data(&extension_data).expect("state present");
        let names: Vec<String> = loaded.extensions.iter().map(|ext| ext.name()).collect();

        assert!(names.iter().any(|name| name == "developer"));
        assert!(!names
            .iter()
            .any(|name| name == "definitely_not_real_platform_extension"));
    }
}
