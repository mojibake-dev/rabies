//! Compacts the conversation when it outgrows the context window.
//!
//! In-band compaction asks for the summary through the normal inference step on
//! the live prefix and harvests the reply afterwards. Standalone compaction
//! summarizes with a separate request; it recovers from context-length errors,
//! where the live prefix no longer fits, and backs up the in-band shape when the
//! reply is unusable. The operation must run before anything that reacts to an
//! assistant reply, so the summary is harvested before tool execution sees it.

mod layout;

use std::sync::Arc;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use oi_kit_context_management::{
    summarize, summary_message, summary_request, CompactionModel, Templates, TokenEstimator,
};
use oi_kit_provider_types::conversation::message::{
    Message, MessageContent, MessageErrorKind, MessageMetadata, SystemNotificationType,
};
use oi_kit_provider_types::conversation::{unanswered_tool_requests, Conversation, EffectiveRole};
use oi_kit_provider_types::errors::ProviderError;
use rmcp::model::Role;

use crate::command::Command;
use crate::inference::InferenceEffect;
use crate::machine::MachineSession;
use crate::operation::{
    applied, last_effective_role, messages_since_kickoff, not_applicable, trailing_error,
    yielded_with, ConversationEffect, Emitter, Operation, OperationResult,
};
use layout::{compacted_conversation, latest_prompt, restore_budget, window_compacted};
pub use layout::{
    CONVERSATION_CONTINUATION_TEXT, MANUAL_COMPACT_CONTINUATION_TEXT, TOOL_LOOP_CONTINUATION_TEXT,
};

pub const NAME: &str = "compaction";
const REQUEST_NOTE: &str = "request";
const MANUAL_NOTE: &str = "manual";
const PROMPT_NOTE: &str = "prompt";
/// The instructions the request carries for what the summary is to focus on.
const FOCUS_NOTE: &str = "focus";
/// What the skills left of the restore budget, in characters, for the files the host
/// puts back after a summary.
pub const RESTORE_NOTE: &str = "restore";
const COMPACTION_THINKING_TEXT: &str = "Compacting the conversation...";
const COMPACTION_COMPLETE_TEXT: &str = "Compaction complete";

pub const MAX_CONTEXT_ERROR_COMPACTIONS: usize = 2;

/// rabies: what stands in, for the model, for a tool result cleared to make room.
pub const CLEARED_RESULT_TEXT: &str = "[Old tool result cleared to make room in the context. \
    Run the call again if you need its output.]";
/// Marks when results were last cleared, so the next check waits for a reply.
const CLEARED_NOTE: &str = "cleared";
/// The most recent tool results stay, as Anthropic's context editing keeps 3 by default
/// (<https://platform.claude.com/docs/en/build-with-claude/context-editing>).
const KEEP_RESULTS: usize = 3;
/// A result shorter than this stays: clearing it would save next to nothing.
const MIN_CLEARED_CHARS: usize = 2_000;
/// Clearing stands in for a summary only when it leaves the context at no more than this
/// share of the threshold. Each clearing breaks the cached prefix, so it clears enough to
/// last, as context editing's `clear_at_least` is for.
const CLEARED_TARGET: f64 = 0.75;

pub trait CompactionEffect: InferenceEffect + From<ConversationEffect> {
    /// Hosts that store messages individually can override this to update them in place.
    fn compact(conversation: Conversation) -> Self {
        Self::from(ConversationEffect::ReplaceConversation(conversation))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionMode {
    InBand,
    Standalone,
}

pub struct CompactionOperation {
    model: Arc<dyn CompactionModel>,
    estimator: Arc<dyn TokenEstimator>,
    templates: Templates,
    context_limit: usize,
    threshold: f64,
    mode: CompactionMode,
    compact_command: bool,
}

fn is_compaction_request(message: &Message) -> bool {
    message
        .metadata
        .operation_note(NAME, REQUEST_NOTE)
        .is_some()
}

pub fn awaits_compaction_reply(conversation: &Conversation) -> bool {
    conversation
        .messages()
        .iter()
        .rev()
        .find(|message| message.is_agent_visible())
        .is_some_and(is_compaction_request)
}

async fn agent_visible_tokens(estimator: &dyn TokenEstimator, messages: &[Message]) -> i64 {
    let visible = Conversation::new_unvalidated(messages.to_vec()).agent_visible_messages();
    estimator.count_chat_tokens("", &visible).await as i64
}

/// Reported usage stops at the inference that requested the tools; their results
/// are not counted until the next request.
async fn unreported_tool_tokens(
    conversation: &Conversation,
    estimator: &dyn TokenEstimator,
) -> Result<i64> {
    let messages = conversation.messages();
    if last_effective_role(messages)? != EffectiveRole::Tool {
        return Ok(0);
    }
    let after_request = messages
        .iter()
        .rposition(Message::is_tool_call)
        .map_or(0, |index| index + 1);
    Ok(agent_visible_tokens(estimator, &messages[after_request..]).await)
}

pub async fn proactive_compaction_tokens<S: MachineSession + ?Sized>(
    session: &S,
    conversation: &Conversation,
    estimator: &dyn TokenEstimator,
    context_limit: usize,
    threshold: f64,
) -> Result<Option<i64>> {
    if threshold <= 0.0 || threshold >= 1.0 {
        return Ok(None);
    }
    if last_effective_role(messages_since_kickoff(conversation)?)? == EffectiveRole::Assistant {
        return Ok(None);
    }
    let tokens = match session.reported_context_tokens() {
        Some(reported) => {
            reported.saturating_add(unreported_tool_tokens(conversation, estimator).await?)
        }
        None => agent_visible_tokens(estimator, conversation.messages()).await,
    };
    Ok((tokens > 0 && tokens as f64 / context_limit as f64 > threshold).then_some(tokens))
}

/// Compacting again before the model replied would only summarize the summary.
fn replied_since_last_summary(conversation: &Conversation) -> bool {
    let messages = conversation.messages();
    let Some(summary) = messages
        .iter()
        .rposition(|message| message.is_compaction_summary() && message.is_agent_visible())
    else {
        return true;
    };
    messages[summary + 1..]
        .iter()
        .any(|message| message.role == Role::Assistant && message.metadata.inference.is_some())
}

/// Results were cleared after the model's last reply: the usage it reported is from
/// before, so wait for the next.
fn cleared_since_last_reply(messages: &[Message]) -> bool {
    let Some(cleared) = messages.iter().rposition(|message| {
        message
            .metadata
            .operation_note(NAME, CLEARED_NOTE)
            .is_some()
    }) else {
        return false;
    };
    !messages[cleared + 1..]
        .iter()
        .any(|message| message.role == Role::Assistant && message.metadata.inference.is_some())
}

fn result_chars(content: &MessageContent) -> usize {
    match content {
        MessageContent::ToolResponse(response) => match &response.tool_result {
            Ok(result) => result
                .content
                .iter()
                .filter_map(|block| block.as_text())
                .map(|text| text.text.len())
                .sum(),
            Err(_) => 0,
        },
        _ => 0,
    }
}

fn cleared_result(content: &MessageContent) -> MessageContent {
    match content {
        MessageContent::ToolResponse(response) => {
            let mut response = response.clone();
            response.tool_result = Ok(rmcp::model::CallToolResult::success(vec![
                rmcp::model::ContentBlock::text(CLEARED_RESULT_TEXT),
            ]));
            MessageContent::ToolResponse(response)
        }
        other => other.clone(),
    }
}

/// Operations ahead of tool execution may answer part of a tool batch; archiving
/// the rest of the requests would orphan their results.
fn has_outstanding_tool_calls(messages: &[Message]) -> bool {
    unanswered_tool_requests(messages).next().is_some()
}

fn has_history_beyond_prompt(messages: &[Message]) -> bool {
    let prompt = latest_prompt(messages);
    messages.iter().enumerate().any(|(index, message)| {
        Some(index) != prompt && message.is_agent_visible() && !message.is_turn_context()
    })
}

fn is_archived(message: &Message) -> bool {
    !message.is_turn_context() && message.error_kind().is_none()
}

fn message_id(message: &Message) -> Result<String> {
    message
        .id
        .clone()
        .ok_or_else(|| anyhow!("persisted message has no id"))
}

fn set_visibility(
    message: &Message,
    user_visible: bool,
    agent_visible: bool,
) -> Result<ConversationEffect> {
    Ok(ConversationEffect::SetMessageVisibility {
        message_id: message_id(message)?,
        user_visible,
        agent_visible,
    })
}

fn hidden_prompt(messages: &[Message], request_index: usize) -> Option<usize> {
    messages[..request_index]
        .iter()
        .rposition(|message| !message.is_turn_context())
        .filter(|&index| {
            let message = &messages[index];
            message.metadata.operation_note(NAME, PROMPT_NOTE).is_some()
                && !message.is_agent_visible()
        })
}

fn compaction_failure_message(error: &anyhow::Error) -> Message {
    let provider_error = error.downcast_ref::<ProviderError>();
    if let Some(err @ ProviderError::CreditsExhausted { .. }) = provider_error {
        return Message::from_provider_error(err);
    }
    Message::assistant().with_error(
        provider_error.map_or(MessageErrorKind::Other, MessageErrorKind::from),
        format!(
            "Ran into this error trying to compact: {error}.\n\n\
             Please try again or create a new session"
        ),
    )
}

fn complete_message() -> Message {
    Message::assistant()
        .with_text(COMPACTION_COMPLETE_TEXT)
        .with_visibility(true, false)
}

impl CompactionOperation {
    pub fn new(
        model: Arc<dyn CompactionModel>,
        estimator: Arc<dyn TokenEstimator>,
        context_limit: usize,
        threshold: f64,
    ) -> Self {
        Self {
            model,
            estimator,
            templates: Templates::default(),
            context_limit,
            threshold,
            mode: CompactionMode::InBand,
            compact_command: false,
        }
    }

    pub fn with_templates(mut self, templates: Templates) -> Self {
        self.templates = templates;
        self
    }

    pub fn with_mode(mut self, mode: CompactionMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn with_compact_command(mut self) -> Self {
        self.compact_command = true;
        self
    }

    fn request_message(&self, manual: bool, instructions: Option<&str>) -> Message {
        let mut request = Message::user()
            .with_text(summary_request(&self.templates.request, instructions))
            .with_metadata(MessageMetadata::agent_only());
        request.metadata.hide_response = true;
        request
            .metadata
            .set_operation_note(NAME, REQUEST_NOTE, serde_json::Value::Bool(true));
        request
            .metadata
            .set_operation_note(NAME, MANUAL_NOTE, serde_json::Value::Bool(manual));
        if let Some(instructions) = instructions {
            request
                .metadata
                .set_operation_note(NAME, FOCUS_NOTE, serde_json::json!(instructions));
        }
        request
    }

    fn request_effects<E: CompactionEffect>(
        &self,
        messages: &[Message],
        manual: bool,
    ) -> Result<Vec<E>> {
        let mut effects = Vec::new();
        if !manual && last_effective_role(messages)? == EffectiveRole::User {
            if let Some(prompt) = latest_prompt(messages).map(|index| &messages[index]) {
                effects.push(E::from(set_visibility(
                    prompt,
                    prompt.is_user_visible(),
                    false,
                )?));
                effects.push(E::from(ConversationEffect::SetMessageOperationNote {
                    message_id: message_id(prompt)?,
                    operation: NAME.to_string(),
                    key: PROMPT_NOTE.to_string(),
                    value: serde_json::Value::Bool(true),
                }));
            }
        }
        effects.push(E::from(self.request_message(manual, None)));
        Ok(effects)
    }

    fn abandon<E: CompactionEffect>(messages: &[Message], request_index: usize) -> Result<Vec<E>> {
        let tail = &messages[request_index..];
        let mut effects = tail
            .iter()
            .filter(|message| is_archived(message))
            .map(|message| set_visibility(message, false, false).map(E::from))
            .collect::<Result<Vec<_>>>()?;
        if let Some(prompt) = hidden_prompt(messages, request_index) {
            let prompt = &messages[prompt];
            effects.push(E::from(set_visibility(
                prompt,
                prompt.is_user_visible(),
                true,
            )?));
        }
        Ok(effects)
    }

    /// rabies: before summarizing, the model's copy of old large tool results gives way to
    /// a placeholder, as Anthropic's context editing clears them oldest first
    /// (<https://platform.claude.com/docs/en/build-with-claude/context-editing>). The last
    /// [`KEEP_RESULTS`] results stay, and so do small ones and the results a skill was
    /// loaded from. Each message changed stays in the user's history as it was, hidden from
    /// the model, with the model's copy after it, as a summary archives what it replaces.
    /// `None` when clearing would not bring `tokens` to [`CLEARED_TARGET`] of the
    /// threshold, and a summary is needed anyway.
    async fn cleared(
        &self,
        messages: &[Message],
        tokens: i64,
    ) -> Result<Option<(Conversation, usize)>> {
        let results: Vec<(usize, usize)> = messages
            .iter()
            .enumerate()
            .filter(|(_, message)| message.is_agent_visible())
            .flat_map(|(index, message)| {
                message
                    .content
                    .iter()
                    .enumerate()
                    .filter(|(_, content)| matches!(content, MessageContent::ToolResponse(_)))
                    .map(move |(position, _)| (index, position))
            })
            .collect();
        let older = results.len().saturating_sub(KEEP_RESULTS);
        let mut clearing: std::collections::BTreeMap<usize, Vec<usize>> = Default::default();
        for &(index, position) in &results[..older] {
            let message = &messages[index];
            let skill = message
                .metadata
                .operations
                .as_ref()
                .is_some_and(|notes| notes.contains_key(crate::skills::SKILL_NOTE));
            if !skill && result_chars(&message.content[position]) >= MIN_CLEARED_CHARS {
                clearing.entry(index).or_default().push(position);
            }
        }
        if clearing.is_empty() {
            return Ok(None);
        }
        let copies: Vec<Message> = clearing
            .iter()
            .map(|(&index, positions)| {
                let mut copy = messages[index].clone();
                for &position in positions {
                    copy.content[position] = cleared_result(&copy.content[position]);
                }
                copy.id = None;
                copy.metadata.user_visible = false;
                copy
            })
            .collect();
        let originals: Vec<Message> = clearing
            .keys()
            .map(|&index| messages[index].clone())
            .collect();
        let saved = agent_visible_tokens(self.estimator.as_ref(), &originals).await
            - agent_visible_tokens(self.estimator.as_ref(), &copies).await;
        let trigger = self.threshold * self.context_limit as f64;
        if (tokens - saved) as f64 > trigger * CLEARED_TARGET {
            return Ok(None);
        }
        let count = clearing.values().map(Vec::len).sum();
        let mut copies = copies.into_iter();
        let mut out = Vec::with_capacity(messages.len() + clearing.len());
        for (index, message) in messages.iter().enumerate() {
            if clearing.contains_key(&index) {
                let mut original = message.clone();
                original.metadata.agent_visible = false;
                out.push(original);
                out.extend(copies.next());
            } else {
                out.push(message.clone());
            }
        }
        // The turn context is made again each turn; the mark goes on the last message that
        // stays.
        if let Some(last) = out
            .iter_mut()
            .rev()
            .find(|message| !message.is_turn_context())
        {
            last.metadata
                .set_operation_note(NAME, CLEARED_NOTE, serde_json::Value::Bool(true));
        }
        Ok(Some((Conversation::new_unvalidated(out), count)))
    }

    fn announce(&self, emit: &Emitter) {
        let threshold_k_tokens = (self.context_limit as f64 * self.threshold / 1000.0) as usize;
        emit.message(Message::assistant().with_system_notification(
            SystemNotificationType::InlineMessage,
            format!(
                "Exceeded auto-compact threshold of {threshold_k_tokens}k tokens. \
                 Performing auto-compaction..."
            ),
        ));
        emit.message(Message::assistant().with_system_notification(
            SystemNotificationType::ThinkingMessage,
            COMPACTION_THINKING_TEXT,
        ));
    }

    #[allow(clippy::too_many_arguments)]
    async fn standalone<E: CompactionEffect>(
        &self,
        messages: &[Message],
        end: usize,
        request_index: Option<usize>,
        prompt: Option<usize>,
        manual: bool,
        instructions: Option<&str>,
        before: Vec<E>,
        emit: &Emitter,
    ) -> Result<OperationResult<E>> {
        let summarizable = Conversation::new_unvalidated(
            messages[..end]
                .iter()
                .filter(|message| !message.is_turn_context())
                .cloned(),
        )
        .agent_visible_messages();
        let mut effects = before;
        match summarize(
            self.model.as_ref(),
            Some(self.estimator.as_ref()),
            &self.templates,
            &summarizable,
            instructions,
        )
        .await
        {
            Ok(summary) => {
                effects.push(E::record_usage(summary.usage));
                self.complete(
                    messages,
                    end,
                    request_index,
                    summary.message,
                    prompt,
                    manual,
                    effects,
                    emit,
                )
            }
            Err(error) => {
                if let Some(unusable) = error.downcast_ref::<UnusableSummaryError>() {
                    effects.push(E::record_usage(unusable.usage.clone()));
                }
                if let Some(request_index) = request_index {
                    effects.extend(Self::abandon(messages, request_index)?);
                }
                effects.push(E::from(emit.message(compaction_failure_message(&error))));
                yielded_with(effects)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn complete<E: CompactionEffect>(
        &self,
        messages: &[Message],
        end: usize,
        request_index: Option<usize>,
        summary: Message,
        prompt: Option<usize>,
        manual: bool,
        mut effects: Vec<E>,
        emit: &Emitter,
    ) -> Result<OperationResult<E>> {
        let budget = restore_budget(self.context_limit, self.threshold);
        let mut compacted = compacted_conversation(messages, end, summary, prompt, manual, budget);
        if let Some(request_index) = request_index {
            let tail = &messages[request_index..];
            for (offset, _) in tail
                .iter()
                .enumerate()
                .filter(|(_, message)| is_archived(message))
            {
                compacted.messages_mut()[request_index + offset]
                    .metadata
                    .user_visible = false;
            }
        }
        effects.push(E::compact(compacted));
        if manual {
            effects.push(E::from(emit.message(complete_message())));
            return yielded_with(effects);
        }
        emit.message(Message::assistant().with_system_notification(
            SystemNotificationType::InlineMessage,
            COMPACTION_COMPLETE_TEXT,
        ));
        applied(effects)
    }

    async fn harvest<E: CompactionEffect>(
        &self,
        conversation: &Conversation,
        request_index: usize,
        emit: &Emitter,
    ) -> Result<OperationResult<E>> {
        let messages = conversation.messages();
        let request = &messages[request_index];
        let manual = request
            .metadata
            .operation_note(NAME, MANUAL_NOTE)
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let replies: Vec<&Message> = messages[request_index + 1..]
            .iter()
            .filter(|message| message.role == Role::Assistant && message.error_kind().is_none())
            .collect();

        if let Some(kind) = trailing_error(conversation) {
            if kind != MessageErrorKind::ContextLengthExceeded {
                let mut effects = Self::abandon(messages, request_index)?;
                if let Some(error) = conversation.last() {
                    let mut shown = error.clone();
                    shown.id = None;
                    shown.metadata.user_visible = true;
                    effects.push(E::from(emit.message(shown)));
                }
                return applied(effects);
            }
        } else if replies.is_empty() {
            return not_applicable();
        }
        let prompt = if manual {
            None
        } else {
            hidden_prompt(messages, request_index)
                .or_else(|| latest_prompt(&messages[..request_index]))
        };

        let text = replies
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(MessageContent::as_text)
            .collect::<Vec<_>>()
            .join("\n");
        let unusable = trailing_error(conversation).is_some()
            || text.trim().is_empty()
            || replies.iter().any(|message| {
                message.is_tool_call() || message.metadata.output_token_limit_reached
            });
        if unusable {
            let focus = request
                .metadata
                .operation_note(NAME, FOCUS_NOTE)
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            return self
                .standalone(
                    messages,
                    request_index,
                    Some(request_index),
                    prompt,
                    manual,
                    focus.as_deref(),
                    Vec::new(),
                    emit,
                )
                .await;
        }
        let summary = summary_message(&text, &self.templates.summary);
        self.complete(
            messages,
            request_index,
            Some(request_index),
            summary,
            prompt,
            manual,
            Vec::new(),
            emit,
        )
    }

    async fn compact<E: CompactionEffect>(
        &self,
        conversation: &Conversation,
        instructions: Option<&str>,
        emit: &Emitter,
    ) -> Result<OperationResult<E>> {
        let command_message = messages_since_kickoff(conversation)?
            .first()
            .ok_or_else(|| anyhow!("compact command conversation has no kickoff message"))?;
        let command_hidden = E::from(set_visibility(command_message, true, false)?);
        match self.mode {
            CompactionMode::InBand => applied([
                command_hidden,
                E::from(self.request_message(true, instructions)),
            ]),
            CompactionMode::Standalone => {
                let messages = conversation.messages();
                self.standalone(
                    messages,
                    messages.len() - 1,
                    None,
                    None,
                    true,
                    instructions,
                    vec![command_hidden],
                    emit,
                )
                .await
            }
        }
    }

    fn stale_request_effects<E: CompactionEffect>(
        conversation: &Conversation,
        request_index: usize,
    ) -> Result<Vec<E>> {
        let turn_start = conversation.len() - messages_since_kickoff(conversation)?.len();
        Self::abandon(&conversation.messages()[..turn_start], request_index)
    }

    /// rabies: summarize the messages from `start` up to `end` where they stand, as
    /// `/rewind N summarize-up-to` and `summarize-from` ask. The effects are the
    /// usage, the conversation with the summary in place of those messages and the
    /// completion notice; if the summary could not be made, the message saying so is.
    pub async fn summarize_window<E: CompactionEffect>(
        &self,
        messages: &[Message],
        start: usize,
        end: usize,
        instructions: Option<&str>,
        emit: &Emitter,
    ) -> std::result::Result<Vec<E>, E> {
        let summarizable = Conversation::new_unvalidated(
            messages[start..end]
                .iter()
                .filter(|message| !message.is_turn_context())
                .cloned(),
        )
        .agent_visible_messages();
        match summarize(
            self.model.as_ref(),
            Some(self.estimator.as_ref()),
            &self.templates,
            &summarizable,
            instructions,
        )
        .await
        {
            Ok(summary) => {
                let budget = restore_budget(self.context_limit, self.threshold);
                let compacted = window_compacted(messages, start, end, summary.message, budget);
                Ok(vec![
                    E::record_usage(summary.usage),
                    E::compact(compacted),
                    E::from(emit.message(Message::assistant().with_system_notification(
                        SystemNotificationType::InlineMessage,
                        COMPACTION_COMPLETE_TEXT,
                    ))),
                ])
            }
            Err(error) => Err(E::from(emit.message(compaction_failure_message(&error)))),
        }
    }
}

#[async_trait]
impl<S: MachineSession, E: CompactionEffect> Operation<S, E> for CompactionOperation {
    fn name(&self) -> &'static str {
        NAME
    }

    async fn commands(&self, _session: &S) -> Result<Vec<Command<'_, S, E>>> {
        if !self.compact_command {
            return Ok(Vec::new());
        }
        let mut compact = Command::new(
            "compact",
            "Compact the conversation history, with focus instructions for the summary when \
             given: /compact [instructions]",
            move |call| Box::pin(self.compact(call.conversation, focus(call.arguments), call.emit)),
        );
        compact.aliases.push("summarize".to_string());
        Ok(vec![compact])
    }

    async fn run(
        &self,
        session: &S,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Result<OperationResult<E>> {
        let messages = conversation.messages();
        if let Some(request_index) = messages
            .iter()
            .rposition(|message| message.is_agent_visible() && is_compaction_request(message))
        {
            let turn_start = conversation.len() - messages_since_kickoff(conversation)?.len();
            if request_index < turn_start {
                return applied(Self::stale_request_effects(conversation, request_index)?);
            }
            return self.harvest(conversation, request_index, emit).await;
        }

        if trailing_error(conversation) == Some(MessageErrorKind::ContextLengthExceeded) {
            let context_errors = messages_since_kickoff(conversation)?
                .iter()
                .filter(|message| {
                    message.error_kind() == Some(MessageErrorKind::ContextLengthExceeded)
                })
                .count();
            if context_errors > MAX_CONTEXT_ERROR_COMPACTIONS {
                return not_applicable();
            }
            self.announce(emit);
            return self
                .standalone(
                    messages,
                    messages.len(),
                    None,
                    latest_prompt(messages),
                    false,
                    None,
                    Vec::new(),
                    emit,
                )
                .await;
        }

        let Some(tokens) = proactive_compaction_tokens(
            session,
            conversation,
            self.estimator.as_ref(),
            self.context_limit,
            self.threshold,
        )
        .await?
        else {
            return not_applicable();
        };
        if !replied_since_last_summary(conversation)
            || !has_history_beyond_prompt(messages)
            || has_outstanding_tool_calls(messages_since_kickoff(conversation)?)
            || cleared_since_last_reply(messages)
        {
            return not_applicable();
        }
        if let Some((cleared, count)) = self.cleared(messages, tokens).await? {
            emit.message(Message::assistant().with_system_notification(
                SystemNotificationType::InlineMessage,
                format!(
                    "Cleared {count} old tool result{} from the model's context to make room; \
                     your history keeps them",
                    if count == 1 { "" } else { "s" }
                ),
            ));
            return applied([E::from(ConversationEffect::ReplaceConversation(cleared))]);
        }
        self.announce(emit);
        match self.mode {
            CompactionMode::InBand => applied(self.request_effects(messages, false)?),
            CompactionMode::Standalone => {
                self.standalone(
                    messages,
                    messages.len(),
                    None,
                    latest_prompt(messages),
                    false,
                    None,
                    Vec::new(),
                    emit,
                )
                .await
            }
        }
    }
}

/// The instructions a command's arguments hold for the summary's focus; none when
/// they hold none.
pub fn focus(arguments: &str) -> Option<&str> {
    let arguments = arguments.trim();
    (!arguments.is_empty()).then_some(arguments)
}
