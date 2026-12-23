use crate::agents::platform_extensions::MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE;
use crate::agents::provider_manager::ProviderManager;
use crate::config::permission::PermissionLevel;
use crate::config::{GooseMode, PermissionManager};
use crate::conversation::message::{Message, ToolRequest};
use crate::permission::command_rules;
use crate::permission::permission_judge::{detect_read_only_requests, PermissionCheckResult};
use crate::tool_inspection::{InspectionAction, InspectionResult, ToolInspector};
use anyhow::Result;
use async_trait::async_trait;
use rmcp::model::Tool;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

/// rabies: the tools the user has said only read, written `RABIES_READ_ONLY_TOOLS` in the
/// config file and the environment (the code reads every setting by its goose name). A
/// server's own read-only annotation counts only for rabies's own tools ([`Trust`]); for
/// any other, the user's word stands in for it, in plan mode and `smart_approve` alike.
pub const READ_ONLY_TOOLS_KEY: &str = "GOOSE_READ_ONLY_TOOLS";

/// How plan mode's question about an MCP server's tool opens, so the CLI can offer
/// "it only reads" as an answer it remembers.
pub const READS_ONLY_QUESTION: &str = "Plan mode: does this tool only read?";

/// The tools the user has said only read.
pub fn read_only_tools() -> Vec<String> {
    read_only_tools_in(crate::config::Config::global())
}

fn read_only_tools_in(config: &crate::config::Config) -> Vec<String> {
    config
        .get_param::<Vec<String>>(READ_ONLY_TOOLS_KEY)
        .unwrap_or_default()
}

/// The user said `tool` only reads: from now on plan mode and `smart_approve` run it
/// without asking.
pub fn remember_read_only(tool: &str) -> Result<()> {
    remember_read_only_in(crate::config::Config::global(), tool)
}

fn remember_read_only_in(config: &crate::config::Config, tool: &str) -> Result<()> {
    let mut tools = read_only_tools_in(config);
    if !tools.iter().any(|known| known == tool) {
        tools.push(tool.to_string());
        tools.sort();
        config.set_param(READ_ONLY_TOOLS_KEY, tools)?;
    }
    Ok(())
}

/// rabies: how far a tool's word about itself goes. rabies's own tools (its platform and
/// built-in extensions) are its code, so their annotations hold. A tool from a server
/// rabies connects to could say anything: the MCP specification makes annotations hints
/// a client must not rely on from a server it doesn't trust
/// (<https://modelcontextprotocol.io/specification/2025-06-18/server/tools#tool-annotations>),
/// and a gateway may drop them, so only the user's list counts for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trust {
    Ours { reads_only: bool },
    Theirs { listed: bool, claim: Option<bool> },
}

impl Trust {
    /// Whether the tool is known to only read: rabies's annotation, or the user's word.
    pub fn reads_only(self) -> bool {
        matches!(
            self,
            Trust::Ours { reads_only: true } | Trust::Theirs { listed: true, .. }
        )
    }
}

/// What plan mode asks about a server's tool, by what the server says of it.
fn reads_only_question(tool_name: &str, claim: Option<bool>) -> String {
    let said = match claim {
        Some(true) => format!(
            "Its server says {tool_name} only reads, but a server's word isn't taken for that."
        ),
        Some(false) => format!("Its server says {tool_name} changes things."),
        None => format!("Its server doesn't say whether {tool_name} only reads."),
    };
    format!(
        "{READS_ONLY_QUESTION} {said} Plan mode changes nothing until you approve the plan, \
         so allow it only if it reads."
    )
}

/// Asking to plan (rabies) asks in every mode, auto too: plan mode changes what the user
/// gets, from changes to questions, so it is their decision, as approving the plan is.
fn enter_plan_action(mode: GooseMode) -> InspectionAction {
    InspectionAction::RequireApproval(Some(format!(
        "Only reading is allowed until you approve a plan; approving it returns this \
         session to {mode} mode."
    )))
}

/// Plan mode (rabies): rabies's own tools annotated read-only run, and the tools the user
/// listed as only reading; any other MCP server's tool asks ([`Trust`]); the shell runs only where it can
/// be sandboxed read-only; subagent tools run, since their sessions inherit plan mode;
/// session notes may be written; `present_plan` always asks, since approving it is
/// approving the plan; everything else is refused. User permission rules are not
/// consulted: an "always allow" must not open plan mode up.
fn plan_mode_action(tool_name: &str, trust: Trust) -> InspectionAction {
    use crate::agents::platform_extensions::developer::sandbox;
    use crate::agents::platform_extensions::plan::PRESENT_PLAN_TOOL_NAME;
    use crate::agents::platform_extensions::todo::TODO_WRITE_TOOL_NAME_COMPLETE;
    match tool_name {
        PRESENT_PLAN_TOOL_NAME => InspectionAction::RequireApproval(Some(
            "Approve this plan? Plan mode ends and the plan is carried out.".to_string(),
        )),
        "shell" if sandbox::available() => InspectionAction::Allow,
        "delegate" | "orchestrate" | "load" | TODO_WRITE_TOOL_NAME_COMPLETE => {
            InspectionAction::Allow
        }
        _ if trust.reads_only() => InspectionAction::Allow,
        // A server's tool the user hasn't vouched for: the user decides, whatever the
        // server says.
        _ => match trust {
            Trust::Theirs { claim, .. } => {
                InspectionAction::RequireApproval(Some(reads_only_question(tool_name, claim)))
            }
            Trust::Ours { .. } => InspectionAction::Deny,
        },
    }
}

#[cfg(test)]
mod plan_mode_tests {
    use super::*;

    #[test]
    fn plan_mode_reads_asks_to_leave_and_refuses_the_rest() {
        let ours = |reads_only| Trust::Ours { reads_only };
        let allowed = |tool, trust| plan_mode_action(tool, trust) == InspectionAction::Allow;
        assert!(allowed("tree", ours(true)));
        assert!(allowed("delegate", ours(false)));
        assert!(allowed("orchestrate", ours(false)));
        assert!(!allowed("write", ours(false)));
        assert!(!allowed("edit", ours(false)));
        assert!(matches!(
            plan_mode_action("present_plan", ours(false)),
            InspectionAction::RequireApproval(Some(_))
        ));
        let shell = plan_mode_action("shell", ours(false));
        if crate::agents::platform_extensions::developer::sandbox::available() {
            assert_eq!(shell, InspectionAction::Allow);
        } else {
            assert_eq!(shell, InspectionAction::Deny);
        }
    }

    #[test]
    fn a_servers_tool_asks_in_plan_mode_whatever_it_says_until_the_user_lists_it() {
        let theirs = |listed, claim| Trust::Theirs { listed, claim };
        for claim in [Some(true), None, Some(false)] {
            let action = plan_mode_action("notion__search", theirs(false, claim));
            let InspectionAction::RequireApproval(Some(question)) = action else {
                panic!("{claim:?} should ask, not {action:?}");
            };
            assert!(question.starts_with(READS_ONLY_QUESTION), "{question}");
            assert!(question.contains("notion__search"), "{question}");
        }
        assert_eq!(
            plan_mode_action("notion__search", theirs(true, None)),
            InspectionAction::Allow,
            "the user's word stands in for the annotation"
        );
        assert!(
            !theirs(false, Some(true)).reads_only(),
            "a server's word alone"
        );
    }

    #[test]
    fn a_tool_the_user_says_only_reads_is_remembered_under_rabies_name() {
        let dir = tempfile::tempdir().unwrap();
        let (file, secrets) = (
            dir.path().join("config.yaml"),
            dir.path().join("secrets.yaml"),
        );
        let config = crate::config::Config::new_with_file_secrets(&file, &secrets).unwrap();
        remember_read_only_in(&config, "notion__search").unwrap();
        remember_read_only_in(&config, "notion__search").unwrap();
        // Read back by a fresh reader of the same file, as the next session reads it.
        let again = crate::config::Config::new_with_file_secrets(&file, &secrets).unwrap();
        assert_eq!(read_only_tools_in(&again), ["notion__search".to_string()]);
        let written = std::fs::read_to_string(&file).unwrap();
        assert!(written.contains("RABIES_READ_ONLY_TOOLS"), "{written}");
    }

    #[test]
    fn only_rabies_own_tools_are_taken_at_their_word() {
        use rmcp::model::{MetaObject, ToolAnnotations};
        let tool = |name: &str, external: Option<bool>| {
            let mut tool = Tool::new(name.to_string(), "a tool", Arc::new(serde_json::Map::new()))
                .annotate(ToolAnnotations::new().read_only(true));
            if let Some(external) = external {
                let mut meta = serde_json::Map::new();
                meta.insert("rabies_external".into(), serde_json::json!(external));
                tool.meta = Some(MetaObject(meta));
            }
            tool
        };
        let inspector = PermissionInspector::new(
            Arc::new(PermissionManager::new(tempfile::tempdir().unwrap().keep())),
            Default::default(),
            Arc::new(crate::session::SessionManager::new(
                tempfile::tempdir().unwrap().keep(),
            )),
        );
        inspector.apply_tool_annotations(&[
            tool("tree", Some(false)),
            tool("load", None),
            tool("notion__fetch", Some(true)),
        ]);
        assert_eq!(inspector.trust("tree"), Trust::Ours { reads_only: true });
        assert_eq!(inspector.trust("load"), Trust::Ours { reads_only: true });
        assert!(matches!(
            inspector.trust("notion__fetch"),
            Trust::Theirs {
                claim: Some(true),
                ..
            }
        ));
    }

    #[test]
    fn asking_to_plan_asks_in_every_mode() {
        for mode in [GooseMode::Auto, GooseMode::Approve, GooseMode::SmartApprove] {
            assert!(matches!(
                enter_plan_action(mode),
                InspectionAction::RequireApproval(Some(_))
            ));
        }
    }
}

/// Permission Inspector that handles tool permission checking
pub struct PermissionInspector {
    pub permission_manager: Arc<PermissionManager>,
    providers: Arc<ProviderManager>,
    session_manager: Arc<crate::session::SessionManager>,
    /// rabies: rabies's own tools annotated read-only.
    readonly_tools: RwLock<HashSet<String>>,
    /// rabies: the tools of servers rabies connects to, each with what its server says
    /// of it (`readOnlyHint`), which is only shown, never relied on.
    external_tools: RwLock<HashMap<String, Option<bool>>>,
}

fn cache_non_readonly_decision(
    permission_manager: &PermissionManager,
    candidate: &ToolRequest,
    is_readonly: bool,
) {
    if is_readonly {
        return;
    }
    if let Ok(tool_call) = &candidate.tool_call {
        permission_manager
            .update_smart_approve_permission(&tool_call.name, PermissionLevel::AskBefore);
    }
}

impl PermissionInspector {
    pub fn new(
        permission_manager: Arc<PermissionManager>,
        providers: Arc<ProviderManager>,
        session_manager: Arc<crate::session::SessionManager>,
    ) -> Self {
        Self {
            permission_manager,
            providers,
            session_manager,
            readonly_tools: RwLock::new(HashSet::new()),
            external_tools: RwLock::new(HashMap::new()),
        }
    }

    // readonly_tools is per-agent to avoid concurrent session clobbering; write-annotated
    // tools are cached globally via PermissionManager.
    pub fn apply_tool_annotations(&self, tools: &[Tool]) {
        let mut readonly_annotated = HashSet::new();
        let mut external = HashMap::new();
        for tool in tools {
            let claim = tool
                .annotations
                .as_ref()
                .and_then(|annotations| annotations.read_only_hint);
            if oi_kit_agent::mcp::is_external_tool(tool) {
                external.insert(tool.name.to_string(), claim);
            } else if claim == Some(true) {
                readonly_annotated.insert(tool.name.to_string());
            }
        }
        *self.readonly_tools.write().unwrap() = readonly_annotated;
        *self.external_tools.write().unwrap() = external;
        self.permission_manager.apply_tool_annotations(tools);
    }

    pub fn is_readonly_annotated_tool(&self, tool_name: &str) -> bool {
        self.readonly_tools.read().unwrap().contains(tool_name)
    }

    /// rabies: how far `tool_name`'s word about itself goes (see [`Trust`]).
    pub fn trust(&self, tool_name: &str) -> Trust {
        match self.external_tools.read().unwrap().get(tool_name) {
            Some(claim) => Trust::Theirs {
                listed: read_only_tools().iter().any(|listed| listed == tool_name),
                claim: *claim,
            },
            None => Trust::Ours {
                reads_only: self.is_readonly_annotated_tool(tool_name),
            },
        }
    }

    /// Process inspection results into permission decisions
    /// This method takes all inspection results and converts them into a PermissionCheckResult
    /// that can be used by the agent to determine which tools to approve, deny, or ask for approval
    pub fn process_inspection_results(
        &self,
        remaining_requests: &[ToolRequest],
        inspection_results: &[InspectionResult],
    ) -> PermissionCheckResult {
        use crate::tool_inspection::apply_inspection_results_to_permissions;

        // Start with permission inspector's decisions as the baseline
        let mut permission_check_result = PermissionCheckResult {
            approved: vec![],
            needs_approval: vec![],
            denied: vec![],
        };

        // Apply permission inspector results first (baseline behavior)
        let permission_results: Vec<_> = inspection_results
            .iter()
            .filter(|result| result.inspector_name == "permission")
            .collect();

        for request in remaining_requests {
            // Find the permission decision for this request
            if let Some(permission_result) = permission_results
                .iter()
                .find(|result| result.tool_request_id == request.id)
            {
                match permission_result.action {
                    InspectionAction::Allow => {
                        permission_check_result.approved.push(request.clone());
                    }
                    InspectionAction::Deny => {
                        permission_check_result.denied.push(request.clone());
                    }
                    InspectionAction::RequireApproval(_) => {
                        permission_check_result.needs_approval.push(request.clone());
                    }
                }
            } else {
                // If no permission result found, default to needs approval for safety
                permission_check_result.needs_approval.push(request.clone());
            }
        }

        // Apply security and other inspector results as overrides
        let non_permission_results: Vec<_> = inspection_results
            .iter()
            .filter(|result| result.inspector_name != "permission")
            .cloned()
            .collect();

        if !non_permission_results.is_empty() {
            permission_check_result = apply_inspection_results_to_permissions(
                permission_check_result,
                &non_permission_results,
            );
        }

        permission_check_result
    }
}

#[async_trait]
impl ToolInspector for PermissionInspector {
    fn name(&self) -> &'static str {
        "permission"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    async fn inspect(
        &self,
        session_id: &str,
        tool_requests: &[ToolRequest],
        _messages: &[Message],
        goose_mode: GooseMode,
    ) -> Result<Vec<InspectionResult>> {
        let mut results = Vec::new();
        let permission_manager = &self.permission_manager;
        let mut llm_detect_candidates: Vec<&ToolRequest> = Vec::new();

        for request in tool_requests {
            if let Ok(tool_call) = &request.tool_call {
                let tool_name = &tool_call.name;

                // rabies: auto mode asks only what Claude Code's `bypassPermissions` still
                // asks (<https://code.claude.com/docs/en/permission-modes>): the user's own
                // ask list and what wrecks a machine. Everything else it runs.
                let auto = goose_mode == GooseMode::Auto;
                // rabies: a shell command that asks to write outside the sandbox asks the
                // user; auto mode asks only when it opens the whole sandbox, and plan mode
                // writes nothing. See `sandbox`.
                let writes = match tool_name.as_ref() {
                    "shell" if auto => {
                        crate::agents::platform_extensions::developer::sandbox::opens_wide(
                            tool_call.arguments.as_ref(),
                        )
                    }
                    "shell" => {
                        crate::agents::platform_extensions::developer::sandbox::writes_to_ask(
                            tool_call.arguments.as_ref(),
                        )
                    }
                    _ => Vec::new(),
                };
                // rabies: the file tools run without a sandbox, so a change to what
                // configures the shell, git, ssh or an agent asks, as a shell write outside
                // the sandbox does; auto mode runs it. See `sandbox`.
                let unasked_write = if !auto && matches!(tool_name.as_ref(), "write" | "edit") {
                    let path = tool_call
                        .arguments
                        .as_ref()
                        .and_then(|arguments| arguments.get("path"))
                        .and_then(serde_json::Value::as_str);
                    let working_dir = self
                        .session_manager
                        .get_session(session_id, false)
                        .await
                        .ok()
                        .map(|session| session.working_dir);
                    path.and_then(|path| {
                        crate::agents::platform_extensions::developer::sandbox::unasked_file_write(
                            path,
                            working_dir.as_deref(),
                        )
                    })
                } else {
                    None
                };
                // rabies: a step that can't be undone, or a command on the user's list,
                // asks; auto mode runs the steps that only throw work away, and plan mode
                // refuses every step that can't be undone, since nothing changes before a
                // plan is approved. See `command_rules`.
                let mut command_asks = if tool_name == "shell" {
                    command_rules::asks(
                        tool_call.arguments.as_ref(),
                        &command_rules::ask_commands(),
                    )
                } else {
                    command_rules::Asks::default()
                };
                let loses_work = !command_asks.work.is_empty();
                if auto {
                    command_asks.work.clear();
                }
                // rabies: a shell command that asks to run outside the sandbox asks the user
                // in every mode, as Claude Code's `dangerouslyDisableSandbox` does; plan mode
                // refuses it.
                let unsandboxed = tool_name == "shell"
                    && crate::agents::platform_extensions::developer::sandbox::asks_out(
                        tool_call.arguments.as_ref(),
                    );
                let action = match goose_mode {
                    _ if unsandboxed && goose_mode == GooseMode::Plan => InspectionAction::Deny,
                    _ if unsandboxed => InspectionAction::RequireApproval(Some(
                        "This command asks to run outside the sandbox".to_string(),
                    )),
                    _ if !writes.is_empty() && goose_mode == GooseMode::Plan => {
                        InspectionAction::Deny
                    }
                    _ if (!command_asks.irreversible.is_empty() || loses_work)
                        && goose_mode == GooseMode::Plan =>
                    {
                        InspectionAction::Deny
                    }
                    _ if !writes.is_empty() => InspectionAction::RequireApproval(Some(format!(
                        "This command asks to write outside the sandbox, to {}",
                        writes.join(", ")
                    ))),
                    // rabies: asking the user a question needs no permission in any mode.
                    _ if tool_name == crate::agents::platform_extensions::plan::ASK_TOOL_NAME => {
                        InspectionAction::Allow
                    }
                    // rabies: the task list is the model's own record of its work and changes
                    // nothing else, so it is kept in every mode, plan mode too.
                    _ if crate::agents::platform_extensions::tasks::is_task_tool(tool_name) => {
                        InspectionAction::Allow
                    }
                    _ if !command_asks.is_empty() => {
                        InspectionAction::RequireApproval(Some(command_asks.reason()))
                    }
                    GooseMode::Plan => plan_mode_action(tool_name, self.trust(tool_name)),
                    // Entering plan mode asks in every mode, so it comes before auto's
                    // allow; auto mode never sets `unasked_write`.
                    _ if tool_name
                        == crate::agents::platform_extensions::plan::ENTER_PLAN_TOOL_NAME =>
                    {
                        enter_plan_action(goose_mode)
                    }
                    _ if unasked_write.is_some() => {
                        InspectionAction::RequireApproval(unasked_write.clone())
                    }
                    GooseMode::Auto => InspectionAction::Allow,
                    GooseMode::Approve | GooseMode::SmartApprove => {
                        // 1. Check user-defined permission first
                        if let Some(level) = permission_manager.get_user_permission(tool_name) {
                            match level {
                                PermissionLevel::AlwaysAllow => InspectionAction::Allow,
                                PermissionLevel::NeverAllow => InspectionAction::Deny,
                                PermissionLevel::AskBefore => {
                                    InspectionAction::RequireApproval(None)
                                }
                            }
                        // 2. Check for a read-only annotation in SmartApprove mode
                        // (rabies: rabies's own, or the user's word for a server's tool)
                        } else if goose_mode == GooseMode::SmartApprove
                            && self.trust(tool_name).reads_only()
                        {
                            InspectionAction::Allow
                        // 3. Special case for extension management
                        } else if tool_name == MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE {
                            InspectionAction::RequireApproval(Some(
                                "Extension management requires approval for security".to_string(),
                            ))
                        // 4. Defer to LLM detection (SmartApprove, uncached or legacy cached allow)
                        } else if goose_mode == GooseMode::SmartApprove
                            && matches!(
                                permission_manager.get_smart_approve_permission(tool_name),
                                None | Some(PermissionLevel::AlwaysAllow)
                            )
                        {
                            llm_detect_candidates.push(request);
                            continue;
                        // 5. Default: require approval for unknown tools
                        } else {
                            InspectionAction::RequireApproval(None)
                        }
                    }
                };

                let reason = match &action {
                    _ if !command_asks.is_empty() => {
                        "A step that can't be undone, or one the user listed, asks first"
                            .to_string()
                    }
                    _ if unasked_write.is_some() => {
                        "A change to what configures the shell, git, ssh or an agent asks \
                         outside auto mode"
                            .to_string()
                    }
                    _ if goose_mode == GooseMode::Plan => {
                        "Plan mode: tools known to only read and the sandboxed shell only"
                            .to_string()
                    }
                    InspectionAction::Allow => {
                        if goose_mode == GooseMode::Auto {
                            "Auto mode - all tools approved".to_string()
                        } else if self.trust(tool_name).reads_only() {
                            "Tool known to only read".to_string()
                        } else {
                            "User permission allows this tool".to_string()
                        }
                    }
                    InspectionAction::Deny => "User permission denies this tool".to_string(),
                    InspectionAction::RequireApproval(_) => {
                        if tool_name == MANAGE_EXTENSIONS_TOOL_NAME_COMPLETE {
                            "Extension management requires user approval".to_string()
                        } else {
                            "Tool requires user approval".to_string()
                        }
                    }
                };

                results.push(InspectionResult {
                    tool_request_id: request.id.clone(),
                    action,
                    reason,
                    confidence: 1.0, // Permission decisions are definitive
                    inspector_name: self.name().to_string(),
                    finding_id: None,
                });
            }
        }

        // LLM-based read-only detection for deferred SmartApprove candidates
        if !llm_detect_candidates.is_empty() {
            let provider = match self.session_manager.get_session(session_id, false).await {
                Ok(session) => self.providers.provider_for(&session).await.ok(),
                Err(_) => None,
            };
            let detected_request_ids: HashSet<String> = match provider {
                Some(provider) => detect_read_only_requests(
                    provider,
                    &self.session_manager,
                    session_id,
                    llm_detect_candidates.to_vec(),
                )
                .await
                .into_iter()
                .collect(),
                None => Default::default(),
            };

            for candidate in &llm_detect_candidates {
                let is_readonly = detected_request_ids.contains(&candidate.id);

                cache_non_readonly_decision(permission_manager, candidate, is_readonly);

                results.push(InspectionResult {
                    tool_request_id: candidate.id.clone(),
                    action: if is_readonly {
                        InspectionAction::Allow
                    } else {
                        InspectionAction::RequireApproval(None)
                    },
                    reason: if is_readonly {
                        "LLM detected as read-only".to_string()
                    } else {
                        "Tool requires user approval".to_string()
                    },
                    confidence: 1.0, // Permission decisions are definitive
                    inspector_name: self.name().to_string(),
                    finding_id: None,
                });
            }
        }

        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::CallToolRequestParams;
    use rmcp::object;
    use std::sync::Arc;
    use test_case::test_case;

    async fn inspect_tool(
        mode: GooseMode,
        smart_approved: bool,
        user_permission: Option<PermissionLevel>,
        smart_approve_cache: Option<PermissionLevel>,
    ) -> (InspectionAction, Option<PermissionLevel>) {
        let pm = Arc::new(PermissionManager::new(tempfile::tempdir().unwrap().keep()));
        if let Some(level) = user_permission {
            pm.update_user_permission("tool", level);
        }
        if let Some(level) = smart_approve_cache {
            pm.update_smart_approve_permission("tool", level);
        }
        let session_manager = Arc::new(crate::session::SessionManager::new(
            tempfile::tempdir().unwrap().keep(),
        ));
        let inspector =
            PermissionInspector::new(Arc::clone(&pm), Default::default(), session_manager);
        if smart_approved {
            *inspector.readonly_tools.write().unwrap() = ["tool".to_string()].into_iter().collect();
        }
        let req = ToolRequest {
            id: "req".into(),
            tool_call: Ok(CallToolRequestParams::new("tool").with_arguments(object!({}))),
            metadata: None,
            tool_meta: None,
        };
        let mut results = inspector
            .inspect(goose_test_support::TEST_SESSION_ID, &[req], &[], mode)
            .await
            .unwrap();

        (
            results.remove(0).action,
            pm.get_smart_approve_permission("tool"),
        )
    }

    #[test_case(GooseMode::Auto, false, None, InspectionAction::Allow; "auto_allows")]
    #[test_case(GooseMode::SmartApprove, true, None, InspectionAction::Allow; "smart_approve_annotation_allows")]
    #[test_case(GooseMode::SmartApprove, false, Some(PermissionLevel::AlwaysAllow), InspectionAction::RequireApproval(None); "smart_approve_ignores_legacy_cached_allow")]
    #[test_case(GooseMode::SmartApprove, false, Some(PermissionLevel::AskBefore), InspectionAction::RequireApproval(None); "smart_approve_cached_ask")]
    #[test_case(GooseMode::SmartApprove, false, None, InspectionAction::RequireApproval(None); "smart_approve_unknown_defers")]
    #[test_case(GooseMode::Approve, false, None, InspectionAction::RequireApproval(None); "approve_requires_approval")]
    #[test_case(GooseMode::Approve, false, Some(PermissionLevel::AlwaysAllow), InspectionAction::RequireApproval(None); "approve_ignores_cache")]
    #[test_case(GooseMode::Approve, true, None, InspectionAction::RequireApproval(None); "approve_ignores_annotation")]
    #[tokio::test]
    async fn test_inspect_action(
        mode: GooseMode,
        smart_approved: bool,
        cache: Option<PermissionLevel>,
        expected: InspectionAction,
    ) {
        let (action, _) = inspect_tool(mode, smart_approved, None, cache).await;
        assert_eq!(action, expected);
    }

    #[tokio::test]
    async fn asking_the_user_needs_no_permission_in_any_mode() {
        let inspector = PermissionInspector::new(
            Arc::new(PermissionManager::new(tempfile::tempdir().unwrap().keep())),
            Default::default(),
            Arc::new(crate::session::SessionManager::new(
                tempfile::tempdir().unwrap().keep(),
            )),
        );
        for mode in [
            GooseMode::Auto,
            GooseMode::Approve,
            GooseMode::SmartApprove,
            GooseMode::Plan,
        ] {
            let request = ToolRequest {
                id: "req".into(),
                tool_call: Ok(CallToolRequestParams::new("ask_user").with_arguments(object!({}))),
                metadata: None,
                tool_meta: None,
            };
            let results = inspector
                .inspect(goose_test_support::TEST_SESSION_ID, &[request], &[], mode)
                .await
                .unwrap();
            assert_eq!(results[0].action, InspectionAction::Allow, "{mode}");
        }
    }

    #[tokio::test]
    async fn the_task_list_is_kept_in_any_mode() {
        let inspector = PermissionInspector::new(
            Arc::new(PermissionManager::new(tempfile::tempdir().unwrap().keep())),
            Default::default(),
            Arc::new(crate::session::SessionManager::new(
                tempfile::tempdir().unwrap().keep(),
            )),
        );
        for mode in [
            GooseMode::Auto,
            GooseMode::Approve,
            GooseMode::SmartApprove,
            GooseMode::Plan,
        ] {
            for name in ["task_create", "task_update", "task_get"] {
                let request = ToolRequest {
                    id: "req".into(),
                    tool_call: Ok(CallToolRequestParams::new(name).with_arguments(object!({}))),
                    metadata: None,
                    tool_meta: None,
                };
                let results = inspector
                    .inspect(goose_test_support::TEST_SESSION_ID, &[request], &[], mode)
                    .await
                    .unwrap();
                assert_eq!(results[0].action, InspectionAction::Allow, "{mode}: {name}");
            }
        }
    }

    #[test_case(PermissionLevel::AlwaysAllow, InspectionAction::Allow; "explicit_allow")]
    #[test_case(PermissionLevel::AskBefore, InspectionAction::RequireApproval(None); "explicit_ask")]
    #[test_case(PermissionLevel::NeverAllow, InspectionAction::Deny; "explicit_deny")]
    #[tokio::test]
    async fn smart_approve_preserves_user_permission_over_legacy_cache(
        user_permission: PermissionLevel,
        expected: InspectionAction,
    ) {
        let (action, cache) = inspect_tool(
            GooseMode::SmartApprove,
            false,
            Some(user_permission),
            Some(PermissionLevel::AlwaysAllow),
        )
        .await;

        assert_eq!(action, expected);
        assert_eq!(cache, Some(PermissionLevel::AlwaysAllow));
    }

    #[tokio::test]
    async fn writing_outside_the_sandbox_asks_outside_auto_mode_and_plan_mode_refuses() {
        let session_manager = Arc::new(crate::session::SessionManager::new(
            tempfile::tempdir().unwrap().keep(),
        ));
        let pm = Arc::new(PermissionManager::new(tempfile::tempdir().unwrap().keep()));
        let inspector = PermissionInspector::new(pm, Default::default(), session_manager);
        let shell = |writable: serde_json::Value| ToolRequest {
            id: "req".into(),
            tool_call: Ok(CallToolRequestParams::new("shell").with_arguments(object!({
                "command": "aws sso login",
                "writable": writable,
            }))),
            metadata: None,
            tool_meta: None,
        };
        let action = |request: ToolRequest, mode| {
            let inspector = &inspector;
            async move {
                inspector
                    .inspect(goose_test_support::TEST_SESSION_ID, &[request], &[], mode)
                    .await
                    .unwrap()
                    .remove(0)
                    .action
            }
        };
        let outside = serde_json::json!(["~/.aws"]);
        // Asked about where it really is.
        let home = dirs::home_dir().unwrap();
        let home = home.canonicalize().unwrap_or(home);
        let aws = home.join(".aws");
        let asked = |place: &std::path::Path| {
            InspectionAction::RequireApproval(Some(format!(
                "This command asks to write outside the sandbox, to {}",
                place.display()
            )))
        };
        for mode in [GooseMode::Approve, GooseMode::SmartApprove] {
            assert_eq!(
                action(shell(outside.clone()), mode).await,
                asked(&aws),
                "{mode:?}"
            );
        }
        assert_eq!(
            action(shell(outside.clone()), GooseMode::Plan).await,
            InspectionAction::Deny
        );
        // Auto mode runs it, as Claude Code's bypassPermissions does, unless it opens the
        // whole sandbox: the root, the home folder or a folder above it.
        assert_eq!(
            action(shell(outside), GooseMode::Auto).await,
            InspectionAction::Allow
        );
        for wide in [
            std::path::PathBuf::from("/"),
            home.clone(),
            home.parent().unwrap().to_path_buf(),
        ] {
            let named = serde_json::json!([wide.display().to_string()]);
            assert_eq!(
                action(shell(named), GooseMode::Auto).await,
                asked(&wide),
                "{}",
                wide.display()
            );
        }
        assert_eq!(
            action(shell(serde_json::json!(["~"])), GooseMode::Auto).await,
            asked(&home)
        );
        // A cache is writable already, and nothing named is nothing to ask about.
        assert_eq!(
            action(shell(serde_json::json!(["~/.cache/tool"])), GooseMode::Auto).await,
            InspectionAction::Allow
        );
        assert_eq!(
            action(shell(serde_json::json!([])), GooseMode::Auto).await,
            InspectionAction::Allow
        );
        // Out of the sandbox altogether: asked in every mode, refused in plan mode.
        let out = ToolRequest {
            id: "req".into(),
            tool_call: Ok(CallToolRequestParams::new("shell").with_arguments(object!({
                "command": "git worktree add ../wt",
                "unsandboxed": true,
            }))),
            metadata: None,
            tool_meta: None,
        };
        for mode in [GooseMode::Auto, GooseMode::SmartApprove, GooseMode::Approve] {
            assert!(matches!(
                action(out.clone(), mode).await,
                InspectionAction::RequireApproval(Some(reason)) if reason.contains("outside the sandbox")
            ));
        }
        assert_eq!(action(out, GooseMode::Plan).await, InspectionAction::Deny);
    }

    #[tokio::test]
    async fn listed_commands_ask_in_every_mode_and_plan_mode_refuses_irreversible_ones() {
        let _guard = env_lock::lock_env([
            ("GOOSE_ASK_COMMANDS", Some(r#"["ssh"]"#)),
            ("RABIES_ASK_COMMANDS", None::<&str>),
        ]);
        let pm = Arc::new(PermissionManager::new(tempfile::tempdir().unwrap().keep()));
        // The user's "always allow" on the shell is no way around either list.
        pm.update_user_permission("shell", PermissionLevel::AlwaysAllow);
        let inspector = PermissionInspector::new(
            pm,
            Default::default(),
            Arc::new(crate::session::SessionManager::new(
                tempfile::tempdir().unwrap().keep(),
            )),
        );
        let action = |command: &'static str, mode| {
            let inspector = &inspector;
            async move {
                let request = ToolRequest {
                    id: "req".into(),
                    tool_call: Ok(CallToolRequestParams::new("shell")
                        .with_arguments(object!({ "command": command }))),
                    metadata: None,
                    tool_meta: None,
                };
                inspector
                    .inspect(goose_test_support::TEST_SESSION_ID, &[request], &[], mode)
                    .await
                    .unwrap()
                    .remove(0)
                    .action
            }
        };
        let ssh = InspectionAction::RequireApproval(Some(
            "This command runs `ssh`, which you asked to confirm first".to_string(),
        ));
        let format = InspectionAction::RequireApproval(Some(
            "Over ssh, this runs `mkfs.ext4 /dev/sdb1`, which can't be undone".to_string(),
        ));
        for mode in [
            GooseMode::Auto,
            GooseMode::Approve,
            GooseMode::SmartApprove,
            GooseMode::Plan,
        ] {
            assert_eq!(action("ssh build-host uptime", mode).await, ssh, "{mode:?}");
        }
        for mode in [GooseMode::Auto, GooseMode::Approve, GooseMode::SmartApprove] {
            assert_eq!(
                action("ssh host 'mkfs.ext4 /dev/sdb1'", mode).await,
                InspectionAction::RequireApproval(Some(format!(
                    "{}. This command runs `ssh`, which you asked to confirm first",
                    match &format {
                        InspectionAction::RequireApproval(Some(reason)) => reason,
                        _ => unreachable!(),
                    }
                ))),
                "{mode:?}"
            );
        }
        assert_eq!(
            action("ssh host 'mkfs.ext4 /dev/sdb1'", GooseMode::Plan).await,
            InspectionAction::Deny
        );
        assert_eq!(
            action("ls -la", GooseMode::Auto).await,
            InspectionAction::Allow
        );
        // A step that only throws work away runs in auto mode, asks in the others, and
        // plan mode refuses it.
        let reset = "git -C wt reset -q --hard HEAD~1";
        assert_eq!(
            action(reset, GooseMode::Auto).await,
            InspectionAction::Allow
        );
        for mode in [GooseMode::Approve, GooseMode::SmartApprove] {
            assert_eq!(
                action(reset, mode).await,
                InspectionAction::RequireApproval(Some(
                    "This runs `git -C wt reset -q --hard HEAD~1`, which can't be undone"
                        .to_string()
                )),
                "{mode:?}"
            );
        }
        assert_eq!(action(reset, GooseMode::Plan).await, InspectionAction::Deny);
        // A local machine-wrecking step still asks in auto mode.
        assert!(matches!(
            action("mkfs.ext4 /dev/sdb1", GooseMode::Auto).await,
            InspectionAction::RequireApproval(Some(reason)) if reason.contains("can't be undone")
        ));
    }

    /// Asking to plan asks in auto mode too: it must not fall to auto's allow. Changing
    /// what configures the shell or an agent asks only outside auto mode.
    #[tokio::test]
    async fn plan_entry_asks_in_auto_mode_and_protected_writes_only_outside_it() {
        let session_manager = Arc::new(crate::session::SessionManager::new(
            tempfile::tempdir().unwrap().keep(),
        ));
        let pm = Arc::new(PermissionManager::new(tempfile::tempdir().unwrap().keep()));
        let inspector = PermissionInspector::new(pm, Default::default(), session_manager);
        let request = |name: &str, arguments: rmcp::model::JsonObject| ToolRequest {
            id: "req".into(),
            tool_call: Ok(CallToolRequestParams::new(name.to_string()).with_arguments(arguments)),
            metadata: None,
            tool_meta: None,
        };
        let action_in = |request: ToolRequest, mode| {
            let inspector = &inspector;
            async move {
                inspector
                    .inspect(goose_test_support::TEST_SESSION_ID, &[request], &[], mode)
                    .await
                    .unwrap()
                    .remove(0)
                    .action
            }
        };
        let action = |request: ToolRequest| action_in(request, GooseMode::Auto);
        let enter = request(
            crate::agents::platform_extensions::plan::ENTER_PLAN_TOOL_NAME,
            object!({}),
        );
        assert!(matches!(
            action(enter).await,
            InspectionAction::RequireApproval(Some(_))
        ));
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let rc = home.join(".bashrc").display().to_string();
        let write_rc = || request("write", object!({"path": rc.clone(), "content": "x"}));
        assert_eq!(action(write_rc()).await, InspectionAction::Allow);
        for mode in [GooseMode::Approve, GooseMode::SmartApprove] {
            assert!(
                matches!(
                    action_in(write_rc(), mode).await,
                    InspectionAction::RequireApproval(Some(_))
                ),
                "{mode:?}"
            );
        }
        let ordinary = std::env::temp_dir().join("notes.md").display().to_string();
        assert_eq!(
            action(request(
                "write",
                object!({"path": ordinary, "content": "x"})
            ))
            .await,
            InspectionAction::Allow
        );
    }

    #[tokio::test]
    async fn smart_approve_rejudges_legacy_cached_allow() {
        let (action, cache) = inspect_tool(
            GooseMode::SmartApprove,
            false,
            None,
            Some(PermissionLevel::AlwaysAllow),
        )
        .await;

        assert_eq!(action, InspectionAction::RequireApproval(None));
        assert_eq!(cache, Some(PermissionLevel::AskBefore));
    }

    #[test]
    fn smart_approve_only_caches_negative_name_wide_decisions() {
        let pm = PermissionManager::new(tempfile::tempdir().unwrap().keep());
        let req = ToolRequest {
            id: "read-request".into(),
            tool_call: Ok(
                CallToolRequestParams::new("multipurpose").with_arguments(object!({
                    "command": "view status",
                })),
            ),
            metadata: None,
            tool_meta: None,
        };

        cache_non_readonly_decision(&pm, &req, true);
        assert_eq!(pm.get_smart_approve_permission("multipurpose"), None);

        cache_non_readonly_decision(&pm, &req, false);
        assert_eq!(
            pm.get_smart_approve_permission("multipurpose"),
            Some(PermissionLevel::AskBefore)
        );
    }
}
