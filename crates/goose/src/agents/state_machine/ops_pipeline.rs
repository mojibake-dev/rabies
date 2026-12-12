//! Runs an `orchestrate` plan: stages in order, the subagents of a stage in parallel,
//! each stage fed the outputs of the stage before it. The plan is fixed when the tool
//! call returns, so no model turn decides what runs next; the parent hears back once,
//! with a report, after the last stage.

use std::num::NonZeroUsize;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use futures::stream::{self, StreamExt};
use oi_kit_agent::subagent::{SubagentOutcome, SubagentRunner, SubagentUpdate};
use serde::{Deserialize, Serialize};

use super::ops_subagent::readable_output;
use crate::agents::state_machine::{
    applied, not_applicable, Emitter, GooseEffect, Operation, OperationResult,
};
use crate::agents::subagent_handler::ForegroundSubagentRunner;
use crate::conversation::message::{Message, MessageContent};
use crate::conversation::Conversation;
use crate::session::{Session, SessionType, WorktreeState};
use crate::utils::safe_truncate;

/// Tool-result meta key under which `orchestrate` leaves its plan.
pub(crate) const PIPELINE_META_KEY: &str = "pipeline";
const OPERATION_NAME: &str = "pipeline";
const DELIVERED: &str = "delivered";
const CANCELLED: &str = "cancelled";

/// Characters of child output one message may carry, split evenly across the outputs
/// it embeds (a stage's inputs, or the report). The full text stays in each child's
/// session. Unbounded, a wide stage could build a message the receiver cannot fit in
/// its context, and the parent cannot compact a report away.
const EMBED_BUDGET: usize = 48_000;
/// Characters kept of a failure reason, which can be a child's whole last message.
const REASON_CHARS: usize = 500;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct PipelinePlan {
    pub id: String,
    pub stages: Vec<StagePlan>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct StagePlan {
    pub name: String,
    /// One subagent per output of the previous stage, given only that output.
    /// Otherwise every subagent in the stage is given all of them.
    #[serde(default)]
    pub each: bool,
    pub subagents: Vec<String>,
}

type Results = Vec<(String, SubagentOutcome)>;

pub(crate) struct PipelineOperation {
    runner: ForegroundSubagentRunner,
    max_concurrency: NonZeroUsize,
}

impl PipelineOperation {
    pub(crate) fn new(runner: ForegroundSubagentRunner, max_concurrency: NonZeroUsize) -> Self {
        Self {
            runner,
            max_concurrency,
        }
    }

    /// Plans requested in the conversation that have neither reported nor been cancelled.
    fn pending(&self, conversation: &Conversation) -> Vec<PipelinePlan> {
        let mut pending: Vec<PipelinePlan> = Vec::new();
        for message in conversation.messages() {
            for key in [DELIVERED, CANCELLED] {
                if let Some(id) = self
                    .message_meta(message, key)
                    .and_then(serde_json::Value::as_str)
                {
                    pending.retain(|plan| plan.id != id);
                }
            }
            pending.extend(requested_plans(&message.content));
        }
        pending
    }

    async fn execute(&self, parent: &Session, plan: &PipelinePlan, emit: &Emitter) -> Vec<Results> {
        let mut done: Vec<Results> = Vec::new();
        for (index, stage) in plan.stages.iter().enumerate() {
            let previous = index.checked_sub(1).map(|i| (&plan.stages[i], &done[i]));
            // Built into a Vec rather than a lazy map: a closure inside the stream
            // trips async_trait's Send check ("FnOnce is not general enough").
            let mut runs = Vec::with_capacity(stage.subagents.len());
            for (i, id) in stage.subagents.iter().enumerate() {
                let input =
                    previous.map(|(before, results)| stage_input(stage, before, results, i));
                runs.push(self.run_one(parent, id, input, emit));
            }
            // `buffered` keeps plan order, so an `each` stage lines up with its inputs.
            let results: Results = stream::iter(runs)
                .buffered(self.max_concurrency.get())
                .collect()
                .await;
            done.push(results);
        }
        done
    }

    async fn run_one(
        &self,
        parent: &Session,
        id: &str,
        input: Option<Result<String, String>>,
        emit: &Emitter,
    ) -> (String, SubagentOutcome) {
        let outcome = match input.transpose() {
            Err(reason) => SubagentOutcome::Failed(format!("skipped: {reason}")),
            Ok(input) => match self.kickoff(parent, id, input).await {
                Err(error) => SubagentOutcome::Failed(error.to_string()),
                Ok(()) => self.follow(parent, id, emit).await,
            },
        };
        self.runner.on_subagent_finished(id, &outcome, 0, emit);
        (id.to_string(), outcome)
    }

    /// Gives a subagent its task and inputs, once: a rerun after a restart finds them there.
    /// Only a child of `parent` is written to; a forked session carries its source's plan,
    /// and must not hand that session's children a task.
    async fn kickoff(&self, parent: &Session, id: &str, input: Option<String>) -> Result<()> {
        let sessions = self.runner.session_manager();
        let subagent = sessions.get_session(id, true).await?;
        if !owned_by(&subagent, parent) {
            return Err(anyhow!("it does not belong to this session"));
        }
        if subagent
            .conversation
            .as_ref()
            .is_some_and(|conversation| !conversation.messages().is_empty())
        {
            return Ok(());
        }
        let task = subagent
            .recipe
            .as_ref()
            .and_then(|recipe| recipe.prompt.clone())
            .unwrap_or_else(|| "Begin.".to_string());
        let mut text = format!("Subagent ID: {id}\n\n{task}");
        if let Some(input) = input {
            text.push_str("\n\n");
            text.push_str(&input);
        }
        sessions
            .add_message(id, &Message::user().with_text(text))
            .await?;
        Ok(())
    }

    /// Runs a subagent through the same runner `delegate` uses, passing its approval
    /// requests up to the parent.
    async fn follow(&self, parent: &Session, id: &str, emit: &Emitter) -> SubagentOutcome {
        let mut updates = self
            .runner
            .start(parent, id, emit.cancel_token().clone())
            .await;
        while let Some(update) = updates.next().await {
            match update {
                SubagentUpdate::Finished(outcome) => return outcome,
                SubagentUpdate::ToParent(message) => {
                    emit.message(message);
                }
                _ => {}
            }
        }
        SubagentOutcome::Failed("it ended without an outcome".to_string())
    }

    /// Deletes the plan's children that never got a task: skipped for a failed input, or
    /// in stages a cancellation never reached. Children that ran keep their sessions.
    async fn discard_unstarted(&self, parent: &Session, plan: &PipelinePlan) {
        let sessions = self.runner.session_manager();
        for id in plan.stages.iter().flat_map(|stage| &stage.subagents) {
            let Ok(subagent) = sessions.get_session(id, true).await else {
                continue;
            };
            let unstarted = subagent
                .conversation
                .as_ref()
                .is_none_or(|conversation| conversation.messages().is_empty());
            if unstarted && owned_by(&subagent, parent) {
                if let Err(error) = sessions.delete_session(id).await {
                    tracing::warn!("could not delete unstarted subagent {id}: {error}");
                }
            }
        }
    }

    /// Where the plan's subagents left work on branches of their own (lysogen
    /// worktrees), stage by stage. The report names only the last stage's outputs in
    /// full, and every branch needs merging or dropping.
    async fn branches(&self, parent: &Session, plan: &PipelinePlan) -> String {
        let sessions = self.runner.session_manager();
        let mut lines = Vec::new();
        for stage in &plan.stages {
            for (i, id) in stage.subagents.iter().enumerate() {
                let Ok(subagent) = sessions.get_session(id, false).await else {
                    continue;
                };
                let Some(worktree) = WorktreeState::of(&subagent) else {
                    continue;
                };
                if !owned_by(&subagent, parent) {
                    continue;
                }
                if let Ok(Some(work)) = worktree.work().await {
                    lines.push(format!("- {} {} ({id}): {work}", stage.name, i + 1));
                }
            }
        }
        if lines.is_empty() {
            return String::new();
        }
        format!("\n\nBranches:\n{}", lines.join("\n"))
    }

    fn noted(&self, text: String, key: &str, plan: &PipelinePlan) -> GooseEffect {
        let mut message = Message::user().with_text(text).with_visibility(false, true);
        self.set_message_meta(&mut message, key, serde_json::json!(plan.id));
        GooseEffect::from(message)
    }
}

#[async_trait]
impl Operation<Session, GooseEffect> for PipelineOperation {
    fn name(&self) -> &'static str {
        OPERATION_NAME
    }

    async fn finalize_cancellation(
        &self,
        session: &Session,
        conversation: &Conversation,
        _emit: &Emitter,
    ) -> Vec<GooseEffect> {
        let mut effects = Vec::new();
        for plan in self.pending(conversation) {
            self.discard_unstarted(session, &plan).await;
            let text = format!(
                "Pipeline {} was cancelled before it finished.{}",
                plan.id,
                self.branches(session, &plan).await
            );
            effects.push(self.noted(text, CANCELLED, &plan));
        }
        effects
    }

    async fn run(
        &self,
        session: &Session,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Result<OperationResult<GooseEffect>> {
        let Some(plan) = self.pending(conversation).into_iter().next() else {
            return not_applicable();
        };
        let results = self.execute(session, &plan, emit).await;
        self.discard_unstarted(session, &plan).await;
        let text = report(&plan, &results) + &self.branches(session, &plan).await;
        applied([self.noted(text, DELIVERED, &plan)])
    }
}

fn owned_by(subagent: &Session, parent: &Session) -> bool {
    subagent.session_type == SessionType::SubAgent
        && subagent.parent_session_id.as_deref() == Some(parent.id.as_str())
}

/// Cuts `text` to `budget` characters, saying so.
fn clip(text: String, budget: usize) -> String {
    if text.chars().count() <= budget {
        return text;
    }
    format!(
        "{}\n[cut to {budget} characters; the full output is in the subagent's session]",
        safe_truncate(&text, budget)
    )
}

/// An even share of `EMBED_BUDGET` for each of `count` outputs.
fn share(count: usize) -> usize {
    EMBED_BUDGET / count.max(1)
}

fn requested_plans(content: &[MessageContent]) -> impl Iterator<Item = PipelinePlan> + '_ {
    content.iter().filter_map(|content| {
        let MessageContent::ToolResponse(response) = content else {
            return None;
        };
        let result = response.tool_result.as_ref().ok()?;
        if result.is_error == Some(true) {
            return None;
        }
        let plan = result.meta.as_ref()?.0.get(PIPELINE_META_KEY)?;
        serde_json::from_value(plan.clone()).ok()
    })
}

fn describe(outcome: &SubagentOutcome, budget: usize) -> String {
    match outcome {
        SubagentOutcome::Completed(output) => clip(readable_output(output), budget),
        SubagentOutcome::Failed(reason) => {
            format!("(failed: {})", safe_truncate(reason, REASON_CHARS))
        }
        SubagentOutcome::Cancelled => "(cancelled)".to_string(),
    }
}

/// What subagent `index` of `stage` is given from the stage before it. An `each`
/// subagent whose input failed is skipped rather than run on nothing.
fn stage_input(
    stage: &StagePlan,
    before: &StagePlan,
    results: &Results,
    index: usize,
) -> Result<String, String> {
    if stage.each {
        let label = format!("{} {}", before.name, index + 1);
        return match results.get(index) {
            Some((_, outcome @ SubagentOutcome::Completed(_))) => Ok(format!(
                "# Input from {label}\n\n{}",
                describe(outcome, EMBED_BUDGET)
            )),
            Some((_, outcome)) => Err(format!(
                "its input, {label}, {}",
                describe(outcome, EMBED_BUDGET)
            )),
            None => Err(format!("{label} does not exist")),
        };
    }
    let mut text = format!("# Inputs from {}", before.name);
    for (i, (_, outcome)) in results.iter().enumerate() {
        text.push_str(&format!(
            "\n\n## {} {}\n\n{}",
            before.name,
            i + 1,
            describe(outcome, share(results.len()))
        ));
    }
    Ok(text)
}

/// The one message the parent gets: a tally per stage, the last stage in full, and
/// any earlier failures.
fn report(plan: &PipelinePlan, results: &[Results]) -> String {
    let completed = |results: &Results| {
        results
            .iter()
            .filter(|(_, outcome)| matches!(outcome, SubagentOutcome::Completed(_)))
            .count()
    };
    let tally: Vec<String> = plan
        .stages
        .iter()
        .zip(results)
        .map(|(stage, results)| format!("{} {}/{}", stage.name, completed(results), results.len()))
        .collect();
    let mut text = format!("Pipeline {} finished: {}", plan.id, tally.join(" -> "));
    if let (Some(stage), Some(last)) = (plan.stages.last(), results.last()) {
        for (i, (id, outcome)) in last.iter().enumerate() {
            text.push_str(&format!(
                "\n\n## {} {} ({id})\n\n{}",
                stage.name,
                i + 1,
                describe(outcome, share(last.len()))
            ));
        }
    }
    let earlier = plan
        .stages
        .iter()
        .zip(results)
        .take(results.len().saturating_sub(1));
    let failures: Vec<String> = earlier
        .flat_map(|(stage, results)| {
            results
                .iter()
                .enumerate()
                .filter(|(_, (_, outcome))| !matches!(outcome, SubagentOutcome::Completed(_)))
                .map(move |(i, (id, outcome))| {
                    let reason = describe(outcome, REASON_CHARS);
                    format!("- {} {} ({id}): {reason}", stage.name, i + 1)
                })
        })
        .collect();
    if !failures.is_empty() {
        text.push_str("\n\nEarlier failures:\n");
        text.push_str(&failures.join("\n"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stage(name: &str, each: bool, n: usize) -> StagePlan {
        StagePlan {
            name: name.to_string(),
            each,
            subagents: (1..=n).map(|i| format!("{name}_{i}")).collect(),
        }
    }

    fn done(output: &str) -> SubagentOutcome {
        SubagentOutcome::Completed(format!(r#"{{"summary":"{output}"}}"#))
    }

    #[test]
    fn each_gets_only_its_own_input() {
        let find = stage("find", false, 2);
        let results = vec![
            ("find_1".to_string(), done("a")),
            ("find_2".to_string(), done("b")),
        ];
        let input = stage_input(&stage("verify", true, 2), &find, &results, 1).unwrap();
        assert_eq!(input, "# Input from find 2\n\nb");
    }

    #[test]
    fn tasks_get_every_input() {
        let find = stage("find", false, 2);
        let results = vec![
            ("find_1".to_string(), done("a")),
            (
                "find_2".to_string(),
                SubagentOutcome::Failed("boom".to_string()),
            ),
        ];
        let input = stage_input(&stage("report", false, 1), &find, &results, 0).unwrap();
        assert_eq!(
            input,
            "# Inputs from find\n\n## find 1\n\na\n\n## find 2\n\n(failed: boom)"
        );
    }

    #[test]
    fn each_skips_a_failed_input() {
        let find = stage("find", false, 1);
        let results = vec![("find_1".to_string(), SubagentOutcome::Cancelled)];
        let skipped = stage_input(&stage("verify", true, 1), &find, &results, 0);
        assert_eq!(skipped, Err("its input, find 1, (cancelled)".to_string()));
    }

    #[test]
    fn report_tallies_stages_and_lists_earlier_failures() {
        let plan = PipelinePlan {
            id: "pipeline_x".to_string(),
            stages: vec![stage("find", false, 2), stage("report", false, 1)],
        };
        let results = vec![
            vec![
                ("find_1".to_string(), done("a")),
                (
                    "find_2".to_string(),
                    SubagentOutcome::Failed("boom".to_string()),
                ),
            ],
            vec![("report_1".to_string(), done("all good"))],
        ];
        assert_eq!(
            report(&plan, &results),
            "Pipeline pipeline_x finished: find 1/2 -> report 1/1\n\n\
             ## report 1 (report_1)\n\nall good\n\n\
             Earlier failures:\n- find 2 (find_2): (failed: boom)"
        );
    }

    #[test]
    fn a_wide_stage_is_cut_to_the_embed_budget() {
        let find = stage("find", false, 4);
        let big = "x".repeat(EMBED_BUDGET);
        let results: Results = (1..=4).map(|i| (format!("find_{i}"), done(&big))).collect();
        let input = stage_input(&stage("report", false, 1), &find, &results, 0).unwrap();
        assert!(input.chars().count() < EMBED_BUDGET + 1_000);
        assert_eq!(input.matches("[cut to 12000 characters").count(), 4);

        let failed = SubagentOutcome::Failed("y".repeat(10_000));
        assert!(describe(&failed, EMBED_BUDGET).chars().count() <= REASON_CHARS + 10);
    }

    #[test]
    fn a_plan_survives_the_round_trip_through_tool_meta() {
        let plan = PipelinePlan {
            id: "pipeline_x".to_string(),
            stages: vec![stage("find", false, 2), stage("verify", true, 2)],
        };
        let value = serde_json::to_value(&plan).unwrap();
        assert_eq!(serde_json::from_value::<PipelinePlan>(value).unwrap(), plan);
    }
}
