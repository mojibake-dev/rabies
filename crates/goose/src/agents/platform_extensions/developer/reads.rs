//! rabies: the files a session has read or changed, and when. Writing one of them
//! whole refuses to overwrite a change made since the session last saw it, and a
//! compaction puts the latest few back into the context, so the model goes on editing
//! without reading them again.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime};

use crate::conversation::message::Message;

const RESTORED_FILES: usize = 5;
const RESTORED_LINES: usize = 400;
const RESTORED_BYTES: usize = 16 * 1024;
const LEAD: &str =
    "Files you read or changed before the context was compacted, as they are on disk \
                    now, most recent first, so you can go on without reading them again. Change \
                    them with edit or splice; read them again when in doubt.";
/// A filesystem stamps a write with a coarser clock than `SystemTime::now()`, so a change
/// this close to the session's own read or write is not taken for someone else's.
const SAME_MOMENT: Duration = Duration::from_secs(2);
const KEPT: usize = 32;

type Seen = HashMap<String, HashMap<PathBuf, SystemTime>>;

static SEEN: LazyLock<Mutex<Seen>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn real(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The session read or changed `path` now.
pub fn record(session_id: &str, path: &Path) {
    let path = real(path);
    let mut seen = SEEN.lock().expect("seen files poisoned");
    let files = seen.entry(session_id.to_string()).or_default();
    files.insert(path, SystemTime::now());
    while files.len() > KEPT {
        let oldest = files
            .iter()
            .min_by_key(|(_, at)| *at)
            .map(|(path, _)| path.clone());
        if let Some(oldest) = oldest {
            files.remove(&oldest);
        }
    }
}

/// Records `path` when the call that read or changed it succeeded.
pub fn keep(session_id: &str, path: &Path, result: &rmcp::model::CallToolResult) {
    if result.is_error != Some(true) {
        record(session_id, path);
    }
}

/// Why writing `path` whole would overwrite a change made since the session last saw it.
pub fn stale_write(session_id: &str, path: &Path) -> Option<String> {
    let path = real(path);
    let at = SEEN
        .lock()
        .expect("seen files poisoned")
        .get(session_id)?
        .get(&path)
        .copied()?;
    let modified = std::fs::metadata(&path)
        .and_then(|metadata| metadata.modified())
        .ok()?;
    (modified > at + SAME_MOMENT).then(|| {
        format!(
            "{} changed on disk since you last read or wrote it, so writing it whole \
             would overwrite that change. Read it again, then write.",
            path.display()
        )
    })
}

/// The files the session saw most recently, as they are on disk now, in one message for
/// the model alone, the most recent first within `budget` characters; `None` when
/// nothing fits.
pub async fn restored(session_id: &str, budget: usize) -> Option<Message> {
    let recent = {
        let seen = SEEN.lock().expect("seen files poisoned");
        let mut recent = seen
            .get(session_id)?
            .iter()
            .map(|(path, at)| (path.clone(), *at))
            .collect::<Vec<_>>();
        recent.sort_by_key(|(_, at)| std::cmp::Reverse(*at));
        recent
            .into_iter()
            .take(RESTORED_FILES)
            .map(|(path, _)| path)
            .collect::<Vec<_>>()
    };
    let mut left = budget.saturating_sub(LEAD.len());
    let mut files = Vec::new();
    for path in recent {
        let headroom = format!(
            "### {} (its first {RESTORED_BYTES} bytes)\n{}",
            path.display(),
            fence("", &path)
        )
        .len();
        let max_bytes = RESTORED_BYTES.min(left.saturating_sub(headroom + 2));
        if max_bytes == 0 {
            break;
        }
        if let Some(file) = head(&path, max_bytes).await {
            left = left.saturating_sub(file.len() + 2);
            files.push(file);
        }
    }
    if files.is_empty() {
        return None;
    }
    let text = format!("{LEAD}\n\n{}", files.join("\n\n"));
    Some(Message::user().with_text(text).agent_only())
}

/// The start of `path`, cut at `RESTORED_LINES` lines or `max_bytes` bytes, under its
/// path; `None` for a file that is missing or holds anything but text.
async fn head(path: &Path, max_bytes: usize) -> Option<String> {
    use tokio::io::AsyncReadExt;

    let file = tokio::fs::File::open(path).await.ok()?;
    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    if bytes.contains(&0) {
        return None;
    }
    let cut_bytes = bytes.len() > max_bytes;
    bytes.truncate(max_bytes);
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.lines().collect::<Vec<_>>();
    let cut_lines = lines.len() > RESTORED_LINES;
    lines.truncate(RESTORED_LINES);
    let note = if cut_bytes {
        format!("its first {max_bytes} bytes")
    } else if cut_lines {
        format!("its first {RESTORED_LINES} lines")
    } else if lines.len() == 1 {
        "1 line".to_string()
    } else {
        format!("{} lines", lines.len())
    };
    Some(format!(
        "### {} ({note})\n{}",
        path.display(),
        fence(&lines.join("\n"), path)
    ))
}

fn fence(body: &str, path: &Path) -> String {
    let ticks = if body.contains("```") { "````" } else { "```" };
    let language = path
        .extension()
        .and_then(|extension| extension.to_str())
        .filter(|extension| extension.bytes().all(|byte| byte.is_ascii_alphanumeric()))
        .unwrap_or_default();
    format!("{ticks}{language}\n{body}\n{ticks}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

    #[test]
    fn a_file_changed_since_the_session_saw_it_is_not_written_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        std::fs::write(&path, "first").unwrap();
        assert_eq!(stale_write("stale", &path), None);

        record("stale", &path);
        assert_eq!(stale_write("stale", &path), None);

        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::now() + Duration::from_secs(60))
            .unwrap();
        let reason = stale_write("stale", &path).unwrap();
        assert!(reason.contains("changed on disk since you last read or wrote it"));

        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(60))
            .unwrap();
        assert_eq!(stale_write("stale", &path), None);
    }

    #[tokio::test]
    async fn the_latest_text_files_go_back_after_a_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let short = dir.path().join("a.rs");
        std::fs::write(&short, "fn a() {}\n").unwrap();
        let binary = dir.path().join("b.bin");
        std::fs::write(&binary, [0u8, 1, 2]).unwrap();
        let gone = dir.path().join("c.txt");
        std::fs::write(&gone, "text\n").unwrap();

        record("restored", &gone);
        record("restored", &binary);
        record("restored", &short);
        std::fs::remove_file(&gone).unwrap();

        let restored = restored("restored", usize::MAX).await.unwrap();
        assert!(restored.is_agent_visible());
        assert!(!restored.is_user_visible());
        let text = restored.as_concat_text();
        let short = real(&short);
        assert!(text.contains(&format!("### {}", short.display())));
        assert!(text.contains("fn a() {}\n"));
        assert!(text.contains("(1 line)"));
        assert!(!text.contains("b.bin"));
        assert!(!text.contains("c.txt"));
        drop(dir);
    }

    #[tokio::test]
    async fn a_restored_file_is_cut_at_its_first_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.rs");
        let lines = (1..=1000)
            .map(|n| format!("line {n}\n"))
            .collect::<String>();
        std::fs::write(&path, lines).unwrap();
        record("cut", &path);

        let text = restored("cut", usize::MAX).await.unwrap().as_concat_text();
        assert!(text.contains(&format!("(its first {RESTORED_LINES} lines)")));
        assert!(text.contains("line 400\n"));
        assert!(!text.contains("line 401"));
        assert!(restored("nobody", usize::MAX).await.is_none());
    }

    #[tokio::test]
    async fn the_files_put_back_fit_the_restore_budget_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let older = dir.path().join("older.rs");
        std::fs::write(&older, "fn older() {}\n").unwrap();
        let newer = dir.path().join("newer.rs");
        let lines = (1..=1000)
            .map(|n| format!("fn newer_{n}() {{}}\n"))
            .collect::<String>();
        std::fs::write(&newer, lines).unwrap();
        record("budget", &older);
        record("budget", &newer);

        let text = restored("budget", 2_000).await.unwrap().as_concat_text();
        assert!(text.len() <= 2_000, "{} characters", text.len());
        assert!(text.contains("its first") && text.contains(" bytes)"));
        assert!(text.contains("fn newer_1()"));
        assert!(!text.contains("fn older"), "the newer file took the budget");

        assert!(restored("budget", LEAD.len()).await.is_none());
        drop(dir);
    }
}
