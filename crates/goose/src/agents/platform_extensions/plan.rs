//! Plan mode (rabies). While a session is in `GooseMode::Plan`, every turn carries a
//! reminder that only reading is allowed, and `present_plan` is the way out. The
//! permission inspector makes `present_plan` always ask: approving the call is
//! approving the plan, and the session goes back to the mode it was in before
//! planning, or to `approve` when that is unknown, never silently to `auto`.
//! `enter_plan_mode` is the way in when the model would rather plan a change than make
//! it; it asks too, in every mode, since plan mode is the user's decision.

use crate::agents::extension::PlatformExtensionContext;
use crate::agents::platform_extensions::PlatformExtension;
use crate::agents::tool_execution::ToolCallContext;
use crate::config::GooseMode;
use crate::conversation::message::MessageContent;
use crate::conversation::Conversation;
use crate::session::extension_data::PlanState;
use crate::session::{Session, SessionManager, SessionType};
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
use tokio_util::sync::CancellationToken;

pub static EXTENSION_NAME: &str = "plan";
pub const PRESENT_PLAN_TOOL_NAME: &str = "present_plan";
pub const ENTER_PLAN_TOOL_NAME: &str = "enter_plan_mode";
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
    search, and run shell commands that only look. {shell} Read web pages with
    web_fetch, and search with web_search when you have it. Subagents you start are
    read-only too.

    If the task changes nothing (a question, research, a review), do it and answer.
    If it would change something, plan it before presenting anything:
    1. Explore until you understand it: the code the change touches and what calls it,
       and the specs, issues and pages it rests on. Check what you assume by reading or
       running read-only commands rather than guessing.
    2. Where what the user wants is unclear, ask, and end the turn with the question.
    3. Call present_plan with a complete plan: what will change, in which files, in
       what order, and how you will verify it.
    In plan mode, end every turn with a question for the user, an answer that changes
    nothing, or present_plan.
"};
const SHELL_OFFLINE: &str = "The shell runs in a sandbox that refuses writes and the network.";
const SHELL_ONLINE: &str = "The shell runs in a sandbox that refuses writes; it may use \
    the network to read, never to send anything that changes something elsewhere (no POST, \
    push, upload, comment or message).";
/// Added while the user's last word on a plan was no: what they say next is about the plan.
const REVISING: &str = indoc! {"
    The user declined your last plan, and their latest message says what should change.
    Don't just reply to it: look into whatever it raises, revise the plan with it, and
    present the whole revised plan again with present_plan.
"};

/// Whether plan mode's shell may use the network: only when approving the plan returns to
/// auto mode, where the shell has the network anyway, so plan mode only takes writing
/// away. A subagent goes by the session that started it, the one that presents the plan.
pub async fn shell_network(sessions: &SessionManager, session: &Session) -> bool {
    let mut top = session.clone();
    // Subagents don't start subagents of their own; the bound is only a guard.
    for _ in 0..4 {
        let Some(parent) = top.parent_session_id.clone() else {
            break;
        };
        match sessions.get_session(&parent, false).await {
            Ok(session) => top = session,
            Err(_) => break,
        }
    }
    PlanState::of(&top).return_mode() == GooseMode::Auto
}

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
        Ok(vec![if session.goose_mode == GooseMode::Plan {
            Self::present_plan_tool()
        } else {
            Self::enter_plan_tool()
        }])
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
        let shell = if shell_network(&self.context.session_manager, &session).await {
            SHELL_ONLINE
        } else {
            SHELL_OFFLINE
        };
        let mut reminder = PLAN_MODE_REMINDER.replace("{shell}", shell);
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
        assert_eq!(client.list_tools(&id).await.unwrap().len(), 1);
        assert!(client.get_moim(&id).await.is_some());

        let text = client
            .approve(&id, plan_args())
            .await
            .map_err(anyhow::Error::msg)?;
        assert!(text.contains("smart_approve"), "{text}");
        let session = sessions.get_session(&id, false).await?;
        assert_eq!(session.goose_mode, GooseMode::SmartApprove);
        let tools = client.list_tools(&id).await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, ENTER_PLAN_TOOL_NAME);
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
    async fn the_shell_reaches_the_network_only_on_the_way_back_to_auto() -> Result<()> {
        let (_dir, sessions, client, id) = fixture(GooseMode::Plan, SessionType::User).await?;
        let reminder = client.get_moim(&id).await.unwrap();
        assert!(reminder.contains(SHELL_OFFLINE), "{reminder}");
        sessions
            .set_extension_state(
                &id,
                &PlanState {
                    return_to: Some(GooseMode::Auto),
                    ..Default::default()
                },
            )
            .await?;
        let reminder = client.get_moim(&id).await.unwrap();
        assert!(reminder.contains(SHELL_ONLINE), "{reminder}");

        let child = sessions
            .create_session(
                _dir.path().to_path_buf(),
                "sub".to_string(),
                SessionType::SubAgent,
                GooseMode::Plan,
            )
            .await?;
        sessions
            .update(&child.id)
            .parent_session_id(Some(id.clone()))
            .apply()
            .await?;
        let child = sessions.get_session(&child.id, false).await?;
        assert!(
            shell_network(&sessions, &child).await,
            "a subagent goes by its parent"
        );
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
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, ENTER_PLAN_TOOL_NAME);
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
