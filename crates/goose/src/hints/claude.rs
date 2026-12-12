//! lysogen: Claude Code's instruction files, read as a fallback. Wherever lysogen looks for
//! its own context files (`.goosehints`, `AGENTS.md`, or `CONTEXT_FILE_NAMES`) and finds
//! none, it reads what Claude Code would read in that place instead. This is how Codex
//! treats `project_doc_fallback_filenames`: each place follows one convention, its own
//! first (<https://learn.chatgpt.com/docs/agent-configuration/agents-md>).
//!
//! What Claude Code reads follows <https://code.claude.com/docs/en/memory>: `CLAUDE.md`,
//! `.claude/CLAUDE.md` and `CLAUDE.local.md` in each directory, `~/.claude/CLAUDE.md` for
//! the user, and the rules in `.claude/rules/` and `~/.claude/rules/`. A rule without
//! `paths:` frontmatter is read at the start; one with `paths:` is read once a tool call
//! touches a file its globs match.

use std::path::{Path, PathBuf};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde::Deserialize;

use crate::config::paths::Paths;

/// Claude Code's files for one directory, in the order it reads them.
const DIRECTORY_FILES: [&str; 3] = ["CLAUDE.md", ".claude/CLAUDE.md", "CLAUDE.local.md"];

/// The Claude Code files in `dir`, in Claude Code's order.
pub(crate) fn directory_files(dir: &Path) -> Vec<PathBuf> {
    DIRECTORY_FILES
        .iter()
        .map(|name| dir.join(name))
        .filter(|path| path.is_file())
        .collect()
}

/// The user's Claude Code file, when it exists.
pub(crate) fn user_file() -> Option<PathBuf> {
    Some(Paths::claude_home_dir().join("CLAUDE.md")).filter(|path| path.is_file())
}

/// Where the user's rules live.
pub(crate) fn user_rules_dir() -> PathBuf {
    Paths::claude_home_dir().join("rules")
}

/// A rule file, and the globs that scope it. No globs: it always applies.
#[derive(Debug)]
pub(crate) struct Rule {
    pub path: PathBuf,
    scope: Option<Gitignore>,
}

#[derive(Deserialize)]
struct Frontmatter {
    paths: Option<Globs>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Globs {
    List(Vec<String>),
    /// Claude Code also takes one comma-separated string.
    Line(String),
}

impl Rule {
    /// Whether the rule applies at the start, not only to files it names.
    pub fn always(&self) -> bool {
        self.scope.is_none()
    }

    /// Whether `file` is one the rule's globs name.
    pub fn applies_to(&self, file: &Path) -> bool {
        let Some(scope) = &self.scope else {
            return true;
        };
        file.starts_with(scope.path()) && scope.matched_path_or_any_parents(file, false).is_ignore()
    }
}

/// The rules in `rules_dir` and its subdirectories, sorted by path. Their globs are read
/// relative to `base`, the directory the rules belong to. Gitignore patterns are the same
/// shape as the globs Claude Code documents: relative to `base`, `**` for any depth, and a
/// pattern without a slash matching at any depth.
pub(crate) fn rules(rules_dir: &Path, base: &Path) -> Vec<Rule> {
    let mut files = Vec::new();
    markdown_files(rules_dir, &mut files, 0);
    files.sort();
    files
        .into_iter()
        .map(|path| {
            let scope = std::fs::read_to_string(&path)
                .ok()
                .and_then(|text| globs(&text))
                .and_then(|globs| {
                    let mut builder = GitignoreBuilder::new(base);
                    for glob in &globs {
                        builder.add_line(None, glob).ok()?;
                    }
                    builder.build().ok()
                });
            Rule { path, scope }
        })
        .collect()
}

/// The `.md` files under `dir`, following links but at most eight levels down.
fn markdown_files(dir: &Path, files: &mut Vec<PathBuf>, depth: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for path in entries.filter_map(Result::ok).map(|entry| entry.path()) {
        if path.is_dir() {
            if depth < 8 {
                markdown_files(&path, files, depth + 1);
            }
        } else if path.is_file() && path.extension().is_some_and(|ext| ext == "md") {
            files.push(path);
        }
    }
}

/// The `paths:` globs of a rule, or None when it has none.
fn globs(text: &str) -> Option<Vec<String>> {
    if !text.trim_start().starts_with("---") {
        return None;
    }
    let (frontmatter, _) =
        crate::sources::parse_frontmatter::<Frontmatter>(text.trim_start()).ok()??;
    let globs: Vec<String> = match frontmatter.paths? {
        Globs::List(list) => list,
        Globs::Line(line) => line.split(',').map(str::to_string).collect(),
    }
    .into_iter()
    .map(|glob| glob.trim().to_string())
    .filter(|glob| !glob.is_empty())
    .collect();
    (!globs.is_empty()).then_some(globs)
}

/// Whether `file` is a rule, for the heading it is shown under.
pub(crate) fn is_rule(file: &Path) -> bool {
    file.starts_with(user_rules_dir()) || file.ancestors().any(|dir| dir.ends_with(".claude/rules"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn rules_read_their_scope_from_frontmatter() {
        let base = tempfile::tempdir().unwrap();
        let base = base.path().canonicalize().unwrap();
        let dir = base.join(".claude/rules");
        fs::create_dir_all(dir.join("nested")).unwrap();
        fs::write(dir.join("always.md"), "# Always\nNo frontmatter.").unwrap();
        fs::write(
            dir.join("server.md"),
            "---\npaths:\n  - \"server/**\"\n  - \"**/*Message*\"\n---\n# Server",
        )
        .unwrap();
        fs::write(
            dir.join("nested/line.md"),
            "---\npaths: \"src/**/*.ts, /*.md\"\n---\nBody",
        )
        .unwrap();
        fs::write(dir.join("notes.txt"), "not a rule").unwrap();

        let rules = rules(&dir, &base);
        let names: Vec<_> = rules
            .iter()
            .map(|rule| rule.path.strip_prefix(&dir).unwrap().to_path_buf())
            .collect();
        assert_eq!(
            names,
            [
                PathBuf::from("always.md"),
                PathBuf::from("nested/line.md"),
                PathBuf::from("server.md")
            ]
        );
        let [always, line, server] = &rules[..] else {
            unreachable!()
        };
        assert!(always.always());
        assert!(!server.always());
        assert!(server.applies_to(&base.join("server/src/main.cpp")));
        assert!(server.applies_to(&base.join("client/src/ChatMessage.h")));
        assert!(!server.applies_to(&base.join("client/src/main.cpp")));
        assert!(!server.applies_to(Path::new("/elsewhere/server/x")));
        assert!(line.applies_to(&base.join("src/a/b.ts")));
        assert!(line.applies_to(&base.join("README.md")));
        assert!(!line.applies_to(&base.join("docs/README.md")));
        assert!(is_rule(&server.path));
    }
}
