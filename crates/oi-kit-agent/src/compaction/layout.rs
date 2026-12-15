use crate::skills::{loaded_skills, SKILL_NOTE};
use oi_kit_provider_types::conversation::message::{Message, MessageContent, MessageMetadata};
use oi_kit_provider_types::conversation::{merge_consecutive_messages, Conversation};
use rmcp::model::Role;

const MAX_RESTORED_SKILLS: usize = 5;
const MAX_RESTORED_SKILL_CHARS: usize = 20_000;

pub const CONVERSATION_CONTINUATION_TEXT: &str =
    "Your context was compacted. The previous message contains a summary of the conversation so far.
Do not mention that you read a summary or that conversation summarization occurred.
Just continue the conversation naturally based on the summarized context.";

pub const TOOL_LOOP_CONTINUATION_TEXT: &str =
    "Your context was compacted. The previous message contains a summary of the conversation so far.
Do not mention that you read a summary or that conversation summarization occurred.
Continue calling tools as necessary to complete the task.";

pub const MANUAL_COMPACT_CONTINUATION_TEXT: &str =
    "Your context was compacted at the user's request. The previous message contains a summary of the conversation so far.
Do not mention that you read a summary or that conversation summarization occurred.
Just continue the conversation naturally based on the summarized context.";

fn is_prompt(message: &Message) -> bool {
    let content = message.agent_visible_content().content;
    !content.is_empty()
        && !content.iter().any(|content| {
            matches!(
                content,
                MessageContent::ToolRequest(_) | MessageContent::ToolResponse(_)
            )
        })
}

pub(super) fn latest_prompt(messages: &[Message]) -> Option<usize> {
    messages.iter().rposition(|message| {
        message.is_agent_visible()
            && !message.is_turn_context()
            && !message.metadata.hide_response
            && message.role == Role::User
            && is_prompt(message)
    })
}

fn reissued(prompt: &Message) -> Message {
    prompt.agent_visible_content().content.into_iter().fold(
        Message::user().with_metadata(MessageMetadata::agent_only()),
        Message::with_content,
    )
}

pub(super) fn compacted_conversation(
    messages: &[Message],
    end: usize,
    summary: Message,
    prompt: Option<usize>,
    manual: bool,
) -> Conversation {
    let prompt_is_latest = prompt.is_some_and(|index| {
        messages[index + 1..end]
            .iter()
            .all(Message::is_turn_context)
    });

    let mut compacted: Vec<Message> = messages
        .iter()
        .map(|message| {
            message
                .clone()
                .with_metadata(message.metadata.clone().with_agent_invisible())
        })
        .collect();

    let continuation_text = if manual {
        MANUAL_COMPACT_CONTINUATION_TEXT
    } else if prompt_is_latest {
        CONVERSATION_CONTINUATION_TEXT
    } else {
        TOOL_LOOP_CONTINUATION_TEXT
    };
    let continuation = Message::assistant()
        .with_text(continuation_text)
        .with_metadata(MessageMetadata::agent_only());
    let continuation_created = continuation.created;
    let (merged, _issues) = merge_consecutive_messages(vec![summary, continuation]);
    compacted.extend(merged);
    // rabies: the skills the conversation loaded are loaded again after the
    // summary, the most recent five, unless the prompt issued again carries one.
    let kept: &[Message] = prompt.map_or(&[], |index| &messages[index..=index]);
    compacted.extend(restored_skills(
        &messages[..end],
        kept,
        continuation_created,
    ));

    if let Some(index) = prompt {
        let mut reissued = reissued(&messages[index]);
        reissued.created = continuation_created;
        // rabies: a skill the prompt carries stays marked, so a later compaction
        // neither loses it nor loads it again beside the prompt.
        if let Some(skills) = messages[index]
            .metadata
            .operations
            .as_ref()
            .and_then(|operations| operations.get(SKILL_NOTE))
        {
            for (name, value) in skills {
                reissued
                    .metadata
                    .set_operation_note(SKILL_NOTE, name, value.clone());
            }
        }
        compacted.push(reissued);

        // Only the turn's own context event follows the prompt; earlier ones belong
        // to previous turns.
        if let Some(turn_context) = messages[index + 1..]
            .iter()
            .rev()
            .find(|message| message.is_turn_context() && message.is_agent_visible())
        {
            let mut carried = turn_context.clone();
            carried.id = None;
            // Storage reloads order by created timestamp, so the copy must sort
            // after the continuation rather than at the original event's time.
            if let Some(latest) = compacted.iter().map(|message| message.created).max() {
                carried.created = carried.created.max(latest);
            }
            compacted.push(carried);
        }
    }

    Conversation::new_unvalidated(compacted)
}

/// rabies: the messages from `start` up to `end` leave the model's context and the
/// summary with its continuation stand in their place at `end`; the messages before
/// `start` and from `end` on stay as they are. Storage reads messages back in creation
/// order, so the messages kept after the summary are dated no earlier than it.
pub(super) fn window_compacted(
    messages: &[Message],
    start: usize,
    end: usize,
    summary: Message,
) -> Conversation {
    let mut compacted: Vec<Message> = messages[..start].to_vec();
    compacted.extend(messages[start..end].iter().map(|message| {
        message
            .clone()
            .with_metadata(message.metadata.clone().with_agent_invisible())
    }));
    let continuation = Message::assistant()
        .with_text(MANUAL_COMPACT_CONTINUATION_TEXT)
        .with_metadata(MessageMetadata::agent_only());
    let continuation_created = continuation.created;
    let (merged, _issues) = merge_consecutive_messages(vec![summary, continuation]);
    compacted.extend(merged);
    compacted.extend(restored_skills(
        &messages[start..end],
        &messages[end..],
        continuation_created,
    ));
    let mut latest = compacted.last().map_or(0, |message| message.created);
    for message in &messages[end..] {
        let mut kept = message.clone();
        latest = latest.max(kept.created);
        kept.created = latest;
        compacted.push(kept);
    }

    Conversation::new_unvalidated(compacted)
}

/// rabies: the skills loaded in `messages` are loaded again after a summary, the
/// most recent five, except those the messages still in the context carry.
fn restored_skills(messages: &[Message], kept: &[Message], created: i64) -> Vec<Message> {
    let carried: Vec<String> = loaded_skills(kept)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    let mut restored: Vec<Message> = loaded_skills(messages)
        .into_iter()
        .rev()
        .filter(|(name, _)| !carried.contains(name))
        .take(MAX_RESTORED_SKILLS)
        .map(|(name, text)| restored_skill(&name, &text, created))
        .collect();
    restored.reverse();
    restored
}

/// The skill as the model last had it, marked so that a later compaction loads
/// it again.
fn restored_skill(name: &str, text: &str, created: i64) -> Message {
    let cut = text.len() > MAX_RESTORED_SKILL_CHARS;
    let text = if cut {
        let mut at = MAX_RESTORED_SKILL_CHARS;
        while !text.is_char_boundary(at) {
            at -= 1;
        }
        text.split_at(at).0
    } else {
        text
    };
    let mut full = format!(
        "The /{name} skill was loaded earlier in this conversation. Its instructions follow again, and still apply.\n\n{text}"
    );
    if cut {
        full.push_str(&format!(
            "\n\nThe rest of the skill is not repeated here. Call load_skill with the name {name} to read it again."
        ));
    }
    let mut message = Message::user()
        .with_text(full)
        .with_metadata(MessageMetadata::agent_only());
    message
        .metadata
        .set_operation_note(SKILL_NOTE, name, serde_json::Value::Null);
    message.created = created;
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn_context(text: &str) -> Message {
        Message::user()
            .with_text(text)
            .with_metadata(MessageMetadata::agent_only().with_turn_context())
    }

    #[test]
    fn preserves_the_prompt_and_carries_only_its_own_turn_context() {
        let messages = [
            Message::user().with_text("earlier request"),
            turn_context("<turn-context>stale</turn-context>"),
            Message::assistant().with_text("earlier response"),
            Message::user().with_text("the real current request"),
            turn_context("<turn-context>frozen</turn-context>"),
        ];
        let summary = Message::user()
            .with_text("summary")
            .with_metadata(MessageMetadata::agent_only().with_compaction_summary());
        let compacted = compacted_conversation(
            &messages,
            messages.len(),
            summary,
            latest_prompt(&messages),
            false,
        );

        let agent_texts: Vec<String> = compacted
            .agent_visible_messages()
            .iter()
            .map(Message::as_concat_text)
            .collect();
        assert_eq!(
            agent_texts,
            [
                "summary",
                CONVERSATION_CONTINUATION_TEXT,
                "the real current request",
                "<turn-context>frozen</turn-context>",
            ]
        );
        assert!(compacted
            .messages()
            .iter()
            .filter(|message| !message.is_agent_visible())
            .all(|message| message.is_turn_context() || message.is_user_visible()));
    }

    #[test]
    fn the_skills_loaded_before_a_compaction_are_loaded_again_after_its_summary() {
        let skill = |name: &str, text: &str| {
            let mut message = Message::user()
                .with_text(text)
                .with_metadata(MessageMetadata::agent_only());
            message
                .metadata
                .set_operation_note(SKILL_NOTE, name, serde_json::Value::Null);
            message
        };
        let mut messages = vec![
            Message::user().with_text("earlier request"),
            skill("first", "first skill text"),
            Message::assistant().with_text("earlier response"),
        ];
        for name in ["second", "third", "fourth", "fifth", "sixth"] {
            messages.push(skill(name, &format!("{name} skill text")));
            messages.push(Message::assistant().with_text("a reply"));
        }
        messages.push(Message::user().with_text("the real current request"));
        let summary = Message::user()
            .with_text("summary")
            .with_metadata(MessageMetadata::agent_only().with_compaction_summary());

        let compacted = compacted_conversation(
            &messages,
            messages.len(),
            summary,
            latest_prompt(&messages),
            false,
        );

        let agent_texts: Vec<String> = compacted
            .agent_visible_messages()
            .iter()
            .map(Message::as_concat_text)
            .collect();
        assert_eq!(
            agent_texts,
            [
                "summary".to_owned(),
                CONVERSATION_CONTINUATION_TEXT.to_owned(),
                "The /second skill was loaded earlier in this conversation. Its instructions follow again, and still apply.\n\nsecond skill text".to_owned(),
                "The /third skill was loaded earlier in this conversation. Its instructions follow again, and still apply.\n\nthird skill text".to_owned(),
                "The /fourth skill was loaded earlier in this conversation. Its instructions follow again, and still apply.\n\nfourth skill text".to_owned(),
                "The /fifth skill was loaded earlier in this conversation. Its instructions follow again, and still apply.\n\nfifth skill text".to_owned(),
                "The /sixth skill was loaded earlier in this conversation. Its instructions follow again, and still apply.\n\nsixth skill text".to_owned(),
                "the real current request".to_owned(),
            ]
        );
        let restored = compacted
            .messages()
            .iter()
            .find(|message| {
                message
                    .as_concat_text()
                    .contains("/second skill was loaded")
            })
            .expect("the second skill loaded again");
        assert!(!restored.is_user_visible());
        assert_eq!(
            restored.metadata.operation_note(SKILL_NOTE, "second"),
            Some(&serde_json::Value::Null)
        );
        let summary_at = compacted
            .messages()
            .iter()
            .position(Message::is_compaction_summary)
            .expect("summary");
        assert_eq!(
            restored.created,
            compacted.messages()[summary_at + 1].created
        );
    }

    #[test]
    fn a_restored_skill_is_cut_and_one_the_prompt_carries_is_not_repeated() {
        let long = "é".repeat(MAX_RESTORED_SKILL_CHARS / 2 + 10);
        let mut carried = Message::user()
            .with_text(long.clone())
            .with_metadata(MessageMetadata::agent_only());
        carried
            .metadata
            .set_operation_note(SKILL_NOTE, "carried", serde_json::Value::Null);
        let mut other = Message::user()
            .with_text("other text")
            .with_metadata(MessageMetadata::agent_only());
        other
            .metadata
            .set_operation_note(SKILL_NOTE, "other", serde_json::Value::Null);
        let messages = vec![other, carried.clone()];
        let prompt = Some(1);
        let summary = Message::user()
            .with_text("summary")
            .with_metadata(MessageMetadata::agent_only().with_compaction_summary());

        let compacted = compacted_conversation(&messages, messages.len(), summary, prompt, false);

        let texts: Vec<String> = compacted
            .agent_visible_messages()
            .iter()
            .map(Message::as_concat_text)
            .collect();
        assert_eq!(
            texts.len(),
            4,
            "summary, continuation, the other skill, the prompt"
        );
        assert!(texts[2].starts_with("The /other skill was loaded earlier"));
        assert_eq!(texts[3], long);
        assert_eq!(
            loaded_skills(compacted.messages())
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["other", "carried"]
        );

        let compacted =
            compacted_conversation(&messages, messages.len(), summary_clone(), None, false);
        let texts: Vec<String> = compacted
            .agent_visible_messages()
            .iter()
            .map(Message::as_concat_text)
            .collect();
        let cut = &texts[3];
        assert!(cut.ends_with("Call load_skill with the name carried to read it again."));
        assert!(!cut.contains(&long));
    }

    #[test]
    fn a_window_of_the_conversation_is_summarized_where_it_stands() {
        let mut messages = vec![
            Message::user().with_text("kept before"),
            Message::user().with_text("hidden first"),
            skill_load("review", "HOT_SKILL_INSTRUCTION"),
            Message::assistant().with_text("hidden reply"),
            Message::user().with_text("kept after"),
        ];
        for (index, message) in messages.iter_mut().enumerate() {
            message.created = 10 * (index as i64 + 1);
        }
        let mut summary = Message::user()
            .with_text("summary")
            .with_metadata(MessageMetadata::agent_only().with_compaction_summary());
        summary.created = 100;
        let restored_review = "The /review skill was loaded earlier in this conversation. Its instructions follow again, and still apply.\n\nHOT_SKILL_INSTRUCTION";

        let up_to = window_compacted(&messages, 1, 4, summary.clone());
        let texts: Vec<String> = up_to
            .agent_visible_messages()
            .iter()
            .map(Message::as_concat_text)
            .collect();
        assert_eq!(
            texts,
            [
                "kept before".to_owned(),
                "summary".to_owned(),
                MANUAL_COMPACT_CONTINUATION_TEXT.to_owned(),
                restored_review.to_owned(),
                "kept after".to_owned(),
            ]
        );
        let kept = up_to
            .messages()
            .last()
            .expect("the message kept after the summary");
        let continuation = &up_to.messages()[up_to.messages().len() - 3];
        assert!(
            kept.created >= continuation.created,
            "kept messages date no earlier than the summary"
        );

        let from = window_compacted(&messages, 1, 5, summary.clone());
        let texts: Vec<String> = from
            .agent_visible_messages()
            .iter()
            .map(Message::as_concat_text)
            .collect();
        assert_eq!(
            texts,
            [
                "kept before".to_owned(),
                "summary".to_owned(),
                MANUAL_COMPACT_CONTINUATION_TEXT.to_owned(),
                restored_review.to_owned(),
            ]
        );
        assert_eq!(from.messages().len(), messages.len() + 3);
        assert!(!from.messages()[3].is_agent_visible());

        messages[4] = skill_load("review", "the skill as the kept prompt has it");
        messages[4].created = 50;
        let carried = window_compacted(&messages, 1, 4, summary);
        assert_eq!(
            carried.agent_visible_messages().len(),
            4,
            "a skill the kept messages still carry is not repeated"
        );
    }

    fn skill_load(name: &str, text: &str) -> Message {
        let mut message = Message::user().with_text(text);
        message
            .metadata
            .set_operation_note(SKILL_NOTE, name, serde_json::Value::Null);
        message
    }

    fn summary_clone() -> Message {
        Message::user()
            .with_text("summary")
            .with_metadata(MessageMetadata::agent_only().with_compaction_summary())
    }
}
