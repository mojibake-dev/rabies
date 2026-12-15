//! rabies: Claude Code's custom commands, `.claude/commands/*.md`, found as skills. Claude
//! Code has merged the two, so a command file and a skill both make a `/name` that runs the
//! same way; here a command runs as a skill runs, with `$ARGUMENTS` filled in. A skill wins
//! a name both have, as in Claude Code.

use crate::sources::parse_frontmatter;
use goose_acp_types::custom_requests::{SourceEntry, SourceType};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// The fields a command's frontmatter has that a skill uses. Claude Code puts them at
/// the top level, where a skill keeps its extras under `metadata`.
#[derive(Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Frontmatter {
    #[serde(default)]
    description: String,
    #[serde(default)]
    argument_hint: Option<String>,
}

/// The project's commands, then the user's. The project's are read from the working
/// directory and each folder above it up to the git root, as Claude Code finds them, and
/// where two share a name the one nearest the working directory wins. A folder reached
/// twice (the home directory inside the project, say) is read once.
pub(super) fn discover(working_dir: Option<&Path>) -> Vec<SourceEntry> {
    use crate::hints::load_hints::{find_git_root, get_local_directories};
    let project = working_dir
        .map(|wd| {
            let mut dirs = get_local_directories(find_git_root(wd), wd);
            dirs.reverse();
            dirs
        })
        .unwrap_or_default()
        .into_iter()
        .map(|dir| (dir.join(".claude").join("commands"), false));
    let user = dirs::home_dir().map(|home| (home.join(".claude").join("commands"), true));
    let mut read = HashSet::new();
    let mut names = HashSet::new();
    project
        .chain(user)
        .filter(|(dir, _)| read.insert(dir.canonicalize().unwrap_or_else(|_| dir.clone())))
        .flat_map(|(dir, global)| scan(&dir, global))
        .filter(|command| names.insert(command.name.clone()))
        .collect()
}

/// The commands in `dir` and the folders in it, which Claude Code uses to sort commands;
/// a command's name is its file's, wherever it sits.
fn scan(dir: &Path, global: bool) -> Vec<SourceEntry> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<_> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            !path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with('.'))
        })
        .collect();
    paths.sort();
    let mut commands = Vec::new();
    for path in paths {
        if path.is_dir() {
            commands.extend(scan(&path, global));
        } else if path.extension().is_some_and(|ext| ext == "md") {
            commands.extend(read(&path, global));
        }
    }
    commands
}

fn read(path: &Path, global: bool) -> Option<SourceEntry> {
    let name = path.file_stem()?.to_str()?.to_string();
    let content = std::fs::read_to_string(path).ok()?;
    // Frontmatter is optional in a command, and only counts at the top of the file.
    let parsed = content
        .trim_start()
        .starts_with("---")
        .then(|| parse_frontmatter::<Frontmatter>(&content).ok().flatten())
        .flatten();
    let (frontmatter, body) =
        parsed.unwrap_or_else(|| (Frontmatter::default(), content.trim().to_string()));
    // Without a description, Claude Code shows the prompt's first line.
    let description = if frontmatter.description.is_empty() {
        let first = body.lines().find(|line| !line.trim().is_empty());
        first
            .unwrap_or_default()
            .trim_start_matches('#')
            .trim()
            .to_string()
    } else {
        frontmatter.description
    };
    let properties: HashMap<String, Value> = frontmatter
        .argument_hint
        .map(|hint| ("argument-hint".to_string(), Value::String(hint)))
        .into_iter()
        .collect();
    Some(SourceEntry {
        source_type: SourceType::Skill,
        name,
        description,
        content: body,
        path: path.to_string_lossy().into_owned(),
        global,
        // Claude Code's files, which goose's skill editing leaves alone.
        writable: false,
        supporting_files: Vec::new(),
        properties,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_found_up_to_the_git_root_and_the_nearest_wins() {
        let outer = tempfile::tempdir().unwrap();
        let repo = outer.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let sub = repo.join("sub");
        let write = |dir: &Path, name: &str, text: &str| {
            let commands = dir.join(".claude").join("commands");
            std::fs::create_dir_all(&commands).unwrap();
            std::fs::write(commands.join(name), text).unwrap();
        };
        write(
            outer.path(),
            "above-the-repo.md",
            "Above the git root: not read.",
        );
        write(&repo, "shared.md", "From the root.");
        write(&repo, "rooted.md", "Only at the root.");
        write(&sub, "shared.md", "From the subdirectory.");
        write(&sub, "local.md", "Only here.");

        let found: HashMap<String, SourceEntry> = discover(Some(&sub))
            .into_iter()
            .map(|command| (command.name.clone(), command))
            .collect();
        assert_eq!(found["shared"].content, "From the subdirectory.");
        assert_eq!(found["local"].content, "Only here.");
        assert_eq!(found["rooted"].content, "Only at the root.");
        assert!(!found.contains_key("above-the-repo"));
    }

    #[test]
    fn commands_are_found_with_their_frontmatter_or_without_any() {
        let dir = tempfile::tempdir().unwrap();
        let commands = dir.path().join(".claude").join("commands");
        std::fs::create_dir_all(commands.join("writing")).unwrap();
        std::fs::write(
            commands.join("incept.md"),
            "---\ndescription: Scaffold a project\nargument-hint: <name> [--parent DIR]\n\
             allowed-tools: Bash(git:*)\n---\n\nRun `incept.py $ARGUMENTS`.\n\n---\n\nThen stop.",
        )
        .unwrap();
        std::fs::write(
            commands.join("writing").join("tidy.md"),
            "# Tidy the draft\n\nFix $ARGUMENTS.",
        )
        .unwrap();
        std::fs::write(commands.join("notes.txt"), "not a command").unwrap();

        let found: HashMap<String, SourceEntry> = scan(&commands, true)
            .into_iter()
            .map(|command| (command.name.clone(), command))
            .collect();
        assert_eq!(found.len(), 2);

        let incept = &found["incept"];
        assert_eq!(incept.description, "Scaffold a project");
        assert_eq!(
            crate::skills::skill_argument_hint(incept).as_deref(),
            Some("<name> [--parent DIR]")
        );
        assert_eq!(
            incept.content,
            "Run `incept.py $ARGUMENTS`.\n\n---\n\nThen stop."
        );
        assert!(!incept.writable);

        let tidy = &found["tidy"];
        assert_eq!(tidy.description, "Tidy the draft");
        assert_eq!(tidy.content, "# Tidy the draft\n\nFix $ARGUMENTS.");
        let content =
            oi_kit_agent::skills::skill_content_with_args(tidy, Some("the intro")).unwrap();
        assert_eq!(content, "# Tidy the draft\n\nFix the intro.");
    }

    #[test]
    fn a_project_command_comes_before_the_users() {
        let dir = tempfile::tempdir().unwrap();
        let commands = dir.path().join(".claude").join("commands");
        std::fs::create_dir_all(&commands).unwrap();
        std::fs::write(commands.join("ship.md"), "Ship it.").unwrap();
        let found = discover(Some(dir.path()));
        assert_eq!(found[0].name, "ship");
        assert!(!found[0].global);
    }
}
