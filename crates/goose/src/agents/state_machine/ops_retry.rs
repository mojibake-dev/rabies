//! Decides whether a completed response should finish, continue, or retry the turn.

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use std::time::Duration;

use crate::agents::execute_commands::is_clear_goal_param;
use crate::agents::retry::{
    execute_on_failure_command_with_timeout, execute_success_checks_with_timeout,
};
use crate::agents::state_machine::goal_check::{self, GoalJudge, Verdict};
use crate::agents::state_machine::{
    applied, ends_turn, messages_since_kickoff, not_applicable, yielded, yielded_with, Command,
    ConversationEffect, Emitter, GooseEffect, Operation, OperationResult,
};
use crate::agents::types::RetryConfig;
use crate::conversation::message::{Message, MessageErrorKind, SystemNotificationType};
use crate::conversation::Conversation;
use crate::session::{GoalOutcome, GoalProgress, GoalState, Session};

pub(super) const NUDGED: &str = "nudged";
pub(super) const ATTEMPTS: &str = "attempts";

fn retry_error(error: &str) -> Message {
    Message::assistant().with_error(
        MessageErrorKind::Other,
        format!("Retry logic encountered an error: {error}"),
    )
}

#[derive(Clone, Copy)]
enum GoalKind {
    Goal,
    Grind,
}

pub struct RetryOperation {
    retry_timeout: Duration,
    on_failure_timeout: Duration,
    judge: GoalJudge,
}

fn notice(text: impl Into<String>) -> Message {
    Message::assistant().with_system_notification(SystemNotificationType::InlineMessage, text)
}

fn session_tokens(session: &Session) -> i64 {
    session.accumulated_usage.total_tokens.unwrap_or(0)
}

fn elapsed_since(progress: &GoalProgress) -> Duration {
    (chrono::Utc::now() - progress.started_at)
        .to_std()
        .unwrap_or_default()
}

impl RetryOperation {
    pub fn new(retry_timeout: Duration, on_failure_timeout: Duration, judge: GoalJudge) -> Self {
        Self {
            retry_timeout,
            on_failure_timeout,
            judge,
        }
    }

    fn retry_config(session: &Session) -> Option<&RetryConfig> {
        session
            .recipe
            .as_ref()
            .and_then(|recipe| recipe.retry.as_ref())
    }

    fn reset_conversation(conversation: &Conversation) -> Result<Conversation> {
        let messages = messages_since_kickoff(conversation)?;
        let kickoff = conversation.len() - messages.len();
        Ok(Conversation::new_unvalidated(
            conversation.messages()[..=kickoff].to_vec(),
        ))
    }

    /// Attempts are counted on the kickoff message because a retry replaces the
    /// conversation with everything up to and including it — the only message
    /// that outlives the attempt it belongs to.
    fn attempts(&self, messages: &[Message]) -> u32 {
        messages
            .first()
            .and_then(|message| self.message_meta(message, ATTEMPTS))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0) as u32
    }

    async fn goal_command(
        &self,
        kind: GoalKind,
        params: &str,
        session: &Session,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Result<OperationResult<GooseEffect>> {
        let mut state = GoalState::of(session);
        let params = params.trim();
        let clearing = is_clear_goal_param(params);
        let mut starts_turn = !params.is_empty() && !clearing;
        let mut changed = !params.is_empty();

        let response = match kind {
            GoalKind::Goal if params.is_empty() => {
                Message::assistant().with_text(goal_status(&state))
            }
            GoalKind::Goal if clearing => {
                let text = match state.goal.take() {
                    Some(goal) => format!("Goal cleared: {goal}"),
                    None => "No goal set".to_string(),
                };
                state.progress = None;
                Message::assistant().with_text(text)
            }
            GoalKind::Goal => match goal_check::validate_condition(params) {
                Ok(condition) => {
                    state.goal = Some(condition.clone());
                    state.progress = Some(GoalProgress {
                        started_at: chrono::Utc::now(),
                        tokens_at_start: session_tokens(session),
                        checks: 0,
                        last_reason: None,
                    });
                    Message::assistant().with_text(format!(
                        "Goal set. After each turn an independent check decides whether this \
                         holds, and lysogen keeps working until it does (`/goal clear` stops it):\n\n> {condition}"
                    ))
                }
                Err(why) => {
                    starts_turn = false;
                    changed = false;
                    Message::assistant().with_text(why)
                }
            },
            GoalKind::Grind if params.is_empty() => {
                Message::assistant().with_text(match &state.grind {
                    Some(value) => format!("Current grind goal: {value}"),
                    None => "No grind goal set. Use `/grind <description>` to set one.".to_string(),
                })
            }
            GoalKind::Grind if clearing => {
                state.grind = None;
                Message::assistant().with_text("Grind cleared. The agent will finish normally.")
            }
            GoalKind::Grind => {
                state.grind = Some(params.to_string());
                Message::assistant().with_text(format!(
                    "Grind goal set. The agent will keep working until max_turns is reached:\n\n> {params}"
                ))
            }
        };

        let command_message = messages_since_kickoff(conversation)?
            .first()
            .cloned()
            .ok_or_else(|| anyhow!("slash command conversation has no kickoff message"))?;
        let message_id = command_message
            .id
            .clone()
            .ok_or_else(|| anyhow!("Persisted slash command message has no id"))?;
        let command_message = command_message.with_visibility(true, false);
        let response = response.with_visibility(true, false);
        emit.message(command_message);
        let response = emit.message(response);

        let mut effects = vec![
            ConversationEffect::SetMessageVisibility {
                message_id,
                user_visible: true,
                agent_visible: false,
            }
            .into(),
            response.into(),
        ];
        if changed {
            effects.push(GooseEffect::extension_state(&state)?);
        }
        if starts_turn {
            let goal = match kind {
                GoalKind::Goal => state.goal.as_deref().unwrap_or(params),
                GoalKind::Grind => params,
            };
            effects.push(
                Message::user()
                    .with_text(format!(
                        "Start working toward this goal now:\n\n**Goal:** {goal}\n\n{}",
                        goal_check::LIMITS
                    ))
                    .with_visibility(false, true)
                    .into(),
            );
        } else {
            return yielded_with(effects);
        }
        applied(effects)
    }

    /// Ask the independent evaluator whether the goal holds after the turn that just
    /// ended, then finish, keep working with its reason as guidance, or stop.
    async fn check_goal(
        &self,
        goal: String,
        mut state: GoalState,
        session: &Session,
        conversation: &Conversation,
        messages: &[Message],
        emit: &Emitter,
    ) -> Result<OperationResult<GooseEffect>> {
        let mut progress = state.progress.clone().unwrap_or_else(|| GoalProgress {
            started_at: chrono::Utc::now(),
            tokens_at_start: session_tokens(session),
            checks: 0,
            last_reason: None,
        });
        let verdict = match self
            .judge
            .judge(
                &session.id,
                &goal,
                progress.checks,
                elapsed_since(&progress),
                conversation.messages(),
            )
            .await
        {
            Ok(verdict) => verdict,
            Err(error) => {
                let warning = emit.message(notice(format!(
                    "Goal check failed ({error}). The goal is still set: send a message to \
                     continue, or run /goal clear."
                )));
                return yielded_with([warning.into()]);
            }
        };
        progress.checks += 1;
        let (achieved, reason) = match verdict {
            Verdict::NotMet(reason) => {
                progress.last_reason = Some(reason.clone());
                state.progress = Some(progress.clone());
                let idle = goal_check::idle_goal_turns(messages, |message| {
                    self.message_meta(message, NUDGED).is_some()
                });
                if idle >= goal_check::IDLE_TURN_CAP {
                    let warning = emit.message(notice(format!(
                        "Goal not yet met ({reason}), and the last {idle} goal turns called no \
                         tools, so lysogen stopped looping. The goal is still set: send a \
                         message to continue, or run /goal clear."
                    )));
                    return yielded_with([GooseEffect::extension_state(&state)?, warning.into()]);
                }
                emit.message(notice(format!(
                    "\u{25CE} goal not yet met (check {}): {reason}",
                    progress.checks
                )));
                let mut nudge = Message::user()
                    .with_text(format!(
                        "An independent check says the goal is not yet met:\n\n{reason}\n\n\
                         Keep working toward it.\n\n**Goal:** {goal}\n\n{}",
                        goal_check::LIMITS
                    ))
                    .with_visibility(false, true);
                self.set_message_meta(&mut nudge, NUDGED, serde_json::json!(true));
                return applied([GooseEffect::extension_state(&state)?, nudge.into()]);
            }
            Verdict::Met(reason) => (true, reason),
            Verdict::Impossible(reason) => (false, reason),
        };
        let elapsed = elapsed_since(&progress);
        emit.message(notice(if achieved {
            format!(
                "\u{2713} Goal achieved after {} check(s), {}: {reason}",
                progress.checks,
                goal_check::format_duration(elapsed)
            )
        } else {
            format!("\u{2717} Goal judged impossible and cleared: {reason}")
        }));
        state.goal = None;
        state.progress = None;
        state.last_outcome = Some(GoalOutcome {
            condition: goal,
            achieved,
            reason,
            checks: progress.checks,
            seconds: elapsed.as_secs() as i64,
            tokens: session_tokens(session) - progress.tokens_at_start,
        });
        applied([GooseEffect::extension_state(&state)?])
    }
}

/// What `/goal` with no arguments shows.
fn goal_status(state: &GoalState) -> String {
    if let Some(goal) = &state.goal {
        let mut text = format!("Current goal: {goal}");
        if let Some(progress) = &state.progress {
            text.push_str(&format!(
                "\n\nRunning for {}, {} check(s) so far.",
                goal_check::format_duration(elapsed_since(progress)),
                progress.checks
            ));
            if let Some(reason) = &progress.last_reason {
                text.push_str(&format!("\nLast check: {reason}"));
            }
        }
        return text;
    }
    match &state.last_outcome {
        Some(outcome) => {
            format!(
            "No goal set. The last one was {} after {} check(s), {} and {} tokens:\n\n> {}\n\n{}",
            if outcome.achieved { "achieved" } else { "judged impossible" },
            outcome.checks,
            goal_check::format_duration(Duration::from_secs(outcome.seconds.max(0) as u64)),
            outcome.tokens,
            outcome.condition,
            outcome.reason,
        )
        }
        None => "No goal set. Usage: `/goal <condition>`".to_string(),
    }
}

#[async_trait]
impl Operation<Session, GooseEffect> for RetryOperation {
    fn name(&self) -> &'static str {
        "retry"
    }

    async fn commands(&self, _session: &Session) -> Result<Vec<Command<'_, Session, GooseEffect>>> {
        Ok(vec![
            Command::new(
                "goal",
                "Set a goal the agent must satisfy before finishing, or clear with /goal off",
                move |call| {
                    Box::pin(self.goal_command(
                        GoalKind::Goal,
                        call.arguments,
                        call.session,
                        call.conversation,
                        call.emit,
                    ))
                },
            ),
            Command::new(
                "grind",
                "Set a goal the agent pursues relentlessly until max_turns, or clear with /grind off",
                move |call| {
                    Box::pin(self.goal_command(
                        GoalKind::Grind,
                        call.arguments,
                        call.session,
                        call.conversation,
                        call.emit,
                    ))
                },
            ),
        ])
    }

    async fn run(
        &self,
        session: &Session,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Result<OperationResult<GooseEffect>> {
        let messages = messages_since_kickoff(conversation)?;
        if !ends_turn(messages) {
            return not_applicable();
        }

        let state = GoalState::of(session);
        if let Some(goal) = state.goal.clone() {
            return self
                .check_goal(goal, state, session, conversation, messages, emit)
                .await;
        }

        if let Some(grind) = &state.grind {
            let nudge = format!(
                "Keep working. The grind goal is not yet complete:\n\n\
                 **Goal:** {grind}\n\n\
                 Continue until it is fully done.\n\n{}",
                goal_check::LIMITS
            );
            let message = Message::user()
                .with_text(&nudge)
                .with_visibility(false, true);
            emit.message(Message::assistant().with_system_notification(
                SystemNotificationType::InlineMessage,
                format!("Grind: {grind}"),
            ));
            return applied([message.into()]);
        }

        let Some(retry_config) = Self::retry_config(session) else {
            return not_applicable();
        };

        let retry_timeout = retry_config
            .timeout_seconds
            .map(Duration::from_secs)
            .unwrap_or(self.retry_timeout);
        let success =
            execute_success_checks_with_timeout(&retry_config.checks, retry_timeout).await;
        let success = match success {
            Ok(success) => success,
            Err(error) => {
                let message = emit.message(retry_error(&error.to_string()));
                return applied([message.into()]);
            }
        };
        if success {
            if messages
                .last()
                .is_some_and(|message| message.content.is_empty())
            {
                return yielded();
            }
            return not_applicable();
        }

        let attempts = self.attempts(messages);
        if attempts >= retry_config.max_retries {
            let message = Message::assistant().with_error(
                MessageErrorKind::Other,
                format!(
                    "Maximum retry attempts ({}) exceeded. Unable to complete the task successfully.",
                    retry_config.max_retries
                ),
            );
            #[cfg(feature = "telemetry")]
            crate::posthog::emit_error(
                "retry_max_exceeded",
                &format!("Max retries ({}) exceeded", retry_config.max_retries),
            );
            let message = emit.message(message);
            return applied([message.into()]);
        }

        if let Some(command) = &retry_config.on_failure {
            let timeout = retry_config
                .on_failure_timeout_seconds
                .map(Duration::from_secs)
                .unwrap_or(self.on_failure_timeout);
            if let Err(error) = execute_on_failure_command_with_timeout(command, timeout).await {
                let message = emit.message(retry_error(&error.to_string()));
                return applied([message.into()]);
            }
        }

        let mut reset = Self::reset_conversation(conversation)?;
        if let Some(kickoff) = reset.messages_mut().last_mut() {
            self.set_message_meta(kickoff, ATTEMPTS, serde_json::json!(attempts + 1));
        }
        applied([reset.into()])
    }
}
