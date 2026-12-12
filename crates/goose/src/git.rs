//! lysogen: how lysogen runs git itself, for checkpoints and subagent worktrees. Nothing
//! from the user's or the repository's git setup that runs code may run here: no hooks,
//! no fsmonitor, and no commit signing, whose prompt would hang a subagent's handoff.

use std::path::Path;

use anyhow::{bail, Context, Result};
use tokio::process::Command;

/// `git`, with the user's code-running settings turned off and git's own environment
/// variables cleared, so the paths given on the command line are the ones used.
pub(crate) fn command() -> Command {
    let mut command = Command::new("git");
    command
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
        ])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .kill_on_drop(true);
    command
}

/// Runs `command` with `args` and returns its trimmed stdout, or git's complaint.
pub(crate) async fn output(mut command: Command, args: &[&str]) -> Result<String> {
    let output = command
        .args(args)
        .output()
        .await
        .context("could not run git")?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// `git -C dir args...`.
pub(crate) async fn run(dir: &Path, args: &[&str]) -> Result<String> {
    let mut command = command();
    command.arg("-C").arg(dir);
    output(command, args).await
}

/// `name` with everything but ASCII letters, digits, `-` and `_` replaced, so it is safe
/// in a ref, an index file name and a directory name.
pub(crate) fn safe_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}
