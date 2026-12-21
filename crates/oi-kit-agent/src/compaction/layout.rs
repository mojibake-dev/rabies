use super::{NAME, RESTORE_NOTE};
use crate::skills::{loaded_skills, SKILL_NOTE};
use oi_kit_provider_types::conversation::message::{Message, MessageContent, MessageMetadata};
use oi_kit_provider_types::conversation::{merge_consecutive_messages, Conversation};
use rmcp::model::Role;

const MAX_RESTORED_SKILLS: usize = 5;
const MAX_RESTORED_SKILL_CHARS: usize = 20_000;
/// rabies: what goes back after a summary is at most this share of the room a summary
/// frees at the threshold, so a small context is not filled again at once. What the
/// user said goes back first, then the skills, most recent first; the files get what
/// is left, which the summary carries for the host.
const RESTORED_SHARE: usize = 5;
const CHARS_PER_TOKEN: usize = 4;
/// rabies: the newest of what the user said stays word for word ahead of a summary, up
/// to about 20,000 tokens, as Codex keeps it (codex-rs/core/src/compact.rs,
/// `COMPACT_USER_MESSAGE_MAX_TOKENS`): a summary the model writes can drop or reword
/// an instruction still in force. At most half the restore budget, so a small
/// context keeps room for the skills and files.
const SAID_CHARS: usize = 20_000 * CHARS_PER_TOKEN;
/// Marks a message kept that way, so the next compaction keeps it again.
const SAID_NOTE: &str = "said";
const SAID_CUT_TEXT: &str = "\n\n[The rest of this message is cut here; the summary covers it.]";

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

/// The prompt for the model alone, marked as said so that a later compaction keeps it.
fn reissued(prompt: &Message) -> Message {
    let mut reissued = prompt.agent_visible_content().content.into_iter().fold(
        Message::user().with_metadata(MessageMetadata::agent_only()),
        Message::with_content,
    );
    reissued
        .metadata
        .set_operation_note(NAME, SAID_NOTE, serde_json::Value::Null);
    reissued
}

pub(super) fn compacted_conversation(
    messages: &[Message],
    end: usize,
    summary: Message,
    prompt: Option<usize>,
    manual: bool,
    budget: usize,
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
    let (said, said_chars) = said(messages, end, prompt, SAID_CHARS.min(budget / 2));
    compacted.extend(said);
    // rabies: the skills the conversation loaded are loaded again after the
    // summary, the most recent five, unless the prompt issued again carries one.
    let kept: &[Message] = prompt.map_or(&[], |index| &messages[index..=index]);
    compacted.extend(summarized(
        summary,
        continuation,
        &messages[..end],
        kept,
        budget - said_chars,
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

/// rabies: what the user said before `end`, newest first within `budget` characters, as
/// copies for the model alone, put back oldest first and each dated as it was said;
/// also the characters they take. What the user said is a message both the user and
/// the model see, or one an earlier compaction kept this way; never `prompt`, which is
/// issued again, a summary, a turn's context, a skill, or a tool's call or result. The
/// message that crosses the budget keeps its start.
fn said(
    messages: &[Message],
    end: usize,
    prompt: Option<usize>,
    budget: usize,
) -> (Vec<Message>, usize) {
    let mut said = Vec::new();
    let mut left = budget;
    for (index, message) in messages[..end].iter().enumerate().rev() {
        if Some(index) == prompt || !is_said(message) {
            continue;
        }
        let text = message.agent_visible_content().as_concat_text();
        if text.is_empty() {
            continue;
        }
        let whole = text.len() <= left;
        let text = if whole {
            text
        } else {
            let room = left.saturating_sub(SAID_CUT_TEXT.len());
            if room == 0 {
                break;
            }
            format!("{}{SAID_CUT_TEXT}", cut(&text, room))
        };
        left -= text.len();
        let mut copy = Message::user()
            .with_text(text)
            .with_metadata(MessageMetadata::agent_only());
        copy.metadata
            .set_operation_note(NAME, SAID_NOTE, serde_json::Value::Null);
        copy.created = message.created;
        said.push(copy);
        if !whole {
            break;
        }
    }
    said.reverse();
    (said, budget - left)
}

fn is_said(message: &Message) -> bool {
    message.role == Role::User
        && message.is_agent_visible()
        && (message.is_user_visible() || message.metadata.operation_note(NAME, SAID_NOTE).is_some())
        && !message.is_turn_context()
        && !message.is_compaction_summary()
        && !message.metadata.hide_response
        && !message
            .metadata
            .operations
            .as_ref()
            .is_some_and(|notes| notes.contains_key(SKILL_NOTE))
        && is_prompt(message)
}

/// `text` up to `at` bytes, cut back to a character's start.
fn cut(text: &str, at: usize) -> &str {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    text.split_at(at).0
}

/// rabies: the messages from `start` up to `end` leave the model's context and the
/// summary with its continuation stand in their place at `end`; the messages before
/// `start` and from `end` on stay as they are, their dates included. The summary
/// group is dated as the first message kept after it, or as now when nothing follows,
/// so the conversation reads back in this order once a save writes its rows in order.
pub(super) fn window_compacted(
    messages: &[Message],
    start: usize,
    end: usize,
    summary: Message,
    budget: usize,
) -> Conversation {
    let mut compacted: Vec<Message> = messages[..start].to_vec();
    compacted.extend(messages[start..end].iter().map(|message| {
        message
            .clone()
            .with_metadata(message.metadata.clone().with_agent_invisible())
    }));
    let mut continuation = Message::assistant()
        .with_text(MANUAL_COMPACT_CONTINUATION_TEXT)
        .with_metadata(MessageMetadata::agent_only());
    continuation.created = messages
        .get(end)
        .map_or(continuation.created, |message| message.created);
    let created = continuation.created;
    compacted.extend(summarized(
        summary,
        continuation,
        &messages[start..end],
        &messages[end..],
        budget,
    ));
    compacted.push(summarized_marker(end < messages.len(), created));
    compacted.extend(messages[end..].iter().cloned());

    Conversation::new_unvalidated(compacted)
}

/// What the user sees where a stretch of the conversation was summarized: the model
/// gets the summary above it and nothing of the marker.
fn summarized_marker(followed: bool, created: i64) -> Message {
    let mut marker = Message::assistant()
        .with_text(if followed {
            "The conversation up to here is summarized; what follows is as it was."
        } else {
            "The conversation from here on is summarized."
        })
        .with_visibility(true, false);
    marker.created = created;
    marker
}

/// rabies: what goes back after a summary, in characters: [`RESTORED_SHARE`] of the
/// tokens the threshold leaves, at about [`CHARS_PER_TOKEN`] to a token.
pub(super) fn restore_budget(context_limit: usize, threshold: f64) -> usize {
    (context_limit as f64 * threshold) as usize * CHARS_PER_TOKEN / RESTORED_SHARE
}

/// The summary, its continuation and the skills loaded again after them, dated as
/// the continuation is; the summary carries what the skills left of the budget.
fn summarized(
    summary: Message,
    continuation: Message,
    window: &[Message],
    kept: &[Message],
    budget: usize,
) -> Vec<Message> {
    let created = continuation.created;
    let (restored, left) = restored_skills(window, kept, budget, created);
    let mut summary = summary;
    summary.created = created;
    summary
        .metadata
        .set_operation_note(NAME, RESTORE_NOTE, serde_json::json!(left));
    let (mut block, _issues) = merge_consecutive_messages(vec![summary, continuation]);
    block.extend(restored);
    block
}

/// rabies: the skills loaded in `window` are loaded again after a summary, the most
/// recent first and the most five, within `budget` characters and except those the
/// messages still in the context carry; also what of the budget they left.
fn restored_skills(
    window: &[Message],
    kept: &[Message],
    budget: usize,
    created: i64,
) -> (Vec<Message>, usize) {
    let carried: Vec<String> = loaded_skills(kept)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    let mut restored: Vec<Message> = Vec::new();
    let mut left = budget;
    for (name, text) in loaded_skills(window).into_iter().rev() {
        if carried.contains(&name) || restored.len() == MAX_RESTORED_SKILLS {
            continue;
        }
        let message = restored_skill(&name, &text, created);
        let cost = message.as_concat_text().len();
        if cost > left {
            break;
        }
        left -= cost;
        restored.push(message);
    }
    restored.reverse();
    (restored, left)
}

/// The skill as the model last had it, marked so that a later compaction loads
/// it again.
fn restored_skill(name: &str, text: &str, created: i64) -> Message {
    let shortened = text.len() > MAX_RESTORED_SKILL_CHARS;
    let text = cut(text, MAX_RESTORED_SKILL_CHARS);
    let mut full = format!(
        "The /{name} skill was loaded earlier in this conversation. Its instructions follow again, for any work it guides that is still going on.\n\n{text}"
    );
    if shortened {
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
            usize::MAX,
        );

        let agent_texts: Vec<String> = compacted
            .agent_visible_messages()
            .iter()
            .map(Message::as_concat_text)
            .collect();
        assert_eq!(
            agent_texts,
            [
                "earlier request",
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
            usize::MAX,
        );

        let agent_texts: Vec<String> = compacted
            .agent_visible_messages()
            .iter()
            .map(Message::as_concat_text)
            .collect();
        assert_eq!(
            agent_texts,
            [
                "earlier request".to_owned(),
                "summary".to_owned(),
                CONVERSATION_CONTINUATION_TEXT.to_owned(),
                "The /second skill was loaded earlier in this conversation. Its instructions follow again, for any work it guides that is still going on.\n\nsecond skill text".to_owned(),
                "The /third skill was loaded earlier in this conversation. Its instructions follow again, for any work it guides that is still going on.\n\nthird skill text".to_owned(),
                "The /fourth skill was loaded earlier in this conversation. Its instructions follow again, for any work it guides that is still going on.\n\nfourth skill text".to_owned(),
                "The /fifth skill was loaded earlier in this conversation. Its instructions follow again, for any work it guides that is still going on.\n\nfifth skill text".to_owned(),
                "The /sixth skill was loaded earlier in this conversation. Its instructions follow again, for any work it guides that is still going on.\n\nsixth skill text".to_owned(),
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

        let compacted = compacted_conversation(
            &messages,
            messages.len(),
            summary,
            prompt,
            false,
            usize::MAX,
        );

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

        let compacted = compacted_conversation(
            &messages,
            messages.len(),
            summary_clone(),
            None,
            false,
            usize::MAX,
        );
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
        let restored_review = "The /review skill was loaded earlier in this conversation. Its instructions follow again, for any work it guides that is still going on.\n\nHOT_SKILL_INSTRUCTION";

        let up_to = window_compacted(&messages, 1, 4, summary.clone(), usize::MAX);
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
        assert_eq!(
            up_to.messages().last().map(|message| message.created),
            Some(50),
            "a message kept after the summary keeps its date"
        );
        let group = &up_to.messages()[4..8];
        assert!(
            group.iter().all(|message| message.created == 50),
            "the summary group is dated as the first message kept after it"
        );

        let marker = up_to
            .messages()
            .iter()
            .position(|message| {
                message
                    .as_concat_text()
                    .starts_with("The conversation up to here is summarized")
            })
            .expect("the marker where the summary stands");
        assert_eq!(marker, up_to.messages().len() - 2);
        assert!(up_to.messages()[marker].is_user_visible());
        assert!(!up_to.messages()[marker].is_agent_visible());

        let from = window_compacted(&messages, 1, 5, summary.clone(), usize::MAX);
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
        assert_eq!(from.messages().len(), messages.len() + 4);
        let group = &from.messages()[5..8];
        assert!(
            group
                .iter()
                .all(|message| message.created == group[0].created),
            "the summary group is dated alike when nothing follows it"
        );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("the clock is after the epoch")
            .as_secs() as i64;
        assert!(
            from.messages().iter().all(|message| message.created <= now),
            "nothing is dated ahead of now"
        );
        assert!(!from.messages()[3].is_agent_visible());
        assert_eq!(
            from.messages().last().map(Message::as_concat_text),
            Some("The conversation from here on is summarized.".to_owned())
        );

        messages[4] = skill_load("review", "the skill as the kept prompt has it");
        messages[4].created = 50;
        let carried = window_compacted(&messages, 1, 4, summary, usize::MAX);
        assert_eq!(
            carried.agent_visible_messages().len(),
            4,
            "a skill the kept messages still carry is not repeated"
        );
    }

    #[test]
    fn the_skills_restored_after_a_summary_fit_the_budget_most_recent_first() {
        let skill = |name: &str| {
            let mut message = Message::user()
                .with_text(format!("{name} skill text"))
                .with_metadata(MessageMetadata::agent_only());
            message
                .metadata
                .set_operation_note(SKILL_NOTE, name, serde_json::Value::Null);
            message
        };
        let cost = |name: &str| {
            restored_skill(name, &format!("{name} skill text"), 0)
                .as_concat_text()
                .len()
        };
        assert_eq!(restore_budget(32_000, 0.8), 20_480);
        let messages = vec![
            skill("old"),
            Message::assistant().with_text("a reply"),
            skill("new"),
        ];
        let budget = cost("old") + cost("new") - 1;

        let compacted = compacted_conversation(
            &messages,
            messages.len(),
            summary_clone(),
            None,
            false,
            budget,
        );

        let visible: Vec<Message> = compacted.agent_visible_messages().into_iter().collect();
        assert_eq!(
            loaded_skills(&visible)
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["new"],
            "the most recent skill goes back and the older one does not fit"
        );
        let left = compacted
            .messages()
            .iter()
            .find(|message| message.is_compaction_summary())
            .and_then(|message| message.metadata.operation_note(NAME, RESTORE_NOTE))
            .and_then(serde_json::Value::as_u64);
        assert_eq!(left, Some((budget - cost("new")) as u64));
    }

    #[test]
    fn what_the_user_said_stays_word_for_word_ahead_of_the_summary() {
        let mut messages = vec![
            Message::user().with_text("the first brief"),
            Message::assistant().with_text("a reply"),
            Message::user()
                .with_text("injected for the model")
                .with_metadata(MessageMetadata::agent_only()),
            turn_context("<turn-context>card</turn-context>"),
            skill_load("review", "skill text"),
            Message::user()
                .with_text("an earlier summary")
                .with_metadata(MessageMetadata::agent_only().with_compaction_summary()),
            Message::user()
                .with_text("taken back")
                .with_metadata(MessageMetadata::user_only()),
            Message::user().with_text("the second brief"),
            Message::assistant().with_text("another reply"),
            Message::user().with_text("the current request"),
        ];
        for (index, message) in messages.iter_mut().enumerate() {
            message.created = 10 * (index as i64 + 1);
            message.id = Some(format!("m{index}"));
        }

        let compacted = compacted_conversation(
            &messages,
            messages.len(),
            summary_clone(),
            latest_prompt(&messages),
            false,
            usize::MAX,
        );

        let visible = compacted.agent_visible_messages();
        let texts: Vec<String> = visible.iter().map(Message::as_concat_text).collect();
        assert_eq!(
            texts,
            [
                "the first brief".to_owned(),
                "the second brief".to_owned(),
                "summary".to_owned(),
                CONVERSATION_CONTINUATION_TEXT.to_owned(),
                "The /review skill was loaded earlier in this conversation. Its instructions follow again, for any work it guides that is still going on.\n\nskill text".to_owned(),
                "the current request".to_owned(),
            ]
        );
        for (copy, created) in visible[..2].iter().zip([10, 80]) {
            assert!(
                !copy.is_user_visible(),
                "the user already sees the original"
            );
            assert_eq!(copy.id, None);
            assert_eq!(copy.created, created, "dated as it was said");
            assert_eq!(
                copy.metadata.operation_note(NAME, SAID_NOTE),
                Some(&serde_json::Value::Null)
            );
        }

        let mut again = compacted.messages().to_vec();
        again.push(Message::assistant().with_text("a reply after the summary"));
        again.push(Message::user().with_text("the next request"));
        let compacted = compacted_conversation(
            &again,
            again.len(),
            summary_clone(),
            latest_prompt(&again),
            false,
            usize::MAX,
        );
        let texts: Vec<String> = compacted
            .agent_visible_messages()
            .iter()
            .map(Message::as_concat_text)
            .collect();
        assert_eq!(
            texts[..4],
            [
                "the first brief",
                "the second brief",
                "the current request",
                "summary"
            ],
            "the next compaction keeps them again, once each"
        );
    }

    #[test]
    fn the_newest_said_fit_the_budget_and_the_one_that_crosses_keeps_its_start() {
        let messages = vec![
            Message::user().with_text("oldest, dropped"),
            Message::user().with_text(format!("crossing {}", "é".repeat(100))),
            Message::user().with_text("b".repeat(300)),
            Message::user().with_text("newest"),
            Message::user().with_text("the current request"),
        ];
        let said_budget = 300 + "newest".len() + SAID_CUT_TEXT.len() + 41;

        let compacted = compacted_conversation(
            &messages,
            messages.len(),
            summary_clone(),
            latest_prompt(&messages),
            false,
            said_budget * 2,
        );

        let texts: Vec<String> = compacted
            .agent_visible_messages()
            .iter()
            .map(Message::as_concat_text)
            .collect();
        let crossing = &texts[0];
        assert!(crossing.starts_with("crossing é"), "{crossing}");
        assert!(crossing.ends_with(SAID_CUT_TEXT));
        assert!(crossing.len() <= 41 + SAID_CUT_TEXT.len());
        assert_eq!(texts[1], "b".repeat(300));
        assert_eq!(texts[2], "newest");
        assert_eq!(texts[3], "summary");
        let left = compacted
            .messages()
            .iter()
            .find(|message| message.is_compaction_summary())
            .and_then(|message| message.metadata.operation_note(NAME, RESTORE_NOTE))
            .and_then(serde_json::Value::as_u64)
            .expect("what the skills and files have left");
        assert!(left as usize >= said_budget, "the said take at most half");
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
