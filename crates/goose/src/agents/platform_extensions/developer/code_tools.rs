//! rabies: code read by item with excerpt and edited by checked script with splice
//! (<https://github.com/Danglebary/excerpt>, <https://github.com/Danglebary/splice>), two
//! Rust tools that run here as their installed binaries, as the pi port ran them. Their
//! guards run before every shell command: printing a source file's lines through `sed -n`,
//! `head`, `tail` or `cat` is refused in favor of excerpt, and editing in place through
//! `sed -i`, `perl -i` or a one-off script in favor of splice. Each guard reads the hook
//! input Claude Code would send for a Bash call, and exit status 2 refuses the command.
//! Without the binaries the tools say how to install them and the guards stand aside.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use rmcp::model::{CallToolResult, ContentBlock};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use super::visible_text;

pub const EXCERPT: &str = "excerpt";
pub const SPLICE: &str = "splice";
const EXCERPT_INSTALL: &str = "cargo install --locked --git https://github.com/Danglebary/excerpt";
const SPLICE_INSTALL: &str = "cargo install --locked --git https://github.com/Danglebary/splice";
const RUN_FOR: Duration = Duration::from_secs(300);
const GUARD_FOR: Duration = Duration::from_secs(10);
/// The exit status a guard refuses a command with.
const REFUSED: i32 = 2;

pub const EXCERPT_DESCRIPTION: &str = "Read Rust and TypeScript code (.rs, .ts, .mts, .cts, \
    .tsx) by item. `outline` lists every item a file or directory declares, with the lines \
    it spans; `show` prints one item whole, by name or by the line a compiler error or \
    stack trace names (PATH:LINE); `uses` prints every line that uses a name, numbered, \
    beneath the item holding it, in place of `grep -n NAME`. Use it rather than a `sed -n` \
    line range, head, tail or cat on these files, which the shell refuses. Plain-text \
    search stays with rg, and other files (Markdown, TOML, JSON) are read through the shell.";

pub const SPLICE_DESCRIPTION: &str = "Edit files with a literal, count-checked script: every \
    hunk must match as it declares, or nothing is written. Use it for several hunks or \
    files at once, edits anchored to a line, renames across files, appends and new files; \
    `edit` is fine for one replacement. The shell refuses sed -i, perl -i and one-off \
    Python or Node writes.

Script:
  === PATH       starts the hunks for one file; consecutive === lines share the hunks below
  @@ [HEADER]    starts a hunk; every hunk line begins with one marker:
   text          a context line: matched and kept
  -text          a removed line: matched and removed
  +text          an added line
  ~              any run of lines, ending where the next matched line matches; kept
                 under a context line, removed under a removed line

Headers:
  @@                     exactly one match
  @@ all                 one match or more, each one changed
  @@ count N             exactly N matches
  @@ line N              the match starts at line N of the file
  @@ inline [all|count N]  '-' lines join into text found anywhere, mid-line included,
                         and '+' lines into what replaces it
  @@ regex [all|count N] '-' lines join into one regex, '+' lines into its replacement
                         ($1, ${name}; $$ for a literal $)
  @@ append [jsonl]      '+' lines added at the end
  @@ create              '+' lines written to a file that does not exist yet
  @@ final newline       ends the last line of a file that lacks a final newline

Matching is literal and by whole lines, except under inline and regex. Every hunk matches \
the file as it was before any hunk applied, so line numbers stay valid across a batch and \
hunks must not overlap. A hunk that would leave its file unchanged is refused. A line \
holding only its marker is a blank line of that kind.";

/// The excerpt tool's operations.
#[derive(Debug, Deserialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExcerptOp {
    Outline,
    Show,
    Uses,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExcerptParams {
    /// outline: what a file or directory declares. show: one item whole. uses: the lines
    /// that use a name.
    pub op: ExcerptOp,
    /// For show: an item name (`Cursor::new`, `impl Display for Cursor`, `fn plan`) or a
    /// place an error names (`src/plan/mod.rs:252`, `PATH:LINE`, `PATH:FIRST-LAST`). For
    /// uses: the name whose uses to print, without its kind.
    pub target: Option<String>,
    /// The file or directory to read: outline's subject, or the scope show and uses
    /// search (default: the working directory). A narrower path is faster and finds
    /// fewer namesakes.
    pub path: Option<String>,
    /// show: print every item that answers the name, up to 20, instead of listing them.
    #[serde(default)]
    pub all: bool,
    /// uses: the PATH:LINE the last page ended on; the next page resumes after it.
    pub after: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SpliceParams {
    /// The splice script, as the description shows it.
    pub script: String,
    /// Print the diff of what was written.
    #[serde(default)]
    pub diff: bool,
    /// Print the diff and write nothing.
    #[serde(default)]
    pub dry_run: bool,
}

/// excerpt's arguments for `params`, or what is missing.
fn excerpt_args(params: &ExcerptParams) -> Result<Vec<String>, String> {
    let op = match params.op {
        ExcerptOp::Outline => "outline",
        ExcerptOp::Show => "show",
        ExcerptOp::Uses => "uses",
    };
    let mut args = vec![op.to_string()];
    if params.op == ExcerptOp::Outline {
        args.push(params.path.clone().unwrap_or_else(|| ".".to_string()));
        return Ok(args);
    }
    let target = params
        .target
        .clone()
        .filter(|target| !target.trim().is_empty())
        .ok_or_else(|| match params.op {
            ExcerptOp::Show => "show needs a target: an item name or PATH:LINE".to_string(),
            _ => "uses needs a target: the name whose uses to print".to_string(),
        })?;
    // A PATH:LINE place carries its own path; a bare name takes a scope.
    let place = params.op == ExcerptOp::Show && target.contains(':') && !target.contains("::");
    args.push(target);
    if let Some(path) = params.path.clone().filter(|_| !place) {
        args.push(path);
    }
    if params.op == ExcerptOp::Show && params.all {
        args.push("--all".to_string());
    }
    if let Some(after) = params
        .after
        .clone()
        .filter(|_| params.op == ExcerptOp::Uses)
    {
        args.extend(["--after".to_string(), after]);
    }
    Ok(args)
}

/// rabies: `confined`, excerpt runs under the shell's read-only sandbox, so it reads only
/// where the shell may, private places left out wherever its walk goes.
pub async fn excerpt(
    params: ExcerptParams,
    cwd: Option<&Path>,
    confined: bool,
    cancel: CancellationToken,
) -> CallToolResult {
    let args = match excerpt_args(&params) {
        Ok(args) => args,
        Err(missing) => return CallToolResult::error(vec![visible_text(missing)]),
    };
    let Some(bin) = installed(EXCERPT) else {
        return not_installed(EXCERPT, EXCERPT_INSTALL);
    };
    let confined = confined.then_some(super::sandbox::SandboxPolicy::ReadOnly { network: false });
    finished(
        EXCERPT,
        run_under(confined, &bin, &args, None, cwd, RUN_FOR, &cancel).await,
    )
}

pub async fn splice(
    params: SpliceParams,
    cwd: Option<&Path>,
    cancel: CancellationToken,
) -> CallToolResult {
    let Some(bin) = installed(SPLICE) else {
        return not_installed(SPLICE, SPLICE_INSTALL);
    };
    let mut args = Vec::new();
    if params.diff {
        args.push("--diff".to_string());
    }
    if params.dry_run {
        args.push("--dry-run".to_string());
    }
    let ran = run(&bin, &args, Some(&params.script), cwd, RUN_FOR, &cancel).await;
    finished(SPLICE, ran)
}

/// The files a splice script changes: its `=== PATH` headers.
pub fn changed_paths(script: &str) -> impl Iterator<Item = &str> {
    script
        .lines()
        .filter_map(|line| line.strip_prefix("=== ").map(str::trim))
}

/// The files an excerpt's output names, one per item shown: each opens with `PATH:LINE`.
pub fn shown_paths(result: &CallToolResult) -> Vec<String> {
    result
        .content
        .iter()
        .filter_map(|content| match content {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .flat_map(str::lines)
        .filter(|line| !line.starts_with(char::is_whitespace))
        .filter_map(|line| {
            line.split_once(':')
                .filter(|(_, rest)| rest.starts_with(|c: char| c.is_ascii_digit()))
                .map(|(path, _)| path.to_string())
        })
        .collect()
}

#[test]
fn paths_are_read_off_the_headers_and_the_lines_they_open() {
    let script = "=== src/a.rs\n@@ line 1\n context\n===  src/b.rs \n@@ append\n+x";
    assert_eq!(
        changed_paths(script).collect::<Vec<_>>(),
        ["src/a.rs", "src/b.rs"]
    );
    let result = CallToolResult::success(vec![visible_text(
        "src/a.rs:10-20 fn a\n   10\tfn a() {}\nsrc/b.rs:5 fn b\n   5\tfn b() {}",
    )]);
    assert_eq!(
        shown_paths(&result),
        ["src/a.rs".to_string(), "src/b.rs".to_string()]
    );
}

/// Runs both guards on a shell command; `Some(reason)` refuses it. A guard that is not
/// installed, fails to run, or takes too long stands aside.
pub async fn refusal(command: &str, cwd: Option<&Path>) -> Option<String> {
    let cwd_text = cwd
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    let hook = serde_json::json!({
        "tool_name": "Bash",
        "tool_input": { "command": command },
        "cwd": cwd_text,
    })
    .to_string();
    let never = CancellationToken::new();
    for name in [EXCERPT, SPLICE] {
        let Some(bin) = installed(name) else {
            continue;
        };
        let args = ["guard".to_string()];
        let Ok(out) = run(&bin, &args, Some(&hook), cwd, GUARD_FOR, &never).await else {
            continue;
        };
        if out.status.code() == Some(REFUSED) {
            let reason = [&out.stderr, &out.stdout]
                .into_iter()
                .map(|bytes| String::from_utf8_lossy(bytes).trim().to_string())
                .find(|text| !text.is_empty())
                .unwrap_or_else(|| format!("refused by {name}'s guard"));
            return Some(reason);
        }
    }
    None
}

/// Where `name` is installed: on PATH, or in cargo's bin directory, which a session
/// started outside a login shell may not have on PATH.
fn installed(name: &str) -> Option<PathBuf> {
    which::which(name).ok().or_else(|| {
        let cargo_bin = dirs::home_dir()?.join(".cargo/bin").join(name);
        cargo_bin.is_file().then_some(cargo_bin)
    })
}

fn not_installed(name: &str, install: &str) -> CallToolResult {
    CallToolResult::error(vec![visible_text(format!(
        "{name} is not installed. Install it with: {install}"
    ))])
}

/// The tool's result: its output, with what it said on stderr after, an error when it
/// exited non-zero.
fn finished(name: &str, ran: io::Result<Output>) -> CallToolResult {
    let out = match ran {
        Ok(out) => out,
        Err(e) => return CallToolResult::error(vec![visible_text(format!("{name}: {e}"))]),
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let text = [stdout.trim_end(), stderr.trim_end()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let code = out.status.code().unwrap_or(-1);
    let content: Vec<ContentBlock> = vec![visible_text(if text.is_empty() {
        format!("{name} exited {code}")
    } else {
        text
    })];
    if out.status.success() {
        CallToolResult::success(content)
    } else {
        CallToolResult::error(content)
    }
}

async fn run(
    bin: &Path,
    args: &[String],
    stdin: Option<&str>,
    cwd: Option<&Path>,
    limit: Duration,
    cancel: &CancellationToken,
) -> io::Result<Output> {
    run_under(None, bin, args, stdin, cwd, limit, cancel).await
}

/// [`run`], under `sandbox` when it names a policy the shell's sandbox can apply here.
async fn run_under(
    sandbox: Option<super::sandbox::SandboxPolicy>,
    bin: &Path,
    args: &[String],
    stdin: Option<&str>,
    cwd: Option<&Path>,
    limit: Duration,
    cancel: &CancellationToken,
) -> io::Result<Output> {
    let confined = sandbox
        .zip(bin.to_str())
        .and_then(|(policy, bin)| super::sandbox::sandboxed(policy, bin, cwd, &[]));
    // The placeholders are kept until the command is done: they go when dropped.
    let (mut command, _placeholders) = match confined {
        Some(sandboxed) => (sandboxed.command, sandboxed.placeholders),
        None => (Command::new(bin), super::sandbox::Placeholders::default()),
    };
    command
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let mut child = command.spawn()?;
    if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
        // A binary that refuses its input early closes the pipe; its output says why.
        let _ = pipe.write_all(input.as_bytes()).await;
    }
    tokio::select! {
        out = child.wait_with_output() => out,
        () = tokio::time::sleep(limit) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("stopped after {}s", limit.as_secs()),
        )),
        () = cancel.cancelled() => Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(op: ExcerptOp, target: Option<&str>, path: Option<&str>) -> ExcerptParams {
        ExcerptParams {
            op,
            target: target.map(str::to_string),
            path: path.map(str::to_string),
            all: false,
            after: None,
        }
    }

    #[test]
    fn excerpt_arguments_follow_its_command_line() {
        let outline = params(ExcerptOp::Outline, None, None);
        assert_eq!(excerpt_args(&outline).unwrap(), ["outline", "."]);
        let by_name = params(ExcerptOp::Show, Some("fn plan"), Some("src"));
        assert_eq!(excerpt_args(&by_name).unwrap(), ["show", "fn plan", "src"]);
        // A place names its own file; a path beside it would be read as a second scope.
        let place = params(ExcerptOp::Show, Some("src/lib.rs:12"), Some("src"));
        assert_eq!(excerpt_args(&place).unwrap(), ["show", "src/lib.rs:12"]);
        let path_name = params(ExcerptOp::Show, Some("Cursor::new"), Some("src"));
        assert_eq!(
            excerpt_args(&path_name).unwrap(),
            ["show", "Cursor::new", "src"]
        );
        let mut uses = params(ExcerptOp::Uses, Some("plan"), None);
        uses.after = Some("src/a.rs:9".to_string());
        assert_eq!(
            excerpt_args(&uses).unwrap(),
            ["uses", "plan", "--after", "src/a.rs:9"]
        );
        assert!(excerpt_args(&params(ExcerptOp::Show, None, None)).is_err());
    }

    #[tokio::test]
    async fn the_guards_refuse_a_line_range_and_an_in_place_edit() {
        if installed(EXCERPT).is_none() || installed(SPLICE).is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("lib.rs"), "fn a() {}\n").unwrap();
        let cwd = Some(dir.path());
        assert!(refusal("sed -n '1,5p' lib.rs", cwd).await.is_some());
        assert!(refusal("sed -i 's/a/b/' lib.rs", cwd).await.is_some());
        assert!(refusal("rg plan lib.rs", cwd).await.is_none());
    }
}
