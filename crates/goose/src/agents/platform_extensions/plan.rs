//! Plan mode (rabies). While a session is in `GooseMode::Plan`, every turn carries a
//! reminder that only reading is allowed, and `present_plan` is the way out. The
//! permission inspector makes `present_plan` always ask: approving the call is
//! approving the plan, and the session goes back to the mode it was in before
//! planning, or to `approve` when that is unknown, never silently to `auto`.
//! `enter_plan_mode` is the way in when the model would rather plan a change than make
//! it; it asks too, in every mode, since plan mode is the user's decision.
//!
//! `ask_user` stops the turn for the user's answers, in every mode, as Claude Code's
//! AskUserQuestion does: a decision only they can make, a fact only they have. Without
//! it a model decides for them or buries the question in a plan; in the core-to-FreeBSD
//! test, no run asked whether to erase a pool before planning to.

use crate::agents::extension::PlatformExtensionContext;
use crate::agents::platform_extensions::PlatformExtension;
use crate::agents::tool_execution::ToolCallContext;
use crate::config::GooseMode;
use crate::conversation::message::MessageContent;
use crate::conversation::Conversation;
use crate::session::extension_data::PlanState;
use crate::session::SessionType;
use anyhow::Result;
use async_trait::async_trait;
use indoc::indoc;
use oi_kit_agent::mcp::client::Error;
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, InitializeResult, JsonObject, ServerCapabilities,
    Tool, ToolAnnotations,
};
use schemars::{schema_for, JsonSchema};
use serde::Deserialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub static EXTENSION_NAME: &str = "plan";
pub const PRESENT_PLAN_TOOL_NAME: &str = "present_plan";
pub const ENTER_PLAN_TOOL_NAME: &str = "enter_plan_mode";
pub const ASK_TOOL_NAME: &str = "ask_user";
/// How long a question waits for its answer: the user may have stepped away.
const ASK_WAIT: std::time::Duration = std::time::Duration::from_secs(12 * 60 * 60);
/// The choice that asks for the answer in the user's own words. A client that can type
/// into the list makes it a text field and sends what is typed as the answer; one that
/// can't sends this choice, and the question is asked again for text.
pub const OWN_ANSWER: &str = "__own_answer__";
/// What the model hears when the user declines a plan: revise it, don't stop.
pub const PLAN_DECLINED: &str = "The user did not approve this plan. Plan mode is still on, \
    so nothing may change yet. Revise the plan using what the user says next, then present it \
    again with present_plan.";

/// What the model hears when the user declines to plan first: the task goes on.
pub const PLAN_ENTRY_DECLINED: &str = "The user declined plan mode. Carry on with the task \
    without presenting a plan, in the mode this session is in, and ask in plain text where \
    you are unsure.";

/// What every plan-mode turn is reminded of, on the model of Claude Code's plan mode:
/// look until the task is understood, ask where it is unclear, and end each turn with a
/// question, an answer that changes nothing, or a plan.
const PLAN_MODE_REMINDER: &str = indoc! {"
    Plan mode is on: nothing may change until the user approves a plan. Read files,
    search, and run shell commands that only look. The shell runs in a sandbox that
    refuses writes; it may use the network to read, never to send anything that changes
    something elsewhere (no POST, push, upload, comment or message). Read web pages with
    web_fetch, and search with web_search when you have it. Subagents you start are
    read-only too.
"};
/// The steps of planning, for the session the user plans in.
const PLAN_MODE_STEPS: &str = indoc! {"

    If the task changes nothing (a question, research, a review), do it and answer.
    If it would change something, plan it before presenting anything:
    1. Explore until you understand it: the code the change touches and what calls it,
       and the specs, issues and pages it rests on. Check what you assume by reading or
       running read-only commands rather than guessing. Research that splits into
       independent parts can go to subagents with delegate, a part each.
    2. Where what the user wants is unclear, or a decision is theirs to make (a
       preference, a tradeoff, which approach), ask with ask_user and wait for the
       answer. Don't decide for them, and don't leave the question inside a plan.
"};
/// rabies: a fresh reader finds what the planner can't see in its own plan; Claude Code's
/// plan mode has its Plan subagents play that part, and its read-only reviewer subagent
/// returns findings "organized by priority"
/// (<https://code.claude.com/docs/en/sub-agents#code-reviewer>). Given to the session the
/// user plans in, not to its subagents, so a reviewer doesn't ask for a review of its own.
const REVIEW_STEP: &str = indoc! {"
    3. Before presenting, have the plan reviewed: delegate it, with what it rests on, to
       a subagent whose task is to find what is wrong with it, not to approve it. Begin
       its instructions with \"Review this plan\". It checks by reading or with
       read-only commands, never by assuming: a claim about the code or the system that
       may be false, a step that can't be undone or has no way back, a rollback that
       wouldn't restore what its step changed, a step that depends on something the plan
       never established. It reports each finding with its evidence, worst first, and
       ends with a line \"Findings: N\", N the number of findings. Revise the plan with
       what holds up. Review once, and again only after a large revision.
"};

/// rabies: what the instructions of a plan's review begin with, so the review can be told
/// from the other subagents a plan has ([`review_of_latest_plan`]).
pub const REVIEW_OPENING: &str = "Review this plan";

/// rabies: the review a plan had before the user was asked to approve it, as the
/// conversation shows it: the user is told whether one ran, since the reminder to review
/// is the model's to follow.
#[derive(Debug, PartialEq)]
pub enum PlanReview {
    /// No review came back since the plan presented before this one.
    None,
    /// A review came back: on the model its call named, if it named one, with the number
    /// of findings its report ended with, if it gave one.
    By {
        model: Option<String>,
        findings: Option<usize>,
    },
}

/// rabies: the review behind the plan now presented: the latest review delegated since the
/// plan presented before it was answered ([`REVIEW_OPENING`]), counted only once its report
/// came back: in the delegate's result, or, from a subagent run in the background, in the
/// message that delivers its output ("Subagent ID completed: ...").
pub fn review_of_latest_plan(conversation: &Conversation) -> PlanReview {
    let mut asked: std::collections::HashMap<&str, Option<String>> = Default::default();
    let mut running: std::collections::HashMap<String, Option<String>> = Default::default();
    let mut plans: std::collections::HashSet<&str> = Default::default();
    let mut review = PlanReview::None;
    for content in conversation.messages().iter().flat_map(|m| &m.content) {
        match content {
            MessageContent::ToolRequest(request) => {
                let Ok(call) = &request.tool_call else {
                    continue;
                };
                if call.name == PRESENT_PLAN_TOOL_NAME {
                    plans.insert(request.id.as_str());
                    continue;
                }
                let arguments = call.arguments.as_ref();
                let text = |key: &str| {
                    arguments
                        .and_then(|args| args.get(key))
                        .and_then(Value::as_str)
                        .map(str::trim)
                };
                let reviews = call.name == "delegate"
                    && text("instructions").is_some_and(|instructions| {
                        instructions
                            .get(..REVIEW_OPENING.len())
                            .is_some_and(|opening| opening.eq_ignore_ascii_case(REVIEW_OPENING))
                    });
                if reviews {
                    let model = text("model").filter(|model| !model.is_empty());
                    asked.insert(request.id.as_str(), model.map(str::to_string));
                }
            }
            MessageContent::ToolResponse(response) => {
                // A plan answered: the next plan needs a review of its own.
                if plans.contains(response.id.as_str()) {
                    review = PlanReview::None;
                    running.clear();
                    continue;
                }
                let Some(model) = asked.get(response.id.as_str()) else {
                    continue;
                };
                let Ok(result) = &response.tool_result else {
                    continue;
                };
                if result.is_error == Some(true) {
                    continue;
                }
                // A subagent in the background reports in a message of its own.
                let subagent = result
                    .meta
                    .as_ref()
                    .and_then(|meta| meta.0.get("subagent_session_id"))
                    .and_then(Value::as_str);
                if let Some(subagent) = subagent {
                    running.insert(subagent.to_string(), model.clone());
                    continue;
                }
                let report: String = result
                    .content
                    .iter()
                    .filter_map(|block| block.as_text().map(|text| text.text.as_str()))
                    .collect::<Vec<_>>()
                    .join("\n");
                review = PlanReview::By {
                    model: model.clone(),
                    findings: findings(&report),
                };
            }
            MessageContent::Text(text) => {
                for (subagent, model) in &running {
                    let opening = format!("Subagent {subagent} completed: ");
                    if let Some(output) = text.text.strip_prefix(&opening) {
                        review = PlanReview::By {
                            model: model.clone(),
                            findings: findings(&report_text(output)),
                        };
                    }
                }
            }
            _ => {}
        }
    }
    review
}

/// A subagent's output as text: its final output's fields, which it hands over as JSON,
/// or the output as it is.
fn report_text(output: &str) -> String {
    match serde_json::from_str::<Value>(output) {
        Ok(Value::Object(fields)) => fields
            .values()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n"),
        Ok(Value::String(text)) => text,
        _ => output.to_string(),
    }
}

/// The number a review's report ends with, on its line "Findings: N".
fn findings(report: &str) -> Option<usize> {
    report.lines().rev().find_map(|line| {
        let line = line.trim().trim_matches(['*', '_', '`']);
        let (name, count) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("findings")
            .then(|| count.trim().trim_matches(['*', '_', '`', '.']).parse().ok())?
    })
}
const PLAN_MODE_END: &str = indoc! {"
    In plan mode, end every turn with a question for the user, an answer that changes
    nothing, or present_plan.
"};

/// What a subagent of a planning session hears instead of the steps: it has no plan to
/// present, so it does its part and reports.
const SUBAGENT_IN_PLAN_MODE: &str = indoc! {"

    The session that started you is planning. Do your task without changing anything,
    and report what you find.
"};

/// The reminder for a plan-mode turn: the steps of planning only where the user plans,
/// with the review step naming the reviewer's model when `RABIES_PLAN_REVIEW_MODEL` sets
/// one.
fn plan_mode_reminder(planner: bool) -> String {
    let mut reminder = PLAN_MODE_REMINDER.to_string();
    if !planner {
        reminder.push_str(SUBAGENT_IN_PLAN_MODE);
        return reminder;
    }
    reminder.push_str(PLAN_MODE_STEPS);
    reminder.push_str(REVIEW_STEP);
    if let Some(reviewer) = reviewer() {
        reminder.push_str(&format!(
            "   Start it with {reviewer}, so a second model reads the plan.\n"
        ));
    }
    reminder.push_str(indoc! {"
        4. Call present_plan with a complete plan: what will change, in which files, in
           what order, and how you will verify it.
    "});
    reminder.push_str(PLAN_MODE_END);
    reminder
}

/// The delegate arguments for the plan's reviewer, from `RABIES_PLAN_REVIEW_MODEL` and
/// `RABIES_PLAN_REVIEW_PROVIDER`; `None` when no model is set, and the reviewer runs on
/// the session's.
fn reviewer() -> Option<String> {
    let config = crate::config::Config::global();
    let setting = |key: &str| {
        config
            .get_param::<String>(key)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    let model = setting("GOOSE_PLAN_REVIEW_MODEL")?;
    Some(match setting("GOOSE_PLAN_REVIEW_PROVIDER") {
        Some(provider) => format!("provider \"{provider}\" and model \"{model}\""),
        None => format!("model \"{model}\""),
    })
}
/// Added while the user's last word on a plan was no: what they say next is about the plan.
const REVISING: &str = indoc! {"
    The user declined your last plan, and their latest message says what should change.
    Don't just reply to it: look into whatever it raises, revise the plan with it, and
    present the whole revised plan again with present_plan.
"};

/// Whether the plan presented last was declined, and no plan has been presented since.
fn revising(conversation: &Conversation) -> bool {
    let mut plan = None;
    let mut declined = false;
    for content in conversation.messages().iter().flat_map(|m| &m.content) {
        match content {
            MessageContent::ToolRequest(request)
                if request
                    .tool_call
                    .as_ref()
                    .is_ok_and(|call| call.name == PRESENT_PLAN_TOOL_NAME) =>
            {
                plan = Some(request.id.as_str());
                declined = false;
            }
            MessageContent::ToolResponse(response) if Some(response.id.as_str()) == plan => {
                declined = response.tool_result.as_ref().is_ok_and(|result| {
                    result.is_error == Some(true)
                        && result
                            .content
                            .iter()
                            .any(|block| block.as_text().is_some_and(|t| t.text == PLAN_DECLINED))
                });
            }
            _ => {}
        }
    }
    declined
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PresentPlanParams {
    /// The plan as markdown: what will change, in which files, in what order, and how
    /// the result will be verified.
    plan: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct AskParams {
    /// One to four questions. Each is asked on its own, in order.
    questions: Vec<AskQuestion>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct AskQuestion {
    /// The question, complete on its own: the user may see only it.
    question: String,
    /// Two to four answers to choose from when the answer is a choice, each with what it
    /// means. The user can always answer in their own words instead. Leave it out for an
    /// open question.
    #[serde(default)]
    options: Vec<AskOption>,
    /// True when more than one of the options can apply, so the user picks any of them;
    /// false, the default, when they pick one.
    #[serde(default, alias = "multiSelect")]
    multi_select: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct AskOption {
    /// The answer, in a few words.
    label: String,
    /// What choosing it means or leads to.
    #[serde(default)]
    description: Option<String>,
}

/// What came of one question.
enum Asked {
    Answer(String),
    Declined,
    /// The user stopped answering (Esc or Ctrl+C), so no more questions are asked.
    Stopped,
}

/// A form with one field, `answer`: a list of `question`'s options and "something
/// else" when it has options, so the CLI offers a list to pick from, or a line to type
/// the answer in when it has none.
fn ask_schema(question: &AskQuestion) -> Value {
    if question.options.is_empty() {
        return serde_json::json!({
            "type": "object",
            "properties": {"answer": {"type": "string", "description": "Type your answer"}},
        });
    }
    let mut choices: Vec<Value> = question
        .options
        .iter()
        .map(|option| {
            let title = match &option.description {
                Some(description) if !description.trim().is_empty() => {
                    format!("{}: {}", option.label, description.trim())
                }
                _ => option.label.clone(),
            };
            let mut choice = serde_json::json!({"const": option.label, "title": title});
            // rabies: a client that draws the label and what it means apart reads both.
            if let Some(description) = option.description.as_deref().map(str::trim) {
                if !description.is_empty() {
                    choice["description"] = serde_json::json!(description);
                }
            }
            choice
        })
        .collect();
    choices.push(serde_json::json!({
        "const": OWN_ANSWER,
        "title": "Something else (in my own words)",
    }));
    // rabies: a question where several options can apply takes a list of them.
    let answer = if question.multi_select {
        serde_json::json!({"type": "array", "items": {"anyOf": choices}})
    } else {
        serde_json::json!({"type": "string", "oneOf": choices})
    };
    // Required, so the list opens on the first option rather than on a "Skip"; Esc still
    // stops the questions.
    serde_json::json!({
        "type": "object",
        "properties": {"answer": answer},
        "required": ["answer"],
    })
}

/// The answers as the model reads them.
fn answers_text(answers: &[(String, String)], stopped: bool) -> String {
    let mut text = String::from("The user's answers:\n");
    for (n, (question, answer)) in answers.iter().enumerate() {
        text.push_str(&format!("\n{}. {question}\n   {answer}\n", n + 1));
    }
    if stopped {
        text.push_str(
            "\nThe user stopped answering here. Don't ask the rest again now: go on with \
             what you have and say what you assumed.",
        );
    } else if answers.iter().any(|(_, answer)| answer == "(no answer)") {
        text.push_str(
            "\nWhere there is no answer, nobody may be there to give one: decide, and say \
             what you assumed.",
        );
    }
    text
}

pub struct PlanClient {
    info: InitializeResult,
    context: PlatformExtensionContext,
}

impl PlanClient {
    pub fn new(context: PlatformExtensionContext) -> Result<Self> {
        let info = InitializeResult::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new(EXTENSION_NAME.to_string(), "1.0.0".to_string())
                    .with_title("Plan"),
            );
        Ok(Self { info, context })
    }

    fn present_plan_tool() -> Tool {
        let schema = serde_json::to_value(schema_for!(PresentPlanParams))
            .expect("PresentPlanParams schema serializes");
        Tool::new(
            PRESENT_PLAN_TOOL_NAME.to_string(),
            indoc! {"
                Present your plan to the user and ask to carry it out. Use this once you have
                investigated enough in plan mode. The user approves it, which ends plan mode so
                you can make the changes, or declines it, and you keep planning with their
                feedback.
            "}
            .to_string(),
            schema.as_object().unwrap().clone(),
        )
        .annotate(ToolAnnotations::from_raw(
            Some("Present plan".to_string()),
            Some(false),
            Some(false),
            Some(true),
            Some(false),
        ))
    }

    fn ask_tool() -> Tool {
        let schema =
            serde_json::to_value(schema_for!(AskParams)).expect("AskParams schema serializes");
        Tool::new(
            ASK_TOOL_NAME.to_string(),
            indoc! {"
                Ask the user and wait for their answers. Use it for a decision only they can
                make (a preference, a tradeoff, which approach) and for a fact only they
                have, before you plan or act on a guess. Ask
                one to four questions at once. Where the answer is a choice, give two to four
                options, each saying what it means; they can always answer in their own
                words. Set multi_select where more than one option can apply, and they pick
                any of them. Don't ask what you can find out by reading, searching or running
                a read-only command.
            "}
            .to_string(),
            schema.as_object().unwrap().clone(),
        )
        .annotate(ToolAnnotations::from_raw(
            Some("Ask the user".to_string()),
            Some(true),
            Some(false),
            Some(true),
            Some(false),
        ))
    }

    /// Asks each question as its own form, waiting for each answer.
    async fn ask(
        &self,
        ctx: &ToolCallContext,
        arguments: Option<JsonObject>,
    ) -> std::result::Result<String, String> {
        let params: AskParams =
            serde_json::from_value(Value::Object(arguments.unwrap_or_default()))
                .map_err(|error| format!("Invalid questions: {error}"))?;
        if params.questions.is_empty() {
            return Err("Ask at least one question.".to_string());
        }
        let request_id = ctx
            .tool_call_request_id
            .clone()
            .ok_or("ask_user needs a tool call id")?;
        let manager = self.context.session_manager.action_required();
        let mut answers = Vec::new();
        for question in params.questions.iter().take(4) {
            let asked = Self::ask_one(&manager, &ctx.session_id, &request_id, question).await?;
            let answer = match asked {
                Asked::Answer(answer) => answer,
                Asked::Declined => "(no answer)".to_string(),
                Asked::Stopped => return Ok(answers_text(&answers, true)),
            };
            answers.push((question.question.clone(), answer));
        }
        Ok(answers_text(&answers, false))
    }

    async fn ask_one(
        manager: &oi_kit_agent::action_required_manager::ActionRequiredManager,
        session_id: &str,
        request_id: &str,
        question: &AskQuestion,
    ) -> std::result::Result<Asked, String> {
        use oi_kit_agent::action_required_manager::ElicitationOutcome;
        let mut schema = ask_schema(question);
        // What was picked before the user chose to answer in their own words, where the
        // client asks for those words apart.
        let mut picked_before: Vec<String> = Vec::new();
        loop {
            let outcome = manager
                .request_and_wait(
                    session_id.to_string(),
                    request_id.to_string(),
                    question.question.clone(),
                    schema,
                    ASK_WAIT,
                )
                .await
                .map_err(|error| error.to_string())?;
            return Ok(match outcome {
                ElicitationOutcome::Accept(value) => {
                    // One answer, or several where any may be picked.
                    let mut picked: Vec<String> = match value.get("answer") {
                        Some(Value::Array(answers)) => answers
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::trim)
                            .filter(|answer| !answer.is_empty())
                            .map(str::to_string)
                            .collect(),
                        Some(Value::String(answer)) if !answer.trim().is_empty() => {
                            vec![answer.trim().to_string()]
                        }
                        _ => Vec::new(),
                    };
                    if let Some(at) = picked.iter().position(|answer| answer == OWN_ANSWER) {
                        picked.remove(at);
                        picked_before.extend(picked);
                        schema = ask_schema(&AskQuestion {
                            question: question.question.clone(),
                            options: Vec::new(),
                            multi_select: false,
                        });
                        continue;
                    }
                    picked_before.extend(picked);
                    if picked_before.is_empty() {
                        Asked::Answer("(skipped)".to_string())
                    } else {
                        Asked::Answer(picked_before.join("; "))
                    }
                }
                ElicitationOutcome::Decline => Asked::Declined,
                ElicitationOutcome::Cancel => Asked::Stopped,
            });
        }
    }

    fn enter_plan_tool() -> Tool {
        Tool::new(
            ENTER_PLAN_TOOL_NAME.to_string(),
            indoc! {"
                Ask the user to plan first before a change that is not simple: one that
                touches several files, needs a design decision, or leaves you guessing at
                what they want. In plan mode nothing may change until they approve a plan you
                present with present_plan. Skip this for small fixes, for research, and for
                tasks whose instructions leave nothing to plan.
            "}
            .to_string(),
            serde_json::json!({"type": "object", "properties": {}})
                .as_object()
                .cloned()
                .expect("the schema is an object"),
        )
        .annotate(ToolAnnotations::from_raw(
            Some("Enter plan mode".to_string()),
            Some(false),
            Some(false),
            Some(true),
            Some(false),
        ))
    }

    async fn session(&self, session_id: &str) -> Option<crate::session::Session> {
        let session = self
            .context
            .session_manager
            .get_session(session_id, false)
            .await
            .ok()?;
        Some(session)
    }

    /// Runs only after the user approved the call: leaves plan mode.
    async fn approve(
        &self,
        session_id: &str,
        arguments: Option<JsonObject>,
    ) -> Result<String, String> {
        let params: PresentPlanParams =
            serde_json::from_value(serde_json::Value::Object(arguments.unwrap_or_default()))
                .map_err(|e| format!("Invalid parameters: {e}"))?;
        if params.plan.trim().is_empty() {
            return Err("The plan is empty".to_string());
        }
        let session = self
            .session(session_id)
            .await
            .filter(|session| session.goose_mode == GooseMode::Plan)
            .ok_or("This session is not in plan mode")?;
        let state = PlanState::of(&session);
        let mode = state.return_mode();
        self.set_mode(session_id, mode).await?;
        Ok(
            match state.edited_plan.filter(|edited| edited != &params.plan) {
                Some(edited) => format!(
                    "The user approved the plan with edits. Carry out the plan as edited, not as \
                 you presented it. Plan mode is off; this session is now in {mode} mode.\n\n\
                 {edited}"
                ),
                None => format!(
                    "The user approved the plan. Plan mode is off; this session is now in {mode} \
                 mode. Carry out the plan."
                ),
            },
        )
    }

    /// Sets the session's mode and tells its provider, as every front end does when the
    /// mode changes.
    async fn set_mode(&self, session_id: &str, mode: GooseMode) -> Result<(), String> {
        if let Ok(provider) = self.context.provider_for_session(session_id).await {
            provider
                .update_mode(session_id, mode)
                .await
                .map_err(|e| format!("Provider rejected mode update: {e}"))?;
        }
        self.context
            .session_manager
            .update(session_id)
            .goose_mode(mode)
            .apply()
            .await
            .map_err(|e| format!("Failed to set the mode to {mode}: {e}"))
    }

    /// Runs only after the user approved the call: enters plan mode, remembering the
    /// mode to return to.
    async fn enter(&self, session_id: &str) -> Result<String, String> {
        let session = self
            .session(session_id)
            .await
            .ok_or("This session is not loaded")?;
        if session.goose_mode == GooseMode::Plan {
            return Err("This session is already in plan mode".to_string());
        }
        if session.session_type == SessionType::SubAgent {
            return Err(
                "A subagent cannot ask to plan; it inherits plan mode from its session".to_string(),
            );
        }
        let mode = session.goose_mode;
        self.context
            .session_manager
            .set_extension_state(
                session_id,
                &PlanState {
                    return_to: Some(mode),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| format!("Failed to remember the mode before plan mode: {e}"))?;
        self.set_mode(session_id, GooseMode::Plan).await?;
        Ok(format!(
            "The user agreed. Plan mode is on: nothing may change until they approve a plan. \
             Explore with read-only tools, then present the plan with present_plan; approving \
             it returns this session to {mode} mode."
        ))
    }
}

#[async_trait]
impl PlatformExtension for PlanClient {
    async fn list_tools(&self, session_id: &str) -> Result<Vec<Tool>, Error> {
        // Subagents inherit plan mode to stay read-only; only the top level plans.
        let Some(session) = self.session(session_id).await else {
            return Ok(Vec::new());
        };
        if session.session_type == SessionType::SubAgent {
            return Ok(Vec::new());
        }
        Ok(vec![
            if session.goose_mode == GooseMode::Plan {
                Self::present_plan_tool()
            } else {
                Self::enter_plan_tool()
            },
            Self::ask_tool(),
        ])
    }

    async fn call_tool(
        &self,
        ctx: &ToolCallContext,
        name: &str,
        arguments: Option<JsonObject>,
        _cancellation_token: CancellationToken,
    ) -> Result<CallToolResult, Error> {
        let result = match name {
            PRESENT_PLAN_TOOL_NAME => self.approve(&ctx.session_id, arguments).await,
            ENTER_PLAN_TOOL_NAME => self.enter(&ctx.session_id).await,
            ASK_TOOL_NAME => self.ask(ctx, arguments).await,
            _ => Err(format!("Unknown tool: {name}")),
        };
        Ok(match result {
            Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
            Err(error) => {
                CallToolResult::error(vec![ContentBlock::text(format!("Error: {error}"))])
            }
        })
    }

    fn get_info(&self) -> Option<&InitializeResult> {
        Some(&self.info)
    }

    async fn get_moim(&self, session_id: &str) -> Option<String> {
        let session = self.session(session_id).await?;
        if session.goose_mode != GooseMode::Plan {
            return None;
        }
        let mut reminder = plan_mode_reminder(session.session_type != SessionType::SubAgent);
        let conversation = self
            .context
            .session_manager
            .get_session(session_id, true)
            .await
            .ok()
            .and_then(|session| session.conversation);
        if conversation.as_ref().is_some_and(revising) {
            reminder.push('\n');
            reminder.push_str(REVISING);
        }
        Some(reminder)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionManager;
    use std::sync::Arc;

    fn delegated(
        id: &str,
        instructions: &str,
        model: Option<&str>,
    ) -> crate::conversation::message::Message {
        let mut arguments = serde_json::json!({"instructions": instructions});
        if let Some(model) = model {
            arguments["model"] = serde_json::json!(model);
        }
        crate::conversation::message::Message::assistant().with_tool_request(
            id,
            Ok(rmcp::model::CallToolRequestParams::new("delegate")
                .with_arguments(arguments.as_object().unwrap().clone())),
        )
    }

    fn reported(id: &str, text: &str, error: bool) -> crate::conversation::message::Message {
        let content = vec![rmcp::model::ContentBlock::text(text.to_string())];
        crate::conversation::message::Message::user().with_tool_response(
            id,
            Ok(if error {
                rmcp::model::CallToolResult::error(content)
            } else {
                rmcp::model::CallToolResult::success(content)
            }),
        )
    }

    fn presented(id: &str) -> crate::conversation::message::Message {
        crate::conversation::message::Message::assistant().with_tool_request(
            id,
            Ok(
                rmcp::model::CallToolRequestParams::new(PRESENT_PLAN_TOOL_NAME).with_arguments(
                    serde_json::json!({"plan": "1. x"})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
            ),
        )
    }

    #[test]
    fn the_approval_knows_whether_the_plan_was_reviewed_and_what_was_found() {
        let conversation = |messages: Vec<crate::conversation::message::Message>| {
            Conversation::new_unvalidated(messages)
        };
        // Research by a subagent is not a review.
        let researched = conversation(vec![
            delegated("r", "Find where the loader reads its config", None),
            reported("r", "config.rs", false),
            presented("p1"),
        ]);
        assert_eq!(review_of_latest_plan(&researched), PlanReview::None);

        let reviewed = conversation(vec![
            delegated("v", "Review this plan: 1. x", Some("reviewer-model")),
            reported(
                "v",
                "1. The rollback misses the cache.\n2. x is unverified.\n\n**Findings: 2**",
                false,
            ),
            presented("p1"),
        ]);
        assert_eq!(
            review_of_latest_plan(&reviewed),
            PlanReview::By {
                model: Some("reviewer-model".to_string()),
                findings: Some(2)
            }
        );

        // A review that failed did not run; one without a count ran all the same.
        let failed = conversation(vec![
            delegated("v", "review this plan", None),
            reported("v", "Error: the subagent could not start", true),
            presented("p1"),
        ]);
        assert_eq!(review_of_latest_plan(&failed), PlanReview::None);
        let uncounted = conversation(vec![
            delegated("v", "Review this plan", None),
            reported("v", "Looks sound.", false),
            presented("p1"),
        ]);
        assert_eq!(
            review_of_latest_plan(&uncounted),
            PlanReview::By {
                model: None,
                findings: None
            }
        );

        // A review run in the background reports in the message that delivers its output.
        let mut meta = rmcp::model::MetaObject::new();
        meta.0.insert(
            "subagent_session_id".to_string(),
            serde_json::json!("sub-1"),
        );
        let started = crate::conversation::message::Message::user().with_tool_response(
            "v",
            Ok(
                rmcp::model::CallToolResult::success(vec![rmcp::model::ContentBlock::text(
                    "Delegated to subagent sub-1".to_string(),
                )])
                .with_meta(Some(meta)),
            ),
        );
        let waiting = conversation(vec![
            delegated("v", "Review this plan:\n1. x", None),
            started.clone(),
            presented("p1"),
        ]);
        assert_eq!(review_of_latest_plan(&waiting), PlanReview::None);
        let delivered = crate::conversation::message::Message::user().with_text(
            r#"Subagent sub-1 completed: {"summary":"1. x is unverified.\n\nFindings: 1"}"#,
        );
        let background = conversation(vec![
            delegated("v", "Review this plan:\n1. x", None),
            started,
            delivered,
            presented("p1"),
        ]);
        assert_eq!(
            review_of_latest_plan(&background),
            PlanReview::By {
                model: None,
                findings: Some(1)
            }
        );

        // Once a plan is answered, the next one needs its own review.
        let revised = conversation(vec![
            delegated("v", "Review this plan", None),
            reported("v", "Findings: 0", false),
            presented("p1"),
            reported("p1", PLAN_DECLINED, true),
            presented("p2"),
        ]);
        assert_eq!(review_of_latest_plan(&revised), PlanReview::None);
    }
    use tempfile::TempDir;

    async fn fixture(
        mode: GooseMode,
        session_type: SessionType,
    ) -> Result<(TempDir, Arc<SessionManager>, PlanClient, String)> {
        let dir = TempDir::new()?;
        let sessions = Arc::new(SessionManager::new(dir.path().to_path_buf()));
        let session = sessions
            .create_session(
                dir.path().to_path_buf(),
                "s".to_string(),
                session_type,
                mode,
            )
            .await?;
        let client = PlanClient::new(PlatformExtensionContext {
            providers: Default::default(),
            session_manager: sessions.clone(),
            scheduler: None,
        })?;
        Ok((dir, sessions, client, session.id))
    }

    #[test]
    fn the_planner_is_told_to_have_its_plan_reviewed_and_a_subagent_to_report() {
        let _guard = env_lock::lock_env([
            ("GOOSE_PLAN_REVIEW_MODEL", None::<&str>),
            ("RABIES_PLAN_REVIEW_MODEL", None::<&str>),
            ("GOOSE_PLAN_REVIEW_PROVIDER", None::<&str>),
            ("RABIES_PLAN_REVIEW_PROVIDER", None::<&str>),
        ]);
        let planner = plan_mode_reminder(true);
        assert!(planner.contains("3. Before presenting, have the plan reviewed"));
        assert!(planner.contains("4. Call present_plan"));
        assert!(!planner.contains("second model"));
        let subagent = plan_mode_reminder(false);
        assert!(subagent.contains("report what you find"));
        assert!(!subagent.contains("present_plan"));
        assert!(!subagent.contains("reviewed"));
    }

    #[test]
    fn a_reviewer_model_is_named_in_the_review_step() {
        let _guard = env_lock::lock_env([
            ("GOOSE_PLAN_REVIEW_MODEL", Some("reviewer-model")),
            ("RABIES_PLAN_REVIEW_MODEL", None::<&str>),
            ("GOOSE_PLAN_REVIEW_PROVIDER", Some("openrouter")),
            ("RABIES_PLAN_REVIEW_PROVIDER", None::<&str>),
        ]);
        assert!(plan_mode_reminder(true).contains(
            "   Start it with provider \"openrouter\" and model \"reviewer-model\", so a second \
             model reads the plan.\n4. Call present_plan"
        ));
    }

    fn plan_args() -> Option<JsonObject> {
        serde_json::json!({"plan": "1. change x\n2. test it"})
            .as_object()
            .cloned()
    }

    #[tokio::test]
    async fn approving_returns_to_the_mode_before_planning() -> Result<()> {
        let (_dir, sessions, client, id) = fixture(GooseMode::Plan, SessionType::User).await?;
        sessions
            .set_extension_state(
                &id,
                &PlanState {
                    return_to: Some(GooseMode::SmartApprove),
                    ..Default::default()
                },
            )
            .await?;
        let names: Vec<String> = client
            .list_tools(&id)
            .await
            .unwrap()
            .iter()
            .map(|tool| tool.name.to_string())
            .collect();
        assert_eq!(names, [PRESENT_PLAN_TOOL_NAME, ASK_TOOL_NAME]);
        assert!(client.get_moim(&id).await.is_some());

        let text = client
            .approve(&id, plan_args())
            .await
            .map_err(anyhow::Error::msg)?;
        assert!(text.contains("smart_approve"), "{text}");
        let session = sessions.get_session(&id, false).await?;
        assert_eq!(session.goose_mode, GooseMode::SmartApprove);
        let tools = client.list_tools(&id).await.unwrap();
        let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_ref()).collect();
        assert_eq!(names, [ENTER_PLAN_TOOL_NAME, ASK_TOOL_NAME]);
        assert!(client.get_moim(&id).await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn without_a_record_approval_falls_back_to_approve_not_auto() -> Result<()> {
        let (_dir, sessions, client, id) = fixture(GooseMode::Plan, SessionType::User).await?;
        client
            .approve(&id, plan_args())
            .await
            .map_err(anyhow::Error::msg)?;
        let session = sessions.get_session(&id, false).await?;
        assert_eq!(session.goose_mode, GooseMode::Approve);
        Ok(())
    }

    #[tokio::test]
    async fn the_user_can_be_asked_in_every_mode_but_not_by_a_subagent() -> Result<()> {
        for mode in [GooseMode::Auto, GooseMode::Approve, GooseMode::Plan] {
            let (_dir, _sessions, client, id) = fixture(mode, SessionType::User).await?;
            let names: Vec<String> = client
                .list_tools(&id)
                .await
                .unwrap()
                .iter()
                .map(|tool| tool.name.to_string())
                .collect();
            assert!(
                names.iter().any(|name| name == ASK_TOOL_NAME),
                "{mode}: {names:?}"
            );
        }
        let (_dir, _sessions, client, id) = fixture(GooseMode::Auto, SessionType::SubAgent).await?;
        assert!(client.list_tools(&id).await.unwrap().is_empty());
        Ok(())
    }

    #[test]
    fn a_question_offers_its_options_and_the_users_own_words() {
        let question = AskQuestion {
            question: "Erase media-2tb-copy?".to_string(),
            options: vec![
                AskOption {
                    label: "Erase".to_string(),
                    description: Some("the test gets the whole drive".to_string()),
                },
                AskOption {
                    label: "Keep".to_string(),
                    description: None,
                },
            ],
            multi_select: false,
        };
        let schema = ask_schema(&question);
        let choices = schema["properties"]["answer"]["oneOf"].as_array().unwrap();
        assert_eq!(choices.len(), 3);
        assert_eq!(choices[0]["const"], "Erase");
        assert_eq!(choices[0]["title"], "Erase: the test gets the whole drive");
        assert_eq!(choices[1]["title"], "Keep");
        assert_eq!(choices[2]["const"], OWN_ANSWER);
        assert_eq!(choices[0]["description"], "the test gets the whole drive");
        assert!(choices[1].get("description").is_none());

        // Where several can apply, the answer is a list of them.
        let any: AskQuestion = serde_json::from_value(serde_json::json!({
            "question": "Which checks?",
            "options": [{"label": "SMART"}, {"label": "badblocks"}],
            "multiSelect": true,
        }))
        .unwrap();
        let schema = ask_schema(&any);
        let answer = &schema["properties"]["answer"];
        assert_eq!(answer["type"], "array");
        assert_eq!(answer["items"]["anyOf"].as_array().unwrap().len(), 3);

        let open = ask_schema(&AskQuestion {
            question: "Which host?".to_string(),
            options: Vec::new(),
            multi_select: false,
        });
        assert!(open["properties"]["answer"].get("oneOf").is_none());

        let text = answers_text(
            &[
                ("Erase?".to_string(), "Keep".to_string()),
                ("Which host?".to_string(), "(no answer)".to_string()),
            ],
            false,
        );
        assert!(text.contains("1. Erase?\n   Keep"), "{text}");
        assert!(text.contains("nobody may be there"), "{text}");
        assert!(answers_text(&[], true).contains("stopped answering"));
    }

    #[tokio::test]
    async fn subagents_stay_read_only_but_cannot_present() -> Result<()> {
        let (_dir, _sessions, client, id) = fixture(GooseMode::Plan, SessionType::SubAgent).await?;
        assert!(client.list_tools(&id).await.unwrap().is_empty());
        assert!(client.get_moim(&id).await.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn subagents_cannot_ask_to_plan_either() -> Result<()> {
        let (_dir, _sessions, client, id) = fixture(GooseMode::Auto, SessionType::SubAgent).await?;
        assert!(client.list_tools(&id).await.unwrap().is_empty());
        assert!(client.enter(&id).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn the_shell_may_read_the_network_whichever_mode_the_plan_returns_to() -> Result<()> {
        for back in [GooseMode::Auto, GooseMode::Approve, GooseMode::SmartApprove] {
            let (_dir, sessions, client, id) = fixture(GooseMode::Plan, SessionType::User).await?;
            sessions
                .set_extension_state(
                    &id,
                    &PlanState {
                        return_to: Some(back),
                        ..Default::default()
                    },
                )
                .await?;
            let reminder = client.get_moim(&id).await.unwrap();
            assert!(
                reminder.contains("it may use the network to read"),
                "{back}: {reminder}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_declined_plan_is_revised_until_another_is_presented() {
        use crate::conversation::message::Message;
        use rmcp::model::CallToolRequestParams;
        let present = |id: &str| {
            Message::assistant().with_tool_request(
                id,
                Ok(CallToolRequestParams::new(
                    PRESENT_PLAN_TOOL_NAME.to_string(),
                )),
            )
        };
        let answer = |id: &str, text: &str, error: bool| {
            let content = vec![ContentBlock::text(text)];
            Message::user().with_tool_response(
                id,
                Ok(if error {
                    CallToolResult::error(content)
                } else {
                    CallToolResult::success(content)
                }),
            )
        };
        let declined = vec![present("a"), answer("a", PLAN_DECLINED, true)];
        assert!(revising(&Conversation::new_unvalidated(declined.clone())));
        let mut again = declined.clone();
        again.push(present("b"));
        assert!(!revising(&Conversation::new_unvalidated(again)));
        let mut approved = declined;
        approved.extend([present("b"), answer("b", "approved", false)]);
        assert!(!revising(&Conversation::new_unvalidated(approved)));
        assert!(!revising(&Conversation::new_unvalidated(vec![])));
    }

    #[tokio::test]
    async fn outside_plan_mode_there_is_nothing_to_present() -> Result<()> {
        let (_dir, _sessions, client, id) = fixture(GooseMode::Auto, SessionType::User).await?;
        let tools = client.list_tools(&id).await.unwrap();
        let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_ref()).collect();
        assert_eq!(names, [ENTER_PLAN_TOOL_NAME, ASK_TOOL_NAME]);
        assert!(client.get_moim(&id).await.is_none());
        assert!(client.approve(&id, plan_args()).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn entering_plan_mode_remembers_where_to_return() -> Result<()> {
        let (_dir, sessions, client, id) =
            fixture(GooseMode::SmartApprove, SessionType::User).await?;
        let text = client.enter(&id).await.map_err(anyhow::Error::msg)?;
        assert!(text.contains("smart_approve"), "{text}");
        let session = sessions.get_session(&id, false).await?;
        assert_eq!(session.goose_mode, GooseMode::Plan);
        assert_eq!(
            PlanState::of(&session).return_mode(),
            GooseMode::SmartApprove
        );
        let tools = client.list_tools(&id).await.unwrap();
        assert_eq!(tools[0].name, PRESENT_PLAN_TOOL_NAME);
        assert!(client.get_moim(&id).await.is_some());
        assert!(client.enter(&id).await.is_err(), "already in plan mode");

        client
            .approve(&id, plan_args())
            .await
            .map_err(anyhow::Error::msg)?;
        let session = sessions.get_session(&id, false).await?;
        assert_eq!(session.goose_mode, GooseMode::SmartApprove);
        Ok(())
    }

    #[tokio::test]
    async fn an_edited_plan_is_the_one_carried_out() -> Result<()> {
        let (_dir, sessions, client, id) = fixture(GooseMode::Plan, SessionType::User).await?;
        sessions
            .set_extension_state(
                &id,
                &PlanState {
                    return_to: Some(GooseMode::Auto),
                    edited_plan: Some("1. change y instead".to_string()),
                },
            )
            .await?;
        let text = client
            .approve(&id, plan_args())
            .await
            .map_err(anyhow::Error::msg)?;
        assert!(text.contains("with edits"), "{text}");
        assert!(text.contains("change y instead"), "{text}");
        assert!(!text.contains("change x"), "{text}");
        let session = sessions.get_session(&id, false).await?;
        assert_eq!(session.goose_mode, GooseMode::Auto);
        Ok(())
    }

    #[tokio::test]
    async fn an_edited_plan_equal_to_the_one_presented_is_not_an_edit() -> Result<()> {
        let (_dir, sessions, client, id) = fixture(GooseMode::Plan, SessionType::User).await?;
        sessions
            .set_extension_state(
                &id,
                &PlanState {
                    return_to: None,
                    edited_plan: Some("1. change x\n2. test it".to_string()),
                },
            )
            .await?;
        let text = client
            .approve(&id, plan_args())
            .await
            .map_err(anyhow::Error::msg)?;
        assert!(text.starts_with("The user approved the plan."), "{text}");
        Ok(())
    }
}
