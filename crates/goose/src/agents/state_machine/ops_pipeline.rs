//! Runs an `orchestrate` plan: stages in order, the subagents of a stage in parallel,
//! each stage fed the outputs of the stage before it. The plan is fixed when the tool
//! call returns, so no model turn decides what runs next; the parent hears back once,
//! with a report, after the last stage.
//!
//! rabies: an `each` stage may vote, as Claude Code's security scan panels do: several
//! voters judge each output of the stage before it, the first two first and a third only
//! where they disagree, and the pipeline counts their `VERDICT <id>: <WORD>` lines itself.
//! The stage hands on one result per output: the verdict per item, then the voters' reasons.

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
    /// rabies: voters per output of the previous stage, in a row in `subagents`; 1 when
    /// the stage does not vote. A voting stage hands on one result per output.
    #[serde(default = "one_vote")]
    pub votes: usize,
    pub subagents: Vec<String>,
}

fn one_vote() -> usize {
    1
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
            if let (true, Some((before, inputs))) = (stage.votes > 1, previous) {
                let results = self.vote(parent, stage, before, inputs, emit).await;
                done.push(results);
                continue;
            }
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

    /// rabies: a voting stage. Each output of the stage before gets its first `quorum`
    /// voters, then the rest only where those did not agree on every item. The stage's
    /// results are one per output: the count, then what each voter said.
    async fn vote(
        &self,
        parent: &Session,
        stage: &StagePlan,
        before: &StagePlan,
        inputs: &Results,
        emit: &Emitter,
    ) -> Results {
        let votes = stage.votes;
        let quorum = quorum(votes);
        let outputs = stage.subagents.len() / votes;
        let mut ballots: Vec<Results> = vec![Vec::new(); outputs];
        let first: Vec<(usize, usize)> = (0..outputs)
            .flat_map(|output| (0..quorum).map(move |seat| (output, seat)))
            .collect();
        for (output, ballot) in self
            .ballots(parent, stage, before, inputs, first, emit)
            .await
        {
            ballots[output].push(ballot);
        }
        let rest: Vec<(usize, usize)> = (0..outputs)
            .filter(|&output| !settled(&ballots[output], quorum))
            .flat_map(|output| (quorum..votes).map(move |seat| (output, seat)))
            .collect();
        for (output, ballot) in self
            .ballots(parent, stage, before, inputs, rest, emit)
            .await
        {
            ballots[output].push(ballot);
        }
        ballots
            .iter()
            .enumerate()
            .map(|(output, ballots)| tally(before, output, ballots, votes))
            .collect()
    }

    /// Runs the voters in `seats` (output, seat) in parallel, each given its output.
    async fn ballots(
        &self,
        parent: &Session,
        stage: &StagePlan,
        before: &StagePlan,
        inputs: &Results,
        seats: Vec<(usize, usize)>,
        emit: &Emitter,
    ) -> Vec<(usize, (String, SubagentOutcome))> {
        let mut runs = Vec::with_capacity(seats.len());
        for &(output, seat) in &seats {
            let id = &stage.subagents[output * stage.votes + seat];
            let input = stage_input(stage, before, inputs, output);
            runs.push(self.run_one(parent, id, Some(input), emit));
        }
        let results: Results = stream::iter(runs)
            .buffered(self.max_concurrency.get())
            .collect()
            .await;
        seats
            .into_iter()
            .map(|(output, _)| output)
            .zip(results)
            .collect()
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

    /// Where the plan's subagents left work on branches of their own (rabies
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

/// rabies: the matching votes a verdict needs: a majority of the stage's voters.
fn quorum(votes: usize) -> usize {
    votes / 2 + 1
}

/// A voter's `VERDICT <id>: <WORD>` lines, in order, the last word kept for an id given
/// twice. Markdown around a line (a bullet, bold, a code span) is ignored.
fn verdicts(text: &str) -> Vec<(String, String)> {
    let decoration = |c: char| c.is_whitespace() || "-*>`_#".contains(c);
    let mut found: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.trim_start_matches(decoration).strip_prefix("VERDICT") else {
            continue;
        };
        let Some((id, word)) = rest
            .strip_prefix(char::is_whitespace)
            .and_then(|rest| rest.split_once(':'))
        else {
            continue;
        };
        let id = id.trim().trim_matches(|c: char| "[]*`_".contains(c)).trim();
        let word: String = word
            .trim_start_matches(decoration)
            .chars()
            .take_while(|c| c.is_ascii_alphabetic() || *c == '_' || *c == '-')
            .collect::<String>()
            .to_ascii_uppercase();
        if id.is_empty() || id.contains(char::is_whitespace) || word.is_empty() {
            continue;
        }
        match found.iter_mut().find(|(known, _)| known == id) {
            Some(entry) => entry.1 = word,
            None => found.push((id.to_string(), word)),
        }
    }
    found
}

/// Each item's verdicts across the ballots that finished: the item's id, then each word
/// with how many voters gave it, most first.
type Count = Vec<(String, Vec<(String, usize)>)>;

fn count(ballots: &Results) -> Count {
    let mut counts: Count = Vec::new();
    for (_, outcome) in ballots {
        let SubagentOutcome::Completed(output) = outcome else {
            continue;
        };
        for (id, word) in verdicts(&readable_output(output)) {
            let index = match counts.iter().position(|(known, _)| *known == id) {
                Some(index) => index,
                None => {
                    counts.push((id, Vec::new()));
                    counts.len() - 1
                }
            };
            let words = &mut counts[index].1;
            match words.iter_mut().find(|(known, _)| *known == word) {
                Some(entry) => entry.1 += 1,
                None => words.push((word, 1)),
            }
        }
    }
    for (_, words) in &mut counts {
        words.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    }
    counts
}

/// The word `quorum` voters agreed on, if any.
fn verdict(words: &[(String, usize)], quorum: usize) -> Option<&str> {
    words
        .iter()
        .find(|(_, votes)| *votes >= quorum)
        .map(|(word, _)| word.as_str())
}

/// Whether the ballots so far decide every item, so the remaining voters need not run.
/// Ballots with no verdict at all decide nothing.
fn settled(ballots: &Results, quorum: usize) -> bool {
    let counts = count(ballots);
    !counts.is_empty()
        && counts
            .iter()
            .all(|(_, words)| verdict(words, quorum).is_some())
}

/// One output's result from its voters: a table of verdicts, then each voter's answer.
fn tally(
    before: &StagePlan,
    output: usize,
    ballots: &Results,
    votes: usize,
) -> (String, SubagentOutcome) {
    let ids = ballots
        .iter()
        .map(|(id, _)| id.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let answered = ballots
        .iter()
        .filter(|(_, outcome)| matches!(outcome, SubagentOutcome::Completed(_)))
        .count();
    if answered == 0 {
        let reasons = ballots
            .iter()
            .map(|(_, outcome)| describe(outcome, REASON_CHARS))
            .collect::<Vec<_>>()
            .join("; ");
        return (
            ids,
            SubagentOutcome::Failed(format!("no voter answered: {reasons}")),
        );
    }
    let quorum = quorum(votes);
    let mut text = format!(
        "# Votes on {} {}\n\n{answered} of {} voters answered; a verdict needs {quorum} matching votes.",
        before.name,
        output + 1,
        ballots.len()
    );
    if ballots.len() < votes {
        text.push_str(&format!(
            " The first {} agreed on every item, so the rest did not run.",
            ballots.len()
        ));
    }
    let counts = count(ballots);
    if counts.is_empty() {
        text.push_str("\n\nNo voter gave a VERDICT line; their answers follow.");
    } else {
        text.push_str("\n\n| item | verdict | votes |\n|---|---|---|");
        for (id, words) in &counts {
            let decided = verdict(words, quorum).unwrap_or("SPLIT");
            let spread = words
                .iter()
                .map(|(word, n)| format!("{word} {n}"))
                .collect::<Vec<_>>()
                .join(", ");
            text.push_str(&format!("\n| {id} | {decided} | {spread} |"));
        }
    }
    let budget = share(ballots.len() + 1);
    for (seat, (_, outcome)) in ballots.iter().enumerate() {
        text.push_str(&format!(
            "\n\n## Voter {}\n\n{}",
            seat + 1,
            describe(outcome, budget)
        ));
    }
    (ids, SubagentOutcome::Completed(text))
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
            votes: 1,
            subagents: (1..=n).map(|i| format!("{name}_{i}")).collect(),
        }
    }

    fn ballot(seat: usize, text: &str) -> (String, SubagentOutcome) {
        (
            format!("verify_{seat}"),
            SubagentOutcome::Completed(text.to_string()),
        )
    }

    #[test]
    fn verdict_lines_are_read_through_markdown() {
        let text = "C1 checks out.\n\
                    VERDICT C1: SUPPORTED\n\
                    - **VERDICT [C2]: weak** (one source)\n\
                    `VERDICT C3: UNSUPPORTED`\n\
                    VERDICTS C4: SUPPORTED\n\
                    VERDICT C5 unsupported\n\
                    VERDICT C1: UNSUPPORTED";
        assert_eq!(
            verdicts(text),
            [
                ("C1".to_string(), "UNSUPPORTED".to_string()),
                ("C2".to_string(), "WEAK".to_string()),
                ("C3".to_string(), "UNSUPPORTED".to_string()),
            ]
        );
    }

    #[test]
    fn two_agreeing_voters_settle_and_a_split_needs_the_third() {
        let agree = vec![
            ballot(1, "VERDICT C1: SUPPORTED\nVERDICT C2: WEAK"),
            ballot(2, "VERDICT C1: SUPPORTED\nVERDICT C2: WEAK"),
        ];
        assert!(settled(&agree, quorum(3)));
        let split = vec![
            ballot(1, "VERDICT C1: SUPPORTED\nVERDICT C2: WEAK"),
            ballot(2, "VERDICT C1: SUPPORTED"),
        ];
        assert!(!settled(&split, quorum(3)), "C2 has one vote");
        let silent = vec![ballot(1, "looks fine"), ballot(2, "looks fine")];
        assert!(!settled(&silent, quorum(3)), "no verdicts decide nothing");
    }

    #[test]
    fn the_tally_counts_verdicts_and_marks_splits() {
        let find = stage("research", false, 1);
        let ballots = vec![
            ballot(1, "VERDICT C1: SUPPORTED\nVERDICT C2: WEAK"),
            ballot(2, "VERDICT C1: SUPPORTED\nVERDICT C2: UNSUPPORTED"),
            ballot(3, "VERDICT C1: UNSUPPORTED\nVERDICT C2: SUPPORTED"),
        ];
        let (ids, outcome) = tally(&find, 0, &ballots, 3);
        assert_eq!(ids, "verify_1, verify_2, verify_3");
        let SubagentOutcome::Completed(text) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(text.starts_with(
            "# Votes on research 1\n\n3 of 3 voters answered; a verdict needs 2 matching votes."
        ));
        assert!(
            text.contains("| C1 | SUPPORTED | SUPPORTED 2, UNSUPPORTED 1 |"),
            "{text}"
        );
        assert!(
            text.contains("| C2 | SPLIT | WEAK 1, UNSUPPORTED 1, SUPPORTED 1 |"),
            "{text}"
        );
        assert!(text.contains("## Voter 3\n\nVERDICT C1: UNSUPPORTED"));

        let early = tally(&find, 0, &ballots[..2].to_vec(), 3).1;
        assert!(
            matches!(&early, SubagentOutcome::Completed(t) if t.contains("so the rest did not run"))
        );
        let failed = vec![("verify_1".to_string(), SubagentOutcome::Cancelled)];
        assert!(matches!(
            tally(&find, 0, &failed, 3).1,
            SubagentOutcome::Failed(_)
        ));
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
        let mut verify = stage("verify", true, 6);
        verify.votes = 3;
        let plan = PipelinePlan {
            id: "pipeline_x".to_string(),
            stages: vec![stage("find", false, 2), verify],
        };
        let value = serde_json::to_value(&plan).unwrap();
        assert_eq!(serde_json::from_value::<PipelinePlan>(value).unwrap(), plan);
        // A plan saved before voting existed reads as one vote per stage.
        let old = serde_json::json!({"id": "p", "stages": [{"name": "find", "subagents": ["a"]}]});
        assert_eq!(
            serde_json::from_value::<PipelinePlan>(old).unwrap().stages[0].votes,
            1
        );
    }
}
