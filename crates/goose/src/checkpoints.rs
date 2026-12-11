//! lysogen: checkpoints for `/rewind`. Before each prompt runs, the working directory is
//! snapshotted into a shadow git repository, the approach Gemini CLI and Cline take
//! (<https://github.com/google-gemini/gemini-cli/blob/main/docs/cli/checkpointing.md>).
//! Because the snapshot is of the directory, not of lysogen's own edits, changes made
//! through the shell come back too.
//!
//! There is one shadow repository per project, under lysogen's data directory, which the
//! sandboxed shell can neither read nor write. Each session keeps its own index and ref,
//! so sessions in one project share objects without colliding. The project's own `.git`
//! is never touched, its `.gitignore` files are honored, and ignored files (build output,
//! dependencies) are neither saved nor restored.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use tokio::process::Command;

/// Excluded on top of the project's own ignore files: dependency and build directories
/// that would make every snapshot huge in a project without a `.gitignore`.
const DEFAULT_EXCLUDES: &str = "node_modules/\ntarget/\n.venv/\nvenv/\n__pycache__/\n.DS_Store\n";
/// A first snapshot that would hold more files than this is refused.
pub const MAX_FILES: usize = 20_000;

pub struct ShadowRepo {
    git_dir: PathBuf,
    work_tree: PathBuf,
    index: PathBuf,
    reference: String,
}

/// What a restore changed: `git diff --name-status` lines from the state before the
/// restore to the restored one, and the snapshot that undoes it.
#[derive(Debug)]
pub struct Restored {
    pub before: String,
    pub changes: Vec<String>,
}

impl ShadowRepo {
    /// The shadow repository in `store` for `session_id` working in `work_tree`, or why
    /// there can't be one.
    pub fn new(store: &Path, session_id: &str, work_tree: &Path) -> Result<Self> {
        let work_tree = work_tree
            .canonicalize()
            .with_context(|| format!("{} is not reachable", work_tree.display()))?;
        if !work_tree.is_dir() {
            bail!("{} is not a directory", work_tree.display());
        }
        let home = dirs::home_dir().and_then(|home| home.canonicalize().ok());
        if work_tree == Path::new("/") || home.as_deref() == Some(work_tree.as_path()) {
            bail!("checkpoints are off in the home and root directories");
        }
        // A rewind must never roll back lysogen's own data, the session database included.
        if resolved(store.parent().unwrap_or(store)).starts_with(&work_tree) {
            bail!("checkpoints are off where lysogen keeps its own data");
        }
        let key = blake3::hash(work_tree.as_os_str().as_encoded_bytes()).to_hex();
        let git_dir = store.join(key.as_str().chars().take(16).collect::<String>());
        let session: String = session_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        Ok(Self {
            index: git_dir.join(format!("index-{session}")),
            reference: format!("refs/sessions/{session}"),
            git_dir,
            work_tree,
        })
    }

    fn git(&self) -> Command {
        let mut command = Command::new("git");
        command
            .arg("--git-dir")
            .arg(&self.git_dir)
            .arg("--work-tree")
            .arg(&self.work_tree)
            // Nothing from the user's git setup may run here or change what is stored.
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.autocrlf=false",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "gc.auto=0",
            ])
            .env("GIT_INDEX_FILE", &self.index)
            .env("GIT_AUTHOR_NAME", "lysogen")
            .env("GIT_AUTHOR_EMAIL", "lysogen@localhost")
            .env("GIT_COMMITTER_NAME", "lysogen")
            .env("GIT_COMMITTER_EMAIL", "lysogen@localhost")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .current_dir(&self.work_tree)
            .kill_on_drop(true);
        command
    }

    async fn run(&self, args: &[&str]) -> Result<String> {
        let output = self
            .git()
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

    async fn ensure_init(&self) -> Result<()> {
        if self.git_dir.join("HEAD").exists() {
            return Ok(());
        }
        std::fs::create_dir_all(&self.git_dir)?;
        let output = Command::new("git")
            .args(["init", "-q", "--bare"])
            .arg(&self.git_dir)
            .output()
            .await
            .context("could not run git")?;
        if !output.status.success() {
            bail!(
                "git init failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        std::fs::create_dir_all(self.git_dir.join("info"))?;
        std::fs::write(self.git_dir.join("info").join("exclude"), DEFAULT_EXCLUDES)?;
        Ok(())
    }

    /// Snapshot the working tree as a commit on this session's ref and return it.
    pub async fn snapshot(&self, label: &str) -> Result<String> {
        self.ensure_init().await?;
        if !self.index.exists() {
            let listing = self
                .run(&["ls-files", "--others", "--exclude-standard", "-z"])
                .await?;
            let files = listing.split('\0').filter(|f| !f.is_empty()).count();
            if files > MAX_FILES {
                bail!(
                    "{} holds {files} files, more than the {MAX_FILES} a checkpoint takes",
                    self.work_tree.display()
                );
            }
        }
        self.run(&["add", "--all", "."]).await?;
        let tree = self.run(&["write-tree"]).await?;
        let parent = self
            .run(&["rev-parse", "--verify", "-q", &self.reference])
            .await
            .ok()
            .filter(|parent| !parent.is_empty());
        let mut args = vec!["commit-tree", tree.as_str(), "-m", label];
        if let Some(parent) = &parent {
            args.extend(["-p", parent.as_str()]);
        }
        let commit = self.run(&args).await?;
        self.run(&["update-ref", &self.reference, &commit]).await?;
        Ok(commit)
    }

    /// Put the working tree back to `commit`. The current state is snapshotted first, so
    /// files that did not exist at `commit` are removed and the restore can be undone.
    pub async fn restore(&self, commit: &str) -> Result<Restored> {
        let before = self.snapshot("before rewind").await?;
        self.run(&["read-tree", "-u", "--reset", commit]).await?;
        let changes = self
            .run(&["diff", "--name-status", "--no-renames", &before, commit])
            .await?
            .lines()
            .map(str::to_string)
            .collect();
        Ok(Restored { before, changes })
    }
}

/// `path` with symlinks resolved, even when its tail does not exist yet: the nearest
/// existing ancestor is canonicalized and the rest appended.
fn resolved(path: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut current = path;
    loop {
        if let Ok(real) = current.canonicalize() {
            return missing.iter().rev().fold(real, |acc, part| acc.join(part));
        }
        match (current.file_name(), current.parent()) {
            (Some(name), Some(parent)) => {
                missing.push(name.to_os_string());
                current = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn repo(store: &Path, work: &Path) -> ShadowRepo {
        ShadowRepo::new(store, "session/1", work).unwrap()
    }

    #[tokio::test]
    async fn restore_brings_back_edits_deletions_and_removes_new_files() {
        let store = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let w = work.path();
        fs::write(w.join("kept.txt"), "original").unwrap();
        fs::write(w.join("deleted.txt"), "will be deleted").unwrap();
        fs::create_dir(w.join("sub")).unwrap();
        fs::write(w.join("sub/nested.txt"), "nested").unwrap();
        fs::write(w.join(".gitignore"), "ignored.log\n").unwrap();
        fs::write(w.join("ignored.log"), "before").unwrap();
        let shadow = repo(store.path(), w);
        let checkpoint = shadow.snapshot("prompt 1").await.unwrap();

        // What a turn might do, through any tool.
        fs::write(w.join("kept.txt"), "edited").unwrap();
        fs::remove_file(w.join("deleted.txt")).unwrap();
        fs::write(w.join("created.txt"), "new").unwrap();
        fs::create_dir(w.join("newdir")).unwrap();
        fs::write(w.join("newdir/deep.txt"), "new").unwrap();
        fs::write(w.join("ignored.log"), "after").unwrap();

        let restored = shadow.restore(&checkpoint).await.unwrap();
        assert_eq!(fs::read_to_string(w.join("kept.txt")).unwrap(), "original");
        assert_eq!(
            fs::read_to_string(w.join("deleted.txt")).unwrap(),
            "will be deleted"
        );
        assert!(!w.join("created.txt").exists());
        assert!(!w.join("newdir/deep.txt").exists());
        assert_eq!(
            fs::read_to_string(w.join("sub/nested.txt")).unwrap(),
            "nested"
        );
        // Ignored files are neither saved nor restored.
        assert_eq!(fs::read_to_string(w.join("ignored.log")).unwrap(), "after");
        assert!(restored.changes.iter().any(|c| c == "D\tcreated.txt"));
        assert!(restored.changes.iter().any(|c| c == "M\tkept.txt"));

        // And the restore itself can be undone.
        shadow.restore(&restored.before).await.unwrap();
        assert_eq!(fs::read_to_string(w.join("kept.txt")).unwrap(), "edited");
        assert!(w.join("created.txt").exists());
        assert!(!w.join("deleted.txt").exists());
    }

    #[tokio::test]
    async fn the_project_git_directory_is_left_alone() {
        let store = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let w = work.path();
        fs::create_dir(w.join(".git")).unwrap();
        fs::write(w.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(w.join("a.txt"), "a").unwrap();
        let shadow = repo(store.path(), w);
        let checkpoint = shadow.snapshot("p").await.unwrap();
        fs::write(w.join(".git/HEAD"), "ref: refs/heads/other\n").unwrap();
        shadow.restore(&checkpoint).await.unwrap();
        assert_eq!(
            fs::read_to_string(w.join(".git/HEAD")).unwrap(),
            "ref: refs/heads/other\n"
        );
    }

    #[test]
    fn a_project_holding_lysogen_data_is_refused() {
        let work = tempfile::tempdir().unwrap();
        let store = work.path().join("data").join("checkpoints");
        assert!(ShadowRepo::new(&store, "s", work.path()).is_err());
    }

    #[test]
    fn home_and_root_are_refused() {
        let store = tempfile::tempdir().unwrap();
        assert!(ShadowRepo::new(store.path(), "s", Path::new("/")).is_err());
        if let Some(home) = dirs::home_dir() {
            assert!(ShadowRepo::new(store.path(), "s", &home).is_err());
        }
    }

    #[tokio::test]
    async fn sessions_in_one_project_keep_separate_refs() {
        let store = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        fs::write(work.path().join("f.txt"), "one").unwrap();
        let first = ShadowRepo::new(store.path(), "a", work.path()).unwrap();
        let second = ShadowRepo::new(store.path(), "b", work.path()).unwrap();
        let a = first.snapshot("a").await.unwrap();
        fs::write(work.path().join("f.txt"), "two").unwrap();
        let b = second.snapshot("b").await.unwrap();
        assert_ne!(a, b);
        assert_eq!(first.git_dir, second.git_dir);
        first.restore(&a).await.unwrap();
        assert_eq!(
            fs::read_to_string(work.path().join("f.txt")).unwrap(),
            "one"
        );
    }
}
