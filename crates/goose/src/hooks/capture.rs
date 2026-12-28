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
//!
//! `/tmux-logging-enforced` turns the mode on or off for the rest of a session, with a
//! marker row each way (`enforced from here`, `released`), since a session may start with
//! a person at the keyboard and be handed to the agent later ([`enforce`], [`release`]).
//!
//! Each hook runs as a process of its own, so what the capture last did with a row, and
//! the rows it missed, are kept on disk, one store per socket in rabies's data directory
//! (on a tmpfs where `XDG_DATA_HOME` points to one), shared by every hook that submits
//! to it, rabies's or Claude Code's ([`health`]). The status row under rabies's input box
//! reads it. A row the capture misses is held there, and once the capture acknowledges a
//! row again, the held rows follow as `message` rows, `{"text", "row"}`: what came of the
//! call, and the row as it would have gone.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::config::paths::Paths;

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
/// Past this many bytes of rows held for the capture, a row is held with its data capped
/// as another tool's is.
const HOLD_LIMIT: u64 = 64 * 1024 * 1024;

/// `/tmux-logging-enforced`'s word for the rest of this process, over the setting: 0
/// leaves it to the setting, 1 is on and 2 is off.
static TOGGLED: AtomicU8 = AtomicU8::new(0);

/// Whether this run is in tmux logging enforced mode.
pub fn enforced() -> bool {
    match TOGGLED.load(Ordering::SeqCst) {
        1 => true,
        2 => false,
        _ => crate::config::Config::global()
            .get_param::<bool>(ENFORCED_KEY)
            .unwrap_or(false),
    }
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
        "ts": now(),
        "session": session,
        "data": data,
    })
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Submits `row`, waits for its acknowledgement and keeps what came of it for the status
/// row. Once the capture acknowledges it, the rows held for the capture follow; a row it
/// misses is held, with `then` saying what came of the call, unless `then` is `None`.
async fn log(row: &Value, then: Option<&str>) -> Result<()> {
    let socket = socket();
    let store = Store::of(&socket);
    let submitted = submit_to(&socket, row, DEADLINE).await;
    store.note(submitted.as_ref().err());
    match (&submitted, then) {
        (Ok(()), _) => store.flush(&socket).await,
        (Err(error), Some(then)) => store.hold(row, &format!("{error:#}"), then),
        (Err(_), None) => {}
    }
    submitted
}

/// What the capture last did with a row, as the status row and `/tmux-logging-enforced
/// status` show it.
#[derive(Clone, Debug, PartialEq)]
pub struct Health {
    pub socket: PathBuf,
    /// The last row any hook submitted to it, if one has.
    pub last: Option<Last>,
    /// Whether rows it missed are held for it.
    pub holding: bool,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Last {
    /// Whether it was acknowledged.
    pub ok: bool,
    pub at: DateTime<Utc>,
    /// Why not, when it wasn't.
    pub error: Option<String>,
}

/// How the capture at the socket is doing.
pub fn health() -> Health {
    let socket = socket();
    let store = Store::of(&socket);
    let last = std::fs::read_to_string(&store.last)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok());
    let holding = store
        .held_files()
        .iter()
        .any(|path| std::fs::metadata(path).is_ok_and(|meta| meta.len() > 0));
    Health {
        socket,
        last,
        holding,
    }
}

/// How many rows are held for the capture at the socket.
pub fn held() -> usize {
    Store::of(&socket())
        .held_files()
        .iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .map(|text| text.lines().filter(|line| !line.trim().is_empty()).count())
        .sum()
}

/// The store for one socket, in rabies's data directory: `<socket>.json`, what the
/// capture did with the last row, and `<socket>.held`, the rows it missed, one per line,
/// the socket's path escaped as a file name.
struct Store {
    dir: PathBuf,
    name: String,
    last: PathBuf,
    held: PathBuf,
}

impl Store {
    fn of(socket: &Path) -> Self {
        let dir = Paths::data_dir().join("capture");
        let name = socket
            .to_string_lossy()
            .replace('%', "%25")
            .replace('/', "%2F");
        Self {
            last: dir.join(format!("{name}.json")),
            held: dir.join(format!("{name}.held")),
            dir,
            name,
        }
    }

    /// Keeps what came of the last row: acknowledged, or missed and why.
    fn note(&self, error: Option<&anyhow::Error>) {
        let last = json!({
            "ok": error.is_none(),
            "at": now(),
            "error": error.map(|error| format!("{error:#}")),
        });
        let _ = std::fs::create_dir_all(&self.dir);
        let temp = self
            .dir
            .join(format!("{}.json.{}", self.name, std::process::id()));
        if std::fs::write(&temp, last.to_string()).is_ok() {
            let _ = std::fs::rename(&temp, &self.last);
        }
    }

    /// Holds a row the capture missed, with why and what came of the call. Only the owner
    /// can read the file, since a row holds a command's whole output.
    fn hold(&self, row: &Value, error: &str, then: &str) {
        use std::io::Write;
        let mut row = row.clone();
        if std::fs::metadata(&self.held).map_or(0, |meta| meta.len()) > HOLD_LIMIT {
            row["data"] = capped(&row["data"]);
        }
        let held = json!({
            "text": format!("The capture missed this row: {error}. {then}"),
            "row": row,
        });
        let _ = std::fs::create_dir_all(&self.dir);
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let written = options
            .open(&self.held)
            .and_then(|mut file| file.write_all(format!("{held}\n").as_bytes()));
        if let Err(error) = written {
            tracing::warn!(path = %self.held.display(), %error, "could not hold a row for the capture");
        }
    }

    /// The held file and those hooks have taken from it to hand over ([`Store::claim`]).
    fn held_files(&self) -> Vec<PathBuf> {
        let taken = format!("{}.held.", self.name);
        let mut files = vec![self.held.clone()];
        if let Ok(entries) = std::fs::read_dir(&self.dir) {
            files.extend(
                entries
                    .flatten()
                    .filter(|entry| entry.file_name().to_string_lossy().starts_with(&taken))
                    .map(|entry| entry.path()),
            );
        }
        files
    }

    /// Takes the held rows for this process to hand over, so no other hook sends them
    /// too: the held file, and what a hook that died while handing rows over had taken,
    /// each renamed to `<socket>.held.<pid>.<n>`.
    fn claim(&self) -> Vec<PathBuf> {
        let me = std::process::id();
        let taken = format!("{}.held.", self.name);
        let mut sources = vec![self.held.clone()];
        sources.extend(self.held_files().into_iter().skip(1).filter(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .and_then(|name| {
                    let rest = name.strip_prefix(&taken)?.to_string();
                    rest.split('.').next()?.parse::<u32>().ok()
                })
                .is_some_and(|pid| pid != me && !alive(pid))
        }));
        sources
            .into_iter()
            .enumerate()
            .filter_map(|(n, source)| {
                let nanos = Utc::now().timestamp_nanos_opt().unwrap_or_default();
                let mine = self.dir.join(format!("{taken}{me}.{nanos}{n}"));
                std::fs::rename(&source, &mine).ok().map(|()| mine)
            })
            .collect()
    }

    /// Hands the capture the rows held for it, as `message` rows, for up to [`DEADLINE`]
    /// in all; what it doesn't take stays held. A row cut off on the way is held again,
    /// so the capture may get it twice but never not at all.
    async fn flush(&self, socket: &Path) {
        let claimed = self.claim();
        if claimed.is_empty() {
            return;
        }
        let lines: Vec<String> = claimed
            .iter()
            .filter_map(|path| std::fs::read_to_string(path).ok())
            .flat_map(|text| {
                text.lines()
                    .filter(|line| !line.trim().is_empty())
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .collect();
        let started = Instant::now();
        let mut kept = Vec::new();
        let mut lines = lines.into_iter();
        while let Some(line) = lines.next() {
            let left = DEADLINE.saturating_sub(started.elapsed());
            let Ok(held) = serde_json::from_str::<Value>(&line) else {
                tracing::warn!("dropped a held capture row that is not JSON");
                continue;
            };
            let source = held["row"]["source"]
                .as_str()
                .unwrap_or("rabies")
                .to_string();
            let session = held["row"]["session"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let message = row(&source, "message", &session, held);
            // What stays held shows on the status row; the next row says how the capture
            // is doing.
            if left.is_zero() || submit_to(socket, &message, left).await.is_err() {
                kept.push(line);
                kept.extend(lines);
                break;
            }
        }
        self.rehold(&kept);
        for path in claimed {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Puts rows a hand-over didn't get through back in the held file.
    fn rehold(&self, lines: &[String]) {
        use std::io::Write;
        if lines.is_empty() {
            return;
        }
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        if let Err(error) = options
            .open(&self.held)
            .and_then(|mut file| file.write_all(text.as_bytes()))
        {
            tracing::warn!(path = %self.held.display(), %error, "could not hold rows for the capture again");
        }
    }
}

/// Whether process `pid` is still running.
#[cfg(unix)]
fn alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 sends nothing; it only asks whether the process exists.
    let found = unsafe { libc::kill(pid, 0) } == 0;
    found || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn alive(_pid: u32) -> bool {
    true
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

fn marker(session: &str, text: &str) -> Value {
    row("rabies", "message", session, json!({ "text": text }))
}

/// The first row of an enforced run, which must be acknowledged before it starts.
pub async fn start(session: &str) -> Result<()> {
    log(&marker(session, "enforced from here"), None)
        .await
        .with_context(|| {
            format!(
                "tmux logging is enforced, and the capture at {} did not take a first row",
                socket().display()
            )
        })
}

/// `/tmux-logging-enforced on`: enforced from here, once the capture acknowledges the
/// marker row.
pub async fn enforce(session: &str) -> Result<()> {
    log(&marker(session, "enforced from here"), None)
        .await
        .with_context(|| {
            format!(
                "tmux logging is not enforced: the capture at {} did not take the marker row",
                socket().display()
            )
        })?;
    TOGGLED.store(1, Ordering::SeqCst);
    Ok(())
}

/// `/tmux-logging-enforced off`: released from here, after the marker row. The mode is
/// off whatever the capture does; a marker it misses is held for it.
pub async fn release(session: &str) -> Result<()> {
    let logged = log(
        &marker(session, "released"),
        Some("Logging was released all the same."),
    )
    .await;
    TOGGLED.store(2, Ordering::SeqCst);
    logged
}

/// What a hook's run of `rabies capture-hook` does with its `input`: the exit code, and
/// what it says on stderr. A shell command whose row isn't acknowledged is refused
/// (exit 2, as a `PreToolUse` hook refuses); a result that isn't is told to the model,
/// since the command already ran; another tool's call goes ahead. Any row the capture
/// misses is held for it.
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
    let then = match kind {
        "tool_call" if required => "The command was refused and did not run.",
        "tool_call" => "The call went ahead.",
        _ => "The call had already run.",
    };
    let Err(error) = log(&row(source, kind, session, data), Some(then)).await else {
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
                 result ({error:#}); the command ran, and its result goes in the log late, \
                 once the capture takes a row again.",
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
        let received = capture_at(&path, answer);
        (dir, path, received)
    }

    /// A capture at `path`, as [`capture`] makes one.
    fn capture_at(
        path: &Path,
        answer: Option<&'static str>,
    ) -> tokio::sync::mpsc::UnboundedReceiver<String> {
        let listener = UnixListener::bind(path).unwrap();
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
        received
    }

    /// The lines a capture has read so far.
    fn read_so_far(lines: &mut tokio::sync::mpsc::UnboundedReceiver<String>) -> Vec<Value> {
        std::iter::from_fn(|| lines.try_recv().ok())
            .map(|line| serde_json::from_str(&line).unwrap())
            .collect()
    }

    /// Leaves the mode to the setting again when a test that toggled it ends.
    struct Untoggle;

    impl Drop for Untoggle {
        fn drop(&mut self) {
            TOGGLED.store(0, Ordering::SeqCst);
        }
    }

    // Under serial_test's lock too, which the tests that move the data root without the
    // env lock take.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_missed_row_is_held_and_follows_the_next_acknowledged_one_as_a_message() {
        let dir = tempfile::Builder::new()
            .prefix("cap")
            .tempdir_in("/tmp")
            .unwrap();
        let path = dir.path().join("c.sock");
        let root = dir.path().join("root");
        let _env = env_lock::lock_env([
            (SOCKET_ENV, Some(path.to_str().unwrap())),
            ("GOOSE_PATH_ROOT", Some(root.to_str().unwrap())),
            ("RABIES_PATH_ROOT", None),
        ]);

        // No capture: the result is held, and so is the shell call it refuses.
        let result = r#"{"session_id":"s1","hook_event_name":"PostToolUse","tool_name":"Bash","tool_input":{"command":"seq 3"},"tool_response":{"stdout":"1\n2\n3\n","exit_code":0}}"#;
        assert_eq!(hook(result, "rabies").await.0, 2);
        let call = r#"{"session_id":"s2","hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"touch x"}}"#;
        assert_eq!(hook(call, "claude-code").await.0, 2);
        let missed = health();
        assert_eq!(missed.socket, path);
        let last = missed.last.unwrap();
        assert!(!last.ok && last.error.unwrap().contains("could not connect"));
        assert!(missed.holding);
        assert_eq!(held(), 2);

        // Rows a hook that died had taken to hand over are handed over too.
        let mut dead = std::process::Command::new("true").spawn().unwrap();
        dead.wait().unwrap();
        let store = Store::of(&path);
        let orphan = store
            .dir
            .join(format!("{}.held.{}.1", store.name, dead.id()));
        let stray = json!({"text": "The capture missed this row: gone. The call went ahead.",
            "row": row("rabies", "tool_call", "s3", json!({"tool": "Write"}))});
        std::fs::write(&orphan, format!("{stray}\n")).unwrap();
        assert_eq!(held(), 3);

        // The capture is back: the next row goes first, then each held one as a message.
        let mut lines = capture_at(&path, Some("OK\n"));
        let write = r#"{"session_id":"s1","hook_event_name":"PreToolUse","tool_name":"Write","tool_input":{}}"#;
        assert_eq!(hook(write, "rabies").await, (0, String::new()));
        let rows = read_so_far(&mut lines);
        assert_eq!(rows.len(), 4, "{rows:#?}");
        assert_eq!(rows[0]["kind"], "tool_call");
        assert_eq!(rows[0]["data"]["tool"], "Write");
        let late = &rows[1];
        assert_eq!(
            (&late["kind"], &late["source"], &late["session"]),
            (&json!("message"), &json!("rabies"), &json!("s1"))
        );
        let text = late["data"]["text"].as_str().unwrap();
        assert!(
            text.starts_with("The capture missed this row: could not connect")
                && text.ends_with("The call had already run."),
            "{text}"
        );
        assert_eq!(late["data"]["row"]["data"]["stdout"], "1\n2\n3\n");
        let refused = &rows[2]["data"];
        assert_eq!(rows[2]["source"], "claude-code");
        assert!(refused["text"]
            .as_str()
            .unwrap()
            .ends_with("The command was refused and did not run."));
        assert_eq!(refused["row"]["data"]["cmd"], "touch x");
        assert_eq!(rows[3]["session"], "s3");
        let back = health();
        assert!(back.last.unwrap().ok && !back.holding);
        assert_eq!(held(), 0);
        assert!(!orphan.exists());
    }

    // Under serial_test's lock too, which the tests that move the data root without the
    // env lock take.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_mode_turns_on_and_off_with_a_marker_row_each_way() {
        let _untoggle = Untoggle;
        let (dir, path, mut lines) = capture(Some("OK\n"));
        let root = tempfile::tempdir().unwrap();
        let _env = env_lock::lock_env([
            (SOCKET_ENV, Some(path.to_str().unwrap())),
            ("GOOSE_PATH_ROOT", Some(root.path().to_str().unwrap())),
            ("RABIES_PATH_ROOT", None),
            ("RABIES_TMUX_LOGGING_ENFORCED", None),
            (ENFORCED_KEY, None),
        ]);
        assert!(!enforced());
        enforce("s1").await.unwrap();
        assert!(enforced());
        release("s1").await.unwrap();
        assert!(!enforced());
        let markers: Vec<_> = read_so_far(&mut lines)
            .iter()
            .map(|row| (row["kind"].clone(), row["data"]["text"].clone()))
            .collect();
        assert_eq!(
            markers,
            [
                (json!("message"), json!("enforced from here")),
                (json!("message"), json!("released")),
            ]
        );

        // Without a capture, the mode doesn't turn on; it turns off, and the marker waits.
        drop(dir);
        let error = enforce("s1").await.unwrap_err();
        assert!(!enforced());
        let said = format!("{error:#}");
        assert!(
            said.starts_with("tmux logging is not enforced")
                && said.contains(path.to_str().unwrap()),
            "{said}"
        );
        TOGGLED.store(1, Ordering::SeqCst);
        let released = release("s1").await;
        assert!(released.is_err());
        assert!(!enforced());
        assert_eq!(held(), 1);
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
        assert!(said.contains("goes in the log late"), "{said}");
        assert_eq!(hook("not json", "rabies").await.0, 2);
    }
}
