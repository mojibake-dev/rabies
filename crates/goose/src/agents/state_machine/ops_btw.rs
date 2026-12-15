//! rabies: `/btw`, a side question about the work so far. The model answers it from
//! the conversation with no tools, and neither the question nor the answer enters the
//! history it keeps. A later side question is asked again with the earlier ones, the
//! newest twenty until `/btw clear`; they are kept with the session. The semantics
//! follow "Side questions with /btw" in the public Claude Code interactive mode
//! documentation (<https://code.claude.com/docs/en/interactive-mode#side-questions-with-btw>).

use std::sync::Arc;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use oi_kit_context_management::CompactionModel;
use oi_kit_providers::conversation::token_usage::ProviderUsage;
use oi_kit_providers::errors::ProviderError;

use crate::agents::state_machine::{
    messages_since_kickoff, yielded_with, Command, ConversationEffect, Emitter, GooseEffect,
    Operation, OperationResult,
};
use crate::conversation::message::Message;
use crate::conversation::Conversation;
use crate::session::{BtwExchange, BtwState, Session};

/// The earlier side questions asked again with a new one.
const KEPT_EXCHANGES: usize = 20;
const SYSTEM: &str = "The user asks a side question about the work in this conversation. Answer \
                      it from the conversation alone, briefly and plainly. You have no tools \
                      here, so say so when the conversation does not say.";

pub struct BtwOperation {
    model: Arc<dyn CompactionModel>,
}

impl BtwOperation {
    pub fn new(model: Arc<dyn CompactionModel>) -> Self {
        Self { model }
    }

    async fn btw(
        &self,
        arguments: &str,
        session: &Session,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Result<OperationResult<GooseEffect>> {
        let kickoff = messages_since_kickoff(conversation)?;
        let command = kickoff
            .first()
            .cloned()
            .ok_or_else(|| anyhow!("btw command conversation has no kickoff message"))?;
        let message_id = command
            .id
            .clone()
            .ok_or_else(|| anyhow!("Persisted slash command message has no id"))?;
        let mut state = BtwState::of(session);
        let question = arguments.trim();
        let mut effects: Vec<GooseEffect> = Vec::new();
        let seen: Vec<Message> = conversation
            .messages()
            .iter()
            .filter(|message| {
                message.is_agent_visible()
                    && !message.is_turn_context()
                    && message.id.as_deref() != Some(message_id.as_str())
            })
            .cloned()
            .collect();
        let answer = match question {
            "clear" => {
                state.exchanges.clear();
                effects.push(GooseEffect::extension_state(&state)?);
                "The earlier side questions are cleared.".to_string()
            }
            "" => state
                .exchanges
                .last()
                .map(|exchange| exchange.answer.clone())
                .unwrap_or_else(|| "No side question has been asked yet.".to_string()),
            question => match self.ask(question, &seen, &state.exchanges).await {
                Ok((answer, usage)) => {
                    state.exchanges.push(BtwExchange {
                        question: question.to_string(),
                        answer: answer.clone(),
                    });
                    if state.exchanges.len() > KEPT_EXCHANGES {
                        let cut = state.exchanges.len() - KEPT_EXCHANGES;
                        state.exchanges.drain(..cut);
                    }
                    effects.push(GooseEffect::extension_state(&state)?);
                    effects.push(GooseEffect::RecordUsage(Box::new(usage)));
                    answer
                }
                Err(error) => format!("The side question could not be answered: {error}"),
            },
        };
        emit.message(command.with_visibility(true, false));
        let answer = emit.message(
            Message::assistant()
                .with_text(answer)
                .with_visibility(true, false),
        );
        effects.extend([
            ConversationEffect::SetMessageVisibility {
                message_id,
                user_visible: true,
                agent_visible: false,
            }
            .into(),
            answer.into(),
        ]);
        yielded_with(effects)
    }

    /// The model's answer to `question`, asked after the conversation `seen` and the
    /// earlier `exchanges`.
    async fn ask(
        &self,
        question: &str,
        seen: &[Message],
        exchanges: &[BtwExchange],
    ) -> Result<(String, ProviderUsage), ProviderError> {
        let mut request: Vec<Message> = seen.to_vec();
        for exchange in exchanges.iter().rev().take(KEPT_EXCHANGES).rev() {
            request.push(Message::user().with_text(&exchange.question));
            request.push(Message::assistant().with_text(&exchange.answer));
        }
        request.push(Message::user().with_text(question));
        let (reply, usage) = self.model.complete(SYSTEM, &request).await?;
        Ok((reply.as_concat_text(), usage))
    }
}

#[async_trait]
impl Operation<Session, GooseEffect> for BtwOperation {
    fn name(&self) -> &'static str {
        "btw"
    }

    async fn commands(&self, _session: &Session) -> Result<Vec<Command<'_, Session, GooseEffect>>> {
        Ok(vec![Command::new(
            "btw",
            "Ask a side question about the work so far, answered with no tools and kept out \
             of the history: /btw [question | clear]",
            move |call| {
                Box::pin(self.btw(call.arguments, call.session, call.conversation, call.emit))
            },
        )])
    }
}
