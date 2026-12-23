//! rabies: tmux logging enforced. A capture of the terminal (tmux `pipe-pane`, `script`)
//! sees only what the screen shows: a command's full output reaches rabies through a
//! pipe, and the screen shows a preview. In this mode each tool call is submitted to a
//! capture process before it runs, and its result after, and a shell command the capture
//! does not acknowledge does not run.
//!
//! The submitting is a Claude Code hook, so it is the same for every agent on the machine:
//! `rabies capture-hook` reads a hook's input on stdin, as Claude Code passes it
//! (<https://code.claude.com/docs/en/hooks>), and Claude Code's settings can run it as
//! rabies does; a row says which ran it (`source`, from [`HOOK_ENV`]).
//! `--tmux-logging-enforced` (or `RABIES_TMUX_LOGGING_ENFORCED`) adds it to every
//! session's `PreToolUse`, `PostToolUse` and `PostToolUseFailure` hooks with
//! `onFailure: "block"`, Claude Code's way to make a hook that can't run refuse the call
//! (see `claude`), in place of any the settings run, so a call is logged once; and the
//! run starts only once the capture acknowledges a first row.
//!
//! The wire: a unix stream socket at `RT_CAPTURE_SOCKET` (default
//! `/run/rt/raw/capture.sock`), one JSON object per line, each acknowledged with `OK\n`
//! within five seconds. A row is `{"source", "kind", "ts", "session", "data"}`, `kind`
//! one of `tool_call`, `tool_result` or `message`. A shell command's rows carry it whole
//! (`cmd`, `cwd`; `cmd`, `rc`, `stdout`, `stderr`); another tool's are capped at 64 KiB
//! and submitted as well as they can be, as the shell is the one that must not run
//! unlogged.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

/// The setting that turns the mode on, `RABIES_TMUX_LOGGING_ENFORCED` by its user name.
pub const ENFORCED_KEY: &str = "GOOSE_TMUX_LOGGING_ENFORCED";
/// Where the capture listens.
pub const SOCKET_ENV: &str = "RT_CAPTURE_SOCKET";
pub const DEFAULT_SOCKET: &str = "/run/rt/raw/capture.sock";
/// Set for every hook rabies runs, so a hook can tell rabies from Claude Code.
pub const HOOK_ENV: &str = "RABIES_HOOK";
/// How long the capture has to acknowledge a row.
const DEADLINE: Duration = Duration::from_secs(5);
/// The most of another tool's input or result a row carries.
const CAP: usize = 64 * 1024;

/// Whether this run is in tmux logging enforced mode.
pub fn enforced() -> bool {
    crate::config::Config::global()
        .get_param::<bool>(ENFORCED_KEY)
        .unwrap_or(false)
}

/// The `source` of a hook's rows: `rabies` when rabies runs it, else `claude-code`.
pub fn host() -> String {
    match std::env::var_os(HOOK_ENV) {
        Some(_) => "rabies".to_string(),
        None => "claude-code".to_string(),
    }
}

/// Whether a hook command runs `capture-hook`, which an enforced run replaces.
pub fn runs_capture_hook(command: &str) -> bool {
    shell_words::split(command)
        .unwrap_or_default()
        .iter()
        .any(|word| word == "capture-hook")
}

/// The capture's socket.
pub fn socket() -> PathBuf {
    std::env::var_os(SOCKET_ENV)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_SOCKET))
}

/// A row as the capture takes it.
pub fn row(source: &str, kind: &str, session: &str, data: Value) -> Value {
    json!({
        "source": source,
        "kind": kind,
        "ts": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "session": session,
        "data": data,
    })
}

/// Submits `row` and waits for its acknowledgement.
pub async fn submit(row: &Value) -> Result<()> {
    submit_to(&socket(), row, DEADLINE).await
}

#[cfg(unix)]
async fn submit_to(socket: &std::path::Path, row: &Value, deadline: Duration) -> Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let exchange = async {
        let mut stream = tokio::net::UnixStream::connect(socket)
            .await
            .context("could not connect")?;
        let mut line = row.to_string();
        line.push('\n');
        stream
            .write_all(line.as_bytes())
            .await
            .context("could not write")?;
        let mut ack = String::new();
        BufReader::new(stream)
            .read_line(&mut ack)
            .await
            .context("could not read the acknowledgement")?;
        if ack.trim_end() != "OK" {
            bail!("answered {:?}, not OK", ack.trim_end());
        }
        Ok(())
    };
    tokio::time::timeout(deadline, exchange)
        .await
        .unwrap_or_else(|_| bail!("no acknowledgement within {}s", deadline.as_secs_f32()))
}

#[cfg(not(unix))]
async fn submit_to(_socket: &std::path::Path, _row: &Value, _deadline: Duration) -> Result<()> {
    bail!("the capture is a unix socket, and this system has none")
}

/// The first row of an enforced run, which must be acknowledged before it starts.
pub async fn start(session: &str) -> Result<()> {
    let first = row(
        "rabies",
        "message",
        session,
        json!({ "text": "enforced from here" }),
    );
    submit(&first).await.with_context(|| {
        format!(
            "tmux logging is enforced, and the capture at {} did not take a first row",
            socket().display()
        )
    })
}

/// What a hook's run of `rabies capture-hook` does with its `input`: the exit code, and
/// what it says on stderr. A shell command whose row isn't acknowledged is refused
/// (exit 2, as a `PreToolUse` hook refuses); a result that isn't is told to the model,
/// since the command already ran; another tool's call goes ahead.
pub async fn hook(input: &str, source: &str) -> (i32, String) {
    let Ok(input) = serde_json::from_str::<Value>(input) else {
        return (
            2,
            "rabies capture-hook: the hook's input is not JSON, so nothing was logged".into(),
        );
    };
    let Some((kind, data, required)) = row_for_hook(&input) else {
        return (0, String::new());
    };
    let session = input["session_id"].as_str().unwrap_or_default();
    let Err(error) = submit(&row(source, kind, session, data)).await else {
        return (0, String::new());
    };
    let socket = socket();
    match kind {
        "tool_call" if required => (
            2,
            format!(
                "tmux logging is enforced and the capture at {} did not acknowledge this \
                 command ({error:#}), so it did not run.",
                socket.display()
            ),
        ),
        "tool_call" => (0, String::new()),
        _ => (
            2,
            format!(
                "tmux logging is enforced and the capture at {} did not acknowledge this \
                 result ({error:#}); the command ran, and its result is not in the log.",
                socket.display()
            ),
        ),
    }
}

/// The row a hook's input stands for: its kind, its data, and whether it must be
/// acknowledged before the call runs. `None` for an event that logs nothing.
fn row_for_hook(input: &Value) -> Option<(&'static str, Value, bool)> {
    let tool = input["tool_name"].as_str().unwrap_or_default();
    let shell = tool == "Bash";
    let command = &input["tool_input"]["command"];
    let response = &input["tool_response"];
    match input["hook_event_name"].as_str()? {
        "PreToolUse" if shell => Some((
            "tool_call",
            json!({ "cmd": command, "cwd": input["cwd"] }),
            true,
        )),
        "PreToolUse" => Some((
            "tool_call",
            json!({ "tool": tool, "input": capped(&input["tool_input"]), "cwd": input["cwd"] }),
            false,
        )),
        "PostToolUse" if shell => Some((
            "tool_result",
            json!({
                "cmd": command,
                "rc": response["exit_code"].as_i64().unwrap_or(0),
                "stdout": response["stdout"].as_str().unwrap_or_default(),
                "stderr": response["stderr"].as_str().unwrap_or_default(),
            }),
            false,
        )),
        "PostToolUse" => Some((
            "tool_result",
            json!({ "tool": tool, "result": capped(response) }),
            false,
        )),
        // rabies passes the shell's streams with a failure; Claude Code passes only the
        // error, `Exit code N` and then the output.
        "PostToolUseFailure" if shell => {
            let error = input["error"].as_str().unwrap_or_default();
            let (first, rest) = error.split_once('\n').unwrap_or((error, ""));
            let parsed = first
                .strip_prefix("Exit code ")
                .and_then(|code| code.trim().parse::<i64>().ok());
            let (stdout, stderr) = match response["stdout"].as_str() {
                Some(stdout) => (stdout, response["stderr"].as_str().unwrap_or_default()),
                None if parsed.is_some() => (rest, ""),
                None => (error, ""),
            };
            Some((
                "tool_result",
                json!({
                    "cmd": command,
                    "rc": response["exit_code"].as_i64().or(parsed),
                    "stdout": stdout,
                    "stderr": stderr,
                }),
                false,
            ))
        }
        "PostToolUseFailure" => Some((
            "tool_result",
            json!({ "tool": tool, "error": capped(&input["error"]) }),
            false,
        )),
        _ => None,
    }
}

/// `value`, or the first 64 KiB of it as text when it is longer.
fn capped(value: &Value) -> Value {
    let text = match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    if text.len() <= CAP {
        return value.clone();
    }
    let cut = (0..=CAP)
        .rev()
        .find(|at| text.is_char_boundary(*at))
        .unwrap_or(0);
    Value::String(format!(
        "{}\n[cut at 64 KiB of {} bytes]",
        text.get(..cut).unwrap_or_default(),
        text.len()
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::path::Path;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    /// A capture at a fresh socket that answers each line with `answer`, or never, and
    /// keeps the lines it read.
    fn capture(
        answer: Option<&'static str>,
    ) -> (
        tempfile::TempDir,
        PathBuf,
        tokio::sync::mpsc::UnboundedReceiver<String>,
    ) {
        let dir = tempfile::Builder::new()
            .prefix("cap")
            .tempdir_in("/tmp")
            .unwrap();
        let path = dir.path().join("c.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let (lines, received) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let lines = lines.clone();
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut read = BufReader::new(read).lines();
                    while let Ok(Some(line)) = read.next_line().await {
                        let _ = lines.send(line);
                        match answer {
                            Some(answer) => {
                                let _ = write.write_all(answer.as_bytes()).await;
                            }
                            None => std::future::pending::<()>().await,
                        }
                    }
                });
            }
        });
        (dir, path, received)
    }

    #[tokio::test]
    async fn a_row_counts_only_once_the_capture_says_ok() {
        let (_dir, path, mut lines) = capture(Some("OK\n"));
        let sent = row("rabies", "message", "s1", json!({"text": "hi"}));
        submit_to(&path, &sent, DEADLINE).await.unwrap();
        let line: Value = serde_json::from_str(&lines.recv().await.unwrap()).unwrap();
        assert_eq!(line, sent);
        assert_eq!(line["kind"], "message");
        assert!(line["ts"].as_str().unwrap().ends_with('Z'));

        let (_dir, path, _lines) = capture(Some("NO\n"));
        assert!(submit_to(&path, &sent, DEADLINE).await.is_err());
        let (_dir, path, _lines) = capture(None);
        let error = submit_to(&path, &sent, Duration::from_millis(200))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("no acknowledgement"), "{error}");
        let missing = submit_to(Path::new("/tmp/no-such-capture.sock"), &sent, DEADLINE)
            .await
            .unwrap_err();
        assert!(format!("{missing:#}").contains("could not connect"));
    }

    #[test]
    fn a_shell_call_must_be_logged_and_its_result_logged_whole() {
        let pre = json!({
            "session_id": "s1", "cwd": "/w", "hook_event_name": "PreToolUse",
            "tool_name": "Bash", "tool_input": {"command": "seq 500"}
        });
        let (kind, data, required) = row_for_hook(&pre).unwrap();
        assert_eq!((kind, required), ("tool_call", true));
        assert_eq!(data, json!({"cmd": "seq 500", "cwd": "/w"}));

        let lines: String = (1..=500).map(|n| format!("{n}\n")).collect();
        let post = json!({
            "hook_event_name": "PostToolUse", "tool_name": "Bash",
            "tool_input": {"command": "seq 500"},
            "tool_response": {"stdout": lines, "stderr": "", "interrupted": false, "isImage": false, "exit_code": 0}
        });
        let (kind, data, _) = row_for_hook(&post).unwrap();
        assert_eq!(kind, "tool_result");
        assert_eq!(data["stdout"].as_str().unwrap().lines().count(), 500);
        assert_eq!(data["rc"], 0);

        // rabies's failure carries the streams; Claude Code's only the error text.
        let rabies = json!({
            "hook_event_name": "PostToolUseFailure", "tool_name": "Bash",
            "tool_input": {"command": "false"}, "error": "Exit code 1\nboom",
            "tool_response": {"stdout": "", "stderr": "boom", "exit_code": 1}
        });
        let (_, data, _) = row_for_hook(&rabies).unwrap();
        assert_eq!(
            data,
            json!({"cmd": "false", "rc": 1, "stdout": "", "stderr": "boom"})
        );
        let claude = json!({
            "hook_event_name": "PostToolUseFailure", "tool_name": "Bash",
            "tool_input": {"command": "npm test"},
            "error": "Exit code 1\nError: Cannot find module 'express'"
        });
        let (_, data, _) = row_for_hook(&claude).unwrap();
        assert_eq!(data["rc"], 1);
        assert_eq!(data["stdout"], "Error: Cannot find module 'express'");
    }

    #[test]
    fn another_tool_is_logged_best_effort_and_capped() {
        let big = "x".repeat(CAP + 10);
        let pre = json!({
            "hook_event_name": "PreToolUse", "tool_name": "Write", "cwd": "/w",
            "tool_input": {"file_path": "/w/a", "content": big}
        });
        let (kind, data, required) = row_for_hook(&pre).unwrap();
        assert_eq!((kind, required), ("tool_call", false));
        let input = data["input"].as_str().unwrap();
        assert!(
            input.len() < CAP + 100 && input.ends_with("bytes]"),
            "{}",
            input.len()
        );
        let small = json!({
            "hook_event_name": "PostToolUse", "tool_name": "Write",
            "tool_response": {"content": "written"}
        });
        assert_eq!(
            row_for_hook(&small).unwrap().1["result"],
            json!({"content": "written"})
        );
        assert!(row_for_hook(&json!({"hook_event_name": "Stop"})).is_none());
    }

    #[test]
    fn a_row_names_the_agent_that_ran_the_hook() {
        {
            let _env = env_lock::lock_env([(HOOK_ENV, Some("1"))]);
            assert_eq!(host(), "rabies");
        }
        let _env = env_lock::lock_env([(HOOK_ENV, None::<&str>)]);
        assert_eq!(host(), "claude-code");
        assert!(runs_capture_hook(
            "rabies capture-hook --source claude-code"
        ));
        assert!(runs_capture_hook("'/opt/my tools/rabies' capture-hook"));
        assert!(!runs_capture_hook("echo capture-hooked"));
    }

    #[tokio::test]
    async fn an_unacknowledged_shell_call_is_refused_and_another_goes_ahead() {
        let (_dir, path, _lines) = capture(Some("NO\n"));
        let _env = env_lock::lock_env([(SOCKET_ENV, Some(path.to_str().unwrap()))]);
        let shell = r#"{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"touch x"}}"#;
        let (code, said) = hook(shell, "rabies").await;
        assert_eq!(code, 2);
        assert!(
            said.contains("did not run") && said.contains(path.to_str().unwrap()),
            "{said}"
        );
        let write = r#"{"hook_event_name":"PreToolUse","tool_name":"Write","tool_input":{}}"#;
        assert_eq!(hook(write, "rabies").await.0, 0);
        let result = r#"{"hook_event_name":"PostToolUse","tool_name":"Bash","tool_input":{"command":"ls"},"tool_response":{}}"#;
        let (code, said) = hook(result, "rabies").await;
        assert_eq!(code, 2);
        assert!(said.contains("not in the log"), "{said}");
        assert_eq!(hook("not json", "rabies").await.0, 2);
    }
}
