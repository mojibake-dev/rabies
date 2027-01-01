use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};

use oi_kit_agent::tool_call_state::pending_tool_requests;
use rmcp::model::{CallToolResult, ContentBlock, ErrorData};

use crate::agents::state_machine::ops_toolcalling::{advertised_working_dir, tool_span};
use crate::agents::state_machine::{messages_since_kickoff, ConversationEffect, GooseEffect};
use crate::agents::tool_snapshot::ToolSnapshot;
use crate::conversation::message::{Message, MessageContent, ToolRequest, ToolResponse};
use crate::hooks::claude::ClaudeHooks;
use crate::hooks::{HookChainOutcome, HookContext, HookDenial, HookEvent, HookManager};
use crate::session::Session;
use oi_kit_agent::final_output::FINAL_OUTPUT_TOOL_NAME;

pub(crate) async fn fire_pre_tool_hooks(
    hook_manager: &HookManager,
    tool_snapshot: &StdMutex<Option<Arc<ToolSnapshot>>>,
    session: &Session,
    effects: &[GooseEffect],
) -> Option<Message> {
    let working_dir = advertised_working_dir(tool_snapshot, session);
    let answered: HashSet<&str> = appended_messages(effects)
        .flat_map(Message::get_tool_response_ids)
        .collect();
    let checks = appended_messages(effects)
        .flat_map(|message| {
            message
                .content
                .iter()
                .filter_map(MessageContent::as_tool_request)
        })
        .filter(|request| {
            !request.was_executed_externally() && !answered.contains(request.id.as_str())
        })
        .map(|request| {
            let working_dir = &working_dir;
            async move {
                let tool_call = request.tool_call.as_ref().ok()?;
                if tool_call.name == FINAL_OUTPUT_TOOL_NAME {
                    return None;
                }
                let denial =
                    check_pre_tool_hooks(hook_manager, &session.id, working_dir, request).await?;
                tool_span(&tool_call.name, &request.id, &session.id)
                    .record("error.type", denial.error_type);
                Some((request, denial))
            }
        });
    let mut denials = Message::user();
    for (request, denial) in futures::future::join_all(checks)
        .await
        .into_iter()
        .flatten()
    {
        denials.add_tool_response_with_metadata(
            request.id.clone(),
            Ok(CallToolResult::error(vec![ContentBlock::text(
                denial.message,
            )])),
            request.metadata.as_ref(),
        );
    }
    (!denials.content.is_empty()).then_some(denials)
}

/// rabies: Claude Code's PostToolUse hooks for the calls these effects answer, and its
/// PostToolUseFailure hooks for those that failed, before the answers are kept: what the
/// hooks tell the model joins the tool's result, as Claude Code shows it beside the
/// result.
pub(crate) async fn fire_claude_post_tool_hooks(
    tool_snapshot: &StdMutex<Option<Arc<ToolSnapshot>>>,
    session: &Session,
    effects: &mut [GooseEffect],
) {
    let working_dir = advertised_working_dir(tool_snapshot, session);
    let Some(hooks) = ClaudeHooks::load(&working_dir) else {
        return;
    };
    let turn = session
        .conversation
        .as_ref()
        .and_then(|conversation| messages_since_kickoff(conversation).ok())
        .unwrap_or_default();
    let pending = pending_tool_requests(turn)
        .map(|request| (request.id.as_str(), request))
        .collect::<HashMap<_, _>>();
    for effect in effects.iter_mut() {
        let GooseEffect::Conversation(ConversationEffect::AppendMessage(message)) = effect else {
            continue;
        };
        for content in message.content.iter_mut() {
            let text = content.as_tool_response_text().unwrap_or_default();
            let MessageContent::ToolResponse(response) = content else {
                continue;
            };
            let Some(Ok(call)) = pending
                .get(response.id.as_str())
                .map(|request| request.tool_call.as_ref())
            else {
                continue;
            };
            if call.name == FINAL_OUTPUT_TOOL_NAME {
                continue;
            }
            let arguments = call
                .arguments
                .clone()
                .map(serde_json::Value::Object)
                .unwrap_or_else(|| serde_json::json!({}));
            let result = match &mut response.tool_result {
                Ok(result) => result,
                // A call that threw has no result to add to; its hooks still run.
                Err(error) => {
                    hooks
                        .post_tool_use_failure(
                            &session.id,
                            &call.name,
                            &response.id,
                            &arguments,
                            &error.message,
                            None,
                        )
                        .await;
                    continue;
                }
            };
            let structured = result.structured_content.as_ref();
            let streams = crate::hooks::claude::tool_response(&call.name, &text, structured);
            let (event, said) = if result.is_error == Some(true) {
                // Claude Code's text for a failed Bash call: `Exit code N`, then the output.
                let error = match structured.and_then(|output| output["exit_code"].as_i64()) {
                    Some(code) => format!("Exit code {code}\n{text}"),
                    None => text.clone(),
                };
                let streams = streams.get("stdout").is_some().then_some(streams);
                let said = hooks
                    .post_tool_use_failure(
                        &session.id,
                        &call.name,
                        &response.id,
                        &arguments,
                        &error,
                        streams,
                    )
                    .await;
                ("PostToolUseFailure", said)
            } else {
                let said = hooks
                    .post_tool_use(&session.id, &call.name, &response.id, &arguments, streams)
                    .await;
                ("PostToolUse", said)
            };
            for said in said {
                result
                    .content
                    .push(ContentBlock::text(format!("{event} hook: {said}")));
            }
        }
    }
}

pub(crate) async fn fire_post_tool_hooks(
    hook_manager: &HookManager,
    tool_snapshot: &StdMutex<Option<Arc<ToolSnapshot>>>,
    session: &Session,
    effects: &[GooseEffect],
) {
    let working_dir = advertised_working_dir(tool_snapshot, session);
    let turn = session
        .conversation
        .as_ref()
        .and_then(|conversation| messages_since_kickoff(conversation).ok())
        .unwrap_or_default();
    let pending = pending_tool_requests(turn)
        .map(|request| (request.id.as_str(), request))
        .collect::<HashMap<_, _>>();
    let hooks = appended_messages(effects)
        .flat_map(|message| {
            message
                .content
                .iter()
                .filter_map(MessageContent::as_tool_response)
        })
        .filter_map(|response| {
            let &request = pending.get(response.id.as_str())?;
            Some(emit_post_tool_hooks(
                hook_manager,
                &session.id,
                &working_dir,
                request,
                response,
            ))
        });
    futures::future::join_all(hooks).await;
}

fn appended_messages(effects: &[GooseEffect]) -> impl Iterator<Item = &Message> {
    effects.iter().filter_map(|effect| match effect {
        GooseEffect::Conversation(ConversationEffect::AppendMessage(message)) => Some(message),
        _ => None,
    })
}

async fn check_pre_tool_hooks(
    hook_manager: &HookManager,
    session_id: &str,
    working_dir: &Path,
    request: &ToolRequest,
) -> Option<HookDenial> {
    let tool_call = request.tool_call.as_ref().ok()?;
    let tool_input = tool_call
        .arguments
        .as_ref()
        .map(|arguments| serde_json::Value::Object(arguments.clone()));
    let outcome = if hook_manager.has_hooks(HookEvent::PreToolUse) {
        let context = HookContext::new(HookEvent::PreToolUse, session_id)
            .with_tool(tool_call.name.to_string(), tool_input.clone())
            .with_tool_call_id(&request.id)
            .with_working_dir(working_dir.to_string_lossy().to_string());
        hook_manager
            .emit_blocking_with_outcome(HookEvent::PreToolUse, context)
            .await
    } else {
        HookChainOutcome::allow(false)
    };

    // Emitted before the denial returns, so an observer sees the denial
    // before the model receives the refusal. Best effort, like every other
    // hook emission: a subscriber that fails or is absent changes nothing.
    emit_pre_tool_use_result(
        hook_manager,
        session_id,
        working_dir,
        &request.id,
        &tool_call.name,
        tool_input.as_ref(),
        &outcome,
    )
    .await;

    if let Some(denial) = outcome.denial() {
        return Some(denial);
    }
    // rabies: Claude Code's own PreToolUse hooks, as Claude Code runs them.
    if let Some(hooks) = ClaudeHooks::load(working_dir) {
        let arguments = tool_input.clone().unwrap_or_else(|| serde_json::json!({}));
        if let Some(reason) = hooks
            .pre_tool_use(session_id, &tool_call.name, &request.id, &arguments)
            .await
        {
            return Some(HookDenial {
                message: format!("A PreToolUse hook refused this call: {reason}"),
                error_type: "hook_denied",
            });
        }
    }
    emit_extended_pre_hooks(
        hook_manager,
        &tool_call.name,
        tool_input.as_ref(),
        session_id,
        working_dir,
    )
    .await;
    None
}

/// Observation-only record of what the `PreToolUse` chain decided. Carries
/// no veto: the decision has already been made by the time this runs.
async fn emit_pre_tool_use_result(
    hook_manager: &HookManager,
    session_id: &str,
    working_dir: &Path,
    tool_call_id: &str,
    tool_name: &str,
    tool_input: Option<&serde_json::Value>,
    outcome: &HookChainOutcome,
) {
    if !hook_manager.has_hooks(HookEvent::PreToolUseResult) {
        return;
    }
    let context = HookContext::new(HookEvent::PreToolUseResult, session_id)
        .with_tool(tool_name.to_string(), tool_input.cloned())
        .with_tool_call_id(tool_call_id)
        .with_working_dir(working_dir.to_string_lossy().to_string())
        .with_pre_tool_use_outcome(outcome);
    hook_manager.emit_pre_tool_use_result(context).await;
}

async fn emit_extended_pre_hooks(
    hook_manager: &HookManager,
    tool_name: &str,
    tool_input: Option<&serde_json::Value>,
    session_id: &str,
    working_dir: &Path,
) {
    let (event, matcher) = match categorize_tool(tool_name) {
        ToolCategory::Shell => (
            HookEvent::BeforeShellExecution,
            tool_input.and_then(|input| string_argument(input, &["command"])),
        ),
        ToolCategory::Read => (
            HookEvent::BeforeReadFile,
            tool_input.and_then(|input| string_argument(input, &["path", "file", "file_path"])),
        ),
        ToolCategory::Write | ToolCategory::Other => return,
    };
    if let Some(matcher) = matcher {
        emit_with_matcher(
            hook_manager,
            event,
            session_id,
            working_dir,
            matcher,
            tool_name,
            tool_input.cloned(),
        )
        .await;
    }
}

async fn emit_post_tool_hooks(
    hook_manager: &HookManager,
    session_id: &str,
    working_dir: &Path,
    request: &ToolRequest,
    response: &ToolResponse,
) {
    let Ok(tool_call) = &request.tool_call else {
        return;
    };
    if tool_call.name == FINAL_OUTPUT_TOOL_NAME {
        return;
    }
    let tool_input = tool_call
        .arguments
        .as_ref()
        .map(|arguments| serde_json::Value::Object(arguments.clone()));
    let event = emit_post_tool_use(
        hook_manager,
        session_id,
        &working_dir.to_string_lossy(),
        &tool_call.name,
        &request.id,
        tool_input.as_ref(),
        &response.tool_result,
    )
    .await;
    if event == HookEvent::PostToolUse {
        emit_extended_post_hooks(
            hook_manager,
            &tool_call.name,
            tool_input.as_ref(),
            session_id,
            working_dir,
        )
        .await;
    }
}

async fn emit_extended_post_hooks(
    hook_manager: &HookManager,
    tool_name: &str,
    tool_input: Option<&serde_json::Value>,
    session_id: &str,
    working_dir: &Path,
) {
    let (event, matcher) = match categorize_tool(tool_name) {
        ToolCategory::Shell => (
            HookEvent::AfterShellExecution,
            tool_input.and_then(|input| string_argument(input, &["command"])),
        ),
        ToolCategory::Write => (
            HookEvent::AfterFileEdit,
            tool_input.and_then(|input| string_argument(input, &["path", "file", "file_path"])),
        ),
        ToolCategory::Read | ToolCategory::Other => return,
    };
    if let Some(matcher) = matcher {
        emit_with_matcher(
            hook_manager,
            event,
            session_id,
            working_dir,
            matcher,
            tool_name,
            tool_input.cloned(),
        )
        .await;
    }
}

/// Emits the post-tool event for a finished call and reports which one fired.
///
/// Which event fires is policy: a result flagged `is_error` counts as a failure,
/// as does a transport error.
async fn emit_post_tool_use(
    hook_manager: &HookManager,
    session_id: &str,
    working_dir: &str,
    tool_name: &str,
    tool_call_id: &str,
    tool_input: Option<&serde_json::Value>,
    result: &std::result::Result<CallToolResult, ErrorData>,
) -> HookEvent {
    let event = match result {
        Ok(result) if result.is_error != Some(true) => HookEvent::PostToolUse,
        _ => HookEvent::PostToolUseFailure,
    };
    if hook_manager.has_hooks(event) {
        let mut context = HookContext::new(event, session_id)
            .with_tool(tool_name.to_string(), tool_input.cloned())
            .with_tool_call_id(tool_call_id)
            .with_working_dir(working_dir.to_string());
        if let Ok(result) = result {
            if let Ok(output) = serde_json::to_value(result) {
                context = context.with_tool_output(output);
            }
        }
        if event == HookEvent::PostToolUseFailure {
            context = context.with_error(failure_message(result));
        }
        hook_manager.emit(event, context).await;
    }
    event
}

fn failure_message(result: &std::result::Result<CallToolResult, ErrorData>) -> String {
    match result {
        Ok(result) => result
            .content
            .iter()
            .filter_map(|content| content.as_text().map(|text| text.text.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        Err(error) => error.message.to_string(),
    }
}

#[derive(Clone, Copy)]
enum ToolCategory {
    Shell,
    Read,
    Write,
    Other,
}

fn categorize_tool(tool_name: &str) -> ToolCategory {
    match tool_name.rsplit("__").next().unwrap_or(tool_name) {
        "shell" | "bash" | "exec" | "run" => ToolCategory::Shell,
        "read" | "view" | "cat" | "read_file" => ToolCategory::Read,
        "write" | "edit" | "patch" | "write_file" | "edit_file" => ToolCategory::Write,
        _ => ToolCategory::Other,
    }
}

fn string_argument(input: &serde_json::Value, keys: &[&str]) -> Option<String> {
    let arguments = input.as_object()?;
    keys.iter().find_map(|key| {
        arguments
            .get(*key)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    })
}

async fn emit_with_matcher(
    hook_manager: &HookManager,
    event: HookEvent,
    session_id: &str,
    working_dir: &Path,
    matcher: String,
    tool_name: &str,
    tool_input: Option<serde_json::Value>,
) {
    if !hook_manager.has_hooks(event) {
        return;
    }
    let mut context = HookContext::new(event, session_id)
        .with_tool(tool_name.to_string(), tool_input)
        .with_working_dir(working_dir.to_string_lossy().to_string());
    context.matcher_context = Some(matcher);
    hook_manager.emit(event, context).await;
}
