use std::collections::HashSet;
use std::sync::{Arc, Mutex as StdMutex};

use anyhow::Result;
use async_trait::async_trait;

use crate::agents::state_machine::effects::GooseEffect;
use crate::agents::state_machine::ops_toolcalling::advertised_working_dir;
use crate::agents::state_machine::tool_hooks::{
    fire_claude_post_tool_hooks, fire_post_tool_hooks, fire_pre_tool_hooks,
};
use crate::agents::state_machine::usage;
use crate::agents::tool_snapshot::ToolSnapshot;
use crate::agents::AgentEvent;
use crate::conversation::message::{ActionRequiredData, Message, MessageContent};
use crate::conversation::Conversation;
use crate::hooks::HookManager;
use crate::session::{Session, SessionManager};
use oi_kit_agent::machine::{EffectHandler, EffectUsage, MachineSession, SessionLoader};
use oi_kit_agent::operation::{ConversationEffect, Emitter, MachineEffect, RunStatus};

use super::ops_auto_effort::current_turn_effort;

fn contains_tool_confirmation_request(message: &Message) -> bool {
    message.content.iter().any(|content| {
        matches!(
            content,
            MessageContent::ActionRequired(action)
                if matches!(&action.data, ActionRequiredData::ToolConfirmation { .. })
        )
    })
}
impl MachineSession for Session {
    fn id(&self) -> &str {
        &self.id
    }
    fn conversation(&self) -> Option<&Conversation> {
        self.conversation.as_ref()
    }
    fn thinking_effort(&self) -> Option<oi_kit_providers::thinking::ThinkingEffort> {
        self.conversation
            .as_ref()
            .and_then(current_turn_effort)
            .or_else(|| {
                self.model_config
                    .as_ref()
                    .and_then(|config| config.thinking_effort())
            })
    }
    fn reported_context_tokens(&self) -> Option<i64> {
        self.usage.total_tokens
    }
}

#[async_trait]
impl SessionLoader<Session> for SessionManager {
    async fn load(&self, session_id: &str) -> Result<Session> {
        self.get_session(session_id, true).await
    }
}

#[async_trait]
impl EffectHandler<Session, GooseEffect> for SessionManager {
    async fn apply_effects(
        &self,
        session: &Session,
        effects: &mut [GooseEffect],
        emit: &Emitter,
    ) -> Result<()> {
        for effect in effects.iter_mut() {
            effect.ensure_message_ids();
        }
        let compaction = usage::is_compaction(session, effects);
        usage::enrich(session, effects, compaction);

        for effect in effects.iter_mut() {
            match effect {
                GooseEffect::Conversation(ConversationEffect::AppendMessage(message)) => {
                    self.add_message(&session.id, message).await?;
                }
                GooseEffect::Conversation(ConversationEffect::ReplaceConversation(
                    conversation,
                )) => {
                    self.replace_conversation(&session.id, conversation).await?;
                    self.update(&session.id)
                        .usage(usage::estimate_context(conversation).await?)
                        .apply()
                        .await?;
                }
                GooseEffect::CompactConversation(conversation) => {
                    restore_after_summary(conversation, session.conversation.as_ref(), &session.id)
                        .await;
                    self.save_compacted_conversation(&session.id, conversation)
                        .await?;
                    self.update(&session.id)
                        .usage(usage::estimate_context(conversation).await?)
                        .apply()
                        .await?;
                }
                GooseEffect::Conversation(ConversationEffect::PatchToolRequestMeta {
                    tool_call_id,
                    patch,
                }) => {
                    self.update_tool_request_meta(&session.id, tool_call_id, patch.clone())
                        .await?;
                }
                GooseEffect::Conversation(ConversationEffect::SetMessageOperationNote {
                    message_id,
                    operation,
                    key,
                    value,
                }) => {
                    self.update_message_metadata(&session.id, message_id, |mut metadata| {
                        metadata.set_operation_note(operation, key, value.clone());
                        metadata
                    })
                    .await?;
                }
                GooseEffect::Conversation(ConversationEffect::SetMessageVisibility {
                    message_id,
                    user_visible,
                    agent_visible,
                }) => {
                    self.update_message_metadata(&session.id, message_id, |mut metadata| {
                        metadata.user_visible = *user_visible;
                        metadata.agent_visible = *agent_visible;
                        metadata
                    })
                    .await?;
                }
                GooseEffect::SetRecipe(recipe) => {
                    self.update(&session.id)
                        .recipe(recipe.as_ref().clone())
                        .apply()
                        .await?;
                }
                GooseEffect::SetExtensionState {
                    extension_name,
                    version,
                    value,
                } => {
                    self.set_extension_value(&session.id, extension_name, version, value.clone())
                        .await?;
                }
                GooseEffect::RecordUsage(provider_usage) => {
                    usage::record(self, session, provider_usage, compaction).await?;
                }
            }
        }

        for (index, effect) in effects.iter().enumerate() {
            match effect {
                GooseEffect::Conversation(ConversationEffect::AppendMessage(message)) => {
                    if contains_tool_confirmation_request(message) {
                        // Responses can arrive immediately, so publish only after the persistence pass.
                        emit.emit(AgentEvent::Message(message.clone()));
                    }
                    if let Some(usage) = message
                        .metadata
                        .usage
                        .as_deref()
                        .filter(|_| !message.user_visible_content().content.is_empty())
                        .cloned()
                    {
                        emit.emit(AgentEvent::MessageUsage {
                            message_id: message.id.clone(),
                            usage,
                        });
                    }
                }
                GooseEffect::Conversation(ConversationEffect::ReplaceConversation(
                    conversation,
                ))
                | GooseEffect::CompactConversation(conversation) => {
                    emit.emit(AgentEvent::HistoryReplaced(replaced_history(
                        conversation,
                        &effects[index + 1..],
                    )));
                }
                GooseEffect::RecordUsage(usage) => {
                    emit.emit(AgentEvent::Usage(usage.as_ref().clone()))
                }
                _ => {}
            }
        }
        Ok(())
    }
}

struct TurnRuntime<'a> {
    session_manager: &'a SessionManager,
    hook_manager: &'a HookManager,
    tool_snapshot: &'a StdMutex<Option<Arc<ToolSnapshot>>>,
    usage: std::sync::Mutex<oi_kit_providers::conversation::token_usage::Usage>,
}

#[async_trait]
impl SessionLoader<Session> for TurnRuntime<'_> {
    async fn load(&self, session_id: &str) -> Result<Session> {
        self.session_manager.load(session_id).await
    }
}

#[async_trait]
impl EffectHandler<Session, GooseEffect> for TurnRuntime<'_> {
    async fn apply_effects(
        &self,
        session: &Session,
        effects: &mut [GooseEffect],
        emit: &Emitter,
    ) -> Result<()> {
        fire_claude_post_tool_hooks(self.tool_snapshot, session, effects).await;
        self.session_manager
            .apply_effects(session, effects, emit)
            .await?;
        fire_post_tool_hooks(self.hook_manager, self.tool_snapshot, session, effects).await;
        // rabies: Claude Code runs its SessionStart hooks again after a compaction.
        if effects
            .iter()
            .any(|effect| matches!(effect, GooseEffect::CompactConversation(_)))
        {
            let working_dir = advertised_working_dir(self.tool_snapshot, session);
            if let Err(error) = crate::hooks::claude::refresh_session_start(
                self.session_manager,
                &session.id,
                &working_dir,
                "compact",
            )
            .await
            {
                tracing::warn!(%error, "Claude Code's SessionStart hooks after compaction");
            }
        }
        let mut turn_usage = self.usage.lock().unwrap();
        for effect in effects.iter() {
            if let Some(usage) = self.session_manager.usage(effect) {
                *turn_usage += usage;
            }
        }
        Ok(())
    }
}

/// rabies: the files put back after a compaction follow its summary, the continuation
/// that answers it and the skills loaded again, ahead of the prompt the turn issues
/// again, and take what the skills left of the restore budget. The summary is the one
/// this compaction made: the newest the model sees whose id is not stored yet, since
/// an earlier summary stays in the conversation, hidden or kept after the new one.
async fn restore_after_summary(
    conversation: &mut Conversation,
    stored: Option<&Conversation>,
    session_id: &str,
) {
    let stored_ids: HashSet<&str> = stored
        .map(|stored| {
            stored
                .messages()
                .iter()
                .filter_map(|message| message.id.as_deref())
                .collect()
        })
        .unwrap_or_default();
    let Some(at) = conversation.messages().iter().rposition(|message| {
        message.is_compaction_summary()
            && message.is_agent_visible()
            && message
                .id
                .as_deref()
                .is_some_and(|id| !stored_ids.contains(id))
    }) else {
        return;
    };
    let budget = conversation.messages()[at]
        .metadata
        .operation_note(
            oi_kit_agent::compaction::NAME,
            oi_kit_agent::compaction::RESTORE_NOTE,
        )
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0) as usize;
    let Some(mut restored) =
        crate::agents::platform_extensions::developer::reads::restored(session_id, budget).await
    else {
        return;
    };
    restored.id = Some(format!("msg_{}", uuid::Uuid::new_v4()));
    let messages = &conversation.messages()[at + 1..];
    let continuations = messages
        .iter()
        .take_while(|message| message.role == rmcp::model::Role::Assistant)
        .count();
    let skills = messages[continuations..]
        .iter()
        .take_while(|message| {
            message
                .metadata
                .operations
                .as_ref()
                .is_some_and(|operations| operations.contains_key(oi_kit_agent::skills::SKILL_NOTE))
        })
        .count();
    let at = at + 1 + continuations + skills;
    restored.created = conversation.messages()[at - 1].created;
    conversation.messages_mut().insert(at, restored);
}

/// Clients swap in the replaced history, so it includes what the same batch appends
/// after the replacement; those messages were already shown live and would otherwise
/// vanish (a `/clear` would leave nothing).
fn replaced_history(replacement: &Conversation, later_effects: &[GooseEffect]) -> Conversation {
    let mut messages = replacement.messages().clone();
    messages.extend(
        later_effects
            .iter()
            .take_while(|effect| {
                !matches!(
                    effect,
                    GooseEffect::Conversation(ConversationEffect::ReplaceConversation(_))
                        | GooseEffect::CompactConversation(_)
                )
            })
            .filter_map(|effect| match effect {
                GooseEffect::Conversation(ConversationEffect::AppendMessage(message)) => {
                    Some(message.clone())
                }
                _ => None,
            }),
    );
    Conversation::new_unvalidated(messages)
}

impl EffectUsage<GooseEffect> for SessionManager {
    fn usage(
        &self,
        effect: &GooseEffect,
    ) -> Option<oi_kit_providers::conversation::token_usage::Usage> {
        match effect {
            GooseEffect::RecordUsage(usage) => Some(usage.usage),
            _ => None,
        }
    }
}

pub(crate) async fn run(
    machine: &crate::agents::state_machine::StateMachine<'_, Session, GooseEffect>,
    runtime: &SessionManager,
    hook_manager: &HookManager,
    tool_snapshot: &StdMutex<Option<Arc<ToolSnapshot>>>,
    session_id: &str,
    emit: &Emitter,
) -> Result<Session> {
    let entry_session = runtime.load(session_id).await?;
    tracing::Span::current().record(
        "gen_ai.agent.name",
        crate::agents::gen_ai_telemetry::agent_name(&entry_session),
    );
    let trace_input = if crate::agents::gen_ai_telemetry::capture_message_content() {
        entry_session
            .conversation()
            .and_then(|conversation| {
                crate::agents::state_machine::messages_since_kickoff(conversation).ok()
            })
            .and_then(|messages| messages.first())
            .map(crate::conversation::message::Message::user_visible_content)
            .map(|message| message.as_concat_text())
            .filter(|text| !text.is_empty())
    } else {
        None
    };
    if let Some(input) = trace_input {
        tracing::Span::current().record("trace_input", input.as_str());
    }

    let runtime = TurnRuntime {
        session_manager: runtime,
        hook_manager,
        tool_snapshot,
        usage: Default::default(),
    };
    loop {
        let session = runtime.load(session_id).await?;
        let mut result = machine.step(&session, emit).await?;
        let pre_tool_hooks =
            fire_pre_tool_hooks(hook_manager, tool_snapshot, &session, &result.effects);
        if let Some(Some(denials)) = emit
            .cancel_token()
            .run_until_cancelled(pre_tool_hooks)
            .await
        {
            result.effects.push(emit.message(denials).into());
        }
        machine
            .apply(&runtime, &session, &mut result.effects, emit)
            .await?;
        if result.status != RunStatus::Continuing {
            break;
        }
    }
    let session = machine.finalize(&runtime, session_id, emit).await?;
    let turn_usage = runtime.usage.into_inner().unwrap();
    let last_assistant_text = session
        .conversation()
        .and_then(|conversation| {
            crate::agents::state_machine::messages_since_kickoff(conversation).ok()
        })
        .into_iter()
        .flatten()
        .rev()
        .filter(|message| message.role == rmcp::model::Role::Assistant)
        .map(crate::conversation::message::Message::user_visible_content)
        .map(|message| message.as_concat_text())
        .find(|text| !text.is_empty())
        .unwrap_or_default();
    if !last_assistant_text.is_empty() {
        let span = tracing::Span::current();
        if crate::agents::gen_ai_telemetry::capture_message_content() {
            span.record("trace_output", last_assistant_text.as_str());
            let output = crate::agents::gen_ai_telemetry::simple_output_json(&last_assistant_text);
            span.record("gen_ai.output.messages", output.as_str());
        }
    }
    crate::agents::gen_ai_telemetry::record_usage(&tracing::Span::current(), &turn_usage);
    Ok(session)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::platform_extensions::developer::reads;
    use crate::config::GooseMode;
    use crate::conversation::message::Message;
    use crate::conversation::message::MessageMetadata;
    use crate::session::session_manager::SessionType;
    use oi_kit_agent::compaction::{NAME, RESTORE_NOTE};

    #[tokio::test]
    async fn live_replacement_preserves_concurrent_transcript_and_hidden_handoff() {
        let manager = SessionManager::new(tempfile::tempdir().unwrap().keep());
        let session = manager
            .create_session(
                "/tmp".into(),
                "concurrent compaction".into(),
                SessionType::User,
                GooseMode::Auto,
            )
            .await
            .unwrap();
        let kickoff = Message::user()
            .with_id("kickoff")
            .with_text("delegated request")
            .agent_only();
        manager.add_message(&session.id, &kickoff).await.unwrap();

        let snapshot = manager.get_session(&session.id, true).await.unwrap();

        manager
            .add_message(
                &session.id,
                &Message::user()
                    .with_id("concurrent-live")
                    .with_text("still speaking")
                    .user_only(),
            )
            .await
            .unwrap();

        let mut compacted = snapshot.conversation.clone().unwrap();
        for message in compacted.messages_mut() {
            message.metadata.agent_visible = false;
        }
        compacted.messages_mut().push(
            Message::assistant()
                .with_id("summary")
                .with_text("summary")
                .agent_only(),
        );
        manager
            .save_compacted_conversation(&session.id, &compacted)
            .await
            .unwrap();

        let reloaded = manager.get_session(&session.id, true).await.unwrap();
        let messages = reloaded.conversation.unwrap();
        let kickoff = messages
            .messages()
            .iter()
            .find(|message| message.id.as_deref() == Some("kickoff"))
            .unwrap();
        assert!(!kickoff.is_user_visible());
        assert!(!kickoff.is_agent_visible());
        assert!(messages
            .messages()
            .iter()
            .any(|message| message.id.as_deref() == Some("concurrent-live")));
        assert!(messages
            .messages()
            .iter()
            .any(|message| message.id.as_deref() == Some("summary")));
    }

    fn summary(text: &str, id: &str) -> Message {
        let mut message = Message::user()
            .with_text(text)
            .with_metadata(MessageMetadata::agent_only().with_compaction_summary());
        message.id = Some(id.to_owned());
        message
    }

    fn continuation(text: &str, id: &str) -> Message {
        let mut message = Message::assistant()
            .with_text(text)
            .with_metadata(MessageMetadata::agent_only());
        message.id = Some(id.to_owned());
        message
    }

    fn skill(text: &str, id: &str) -> Message {
        let mut message = Message::user()
            .with_text(text)
            .with_metadata(MessageMetadata::agent_only());
        message.metadata.set_operation_note(
            oi_kit_agent::skills::SKILL_NOTE,
            "review",
            serde_json::Value::Null,
        );
        message.id = Some(id.to_owned());
        message
    }

    #[tokio::test]
    async fn the_files_put_back_follow_the_summary_this_compaction_made() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "notes\n").unwrap();
        let session_id = "restore_after_summary";
        reads::record(session_id, &path);

        // The older summary stays in the conversation after where the new one stands.
        let stored = Conversation::new_unvalidated(vec![
            Message::user().with_text("kept prompt"),
            summary("the older summary", "msg_older"),
            continuation("the older continuation", "msg_older_continuation"),
        ]);
        let mut conversation = Conversation::new_unvalidated(vec![
            summary("the new summary", "msg_new"),
            continuation("the new continuation", "msg_new_continuation"),
            skill("the review skill again", "msg_skill"),
            Message::user().with_text("kept prompt"),
            summary("the older summary", "msg_older"),
            continuation("the older continuation", "msg_older_continuation"),
        ]);
        conversation.messages_mut()[0].metadata.set_operation_note(
            NAME,
            RESTORE_NOTE,
            serde_json::json!(10_000),
        );

        restore_after_summary(&mut conversation, Some(&stored), session_id).await;

        let texts: Vec<String> = conversation
            .messages()
            .iter()
            .map(Message::as_concat_text)
            .collect();
        assert_eq!(texts.len(), 7);
        assert!(texts[3].starts_with("Files you read or changed before the context was compacted"));
        assert_eq!(texts[4], "kept prompt");
        assert_eq!(
            conversation.messages()[3].created,
            conversation.messages()[2].created,
            "the files are dated as the summary group they follow"
        );
        drop(dir);
    }
}
