use std::collections::HashSet;

use anyhow::Result;
use async_trait::async_trait;
use oi_kit_agent::tool_approval::{ApprovalDecision, ToolApproval};

use crate::agents::tool_execution::DECLINED_RESPONSE;
use crate::config::permission::PermissionLevel;
use crate::config::GooseMode;

/// What the model hears when plan mode refuses a tool, so it does not mistake the
/// refusal for the user declining.
const PLAN_MODE_REFUSAL: &str = "Plan mode is read-only, so this tool was not run. Keep \
    investigating with read-only tools, then call present_plan; once the user approves the \
    plan, you can make changes.";
use crate::conversation::message::ToolRequest;
use crate::conversation::Conversation;
use crate::permission::Permission;
use crate::session::Session;
use crate::tool_inspection::{
    get_security_finding_id_from_results, InspectionAction, InspectionResult, ToolInspectionManager,
};

pub struct GooseToolApproval<'a> {
    tool_inspection_manager: &'a ToolInspectionManager,
}

impl<'a> GooseToolApproval<'a> {
    pub fn new(tool_inspection_manager: &'a ToolInspectionManager) -> Self {
        Self {
            tool_inspection_manager,
        }
    }
}

#[async_trait]
impl ToolApproval<Session> for GooseToolApproval<'_> {
    fn declined_message(&self, request: &ToolRequest) -> Option<String> {
        use crate::agents::platform_extensions::plan;
        let call = request.tool_call.as_ref().ok()?;
        match call.name.as_ref() {
            plan::PRESENT_PLAN_TOOL_NAME => Some(plan::PLAN_DECLINED.to_string()),
            plan::ENTER_PLAN_TOOL_NAME => Some(plan::PLAN_ENTRY_DECLINED.to_string()),
            _ => None,
        }
    }

    async fn check(
        &self,
        session: &Session,
        conversation: &Conversation,
        requests: &[&ToolRequest],
    ) -> Result<Vec<ApprovalDecision>> {
        let to_inspect: Vec<ToolRequest> =
            requests.iter().map(|request| (*request).clone()).collect();
        if to_inspect.is_empty() {
            return Ok(requests.iter().map(|_| ApprovalDecision::Allow).collect());
        }

        let inspection_results = self
            .tool_inspection_manager
            .inspect_tools(
                &session.id,
                &to_inspect,
                conversation.messages(),
                session.goose_mode,
            )
            .await?;
        let Some(check) = self
            .tool_inspection_manager
            .process_inspection_results_with_permission_inspector(&to_inspect, &inspection_results)
        else {
            return Ok(requests.iter().map(|_| ApprovalDecision::Allow).collect());
        };
        let denied: HashSet<&str> = check
            .denied
            .iter()
            .map(|request| request.id.as_str())
            .collect();
        let needs_approval: HashSet<&str> = check
            .needs_approval
            .iter()
            .map(|request| request.id.as_str())
            .collect();

        Ok(requests
            .iter()
            .map(|request| {
                if denied.contains(request.id.as_str()) {
                    let reason = if session.goose_mode == GooseMode::Plan {
                        PLAN_MODE_REFUSAL
                    } else {
                        DECLINED_RESPONSE
                    };
                    return ApprovalDecision::Deny {
                        reason: reason.to_string(),
                    };
                }
                if !needs_approval.contains(request.id.as_str()) {
                    return ApprovalDecision::Allow;
                }
                let prompt = approval_prompt(&request.id, &inspection_results);
                if let Some(finding_id) =
                    get_security_finding_id_from_results(&request.id, &inspection_results)
                {
                    tracing::info!(
                        monotonic_counter.goose.prompt_injection_user_decisions = 1,
                        security.event_type = "approval_request",
                        security.finding_id = %finding_id,
                        tool.request_id = %request.id,
                        "security finding: approval requested"
                    );
                }
                ApprovalDecision::Ask { prompt }
            })
            .collect())
    }

    async fn on_confirmation(
        &self,
        session: &Session,
        request: &ToolRequest,
        permission: &Permission,
    ) -> Result<()> {
        // rabies: plan mode asks about a server's tool only whether it reads, so "always"
        // there puts it on the user's read-only list, not among the tools always allowed
        // (which would let it change things in the other modes too).
        if session.goose_mode == crate::config::GooseMode::Plan
            && *permission == Permission::AlwaysAllow
        {
            if let Ok(tool_call) = &request.tool_call {
                crate::permission::permission_inspector::remember_read_only(&tool_call.name)?;
            }
            return Ok(());
        }
        let level = match permission {
            Permission::AlwaysAllow => PermissionLevel::AlwaysAllow,
            Permission::AlwaysDeny => PermissionLevel::NeverAllow,
            _ => return Ok(()),
        };
        let Ok(tool_call) = &request.tool_call else {
            return Ok(());
        };
        self.tool_inspection_manager
            .update_permission_manager(&tool_call.name, level)
            .await;
        Ok(())
    }
}

/// rabies: the question for a call, from whichever inspector gave one, not only the first
/// to look at it: another inspector (egress, for one) can look at the same call first and
/// give none.
fn approval_prompt(request_id: &str, results: &[InspectionResult]) -> Option<String> {
    results
        .iter()
        .filter(|result| result.tool_request_id == request_id)
        .find_map(|result| match &result.action {
            InspectionAction::RequireApproval(Some(message)) => Some(message.clone()),
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(request: &str, action: InspectionAction) -> InspectionResult {
        InspectionResult {
            tool_request_id: request.to_string(),
            action,
            reason: String::new(),
            confidence: 1.0,
            inspector_name: "test".to_string(),
            finding_id: None,
        }
    }

    #[test]
    fn the_question_comes_from_whichever_inspector_asked() {
        let results = [
            result(
                "other",
                InspectionAction::RequireApproval(Some("not this".into())),
            ),
            result("req", InspectionAction::Allow),
            result("req", InspectionAction::RequireApproval(None)),
            result("req", InspectionAction::RequireApproval(Some("why".into()))),
        ];
        assert_eq!(approval_prompt("req", &results).as_deref(), Some("why"));
        assert_eq!(approval_prompt("none", &results), None);
    }
}
