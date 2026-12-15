//! rabies: checkpoints for `/rewind`. Before each prompt runs, the working directory is
//! snapshotted into a shadow git repository, the approach Gemini CLI and Cline take
//! (<https://github.com/google-gemini/gemini-cli/blob/main/docs/cli/checkpointing.md>).
//! Because the snapshot is of the directory, not of rabies's own edits, changes made
//! through the shell come back too.
//!
//! There is one shadow repository per project, under rabies's data directory, which the
//! sandboxed shell can neither read nor write. Each session keeps its own index and ref,
//! so sessions in one project share objects without colliding. The project's own `.git`
//! is never touched, its `.gitignore` files are honored, and ignored files (build output,
//! dependencies) are neither saved nor restored.
//!
//! Git records a repository nested in the directory, a submodule for one, only as the
//! commit it has checked out (<https://git-scm.com/docs/gitsubmodules>), so its files are
//! snapshotted into a shadow repository of their own. The checkpoint's commit message
//! names those snapshots, one `Rabies-Nested: <commit> <path>` line each, and a restore
//! puts them back too.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use futures::future::BoxFuture;
use tokio::process::Command;

use crate::git;

/// Excluded on top of the project's own ignore files: dependency and build directories
/// that would make every snapshot huge in a project without a `.gitignore`, and the
/// subagent worktrees under `.rabies/`, whose work lives on their own branches.
const DEFAULT_EXCLUDES: &str =
    "node_modules/\ntarget/\n.venv/\nvenv/\n__pycache__/\n.DS_Store\n/.rabies/\n";
/// A first snapshot that would hold more files than this is refused.
pub const MAX_FILES: usize = 20_000;
/// The commit-message line naming a nested repository's snapshot.
const NESTED: &str = "Rabies-Nested";
/// The line naming a nested repository that could not be snapshotted, and why.
const SKIPPED: &str = "Rabies-Nested-Skipped";

pub struct ShadowRepo {
    store: PathBuf,
    session_id: String,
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
        // A rewind must never roll back rabies's own data, the session database included.
        if resolved(store.parent().unwrap_or(store)).starts_with(&work_tree) {
            bail!("checkpoints are off where rabies keeps its own data");
        }
        let key = blake3::hash(work_tree.as_os_str().as_encoded_bytes()).to_hex();
        let git_dir = store.join(key.as_str().chars().take(16).collect::<String>());
        let session = git::safe_name(session_id);
        Ok(Self {
            store: store.to_path_buf(),
            session_id: session_id.to_string(),
            index: git_dir.join(format!("index-{session}")),
            reference: format!("refs/sessions/{session}"),
            git_dir,
            work_tree,
        })
    }

    fn git(&self) -> Command {
        let mut command = git::command();
        command
            .arg("--git-dir")
            .arg(&self.git_dir)
            .arg("--work-tree")
            .arg(&self.work_tree)
            // Nothing in the project's files may change what is stored.
            .args(["-c", "core.autocrlf=false", "-c", "gc.auto=0"])
            .env("GIT_INDEX_FILE", &self.index)
            .env("GIT_AUTHOR_NAME", "rabies")
            .env("GIT_AUTHOR_EMAIL", "rabies@localhost")
            .env("GIT_COMMITTER_NAME", "rabies")
            .env("GIT_COMMITTER_EMAIL", "rabies@localhost")
            .current_dir(&self.work_tree);
        command
    }

    async fn run(&self, args: &[&str]) -> Result<String> {
        git::output(self.git(), args).await
    }

    async fn ensure_init(&self) -> Result<()> {
        let exclude = self.git_dir.join("info").join("exclude");
        if !self.git_dir.join("HEAD").exists() {
            std::fs::create_dir_all(&self.git_dir)?;
            let dir = self.git_dir.to_string_lossy().into_owned();
            git::output(git::command(), &["init", "-q", "--bare", &dir]).await?;
        }
        // Rewritten when the defaults change, so older stores pick up new excludes.
        if std::fs::read_to_string(&exclude).ok().as_deref() != Some(DEFAULT_EXCLUDES) {
            std::fs::create_dir_all(self.git_dir.join("info"))?;
            std::fs::write(&exclude, DEFAULT_EXCLUDES)?;
        }
        Ok(())
    }

    /// Snapshot the working tree as a commit on this session's ref and return it. Nested
    /// repositories are snapshotted into their own shadow repositories, and named in the
    /// commit's message.
    pub fn snapshot<'a>(&'a self, label: &'a str) -> BoxFuture<'a, Result<String>> {
        Box::pin(self.snapshot_once(label))
    }

    async fn snapshot_once(&self, label: &str) -> Result<String> {
        self.ensure_init().await?;
        // A snapshot cut short (its turn interrupted, git killed with it) leaves git's lock
        // on this session's index, and every later snapshot would fail on it. Only this
        // session writes that index, one snapshot at a time, so a lock here is that one.
        let mut lock = self.index.clone().into_os_string();
        lock.push(".lock");
        let _ = std::fs::remove_file(lock);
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
        self.run(&["-c", "advice.addEmbeddedRepo=false", "add", "--all", "."])
            .await?;
        let tree = self.run(&["write-tree"]).await?;
        let mut message = label.to_string();
        for path in self.nested_paths().await? {
            let line = match self.nested(&path) {
                Ok(repo) => match repo.snapshot(label).await {
                    Ok(commit) => format!("{NESTED}: {commit} {path}"),
                    Err(error) => format!("{SKIPPED}: {path}: {}", one_line(&error)),
                },
                Err(error) => format!("{SKIPPED}: {path}: {}", one_line(&error)),
            };
            if !message.contains("\n\n") {
                message.push('\n');
            }
            message.push('\n');
            message.push_str(&line);
        }
        let parent = self
            .run(&["rev-parse", "--verify", "-q", &self.reference])
            .await
            .ok()
            .filter(|parent| !parent.is_empty());
        let mut args = vec!["commit-tree", tree.as_str(), "-m", message.as_str()];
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
        let changes = self.checkout(commit, &before).await?;
        Ok(Restored { before, changes })
    }

    /// The paths that differ between `commit` and `until`, or between `commit` and the
    /// working tree as it stands when there is no `until`; the working tree is read into
    /// the index a snapshot writes its tree from, and nothing is committed.
    pub async fn changed_since(&self, commit: &str, until: Option<&str>) -> Result<Vec<String>> {
        self.ensure_init().await?;
        let listing = match until {
            Some(until) => {
                self.run(&["diff", "--name-only", "--no-renames", commit, until])
                    .await?
            }
            None => {
                self.run(&["-c", "advice.addEmbeddedRepo=false", "add", "--all", "."])
                    .await?;
                self.run(&["diff", "--cached", "--name-only", "--no-renames", commit])
                    .await?
            }
        };
        Ok(listing
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// Put the working tree and its nested repositories back to `commit`, and list what
    /// changed from `before`, a snapshot of the state just before.
    fn checkout<'a>(
        &'a self,
        commit: &'a str,
        before: &'a str,
    ) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move {
            self.run(&["read-tree", "-u", "--reset", commit]).await?;
            let (target, skipped) = self.nested_snapshots(commit).await?;
            let (was, _) = self.nested_snapshots(before).await?;
            let mut changes: Vec<String> = self
                .run(&["diff", "--name-status", "--no-renames", before, commit])
                .await?
                .lines()
                // A nested repository's own entry is only the commit it had checked out,
                // which a restore does not move.
                .filter(|line| {
                    let path = line.split_once('\t').map_or("", |(_, path)| path);
                    !target.contains_key(path) && !was.contains_key(path)
                })
                .map(str::to_string)
                .collect();
            for (path, nested_commit) in &target {
                let nested = match self.nested(path) {
                    Ok(repo) => match was.get(path) {
                        Some(nested_before) => repo.checkout(nested_commit, nested_before).await,
                        None => repo.restore(nested_commit).await.map(|r| r.changes),
                    },
                    Err(error) => Err(error),
                };
                match nested {
                    Ok(lines) => {
                        changes.extend(lines.iter().map(|line| match line.split_once('\t') {
                            Some((status, file)) => format!("{status}\t{path}/{file}"),
                            None => line.clone(),
                        }))
                    }
                    Err(error) => {
                        changes.push(format!("!\t{path}: not restored: {}", one_line(&error)))
                    }
                }
            }
            for (path, reason) in skipped {
                changes.push(format!("!\t{path}: not in this checkpoint: {reason}"));
            }
            Ok(changes)
        })
    }

    /// The repositories nested in the working tree, by path: what git recorded as gitlinks.
    async fn nested_paths(&self) -> Result<Vec<String>> {
        Ok(self
            .run(&["ls-files", "--stage", "-z"])
            .await?
            .split('\0')
            .filter_map(|entry| {
                let (meta, path) = entry.split_once('\t')?;
                meta.starts_with("160000 ").then(|| path.to_string())
            })
            .collect())
    }

    fn nested(&self, path: &str) -> Result<ShadowRepo> {
        ShadowRepo::new(&self.store, &self.session_id, &self.work_tree.join(path))
    }

    /// The nested snapshots `commit` names, by path, and the paths it could not snapshot
    /// with the reason.
    async fn nested_snapshots(
        &self,
        commit: &str,
    ) -> Result<(BTreeMap<String, String>, Vec<(String, String)>)> {
        let message = self.run(&["show", "-s", "--format=%B", commit]).await?;
        let mut snapshots = BTreeMap::new();
        let mut skipped = Vec::new();
        for line in message.lines() {
            if let Some(rest) = line.strip_prefix(&format!("{NESTED}: ")) {
                if let Some((nested_commit, path)) = rest.split_once(' ') {
                    snapshots.insert(path.to_string(), nested_commit.to_string());
                }
            } else if let Some(rest) = line.strip_prefix(&format!("{SKIPPED}: ")) {
                if let Some((path, reason)) = rest.split_once(": ") {
                    skipped.push((path.to_string(), reason.to_string()));
                }
            }
        }
        Ok((snapshots, skipped))
    }
}

fn one_line(error: &anyhow::Error) -> String {
    format!("{error:#}").replace('\n', " ")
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
    async fn changed_since_names_what_changed_before_a_later_snapshot_and_until_now() {
        let store = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let w = work.path();
        fs::write(w.join("notes.txt"), "v1").unwrap();
        let shadow = repo(store.path(), w);
        let first = shadow.snapshot("prompt 1").await.unwrap();

        fs::write(w.join("notes.txt"), "v2").unwrap();
        fs::write(w.join("extra.txt"), "new").unwrap();
        assert_eq!(
            shadow.changed_since(&first, None).await.unwrap(),
            ["extra.txt", "notes.txt"]
        );
        let second = shadow.snapshot("prompt 2").await.unwrap();
        fs::write(w.join("third.txt"), "later").unwrap();

        assert_eq!(
            shadow.changed_since(&first, Some(&second)).await.unwrap(),
            ["extra.txt", "notes.txt"],
            "a later change does not count"
        );
        assert_eq!(
            shadow.changed_since(&second, None).await.unwrap(),
            ["third.txt"]
        );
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
    async fn a_snapshot_cut_short_does_not_stop_the_next() {
        let store = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        fs::write(work.path().join("a.txt"), "a").unwrap();
        let shadow = repo(store.path(), work.path());
        shadow.snapshot("prompt 1").await.unwrap();
        // What git leaves when it is killed while it writes the index.
        let mut lock = shadow.index.clone().into_os_string();
        lock.push(".lock");
        fs::write(&lock, "").unwrap();
        fs::write(work.path().join("a.txt"), "b").unwrap();
        shadow.snapshot("prompt 2").await.unwrap();
        assert!(!Path::new(&lock).exists());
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
    fn a_project_holding_rabies_data_is_refused() {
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

    #[tokio::test]
    async fn a_nested_repository_is_saved_and_restored_with_the_checkpoint() {
        let store = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let w = work.path();
        let sub = w.join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("inner.txt"), "inner").unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["add", "-A"],
            vec![
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "commit",
                "-q",
                "-m",
                "i",
            ],
        ] {
            git::run(&sub, &args).await.unwrap();
        }
        fs::write(w.join("top.txt"), "top").unwrap();
        let shadow = repo(store.path(), w);
        let checkpoint = shadow.snapshot("prompt 1").await.unwrap();

        fs::write(w.join("top.txt"), "top edited").unwrap();
        fs::write(sub.join("inner.txt"), "inner edited").unwrap();
        fs::write(sub.join("new.txt"), "new").unwrap();

        let restored = shadow.restore(&checkpoint).await.unwrap();
        assert_eq!(fs::read_to_string(w.join("top.txt")).unwrap(), "top");
        assert_eq!(fs::read_to_string(sub.join("inner.txt")).unwrap(), "inner");
        assert!(!sub.join("new.txt").exists());
        let mut changes = restored.changes.clone();
        changes.sort();
        assert_eq!(
            changes,
            ["D\tsub/new.txt", "M\tsub/inner.txt", "M\ttop.txt"]
        );
        // The nested repository's own git directory is left alone.
        assert!(git::run(&sub, &["rev-parse", "HEAD"]).await.is_ok());

        shadow.restore(&restored.before).await.unwrap();
        assert_eq!(
            fs::read_to_string(sub.join("inner.txt")).unwrap(),
            "inner edited"
        );
        assert!(sub.join("new.txt").exists());
    }
}
