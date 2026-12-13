//! Plan mode (rabies). While a session is in `GooseMode::Plan`, every turn carries a
//! reminder that only reading is allowed, and `present_plan` is the way out. The
//! permission inspector makes `present_plan` always ask: approving the call is
//! approving the plan, and the session goes back to the mode it was in before
//! planning, or to `approve` when that is unknown, never silently to `auto`.

use crate::agents::extension::PlatformExtensionContext;
use crate::agents::platform_extensions::PlatformExtension;
use crate::agents::tool_execution::ToolCallContext;
use crate::config::GooseMode;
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
use tokio_util::sync::CancellationToken;

pub static EXTENSION_NAME: &str = "plan";
pub const PRESENT_PLAN_TOOL_NAME: &str = "present_plan";
/// What the model hears when the user declines a plan: revise it, don't stop.
pub const PLAN_DECLINED: &str = "The user did not approve this plan. Plan mode is still on, \
    so nothing may change yet. Revise the plan using what the user says next, then present it \
    again with present_plan.";

const PLAN_MODE_REMINDER: &str = indoc! {"
    Plan mode is on: this session is read-only. Read files, search, and run shell
    commands that only look (they run in a sandbox that refuses writes and network).
    Subagents you start are read-only too. Do not try to change anything.

    If the task changes nothing (a question, research, a review), just do it and answer;
    research may use subagents and the web tools. If it would change something, call
    present_plan once you understand it, with a complete plan: what will change, in which
    files, in what order, and how you will verify it. The user approves it or asks for
    changes; only after approval may anything be modified.
"};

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

    async fn in_plan_mode(&self, session_id: &str) -> Option<crate::session::Session> {
        let session = self
            .context
            .session_manager
            .get_session(session_id, false)
            .await
            .ok()?;
        (session.goose_mode == GooseMode::Plan).then_some(session)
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
            .in_plan_mode(session_id)
            .await
            .ok_or("This session is not in plan mode")?;
        let mode = PlanState::of(&session).return_mode();
        self.context
            .session_manager
            .update(session_id)
            .goose_mode(mode)
            .apply()
            .await
            .map_err(|e| format!("Failed to leave plan mode: {e}"))?;
        Ok(format!(
            "The user approved the plan. Plan mode is off; this session is now in {mode} \
             mode. Carry out the plan."
        ))
    }
}

#[async_trait]
impl PlatformExtension for PlanClient {
    async fn list_tools(&self, session_id: &str) -> Result<Vec<Tool>, Error> {
        // Subagents inherit plan mode to stay read-only; only the top level presents.
        Ok(match self.in_plan_mode(session_id).await {
            Some(session) if session.session_type != SessionType::SubAgent => {
                vec![Self::present_plan_tool()]
            }
            _ => Vec::new(),
        })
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
        self.in_plan_mode(session_id)
            .await
            .map(|_| PLAN_MODE_REMINDER.to_string())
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
        assert!(client.list_tools(&id).await.unwrap().is_empty());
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
    async fn outside_plan_mode_there_is_nothing_to_present() -> Result<()> {
        let (_dir, _sessions, client, id) = fixture(GooseMode::Auto, SessionType::User).await?;
        assert!(client.list_tools(&id).await.unwrap().is_empty());
        assert!(client.approve(&id, plan_args()).await.is_err());
        Ok(())
    }
}
