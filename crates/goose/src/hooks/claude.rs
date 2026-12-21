//! rabies: Claude Code's hooks, run as Claude Code runs them
//! (<https://code.claude.com/docs/en/hooks>), as rabies reads Claude Code's instruction
//! files where it has none of its own: the `hooks` in `~/.claude/settings.json`, and in
//! the project's `.claude/settings.json` and `.claude/settings.local.json`. A project's
//! hooks are commands its repository brings, so they run only where Claude Code has been
//! told to trust the project (its trust dialog, recorded in `~/.claude.json`, for the
//! project or a folder above it). `disableAllHooks` in any of them turns them all off.
//!
//! Three events run, with Claude Code's input on stdin and its output read back:
//! - `SessionStart`, with `source` `startup`, `resume`, or `compact` after a compaction:
//!   what it prints, or its `additionalContext`, goes in the system prompt, where it holds
//!   until the next compaction runs it again.
//! - `PreToolUse`: exit 2 (the reason on stderr), `permissionDecision: "deny"` or a
//!   `decision: "block"` refuses the call and tells the model why. `"ask"` refuses it as
//!   well, saying the hook wants the user to approve it, since nothing here can ask;
//!   `"allow"` changes nothing, as rabies's own checks still apply.
//! - `PostToolUse`: exit 2 (stderr), `decision: "block"` with a `reason`, or
//!   `additionalContext` reaches the model beside the tool's result.
//!
//! rabies's tools take Claude Code's names where one fits, with Claude Code's input: the
//! shell is `Bash` (`command`), write is `Write` (`file_path`, `content`) and edit is
//! `Edit` (`file_path`, `old_string`, `new_string`); other tools keep their own names. A
//! matcher is a pattern on that name, whole (`Edit|Write`), or `*` or empty for any; for
//! `SessionStart` it matches the source. Each command runs through `sh -c` in the
//! session's directory with `CLAUDE_PROJECT_DIR` set to the project, for at most its
//! `timeout` seconds, 60 by default.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::config::paths::Paths;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Default, Deserialize)]
struct Settings {
    #[serde(default)]
    hooks: HashMap<String, Vec<Group>>,
    #[serde(default, rename = "disableAllHooks")]
    disable_all_hooks: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct Group {
    #[serde(default)]
    matcher: Option<String>,
    #[serde(default)]
    hooks: Vec<Action>,
}

#[derive(Debug, Clone, Deserialize)]
struct Action {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    timeout: Option<f64>,
}

/// The Claude Code hooks that apply to a session's directory.
#[derive(Debug)]
pub struct ClaudeHooks {
    /// `CLAUDE_PROJECT_DIR`: the folder whose `.claude` the project's hooks come from.
    project: PathBuf,
    /// Where the commands run.
    working_dir: PathBuf,
    groups: HashMap<String, Vec<Group>>,
}

/// One command's run.
struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Ran {
    fn json(&self) -> Option<Value> {
        serde_json::from_str::<Value>(self.stdout.trim())
            .ok()
            .filter(Value::is_object)
    }

    fn blocked(&self) -> bool {
        self.code == Some(2)
    }
}

impl ClaudeHooks {
    /// The hooks for a session in `working_dir`, or `None` when there are none to run.
    pub fn load(working_dir: &Path) -> Option<Self> {
        let project = project_dir(working_dir);
        let user = Paths::claude_home_dir().join("settings.json");
        let mut files = vec![user.clone()];
        if trusted(&project) {
            files.extend(
                ["settings.json", "settings.local.json"]
                    .iter()
                    .map(|name| project.join(".claude").join(name))
                    .filter(|path| *path != user),
            );
        }
        let mut groups: HashMap<String, Vec<Group>> = HashMap::new();
        for file in files {
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            let settings = match serde_json::from_str::<Settings>(&text) {
                Ok(settings) => settings,
                Err(error) => {
                    tracing::warn!(path = %file.display(), %error, "Claude Code settings unreadable");
                    continue;
                }
            };
            if settings.disable_all_hooks {
                return None;
            }
            for (event, found) in settings.hooks {
                groups.entry(event).or_default().extend(found);
            }
        }
        groups.retain(|_, found| !found.is_empty());
        (!groups.is_empty()).then(|| Self {
            project,
            working_dir: working_dir.to_path_buf(),
            groups,
        })
    }

    /// What `SessionStart` hooks give the model for `source` (`startup`, `resume` or
    /// `compact`), if anything.
    pub async fn session_start(&self, session_id: &str, source: &str) -> Option<String> {
        let input = self.input(session_id, "SessionStart", json!({ "source": source }));
        let context: Vec<String> = self
            .run("SessionStart", source, &input)
            .await
            .into_iter()
            .filter(|ran| ran.code == Some(0))
            .filter_map(|ran| match ran.json() {
                Some(output) => output["hookSpecificOutput"]["additionalContext"]
                    .as_str()
                    .map(str::to_string),
                None => Some(ran.stdout.trim().to_string()),
            })
            .filter(|text| !text.trim().is_empty())
            .collect();
        (!context.is_empty()).then(|| context.join("\n\n"))
    }

    /// Why a `PreToolUse` hook refuses the call to `tool` with `arguments`, if one does.
    pub async fn pre_tool_use(
        &self,
        session_id: &str,
        tool: &str,
        arguments: &Value,
    ) -> Option<String> {
        let (name, tool_input) = claude_tool(tool, arguments, &self.working_dir);
        let input = self.input(
            session_id,
            "PreToolUse",
            json!({ "tool_name": name, "tool_input": tool_input }),
        );
        self.run("PreToolUse", &name, &input)
            .await
            .into_iter()
            .find_map(|ran| refusal(&ran))
    }

    /// What `PostToolUse` hooks tell the model about the call to `tool`, which returned
    /// `result`.
    pub async fn post_tool_use(
        &self,
        session_id: &str,
        tool: &str,
        arguments: &Value,
        result: &str,
    ) -> Vec<String> {
        let (name, tool_input) = claude_tool(tool, arguments, &self.working_dir);
        let input = self.input(
            session_id,
            "PostToolUse",
            json!({
                "tool_name": name,
                "tool_input": tool_input,
                "tool_response": { "content": result },
            }),
        );
        self.run("PostToolUse", &name, &input)
            .await
            .into_iter()
            .flat_map(|ran| feedback(&ran))
            .collect()
    }

    /// Claude Code's input for `event`, its own fields added to the ones every event has.
    fn input(&self, session_id: &str, event: &str, fields: Value) -> Value {
        let mut input = json!({
            "session_id": session_id,
            "transcript_path": "",
            "cwd": self.working_dir,
            "hook_event_name": event,
        });
        if let (Some(input), Value::Object(fields)) = (input.as_object_mut(), fields) {
            input.extend(fields);
        }
        input
    }

    /// Runs the commands of `event`'s groups whose matcher takes `target`, together.
    async fn run(&self, event: &str, target: &str, input: &Value) -> Vec<Ran> {
        let payload = input.to_string();
        let runs = self
            .groups
            .get(event)
            .into_iter()
            .flatten()
            .filter(|group| matches(group.matcher.as_deref(), target))
            .flat_map(|group| &group.hooks)
            .filter(|action| action.kind == "command")
            .filter_map(|action| {
                let timeout = action
                    .timeout
                    .filter(|secs| *secs > 0.0)
                    .map_or(DEFAULT_TIMEOUT, Duration::from_secs_f64);
                Some((action.command.clone()?, timeout))
            })
            .map(|(command, timeout)| self.run_one(command, timeout, &payload));
        futures::future::join_all(runs)
            .await
            .into_iter()
            .flatten()
            .collect()
    }

    async fn run_one(&self, command: String, timeout: Duration, payload: &str) -> Option<Ran> {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(&command)
            .current_dir(&self.working_dir)
            .env("CLAUDE_PROJECT_DIR", &self.project)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| tracing::warn!(%command, %error, "Claude Code hook did not start"))
            .ok()?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(payload.as_bytes()).await;
        }
        match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Ok(Ok(output)) => Some(Ran {
                code: output.status.code(),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            }),
            Ok(Err(error)) => {
                tracing::warn!(%command, %error, "Claude Code hook failed");
                None
            }
            Err(_) => {
                tracing::warn!(%command, "Claude Code hook timed out");
                None
            }
        }
    }
}

/// Why a `PreToolUse` run refuses the call, if it does.
fn refusal(ran: &Ran) -> Option<String> {
    if ran.blocked() {
        let reason = ran.stderr.trim();
        return Some(if reason.is_empty() {
            "a PreToolUse hook blocked it".to_string()
        } else {
            reason.to_string()
        });
    }
    if ran.code != Some(0) {
        return None;
    }
    let output = ran.json()?;
    let specific = &output["hookSpecificOutput"];
    let reason = specific["permissionDecisionReason"]
        .as_str()
        .or_else(|| output["reason"].as_str())
        .unwrap_or("a PreToolUse hook refused it")
        .to_string();
    match specific["permissionDecision"].as_str() {
        Some("deny") => Some(reason),
        Some("ask") => Some(format!(
            "a hook wants the user to approve this call, and nothing here can ask: {reason}"
        )),
        Some(_) => None,
        None => (output["decision"].as_str() == Some("block")).then_some(reason),
    }
}

/// What a `PostToolUse` run tells the model.
fn feedback(ran: &Ran) -> Vec<String> {
    if ran.blocked() {
        return Some(ran.stderr.trim().to_string())
            .filter(|text| !text.is_empty())
            .into_iter()
            .collect();
    }
    let Some(output) = ran.json().filter(|_| ran.code == Some(0)) else {
        return Vec::new();
    };
    let mut said = Vec::new();
    if output["decision"].as_str() == Some("block") {
        said.extend(output["reason"].as_str().map(str::to_string));
    }
    said.extend(
        output["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .map(str::to_string),
    );
    said.retain(|text| !text.trim().is_empty());
    said
}

/// Whether a group's matcher takes `target`: no matcher, empty or `*` takes any; else the
/// pattern must match the whole of it.
fn matches(matcher: Option<&str>, target: &str) -> bool {
    match matcher.map(str::trim) {
        None | Some("") | Some("*") => true,
        Some(pattern) => Regex::new(&format!("^(?:{pattern})$"))
            .map(|pattern| pattern.is_match(target))
            .unwrap_or(false),
    }
}

/// A rabies tool call as Claude Code names it, with Claude Code's input where the tool is
/// one of its own; a relative path is made whole against `working_dir`.
fn claude_tool(tool: &str, arguments: &Value, working_dir: &Path) -> (String, Value) {
    let (extension, name) = tool.rsplit_once("__").unwrap_or(("developer", tool));
    let path = || {
        let path = arguments["path"].as_str().unwrap_or_default();
        working_dir.join(path).to_string_lossy().into_owned()
    };
    match (extension, name) {
        ("developer", "shell") => ("Bash".into(), json!({ "command": arguments["command"] })),
        ("developer", "write") => (
            "Write".into(),
            json!({ "file_path": path(), "content": arguments["content"] }),
        ),
        ("developer", "edit") => (
            "Edit".into(),
            json!({
                "file_path": path(),
                "old_string": arguments["before"],
                "new_string": arguments["after"],
                "replace_all": false,
            }),
        ),
        _ => (tool.to_string(), arguments.clone()),
    }
}

/// The project a session in `dir` is in, for Claude Code: the nearest folder from `dir`
/// up to its git repository's top with Claude Code settings in its `.claude`, else `dir`.
fn project_dir(dir: &Path) -> PathBuf {
    let has_settings = |folder: &Path| {
        ["settings.json", "settings.local.json"]
            .iter()
            .any(|name| folder.join(".claude").join(name).is_file())
    };
    for folder in dir.ancestors() {
        if has_settings(folder) {
            return folder.to_path_buf();
        }
        if folder.join(".git").exists() {
            break;
        }
    }
    dir.to_path_buf()
}

/// Whether Claude Code was told to trust `project`, or a folder above it.
fn trusted(project: &Path) -> bool {
    let config = match std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from) {
        Some(dir) if dir.is_absolute() => dir.join(".claude.json"),
        _ => Paths::claude_home_dir().with_file_name(".claude.json"),
    };
    std::fs::read_to_string(config)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .is_some_and(|config| trusted_in(&config, project))
}

/// [`trusted`], with Claude Code's `.claude.json` read already.
fn trusted_in(config: &Value, project: &Path) -> bool {
    let project = project
        .canonicalize()
        .unwrap_or_else(|_| project.to_path_buf());
    project.ancestors().any(|folder| {
        config["projects"][folder.to_string_lossy().as_ref()]["hasTrustDialogAccepted"]
            .as_bool()
            .unwrap_or(false)
    })
}

/// The key the `SessionStart` hooks' context has among the session's system prompt
/// extras.
const SESSION_START_EXTRA: &str = "claude_code_session_start";

/// rabies: runs the `SessionStart` hooks for `source` and puts what they give in the
/// session's system prompt, in place of what they gave before; with nothing to give,
/// what they gave before goes.
pub async fn refresh_session_start(
    sessions: &crate::session::SessionManager,
    session_id: &str,
    working_dir: &Path,
    source: &str,
) -> anyhow::Result<()> {
    let context = match ClaudeHooks::load(working_dir) {
        Some(hooks) => hooks.session_start(session_id, source).await,
        None => None,
    };
    let text = context.map(|context| {
        format!(
            "## Claude Code's SessionStart hooks\n\nWhat the project's SessionStart hooks \
             gave (source: {source}); they run again after each compaction.\n\n{context}"
        )
    });
    sessions
        .set_system_prompt_extra(session_id, SESSION_START_EXTRA, text)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ran(code: i32, stdout: &str, stderr: &str) -> Ran {
        Ran {
            code: Some(code),
            stdout: stdout.into(),
            stderr: stderr.into(),
        }
    }

    #[test]
    fn a_pre_tool_hook_refuses_as_claude_code_reads_it() {
        assert_eq!(
            refusal(&ran(2, "", "no hand starts\n")).as_deref(),
            Some("no hand starts")
        );
        let deny = r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"use just turbo-srv"}}"#;
        assert_eq!(
            refusal(&ran(0, deny, "")).as_deref(),
            Some("use just turbo-srv")
        );
        let ask = r#"{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"pushes"}}"#;
        assert!(refusal(&ran(0, ask, "")).unwrap().contains("approve"));
        let allow = r#"{"hookSpecificOutput":{"permissionDecision":"allow"}}"#;
        assert_eq!(refusal(&ran(0, allow, "")), None);
        let block = r#"{"decision":"block","reason":"old form"}"#;
        assert_eq!(refusal(&ran(0, block, "")).as_deref(), Some("old form"));
        // Another failure is not a refusal, and neither is plain output.
        assert_eq!(refusal(&ran(1, deny, "crashed")), None);
        assert_eq!(refusal(&ran(0, "checked", "")), None);
    }

    #[test]
    fn a_post_tool_hook_speaks_to_the_model_as_claude_code_lets_it() {
        assert_eq!(
            feedback(&ran(2, "", "an em dash on line 3\n")),
            ["an em dash on line 3"]
        );
        let both = r#"{"decision":"block","reason":"fix it","hookSpecificOutput":{"additionalContext":"see rule 11"}}"#;
        assert_eq!(feedback(&ran(0, both, "")), ["fix it", "see rule 11"]);
        assert!(feedback(&ran(0, "plain output stays out", "")).is_empty());
        assert!(feedback(&ran(1, "", "a crash stays out")).is_empty());
    }

    #[test]
    fn matchers_take_the_whole_name_or_anything() {
        assert!(matches(Some("Edit|Write"), "Write"));
        assert!(!matches(Some("Edit"), "MultiEdit"));
        assert!(matches(Some("Notebook.*"), "NotebookEdit"));
        assert!(matches(None, "Bash") && matches(Some(""), "Bash") && matches(Some("*"), "Bash"));
        assert!(!matches(Some("(unclosed"), "Bash"));
    }

    #[test]
    fn rabies_tools_reach_hooks_by_claude_codes_names() {
        let dir = Path::new("/w");
        let (name, input) = claude_tool(
            "developer__shell",
            &json!({"command": "ls", "timeout_secs": 5}),
            dir,
        );
        assert_eq!((name.as_str(), input), ("Bash", json!({"command": "ls"})));
        let (name, input) = claude_tool(
            "developer__write",
            &json!({"path": "a/b.md", "content": "x"}),
            dir,
        );
        assert_eq!(name, "Write");
        assert_eq!(input, json!({"file_path": "/w/a/b.md", "content": "x"}));
        let (name, input) = claude_tool(
            "developer__edit",
            &json!({"path": "/abs.rs", "before": "a", "after": "b"}),
            dir,
        );
        assert_eq!(name, "Edit");
        assert_eq!(input["file_path"], "/abs.rs");
        assert_eq!(
            (input["old_string"].as_str(), input["new_string"].as_str()),
            (Some("a"), Some("b"))
        );
        let other = json!({"q": 1});
        assert_eq!(
            claude_tool("web__search", &other, dir),
            ("web__search".to_string(), other)
        );
    }

    #[test]
    fn a_project_is_trusted_where_claude_code_trusts_it_or_a_folder_above() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let project = root.join("thuum");
        std::fs::create_dir_all(project.join("skymp")).unwrap();
        let key = |path: &Path| path.to_string_lossy().into_owned();
        let config = json!({"projects": {
            key(&project): {"hasTrustDialogAccepted": true},
            key(&root): {"hasTrustDialogAccepted": false},
        }});
        assert!(trusted_in(&config, &project));
        assert!(trusted_in(&config, &project.join("skymp")));
        assert!(!trusted_in(&config, &root));
        assert!(!trusted_in(&json!({}), &project));
    }

    #[test]
    fn the_project_is_the_nearest_folder_with_settings_within_the_repository() {
        let root = tempfile::tempdir().unwrap();
        let top = root.path().join("repo");
        std::fs::create_dir_all(top.join(".git")).unwrap();
        std::fs::create_dir_all(top.join(".claude")).unwrap();
        std::fs::write(top.join(".claude/settings.json"), "{}").unwrap();
        let deep = top.join("src/deep");
        std::fs::create_dir_all(&deep).unwrap();
        assert_eq!(project_dir(&deep), top);
        // Settings above the repository's top are not the project's.
        let outside = root.path().join("other");
        std::fs::create_dir_all(outside.join(".git")).unwrap();
        std::fs::create_dir_all(root.path().join(".claude")).unwrap();
        std::fs::write(root.path().join(".claude/settings.json"), "{}").unwrap();
        assert_eq!(project_dir(&outside), outside);
    }

    #[tokio::test]
    async fn hooks_run_with_claude_codes_input_and_project_dir() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().canonicalize().unwrap();
        let hooks = ClaudeHooks {
            project: project.clone(),
            working_dir: project.clone(),
            groups: serde_json::from_value(json!({
                "SessionStart": [{"hooks": [
                    {"type": "command", "command": "printf 'card from %s' \"$CLAUDE_PROJECT_DIR\""},
                    {"type": "command", "command": "printf '{\"hookSpecificOutput\":{\"additionalContext\":\"board\"}}'"}
                ]}],
                "PreToolUse": [{"matcher": "Bash", "hooks": [
                    {"type": "command", "command": "grep -q 'docker compose' && { echo 'use just turbo-srv' >&2; exit 2; }; exit 0"}
                ]}],
                "PostToolUse": [{"matcher": "Edit|Write", "hooks": [
                    {"type": "command", "command": "grep -q '\"file_path\":\"[^\"]*notes.md\"' && { echo 'no em dashes' >&2; exit 2; }; exit 0"}
                ]}],
                "Stop": [{"hooks": [{"type": "command", "command": "sleep 5", "timeout": 0.2}]}]
            }))
            .unwrap(),
        };
        let context = hooks.session_start("s", "startup").await.unwrap();
        assert!(
            context.contains(&format!("card from {}", project.display())),
            "{context}"
        );
        assert!(context.contains("board"));

        let compose = json!({"command": "docker compose down"});
        assert_eq!(
            hooks
                .pre_tool_use("s", "developer__shell", &compose)
                .await
                .as_deref(),
            Some("use just turbo-srv")
        );
        assert_eq!(
            hooks
                .pre_tool_use("s", "developer__shell", &json!({"command": "ls"}))
                .await,
            None
        );
        assert_eq!(
            hooks.pre_tool_use("s", "developer__write", &compose).await,
            None
        );

        let write = json!({"path": "notes.md", "content": "x"});
        assert_eq!(
            hooks
                .post_tool_use("s", "developer__write", &write, "written")
                .await,
            ["no em dashes"]
        );
        assert!(hooks
            .post_tool_use("s", "developer__shell", &write, "ran")
            .await
            .is_empty());
        // A hook past its timeout is stopped and says nothing.
        let started = std::time::Instant::now();
        assert!(hooks.run("Stop", "", &json!({})).await.is_empty());
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}
