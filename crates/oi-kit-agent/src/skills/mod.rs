//! Application-independent skill argument substitution, rendering and the skill operation.
//! Native targets also support filesystem discovery under explicit roots.

mod arguments;
#[cfg(not(target_arch = "wasm32"))]
mod discovery;
mod operation;

#[cfg(not(target_arch = "wasm32"))]
pub use discovery::{discover_skills, SkillRoot};
pub use operation::{SkillOperation, SkillSource, LOAD_SKILL_TOOL_NAME};

use anyhow::Result;
use arguments::apply_skill_arguments;
use goose_acp_types::custom_requests::SourceEntry;
use oi_kit_provider_types::conversation::message::{Message, MessageContent};
use rmcp::model::ContentBlock;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillKind {
    Filesystem,
    Builtin,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Skill {
    pub kind: SkillKind,
    pub name: String,
    pub description: String,
    pub content: String,
    /// Directory containing SKILL.md or a host-defined identifier for a built-in.
    pub path: String,
    pub global: bool,
    pub writable: bool,
    /// Paths of files alongside SKILL.md, including the skill directory.
    pub supporting_files: Vec<String>,
    pub properties: std::collections::HashMap<String, serde_json::Value>,
}

fn skill_argument_names(skill: &Skill) -> Vec<String> {
    skill
        .properties
        .get("arguments")
        .and_then(|value| value.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str())
                .filter(|name| !name.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Returns skill content with optional argument substitution.
pub fn skill_content_with_args(skill: &Skill, args: Option<&str>) -> Result<String> {
    let content = if let Some(args) = args {
        apply_skill_arguments(&skill.content, args, &skill_argument_names(skill))?
    } else {
        skill.content.clone()
    };

    Ok(content)
}

/// Formats a loaded skill using caller-supplied, postprocessed content.
pub fn loaded_skill_context(skill: &Skill, content: &str) -> String {
    let kind = match skill.kind {
        SkillKind::Filesystem => "skill",
        SkillKind::Builtin => "builtin skill",
    };
    let title = format!("{} ({kind})", skill.name);
    let mut output = format!(
        "# Loaded Skill: {title}\n\n{}\n\n## Content\n\n{}\n",
        skill.description, content
    );

    if !skill.supporting_files.is_empty() {
        let skill_dir = Path::new(&skill.path);
        output.push_str(&format!(
            "\n## Supporting Files\n\nSkill directory: {}\n\n\
             Relative paths in this skill resolve from the skill directory. \
             The shell tool runs in the session working directory, so use the \
             resolved path below or `cd` into the skill directory before running \
             supporting scripts.\n\n",
            skill.path
        ));
        for file in &skill.supporting_files {
            if let Ok(relative) = Path::new(file).strip_prefix(skill_dir) {
                let rel_str = relative.to_string_lossy().replace('\\', "/");
                let resolved_path = Path::new(file).to_string_lossy().replace('\\', "/");
                output.push_str(&format!(
                    "- {} → {} (load_skill(name: \"{}/{}\"))\n",
                    rel_str, resolved_path, skill.name, rel_str
                ));
            }
        }
    }

    output
}

/// Marks a message carrying a skill's loaded content, keyed by the skill's name.
/// A null value means the content is the message's own text, as when the skill's
/// command loaded it; a tool call id means it is the response to that call, as
/// when `load_skill` loaded it.
pub const SKILL_NOTE: &str = "skill";

/// The skills a conversation has loaded for the model, once each and in the
/// order they were last loaded, each with the text the model was given that
/// time, so the most recent come last. A compaction hands them back: its summary keeps what was done,
/// not the instructions to keep doing it.
pub fn loaded_skills(messages: &[Message]) -> Vec<(String, String)> {
    let mut loaded: Vec<(String, String)> = Vec::new();
    for message in messages {
        let Some(skills) = message
            .metadata
            .operations
            .as_ref()
            .and_then(|operations| operations.get(SKILL_NOTE))
        else {
            continue;
        };
        for (name, content) in skills {
            let text = match content {
                serde_json::Value::Null => own_text(message),
                serde_json::Value::String(id) => response_text(message, id),
                _ => None,
            };
            let Some(text) = text else { continue };
            loaded.retain(|(seen, _)| seen != name);
            loaded.push((name.clone(), text));
        }
    }
    loaded
}

fn own_text(message: &Message) -> Option<String> {
    let text = message
        .content
        .iter()
        .filter_map(MessageContent::as_text)
        .collect::<Vec<_>>()
        .join("\n");
    (!text.is_empty()).then_some(text)
}

fn response_text(message: &Message, id: &str) -> Option<String> {
    let text = message
        .content
        .iter()
        .filter_map(|content| match content {
            MessageContent::ToolResponse(response) if response.id == id => {
                response.tool_result.as_ref().ok()
            }
            _ => None,
        })
        .flat_map(|result| result.content.iter())
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::{CallToolResult, ContentBlock};

    #[test]
    fn loaded_skills_reads_both_ways_a_skill_is_loaded_and_keeps_the_latest_text() {
        let mut command = Message::user().with_text("first text");
        command
            .metadata
            .set_operation_note(SKILL_NOTE, "review", serde_json::Value::Null);
        let mut response = Message::user().with_tool_response(
            "call_1",
            Ok(CallToolResult::success(vec![ContentBlock::text(
                "second text",
            )])),
        );
        response
            .metadata
            .set_operation_note(SKILL_NOTE, "review", serde_json::json!("call_1"));
        let mut other = Message::user().with_text("other skill");
        other
            .metadata
            .set_operation_note(SKILL_NOTE, "ultra", serde_json::Value::Null);
        let plain = Message::user().with_text("no skill here");

        let loaded = loaded_skills(&[command, plain, other, response]);

        assert_eq!(
            loaded,
            vec![
                ("ultra".to_owned(), "other skill".to_owned()),
                ("review".to_owned(), "second text".to_owned())
            ],
            "a skill loaded again moves after the ones loaded since"
        );
    }
}
