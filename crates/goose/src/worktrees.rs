//! lysogen: a git worktree per subagent, for `isolation: "worktree"` on `delegate` and on
//! `orchestrate` stages, so subagents that edit files in parallel never share a checkout.
//! The layout follows Claude Code's (<https://code.claude.com/docs/en/worktrees>): the
//! worktree is `.lysogen/worktrees/<id>` at the top of the checkout, on a new branch
//! `lysogen/<id>` made from that checkout's `HEAD`.
//!
//! A worktree exists only while its subagent runs. When the run ends, whatever is left
//! uncommitted is committed to the branch and the worktree is removed. The work comes
//! back as a branch to merge, and nothing built inside the worktree stays on disk. A
//! branch that gained nothing is deleted. Resuming the subagent checks its branch out
//! again.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};
use tokio::sync::Mutex;

use crate::git;
pub use crate::session::WorktreeState;

/// Where worktrees go, relative to the top of the checkout.
const DIR: &str = ".lysogen/worktrees";
/// The line in the repository's `info/exclude` that keeps them out of `git status`.
const EXCLUDE: &str = "/.lysogen/";

/// Worktrees are added and removed one at a time, whatever the repository.
static LOCK: Mutex<()> = Mutex::const_new(());

/// The checkout a subagent's worktree is made from.
#[derive(Debug)]
pub struct Checkout {
    top: PathBuf,
    base: String,
    /// Where the parent works, relative to `top`; the subagent works at the same place.
    subdir: PathBuf,
}

impl Checkout {
    /// The checkout `dir` is in, or why a worktree cannot be made from it.
    pub async fn of(dir: &Path) -> Result<Self> {
        let top = git::run(dir, &["rev-parse", "--show-toplevel"])
            .await
            .map_err(|_| anyhow!("{} is not in a git repository", dir.display()))?;
        let base = git::run(dir, &["rev-parse", "--verify", "-q", "HEAD^{commit}"])
            .await
            .map_err(|_| anyhow!("the repository has no commits to branch from"))?;
        let top = PathBuf::from(top).canonicalize()?;
        let subdir = dir
            .canonicalize()?
            .strip_prefix(&top)
            .map(Path::to_path_buf)
            .unwrap_or_default();
        Ok(Self { top, base, subdir })
    }

    /// The worktree for subagent `id`, and where in it the subagent works.
    pub fn worktree(&self, id: &str) -> (WorktreeState, PathBuf) {
        let name = git::safe_name(id);
        let path = self.top.join(DIR).join(&name);
        let working_dir = path.join(&self.subdir);
        let state = WorktreeState {
            repo: self.top.clone(),
            path,
            branch: format!("lysogen/{name}"),
            base: self.base.clone(),
        };
        (state, working_dir)
    }
}

impl WorktreeState {
    /// What the subagent is told about where it works.
    pub fn brief(&self) -> String {
        format!(
            "You work in your own git worktree, on branch `{}` made from commit {}, so no \
             other agent sees or changes your files. Commit as you go if you like; anything \
             left uncommitted is committed to the branch for you when you finish.",
            self.branch,
            short(&self.base)
        )
    }

    /// Makes sure the worktree is there for a run: added on a new branch the first time,
    /// and checked out from the branch again when the subagent is resumed.
    pub async fn ensure(&self) -> Result<()> {
        let _one_at_a_time = LOCK.lock().await;
        if self.path.join(".git").exists() {
            return Ok(());
        }
        exclude(&self.repo).await?;
        git::run(&self.repo, &["worktree", "prune"]).await?;
        let path = self.path.to_string_lossy();
        if self.branch_exists().await {
            git::run(&self.repo, &["worktree", "add", "-q", &path, &self.branch]).await?;
        } else {
            git::run(
                &self.repo,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    &self.branch,
                    &path,
                    &self.base,
                ],
            )
            .await?;
        }
        Ok(())
    }

    /// Ends a run: commits what is left, removes the worktree, and says where the work
    /// is. On failure the worktree stays, and the note says so.
    pub async fn settle(&self) -> String {
        match self.try_settle().await {
            Ok(note) => note,
            Err(error) => format!(
                "Its worktree is still at {}, on branch `{}`, because it could not be \
                 cleaned up: {error}",
                self.path.display(),
                self.branch
            ),
        }
    }

    async fn try_settle(&self) -> Result<String> {
        let _one_at_a_time = LOCK.lock().await;
        if self.path.join(".git").exists() {
            git::run(&self.path, &["add", "-A"]).await?;
            if git::run(&self.path, &["diff", "--cached", "--quiet"])
                .await
                .is_err()
            {
                self.commit().await?;
            }
            let path = self.path.to_string_lossy();
            git::run(&self.repo, &["worktree", "remove", "--force", &path]).await?;
            // `.lysogen/worktrees` and `.lysogen`, when nothing else is in them.
            for dir in self.path.ancestors().skip(1).take(2) {
                let _ = std::fs::remove_dir(dir);
            }
        }
        match self.work().await? {
            Some(note) => Ok(note),
            None => {
                if self.branch_exists().await {
                    git::run(&self.repo, &["branch", "-D", &self.branch]).await?;
                }
                Ok(format!(
                    "It changed nothing, so its worktree and branch `{}` are gone.",
                    self.branch
                ))
            }
        }
    }

    /// Where this subagent's work is, when its branch holds any.
    pub async fn work(&self) -> Result<Option<String>> {
        if !self.branch_exists().await {
            return Ok(None);
        }
        let range = format!("{}..{}", self.base, self.branch);
        let commits: usize = git::run(&self.repo, &["rev-list", "--count", &range])
            .await?
            .parse()?;
        if commits == 0 {
            return Ok(None);
        }
        let stat = git::run(
            &self.repo,
            &["diff", "--shortstat", &self.base, &self.branch],
        )
        .await?;
        let b = &self.branch;
        Ok(Some(format!(
            "Its work is on branch `{b}`: {commits} commit{} on top of {}{}. Merge it with \
             `git merge {b}`, or drop it with `git branch -D {b}`.",
            if commits == 1 { "" } else { "s" },
            short(&self.base),
            if stat.is_empty() {
                String::new()
            } else {
                format!(" ({stat})")
            }
        )))
    }

    async fn branch_exists(&self) -> bool {
        let reference = format!("refs/heads/{}", self.branch);
        git::run(&self.repo, &["rev-parse", "--verify", "-q", &reference])
            .await
            .is_ok()
    }

    /// Commits the staged leftovers as the user when git knows who that is, else as
    /// lysogen.
    async fn commit(&self) -> Result<()> {
        let mut command = git::command();
        command.arg("-C").arg(&self.path);
        if git::run(&self.path, &["config", "user.email"])
            .await
            .is_err()
        {
            for (key, value) in [
                ("GIT_AUTHOR_NAME", "lysogen"),
                ("GIT_AUTHOR_EMAIL", "lysogen@localhost"),
                ("GIT_COMMITTER_NAME", "lysogen"),
                ("GIT_COMMITTER_EMAIL", "lysogen@localhost"),
            ] {
                command.env(key, value);
            }
        }
        let message = format!("lysogen: work left uncommitted on {}", self.branch);
        git::output(command, &["commit", "-q", "--no-verify", "-m", &message]).await?;
        Ok(())
    }
}

/// Keeps `.lysogen/` out of `git status` in every checkout of the repository at `repo`.
async fn exclude(repo: &Path) -> Result<()> {
    let common = git::run(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .await?;
    let file = Path::new(&common).join("info").join("exclude");
    let text = std::fs::read_to_string(&file).unwrap_or_default();
    if text.lines().any(|line| line.trim() == EXCLUDE) {
        return Ok(());
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let separator = if text.is_empty() || text.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    std::fs::write(
        &file,
        format!("{text}{separator}# lysogen: subagent worktrees\n{EXCLUDE}\n"),
    )?;
    Ok(())
}

fn short(commit: &str) -> &str {
    commit.get(..10).unwrap_or(commit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    async fn git_in(dir: &Path, args: &[&str]) -> String {
        let mut command = git::command();
        command
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"]);
        git::output(command, args).await.unwrap()
    }

    /// A repository with one commit and a subdirectory.
    async fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git_in(dir.path(), &["init", "-q"]).await;
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/a.txt"), "a").unwrap();
        git_in(dir.path(), &["add", "-A"]).await;
        git_in(dir.path(), &["commit", "-q", "-m", "first"]).await;
        dir
    }

    #[tokio::test]
    async fn work_comes_back_as_a_branch_and_a_resume_checks_it_out_again() {
        let repo = repo().await;
        let checkout = Checkout::of(&repo.path().join("sub")).await.unwrap();
        let (worktree, working_dir) = checkout.worktree("20261211_3");
        assert!(working_dir.ends_with(".lysogen/worktrees/20261211_3/sub"));
        assert_eq!(worktree.branch, "lysogen/20261211_3");

        worktree.ensure().await.unwrap();
        assert!(working_dir.join("a.txt").exists());
        // The live worktree does not show up in the main checkout.
        assert_eq!(git_in(repo.path(), &["status", "--porcelain"]).await, "");

        fs::write(working_dir.join("committed.txt"), "c").unwrap();
        git_in(&working_dir, &["add", "committed.txt"]).await;
        git_in(&working_dir, &["commit", "-q", "-m", "by the subagent"]).await;
        fs::write(working_dir.join("left.txt"), "l").unwrap();

        let note = worktree.settle().await;
        assert!(note.contains("2 commits"), "{note}");
        assert!(!worktree.path.exists());
        assert!(!repo.path().join(".lysogen").exists());
        let files = git_in(
            repo.path(),
            &["ls-tree", "-r", "--name-only", &worktree.branch],
        )
        .await;
        assert!(files.contains("sub/committed.txt") && files.contains("sub/left.txt"));
        assert_eq!(git_in(repo.path(), &["status", "--porcelain"]).await, "");

        worktree.ensure().await.unwrap();
        assert!(working_dir.join("left.txt").exists());
        let note = worktree.settle().await;
        assert!(note.contains("2 commits"), "{note}");
    }

    #[tokio::test]
    async fn a_subagent_that_changed_nothing_leaves_no_branch() {
        let repo = repo().await;
        let checkout = Checkout::of(repo.path()).await.unwrap();
        let (worktree, _) = checkout.worktree("x");
        worktree.ensure().await.unwrap();
        let note = worktree.settle().await;
        assert!(note.contains("changed nothing"), "{note}");
        assert!(!worktree.branch_exists().await);
        assert!(!worktree.path.exists());
        assert!(worktree.work().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn no_worktree_without_a_repository_or_a_commit() {
        let plain = tempfile::tempdir().unwrap();
        assert!(Checkout::of(plain.path()).await.is_err());
        let empty = tempfile::tempdir().unwrap();
        git_in(empty.path(), &["init", "-q"]).await;
        let error = Checkout::of(empty.path()).await.unwrap_err();
        assert!(error.to_string().contains("no commits"), "{error}");
    }
}
