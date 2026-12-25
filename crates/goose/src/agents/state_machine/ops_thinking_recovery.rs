use anyhow::Result;
use async_trait::async_trait;
use oi_kit_agent::empty_response::{
    is_answer_content, response_recovery_attempts, RESPONSE_RECOVERY_OPERATION,
    RESPONSE_RECOVERY_RETRIED,
};
use rmcp::model::Role;
use tracing::warn;

use crate::agents::state_machine::effects::GooseEffect;
use crate::agents::state_machine::{
    applied, ends_turn, messages_since_kickoff, not_applicable, yielded_with, Emitter, Operation,
    OperationResult,
};
use crate::conversation::message::{Message, MessageContent};
use crate::conversation::Conversation;
use crate::session::Session;

pub(crate) const THINKING_ONLY_CONTINUATION_MESSAGE: &str =
    "You did some thinking but did not produce an answer. Please continue.";
pub(crate) const THINKING_ONLY_TURN_MESSAGE: &str =
    "The model finished thinking but did not produce an answer. Please resend your message to continue.";
pub(crate) const OUTPUT_LIMIT_CONTINUATION_MESSAGE: &str =
    "Your answer hit the output limit and was cut off. Resume exactly where it stopped, without apology or recap, and break what remains into smaller pieces.";
const MAX_THINKING_RECOVERY_ATTEMPTS: usize = 3;
/// rabies: how often one turn resumes an answer the output limit cut, before the
/// client's warning stands and the user decides.
const MAX_OUTPUT_LIMIT_RECOVERIES: usize = 3;
const OUTPUT_LIMIT_RECOVERY: &str = "output_limit_recovery";

pub(crate) fn is_thinking_content(content: &MessageContent) -> bool {
    match content {
        MessageContent::Thinking(thinking) => {
            !thinking.thinking.is_empty() || !thinking.signature.is_empty()
        }
        MessageContent::RedactedThinking(thinking) => !thinking.data.is_empty(),
        _ => false,
    }
}

fn is_thinking_only_turn(messages: &[Message]) -> bool {
    let mut produced_thinking = false;
    for content in messages
        .iter()
        .rev()
        .take_while(|message| message.role == Role::Assistant)
        .flat_map(|message| message.content.iter())
    {
        if is_answer_content(content) {
            return false;
        }
        produced_thinking |= is_thinking_content(content);
    }
    produced_thinking
}

/// Whether the reply that ended the turn stopped at the output limit.
fn reached_output_token_limit(messages: &[Message]) -> bool {
    messages
        .iter()
        .rev()
        .take_while(|message| message.role == Role::Assistant)
        .any(|message| message.metadata.output_token_limit_reached)
}

/// Whether that reply produced anything to pick up from: text, tool calls or
/// thinking. One with nothing at all cannot be resumed, so the turn ends with
/// the client's warning instead.
fn produced_something(messages: &[Message]) -> bool {
    messages
        .iter()
        .rev()
        .take_while(|message| message.role == Role::Assistant)
        .any(|message| {
            message.content.iter().any(|content| match content {
                MessageContent::Text(text) => !text.text.trim().is_empty(),
                MessageContent::ToolRequest(_) => true,
                _ => is_thinking_content(content),
            })
        })
}

/// The output-limit continuations already made in this turn.
fn output_limit_recoveries(messages: &[Message]) -> usize {
    messages
        .iter()
        .filter(|message| {
            message
                .metadata
                .operation_note(OUTPUT_LIMIT_RECOVERY, RESPONSE_RECOVERY_RETRIED)
                .is_some()
        })
        .count()
}

pub struct ThinkingRecoveryOperation;

#[async_trait]
impl Operation<Session, GooseEffect> for ThinkingRecoveryOperation {
    fn name(&self) -> &'static str {
        "thinking_recovery"
    }

    async fn run(
        &self,
        _session: &Session,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Result<OperationResult<GooseEffect>> {
        let messages = messages_since_kickoff(conversation)?;
        if !ends_turn(messages) {
            return not_applicable();
        }

        let recoveries = output_limit_recoveries(messages);
        if reached_output_token_limit(messages) {
            if recoveries >= MAX_OUTPUT_LIMIT_RECOVERIES || !produced_something(messages) {
                return not_applicable();
            }
            warn!(
                "Provider stopped at the output limit; prompting it to resume ({}/{})",
                recoveries + 1,
                MAX_OUTPUT_LIMIT_RECOVERIES
            );
            let continuation =
                recovery_message(OUTPUT_LIMIT_CONTINUATION_MESSAGE, OUTPUT_LIMIT_RECOVERY);
            return applied([continuation.into()]);
        }

        if !is_thinking_only_turn(messages) {
            return not_applicable();
        }

        let attempts = response_recovery_attempts(conversation);

        if attempts < MAX_THINKING_RECOVERY_ATTEMPTS {
            warn!(
                "Provider returned a thinking-only response; prompting it to continue ({}/{})",
                attempts + 1,
                MAX_THINKING_RECOVERY_ATTEMPTS
            );
            let mut continuation = Message::user()
                .with_text(THINKING_ONLY_CONTINUATION_MESSAGE)
                .with_visibility(false, true);
            continuation.metadata.set_operation_note(
                RESPONSE_RECOVERY_OPERATION,
                RESPONSE_RECOVERY_RETRIED,
                serde_json::json!(true),
            );
            applied([continuation.into()])
        } else {
            warn!("Provider returned a thinking-only response after retries; ending turn");
            let message = Message::assistant()
                .with_text(THINKING_ONLY_TURN_MESSAGE)
                .with_visibility(true, false);
            let message = emit.message(message);
            yielded_with([message.into()])
        }
    }
}

/// A request to go on that only the model sees, marked as this operation's.
fn recovery_message(text: &str, operation: &str) -> Message {
    let mut continuation = Message::user().with_text(text).with_visibility(false, true);
    continuation.metadata.set_operation_note(
        operation,
        RESPONSE_RECOVERY_RETRIED,
        serde_json::json!(true),
    );
    continuation
}
