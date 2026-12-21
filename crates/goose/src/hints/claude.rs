//! rabies: Claude Code's instruction files, read as a fallback. Wherever rabies looks for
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

/// How much of the memory's index Claude Code loads at the start: 200 lines, at most
/// 25KB (<https://code.claude.com/docs/en/memory#auto-memory>).
const MEMORY_LINES: usize = 200;
const MEMORY_BYTES: usize = 25 * 1024;

/// rabies: the folder of Claude Code's auto memory for the project `dir` belongs to:
/// `projects/<name>/memory` in Claude Code's directory, named for the project's path as
/// Claude Code names its project folders ([`project_folder_name`]). The project is the
/// main checkout of the git repository `dir` is in, so its worktrees share one memory, as
/// in Claude Code, else `dir` itself.
pub(crate) fn memory_dir(dir: &Path) -> PathBuf {
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let project = main_checkout(&dir).unwrap_or(dir);
    Paths::claude_home_dir()
        .join("projects")
        .join(project_folder_name(&project))
        .join("memory")
}

/// A project's path as Claude Code names its folder: every character but an ASCII letter
/// or digit as `-`, so `/Users/eli/.pi` is `-Users-eli--pi`.
fn project_folder_name(project: &Path) -> String {
    project
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// The main checkout of the git repository `dir` (resolved) is in: the folder holding a
/// `.git` folder, or for a linked worktree, the folder holding the `.git` its `commondir`
/// names (gitrepository-layout(5)). A submodule's checkout is its own.
fn main_checkout(dir: &Path) -> Option<PathBuf> {
    let top = dir.ancestors().find(|top| top.join(".git").exists())?;
    let entry = top.join(".git");
    if entry.is_dir() {
        return Some(top.to_path_buf());
    }
    let main = (|| {
        let text = std::fs::read_to_string(&entry).ok()?;
        let git_dir = top.join(text.trim().strip_prefix("gitdir:")?.trim());
        let common = std::fs::read_to_string(git_dir.join("commondir")).ok()?;
        let common = git_dir.join(common.trim()).canonicalize().ok()?;
        (common.file_name()? == ".git").then(|| common.parent().map(Path::to_path_buf))?
    })();
    Some(main.unwrap_or_else(|| top.to_path_buf()))
}

/// rabies: what Claude Code loads of the project's memory at the start, as a hints
/// section: the first lines of its `MEMORY.md` as far as Claude Code takes them, and the
/// folder the files it names are in, which the model reads as it needs them. The shell
/// and the file tools may read that folder, though it lies among other sessions'
/// transcripts (see the developer sandbox).
pub(crate) fn memory_index(dir: &Path) -> Option<String> {
    let memory = memory_dir(dir);
    let index = memory.join("MEMORY.md");
    let text = std::fs::read_to_string(&index).ok()?;
    let (kept, cut) = loaded_memory(&text);
    if kept.trim().is_empty() {
        return None;
    }
    let mut section = format!(
        "### Claude Code's memory\nWhat Claude Code remembers about this project: the index \
         of its notes, from {}. Each note it names is a file in {}; read one when it bears \
         on the work.\n",
        index.display(),
        memory.display()
    );
    section.push_str(&kept);
    if cut {
        section
            .push_str("(MEMORY.md goes on past what is loaded here; the rest is in the file.)\n");
    }
    Some(section)
}

/// The start of `text` that Claude Code loads, whole lines only, and whether it was cut.
fn loaded_memory(text: &str) -> (String, bool) {
    let mut kept = String::new();
    for (i, line) in text.lines().enumerate() {
        if i == MEMORY_LINES || kept.len() + line.len() + 1 > MEMORY_BYTES {
            return (kept, true);
        }
        kept.push_str(line);
        kept.push('\n');
    }
    (kept, false)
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

/// Whether `file` is one of Claude Code's instruction files: a `CLAUDE.md` (in a folder,
/// under `.claude/`, or the user's), a `CLAUDE.local.md`, or a rule.
pub(crate) fn is_instruction_file(file: &Path) -> bool {
    matches!(
        file.file_name().and_then(|name| name.to_str()),
        Some("CLAUDE.md" | "CLAUDE.local.md")
    ) || is_rule(file)
}

/// `text` without its HTML comments, `<!-- ... -->` on one line or across several: in
/// Claude Code's instruction files they are notes for people, not for the model. A fenced
/// code block (``` or ~~~) is left as it is, comments and all. A line that held only a
/// comment goes, line break and all.
pub(crate) fn strip_html_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut fence: Option<&str> = None;
    let mut in_comment = false;
    for line in text.split_inclusive('\n') {
        if !in_comment {
            let marker = ["```", "~~~"]
                .into_iter()
                .find(|marker| line.trim_start().starts_with(marker));
            match (fence, marker) {
                (Some(open), Some(close)) if open == close => {
                    fence = None;
                    out.push_str(line);
                    continue;
                }
                (Some(_), _) => {
                    out.push_str(line);
                    continue;
                }
                (None, Some(open)) => {
                    fence = Some(open);
                    out.push_str(line);
                    continue;
                }
                (None, None) => {}
            }
        }
        let mut kept = String::new();
        let mut rest = line;
        loop {
            if in_comment {
                match rest.split_once("-->") {
                    Some((_, after)) => {
                        rest = after;
                        in_comment = false;
                    }
                    None => break,
                }
            } else {
                match rest.split_once("<!--") {
                    Some((before, after)) => {
                        kept.push_str(before);
                        rest = after;
                        in_comment = true;
                    }
                    None => {
                        kept.push_str(rest);
                        break;
                    }
                }
            }
        }
        if kept.len() != line.len() && kept.trim().is_empty() {
            continue;
        }
        out.push_str(&kept);
    }
    out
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
    fn html_comments_go_and_code_fences_keep_theirs() {
        let text = "# Notes\n\
                    Keep this. <!-- one-line note -->Keep that.\n\
                    <!-- a whole line -->\n\
                    <!--\n\
                    three lines\n\
                    -->\n\
                    After.\n\
                    ```html\n\
                    <!-- shown as code -->\n\
                    ```\n\
                    End.\n";
        assert_eq!(
            strip_html_comments(text),
            "# Notes\nKeep this. Keep that.\nAfter.\n```html\n<!-- shown as code -->\n```\nEnd.\n"
        );
        assert_eq!(strip_html_comments("no comments\n"), "no comments\n");
    }

    #[test]
    fn comments_are_stripped_from_claude_files_only() {
        let dir = tempfile::tempdir().unwrap();
        let claude = dir.path().join("CLAUDE.md");
        let agents = dir.path().join("AGENTS.md");
        fs::write(&claude, "Do this.\n<!-- for people -->\n").unwrap();
        fs::write(&agents, "Do this.\n<!-- for people -->\n").unwrap();
        let read = |file: &Path| {
            crate::hints::import_files::read_referenced_files(
                file,
                dir.path(),
                &mut std::collections::HashSet::new(),
                0,
                &ignore::gitignore::Gitignore::empty(),
            )
        };
        assert!(!read(&claude).contains("for people"), "{}", read(&claude));
        assert!(read(&agents).contains("for people"), "{}", read(&agents));
        assert!(is_instruction_file(
            &dir.path().join(".claude/rules/style.md")
        ));
    }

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

    #[test]
    fn a_project_folder_is_named_as_claude_code_names_it() {
        assert_eq!(
            project_folder_name(Path::new("/Users/eli/Code/mojibake/thuum")),
            "-Users-eli-Code-mojibake-thuum"
        );
        assert_eq!(
            project_folder_name(Path::new("/Users/eli/.pi/claude-bridge")),
            "-Users-eli--pi-claude-bridge"
        );
        assert_eq!(
            project_folder_name(Path::new("/a/Project O.R.C.A Zine")),
            "-a-Project-O-R-C-A-Zine"
        );
    }

    #[test]
    fn worktrees_share_their_main_checkout_and_a_submodule_keeps_its_own() {
        let root = tempfile::tempdir().unwrap();
        let main = root.path().canonicalize().unwrap().join("main");
        fs::create_dir_all(main.join(".git/worktrees/wt")).unwrap();
        fs::create_dir_all(main.join("deep/er")).unwrap();
        assert_eq!(main_checkout(&main.join("deep/er")), Some(main.clone()));

        let linked = main.join(".claude/worktrees/wt");
        fs::create_dir_all(&linked).unwrap();
        let git_dir = main.join(".git/worktrees/wt");
        fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", git_dir.display()),
        )
        .unwrap();
        fs::write(git_dir.join("commondir"), "../..\n").unwrap();
        assert_eq!(main_checkout(&linked), Some(main.clone()));

        let submodule = main.join("sub");
        fs::create_dir_all(main.join(".git/modules/sub")).unwrap();
        fs::create_dir_all(&submodule).unwrap();
        fs::write(submodule.join(".git"), "gitdir: ../.git/modules/sub\n").unwrap();
        assert_eq!(main_checkout(&submodule), Some(submodule.clone()));

        let loose = tempfile::tempdir().unwrap();
        assert_eq!(main_checkout(&loose.path().canonicalize().unwrap()), None);
    }

    #[test]
    fn the_memory_index_loads_as_far_as_claude_code_takes_it() {
        let short = "- [one](one.md)\n- [two](two.md)\n";
        assert_eq!(loaded_memory(short), (short.to_string(), false));
        let long: String = (0..250).map(|i| format!("- line {i}\n")).collect();
        let (kept, cut) = loaded_memory(&long);
        assert!(cut);
        assert_eq!(kept.lines().count(), MEMORY_LINES);
        let wide: String = (0..60)
            .map(|i| format!("- {i} {}\n", "x".repeat(500)))
            .collect();
        let (kept, cut) = loaded_memory(&wide);
        assert!(cut);
        assert!(kept.len() <= MEMORY_BYTES && kept.ends_with('\n'));
    }
}
