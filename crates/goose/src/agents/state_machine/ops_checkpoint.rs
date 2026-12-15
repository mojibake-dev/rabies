//! rabies: a checkpoint before every prompt, and `/rewind` to go back to one.
//!
//! - Each user prompt (the kickoff of a turn) snapshots the working directory first
//!   (see [`crate::checkpoints`]), recorded in the session against that prompt.
//! - `/rewind` lists them; `/rewind N` puts files and conversation back to before the
//!   Nth most recent prompt; `/rewind N code` or `/rewind N chat` does one half;
//!   `/rewind undo` puts the files back as they were before the last rewind;
//!   `/rewind N summarize-up-to` summarizes the conversation before that prompt and
//!   keeps what followed in the context; `/rewind N summarize-from` summarizes it
//!   from that prompt on and keeps what came before; either takes instructions for what
//!   the summary is to focus on after it.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use rmcp::model::Role;

use crate::agents::state_machine::{
    applied, messages_since_kickoff, not_applicable, yielded_with, Command, CompactionOperation,
    ConversationEffect, Emitter, GooseEffect, Operation, OperationResult,
};
use crate::checkpoints::ShadowRepo;
use crate::conversation::message::{Message, SystemNotificationType};
use crate::conversation::Conversation;
use crate::session::{Checkpoint, CheckpointState, Session, SessionType};

/// Checkpoints kept per session; older ones drop off the list (their commits stay in
/// the shadow repository).
const KEEP: usize = 100;

pub struct CheckpointOperation {
    store: PathBuf,
    enabled: bool,
    /// rabies: what summarizes part of the conversation; none where the provider
    /// manages the context itself.
    compaction: Option<Arc<CompactionOperation>>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Part {
    Both,
    Code,
    Chat,
    SummarizeUpTo,
    SummarizeFrom,
}

impl CheckpointOperation {
    /// Checkpoints live in `store`; `GOOSE_CHECKPOINTS=off` or a missing git turns them off.
    pub fn new(store: PathBuf, compaction: Option<Arc<CompactionOperation>>) -> Self {
        let setting = crate::config::Config::global()
            .get_param::<String>("GOOSE_CHECKPOINTS")
            .unwrap_or_default();
        let off = matches!(
            setting.trim().to_ascii_lowercase().as_str(),
            "off" | "false" | "0" | "none"
        );
        Self {
            store,
            enabled: !off && which::which("git").is_ok(),
            compaction,
        }
    }

    fn repo(&self, session: &Session) -> Result<ShadowRepo> {
        ShadowRepo::new(&self.store, &session.id, &session.working_dir)
    }

    async fn rewind(
        &self,
        args: &str,
        session: &Session,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Result<OperationResult<GooseEffect>> {
        let mut state = CheckpointState::of(session);
        let mut words = args.split_whitespace();
        let first = words.next();
        let part = match words.next() {
            None | Some("both" | "all") => Ok(Part::Both),
            Some("code" | "files") => Ok(Part::Code),
            Some("chat" | "conversation") => Ok(Part::Chat),
            Some("summarize-up-to" | "summarize") => Ok(Part::SummarizeUpTo),
            Some("summarize-from") => Ok(Part::SummarizeFrom),
            Some(other) => Err(format!(
                "Unknown part `{other}`: use `code`, `chat`, `summarize-up-to`, \
                 `summarize-from`, or nothing for both."
            )),
        };
        let rest = words.collect::<Vec<_>>().join(" ");
        let instructions = oi_kit_agent::compaction::focus(&rest);

        let mut effects: Vec<GooseEffect> = Vec::new();
        let text = match (first, part) {
            (_, Err(why)) => why,
            (None, _) => {
                let repo = self.repo(session).ok();
                list(&state, repo.as_ref()).await
            }
            (Some("undo"), _) => match state.undo.take() {
                None => "Nothing to undo: no rewind has changed files yet.".to_string(),
                Some(before) => match self.repo(session) {
                    Err(error) => format!("Checkpoints are unavailable here: {error}"),
                    Ok(repo) => match repo.restore(&before).await {
                        Err(error) => format!("Undo failed: {error}"),
                        Ok(restored) => {
                            effects.push(GooseEffect::extension_state(&state)?);
                            format!(
                                "Files are back as they were before the rewind.{}",
                                changes(&restored.changes)
                            )
                        }
                    },
                },
            },
            (Some(n), Ok(part @ (Part::SummarizeUpTo | Part::SummarizeFrom))) => {
                match n.parse::<usize>() {
                    Ok(n) if n >= 1 && n <= state.entries.len() => {
                        let index = state.entries.len() - n;
                        let checkpoint = state.entries[index].clone();
                        self.summarize(
                            part,
                            &checkpoint,
                            instructions,
                            conversation,
                            emit,
                            &mut effects,
                        )
                        .await
                    }
                    _ => format!("`{n}` is not a checkpoint number. Run `/rewind` to list them."),
                }
            }
            (Some(n), Ok(part)) => match n.parse::<usize>() {
                Ok(n) if n >= 1 && n <= state.entries.len() => {
                    let index = state.entries.len() - n;
                    let checkpoint = state.entries[index].clone();
                    let mut lines = Vec::new();
                    let mut chat_ok = true;
                    if part != Part::Code {
                        match conversation
                            .messages()
                            .iter()
                            .position(|m| m.id.as_deref() == Some(checkpoint.message_id.as_str()))
                        {
                            Some(position) => {
                                effects.push(
                                    Conversation::new_unvalidated(
                                        conversation.messages()[..position].to_vec(),
                                    )
                                    .into(),
                                );
                                // The prompt and everything after it are gone; the files
                                // at that checkpoint are what the restore below brings back.
                                state.entries.truncate(index);
                                lines.push(format!(
                                    "The conversation is back to before:\n\n> {}",
                                    checkpoint.prompt
                                ));
                            }
                            None => {
                                chat_ok = false;
                                lines.push(format!(
                                    "That prompt is no longer in the conversation, so nothing \
                                     was changed. `/rewind {n} code` restores only the files."
                                ));
                            }
                        }
                    }
                    if part != Part::Chat && (chat_ok || part == Part::Code) {
                        match self.repo(session) {
                            Err(error) => lines.push(format!("Files were not restored: {error}")),
                            Ok(repo) => match repo.restore(&checkpoint.commit).await {
                                Err(error) => {
                                    lines.push(format!("Files were not restored: {error}"))
                                }
                                Ok(restored) => {
                                    state.undo = Some(restored.before);
                                    lines.push(format!(
                                        "Files are back as they were before that prompt \
                                         (`/rewind undo` reverses this).{}",
                                        changes(&restored.changes)
                                    ));
                                }
                            },
                        }
                    }
                    effects.push(GooseEffect::extension_state(&state)?);
                    lines.join("\n\n")
                }
                _ => format!("`{n}` is not a checkpoint number. Run `/rewind` to list them."),
            },
        };

        let command = messages_since_kickoff(conversation)?
            .first()
            .cloned()
            .ok_or_else(|| anyhow!("rewind command conversation has no kickoff message"))?;
        let replaced = effects.iter().any(|effect| {
            matches!(
                effect,
                GooseEffect::Conversation(ConversationEffect::ReplaceConversation(_))
            )
        });
        if replaced {
            // The conversation was cut back: append the command and its answer to it.
            let command = emit.message(command.with_visibility(true, false));
            effects.push(command.into());
        } else {
            let message_id = command
                .id
                .clone()
                .ok_or_else(|| anyhow!("Persisted slash command message has no id"))?;
            emit.message(command.with_visibility(true, false));
            effects.push(
                ConversationEffect::SetMessageVisibility {
                    message_id,
                    user_visible: true,
                    agent_visible: false,
                }
                .into(),
            );
        }
        // The answer goes out after the command it answers.
        let response = emit.message(
            Message::assistant()
                .with_text(text)
                .with_visibility(true, false),
        );
        effects.push(response.into());
        yielded_with(effects)
    }
}

/// The checkpoints with the files each prompt's turn changed, when the shadow
/// repository can tell: a snapshot is taken before each prompt, so a prompt's turn is
/// what differs between its snapshot and the next one, or the working tree for the
/// newest.
async fn list(state: &CheckpointState, repo: Option<&ShadowRepo>) -> String {
    if state.entries.is_empty() {
        return "No checkpoints yet. One is taken before each prompt runs.".to_string();
    }
    let mut text = String::from("Checkpoints, newest first:\n");
    for (n, checkpoint) in state.entries.iter().rev().enumerate().take(20) {
        let index = state.entries.len() - 1 - n;
        let changed = match repo {
            Some(repo) => repo
                .changed_since(
                    &checkpoint.commit,
                    state
                        .entries
                        .get(index + 1)
                        .map(|newer| newer.commit.as_str()),
                )
                .await
                .unwrap_or_default(),
            None => Vec::new(),
        };
        text.push_str(&format!(
            "\n{}. {}  {}",
            n + 1,
            checkpoint
                .at
                .with_timezone(&chrono::Local)
                .format("%b %d %H:%M"),
            checkpoint.prompt
        ));
        if !changed.is_empty() {
            text.push_str(&changed_files(&changed));
        }
    }
    text.push_str(
        "\n\n`/rewind N` restores files and conversation to before prompt N; add `code` or \
         `chat` for one half, `summarize-up-to` to summarize what came before it and keep \
         the rest, or `summarize-from` to summarize it and what followed and keep what \
         came before; either takes instructions for the summary after it.",
    );
    text
}

fn changed_files(paths: &[String]) -> String {
    let shown: Vec<&str> = paths.iter().take(5).map(String::as_str).collect();
    let more = paths.len().saturating_sub(shown.len());
    format!(
        "\n   {} {} changed: {}{}",
        paths.len(),
        if paths.len() == 1 { "file" } else { "files" },
        shown.join(", "),
        if more > 0 {
            format!(", and {more} more")
        } else {
            String::new()
        }
    )
}

impl CheckpointOperation {
    /// rabies: summarize the conversation up to a prompt, keeping what followed in the
    /// context, or from that prompt on, keeping what came before.
    async fn summarize(
        &self,
        part: Part,
        checkpoint: &Checkpoint,
        instructions: Option<&str>,
        conversation: &Conversation,
        emit: &Emitter,
        effects: &mut Vec<GooseEffect>,
    ) -> String {
        let Some(compaction) = &self.compaction else {
            return "This session's context is managed by its provider, so it cannot be \
                    summarized here."
                .to_string();
        };
        let messages = conversation.messages();
        let Some(at) = messages
            .iter()
            .position(|message| message.id.as_deref() == Some(checkpoint.message_id.as_str()))
        else {
            return "That prompt is no longer in the conversation, so nothing was \
                    summarized."
                .to_string();
        };
        let up_to = part == Part::SummarizeUpTo;
        let (start, end) = if up_to { (0, at) } else { (at, messages.len()) };
        let answered = messages[start..end].iter().any(|message| {
            message.is_agent_visible()
                && message.role == Role::Assistant
                && !message.is_turn_context()
        });
        if !answered {
            return format!(
                "Nothing to summarize {} that prompt yet.",
                if up_to { "before" } else { "from" }
            );
        }
        match compaction
            .summarize_window(messages, start, end, instructions, emit)
            .await
        {
            Ok(mut summarized) => {
                effects.append(&mut summarized);
                format!(
                    "The conversation is summarized {}:\n\n> {}\n\nand leaves the \
                     context; {} as it was.",
                    if up_to {
                        "up to before the prompt"
                    } else {
                        "from the prompt"
                    },
                    checkpoint.prompt,
                    if up_to {
                        "what followed it stays"
                    } else {
                        "what came before it stays"
                    }
                )
            }
            Err(failure) => {
                effects.push(failure);
                "The conversation was not summarized.".to_string()
            }
        }
    }
}

fn changes(lines: &[String]) -> String {
    if lines.is_empty() {
        return " No files differed.".to_string();
    }
    let shown: Vec<&str> = lines.iter().take(20).map(String::as_str).collect();
    let more = lines.len().saturating_sub(shown.len());
    format!(
        "\n\n```\n{}\n```{}",
        shown.join("\n"),
        if more > 0 {
            format!("\n…and {more} more")
        } else {
            String::new()
        }
    )
}

fn preview(message: &Message) -> String {
    let text = message.as_concat_text();
    let line = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    crate::utils::safe_truncate(line, 80)
}

#[async_trait]
impl Operation<Session, GooseEffect> for CheckpointOperation {
    fn name(&self) -> &'static str {
        "checkpoint"
    }

    async fn commands(&self, _session: &Session) -> Result<Vec<Command<'_, Session, GooseEffect>>> {
        Ok(vec![Command::new(
            "rewind",
            "Restore files and conversation to before an earlier prompt, or summarize part of it with optional focus instructions: /rewind [N [code|chat|summarize-up-to|summarize-from [instructions]] | undo]",
            move |call| {
                Box::pin(self.rewind(call.arguments, call.session, call.conversation, call.emit))
            },
        )])
    }

    async fn run(
        &self,
        session: &Session,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Result<OperationResult<GooseEffect>> {
        if !self.enabled
            || matches!(
                session.session_type,
                SessionType::SubAgent | SessionType::Hidden
            )
        {
            return not_applicable();
        }
        let Ok(messages) = messages_since_kickoff(conversation) else {
            return not_applicable();
        };
        let Some(kickoff) = messages.first() else {
            return not_applicable();
        };
        let Some(message_id) = kickoff.id.clone() else {
            return not_applicable();
        };
        if kickoff.role != Role::User || !kickoff.is_user_visible() {
            return not_applicable();
        }
        let mut state = CheckpointState::of(session);
        if state.last_seen.as_deref() == Some(message_id.as_str()) {
            return not_applicable();
        }
        state.last_seen = Some(message_id.clone());
        let prompt = preview(kickoff);
        match self.repo(session) {
            Ok(repo) => match repo.snapshot(&prompt).await {
                Ok(commit) => {
                    state.entries.push(Checkpoint {
                        message_id,
                        commit,
                        at: chrono::Utc::now(),
                        prompt,
                    });
                    if state.entries.len() > KEEP {
                        let excess = state.entries.len() - KEEP;
                        state.entries.drain(..excess);
                    }
                }
                Err(error) => {
                    emit.message(Message::assistant().with_system_notification(
                        SystemNotificationType::InlineMessage,
                        format!("No checkpoint for this prompt: {error}"),
                    ));
                }
            },
            Err(error) => {
                tracing::debug!("checkpoints off for this session: {error}");
            }
        }
        applied([GooseEffect::extension_state(&state)?])
    }
}
