use anyhow::Result;

use self::calculator_extension::{value, ADD};
use self::pipeline::MessageKind::{Agent, Error, ToolCall};
use self::pipeline::{test_pipeline, MAX_TURNS};
use crate::agents::state_machine::ops_retry::NUDGED;
use crate::agents::state_machine::Emitter;
use crate::session::extension_data::{EnabledExtensionsState, ExtensionData, ExtensionState};
use oi_kit_agent::max_turns::MAX_TURNS_MESSAGE;

mod agent_reply;
mod calculator_extension;
mod cancellation;
mod compaction_lifecycle;
mod context_relevance;
mod dummy_api;
pub(super) mod hooks_lifecycle;
mod pipeline;
mod prompt_skill_lifecycle;
mod provider_lifecycle;
mod recipe_scheduling_lifecycle;
mod reconstruction_isolation_lifecycle;
mod steering_lifecycle;
mod tool_lifecycle;

async fn capture_state_machine_trace_fields(
    capture_setting: Option<&'static str>,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    use goose_test_support::otel::clear_otel_env;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;
    use tracing_futures::Instrument;

    use crate::agents::gen_ai_telemetry::{
        test_support::SpanFieldCapture, CAPTURE_MESSAGE_CONTENT_ENV,
    };
    use crate::conversation::message::Message;

    let _env = match capture_setting {
        Some(value) => clear_otel_env(&[(CAPTURE_MESSAGE_CONTENT_ENV, value)]),
        None => clear_otel_env(&[]),
    };
    let capture = SpanFieldCapture::new("state_machine_security_trace");
    let _subscriber = capture.clone().set_default();
    let (pipeline, api) = test_pipeline().await?;
    api.on("input-super-secret-token")
        .reply("output-super-secret-token");
    pipeline
        .session_manager
        .add_message(
            &pipeline.session_id,
            &Message::user().with_text("input-super-secret-token"),
        )
        .await?;

    let cancel = CancellationToken::new();
    let machine = pipeline.machine(cancel.clone()).await;
    let (tx, _rx) = mpsc::unbounded_channel();
    let emit = Emitter::new(tx, cancel);
    let span = tracing::info_span!(
        "state_machine_security_trace",
        trace_input = tracing::field::Empty,
        trace_output = tracing::field::Empty,
        gen_ai.agent.name = tracing::field::Empty,
        gen_ai.output.messages = tracing::field::Empty,
    );
    super::session::run(
        &machine,
        pipeline.session_manager.as_ref(),
        &crate::hooks::HookManager::default(),
        &Default::default(),
        &pipeline.session_id,
        &emit,
    )
    .instrument(span)
    .await?;

    Ok(capture.fields())
}

#[tokio::test]
async fn state_machine_trace_omits_content_without_capture() -> Result<()> {
    for capture_setting in [None, Some("false")] {
        let fields = capture_state_machine_trace_fields(capture_setting).await?;
        let recorded = serde_json::to_string(&fields)?;
        assert!(!recorded.contains("super-secret-token"));
        assert!(!fields.contains_key("trace_input"));
        assert!(!fields.contains_key("trace_output"));
        assert!(!fields.contains_key("gen_ai.output.messages"));
        assert_eq!(fields["gen_ai.agent.name"], "goose");
    }
    Ok(())
}

#[tokio::test]
async fn state_machine_trace_retains_content_with_capture() -> Result<()> {
    let fields = capture_state_machine_trace_fields(Some("true")).await?;
    assert_eq!(fields["trace_input"], "input-super-secret-token");
    assert_eq!(fields["trace_output"], "output-super-secret-token");
    assert!(fields["gen_ai.output.messages"]
        .as_str()
        .unwrap()
        .contains("output-super-secret-token"));
    Ok(())
}

async fn capture_tool_span_fields(
    capture_setting: Option<&'static str>,
) -> Result<(serde_json::Map<String, serde_json::Value>, String)> {
    use crate::agents::gen_ai_telemetry::{
        test_support::SpanFieldCapture, CAPTURE_MESSAGE_CONTENT_ENV,
    };
    use goose_test_support::otel::clear_otel_env;

    let _env = match capture_setting {
        Some(value) => clear_otel_env(&[(CAPTURE_MESSAGE_CONTENT_ENV, value)]),
        None => clear_otel_env(&[]),
    };
    let capture = SpanFieldCapture::new("execute_tool");
    let _subscriber = capture.clone().set_default();
    let (pipeline, api) = test_pipeline().await?;
    api.on("add the secret").calls([(
        "call-secret",
        ADD,
        serde_json::json!({ "value": 1, "note": "tool-input-super-secret-token" }),
    )]);
    api.on("result: 1").reply("done");

    pipeline.run(["add the secret"]).await?;
    Ok((capture.fields(), pipeline.session_id.clone()))
}

#[tokio::test]
async fn tool_span_records_gen_ai_attributes_and_gates_arguments() -> Result<()> {
    for capture_setting in [None, Some("false")] {
        let (fields, session_id) = capture_tool_span_fields(capture_setting).await?;
        assert!(!serde_json::to_string(&fields)?.contains("tool-input-super-secret-token"));
        assert_eq!(fields["gen_ai.operation.name"], "execute_tool");
        assert_eq!(fields["gen_ai.tool.name"], ADD);
        assert_eq!(fields["gen_ai.tool.call.id"], "call-secret");
        assert_eq!(fields["gen_ai.conversation.id"], session_id.as_str());
    }

    let (fields, _) = capture_tool_span_fields(Some("true")).await?;
    let arguments: serde_json::Value =
        serde_json::from_str(fields["gen_ai.tool.call.arguments"].as_str().unwrap())?;
    assert_eq!(arguments["note"], "tool-input-super-secret-token");
    Ok(())
}

#[tokio::test]
async fn bang_shell_requests_the_shell_tool() -> Result<()> {
    let (pipeline, api) = test_pipeline().await?;

    let result = pipeline.run(["!echo hello"]).await?;
    result.assert_message(1, ToolCall, r#"shell({"command":"echo hello"})"#);
    assert_eq!(api.call_count(), 0);

    Ok(())
}

#[tokio::test]
async fn doctor_refuses_without_developer_before_inference() -> Result<()> {
    let (pipeline, api) = test_pipeline().await?;
    let mut extension_data = ExtensionData::default();
    EnabledExtensionsState::new(Vec::new()).to_extension_data(&mut extension_data)?;
    pipeline
        .session_manager
        .update(&pipeline.session_id)
        .extension_data(extension_data)
        .apply()
        .await?;

    let result = pipeline.run(["/doctor"]).await?;

    result.assert_message(
        -1,
        Agent,
        crate::doctor::DEVELOPER_EXTENSION_REQUIRED_MESSAGE,
    );
    assert_eq!(api.call_count(), 0);

    Ok(())
}

#[tokio::test]
async fn max_turns_counts_inference_calls_and_injects_budget() -> Result<()> {
    let (pipeline, api) = test_pipeline().await?;
    api.on("keep going").call(ADD, value(1));

    let result = pipeline.run(["keep going"]).await?;
    let calls = api.calls();
    assert_eq!(calls.len(), MAX_TURNS as usize);
    assert_eq!(pipeline.calculator_total(), MAX_TURNS as i64);

    let first_budgeted_call = MAX_TURNS.div_ceil(2) as usize;
    assert!(!calls[first_budgeted_call - 1].input_contains("<turn-budget>"));
    assert!(calls[first_budgeted_call].input_contains("<turn-budget>"));
    result.assert_message(-1, Error, MAX_TURNS_MESSAGE);
    result.assert_emitted_message_matches_persisted(MAX_TURNS_MESSAGE);
    assert_eq!(
        result.conversation().last().unwrap().error_kind(),
        Some(crate::conversation::message::MessageErrorKind::ResourceExhausted)
    );

    Ok(())
}

#[tokio::test]
async fn auto_effort_is_scoped_to_each_turn_and_reused_across_inferences() -> Result<()> {
    use std::sync::Arc;

    use oi_kit_providers::api_client::{ApiClient, AuthMethod};
    use oi_kit_providers::model::ModelConfig;
    use oi_kit_providers::thinking::{ThinkingEffort, ThinkingEffortSupport};
    use oi_kit_providers::typesafe::TypeSafeProvider;
    use serde_json::json;
    use wiremock::matchers::{body_partial_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::agents::services::available_auto_efforts;
    use crate::agents::state_machine::AutoEffortOperation;

    let (pipeline, api) = test_pipeline().await?;
    let skill_dir = pipeline
        .working_dir()
        .join(".agents/skills/auto-effort-review");
    std::fs::create_dir_all(&skill_dir)?;
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: auto-effort-review\ndescription: Review helper\n---\nReview the expanded request carefully.\n",
    )?;
    let skill = crate::skills::skills_for_session(pipeline.working_dir())?
        .into_iter()
        .find(|skill| skill.name == "auto-effort-review")
        .expect("project skill should be installed");
    let expanded_skill_prompt = oi_kit_agent::skills::loaded_skill_context(&skill, &skill.content);

    let jev = MockServer::start().await;
    for (request, effort) in [
        ("add one", "high"),
        (expanded_skill_prompt.as_str(), "high"),
        ("hello", "off"),
    ] {
        let probabilities = std::collections::HashMap::from([(effort, 0.9)]);
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .and(header("authorization", "Bearer test-key"))
            .and(body_partial_json(json!({
                "model": "test-effort-model",
                "state": request
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "model": "jev-latest",
                "answers": {
                    "effort": {
                        "type": "choice",
                        "choice": effort,
                        "confidence": 0.9,
                        "probabilities": probabilities
                    }
                },
                "usage": {"input_tokens": 12, "output_tokens": 3}
            })))
            .expect(1)
            .mount(&jev)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/v1/systemone"))
        .and(header("authorization", "Bearer test-key"))
        .and(body_partial_json(json!({
            "model": "test-effort-model",
            "state": "fallback"
        })))
        .respond_with(ResponseTemplate::new(500))
        .expect(1)
        .mount(&jev)
        .await;

    let decision_provider = TypeSafeProvider::new(ApiClient::new_with_tls(
        jev.uri(),
        AuthMethod::BearerToken("test-key".to_string()),
        None,
    )?);
    let efforts = vec![ThinkingEffort::Off, ThinkingEffort::High];
    assert_eq!(
        available_auto_efforts(
            "openai",
            &ModelConfig::new("gpt-5.2-pro"),
            ThinkingEffortSupport::Unspecified,
        ),
        vec![
            ThinkingEffort::Medium,
            ThinkingEffort::High,
            ThinkingEffort::Max
        ]
    );
    assert_eq!(
        available_auto_efforts(
            "anthropic",
            &ModelConfig::new("claude-opus-5-5").with_canonical_limits("anthropic"),
            ThinkingEffortSupport::Unspecified,
        ),
        vec![
            ThinkingEffort::Low,
            ThinkingEffort::Medium,
            ThinkingEffort::High,
            ThinkingEffort::Max,
        ]
    );
    assert!(available_auto_efforts(
        "claude-acp",
        &ModelConfig::new("current"),
        ThinkingEffortSupport::Options(oi_kit_providers::thinking::ThinkingEffortCapability {
            option_id: "effort".to_string(),
            values: vec![oi_kit_providers::thinking::ThinkingEffortOption {
                value: "high".to_string(),
                label: "High".to_string(),
            }],
            current: Some("high".to_string()),
        }),
    )
    .is_empty());
    for (provider, model) in [
        ("snowflake", "openai-gpt-5"),
        ("snowflake", "claude-sonnet-4-5"),
        ("zhipu", "glm-5.3"),
        ("ollama", "qwen3"),
    ] {
        assert!(available_auto_efforts(
            provider,
            &ModelConfig::new(model),
            ThinkingEffortSupport::Unspecified,
        )
        .is_empty());
    }
    let pipeline = pipeline
        .with_model_config(
            ModelConfig::new("gpt-6.1-sol")
                .with_canonical_limits("openai")
                .with_thinking_effort(ThinkingEffort::Low),
        )
        .await
        .record_model_configs()
        .with_auto_effort(Arc::new(AutoEffortOperation::new(
            Arc::new(decision_provider),
            "test-effort-model".to_string(),
            efforts,
        )));
    api.on("add one").call(ADD, value(1));
    api.on("result: 1").reply("The total is 1");
    api.on("Review the expanded request carefully")
        .reply("reviewed");
    api.on("hello").reply("hi there!");
    api.on("fallback").reply("using configured effort");

    let result = pipeline
        .run(["add one", "/auto-effort-review", "hello", "fallback"])
        .await?;

    let requests = jev
        .received_requests()
        .await
        .expect("requests should be recorded");
    assert_eq!(requests.len(), 4);
    for request in requests {
        let body: serde_json::Value = serde_json::from_slice(&request.body)?;
        let criteria = body["questions"]["effort"]["criteria"]
            .as_object()
            .expect("effort criteria should be an object");
        assert_eq!(criteria.len(), 2);
        assert!(criteria.contains_key("off"));
        assert!(criteria.contains_key("high"));
    }

    let conversation = result.conversation();
    let events: Vec<_> = conversation
        .messages()
        .iter()
        .filter(|message| message.is_turn_context())
        .collect();
    assert_eq!(
        events.len(),
        4,
        "one turn-context event per turn; the turn's second inference reuses it"
    );
    assert!(events.iter().all(|event| !event.is_user_visible()));
    assert!(api
        .calls()
        .iter()
        .all(|call| call.input_contains("<turn-context>")));
    assert_eq!(
        pipeline.recorded_efforts(),
        vec![
            Some(ThinkingEffort::High),
            Some(ThinkingEffort::High),
            Some(ThinkingEffort::High),
            Some(ThinkingEffort::Off),
            Some(ThinkingEffort::Low),
        ]
    );

    let decisions: Vec<_> = conversation
        .messages()
        .iter()
        .filter_map(|message| message.metadata.operation_note("auto_effort", "decision"))
        .collect();
    assert_eq!(decisions.len(), 4);
    assert_eq!(decisions[0]["effort"], "high");
    assert_eq!(decisions[0]["probabilities"]["high"], 0.9);
    assert_eq!(decisions[1]["effort"], "high");
    assert_eq!(decisions[2]["effort"], "off");
    assert!(decisions[3]["effort"].is_null());

    let logged_messages: Vec<_> = conversation
        .messages()
        .iter()
        .filter(|message| !message.metadata.operation_logs.is_empty())
        .collect();
    assert_eq!(logged_messages.len(), 3);
    assert_eq!(
        logged_messages[0].metadata.operation_logs,
        ["ops_auto_effort: thinking high"]
    );
    assert_eq!(
        logged_messages[1].metadata.operation_logs,
        ["ops_auto_effort: thinking high"]
    );
    assert_eq!(
        logged_messages[2].metadata.operation_logs,
        ["ops_auto_effort: thinking off"]
    );
    assert!(logged_messages[0].is_tool_call());
    assert_eq!(logged_messages[1].as_concat_text(), "reviewed");
    assert_eq!(logged_messages[2].as_concat_text(), "hi there!");
    assert_eq!(
        result
            .session
            .model_config
            .as_ref()
            .and_then(|config| config.thinking_effort()),
        Some(ThinkingEffort::Low)
    );

    Ok(())
}

const EVALUATOR: &str = "goal evaluator";

#[tokio::test]
async fn goal_is_judged_by_a_separate_check_until_met() -> Result<()> {
    let (pipeline, api) = test_pipeline().await?;
    api.on("Start working toward this goal now")
        .reply("did some work");
    api.on("independent check says")
        .reply("migration finished, tests green");
    api.on_system(EVALUATOR)
        .reply(r#"{"verdict":"met","reason":"tests pass"}"#);
    api.on_system(EVALUATOR)
        .reply(r#"{"verdict":"not_met","reason":"run the migration tests"}"#)
        .times(1);

    let (pipeline, result, _) = pipeline
        .run_reconstructing_each_step("/goal finish the migration")
        .await?;

    // Two agent turns, each judged by a separate tool-less call.
    assert_eq!(api.call_count(), 4);
    let evaluations: Vec<_> = api
        .calls()
        .into_iter()
        .filter(|call| call.system_contains(EVALUATOR))
        .collect();
    assert_eq!(evaluations.len(), 2);
    assert!(evaluations[0].input_contains("<condition>\nfinish the migration\n</condition>"));
    assert!(evaluations[1].input_contains("migration finished, tests green"));

    assert!(pipeline.get_goal().await.is_none());
    let state = crate::session::GoalState::of(&pipeline.session().await?);
    let outcome = state.last_outcome.expect("goal outcome recorded");
    assert!(outcome.achieved);
    assert_eq!(outcome.checks, 2);
    assert_eq!(outcome.reason, "tests pass");
    result.assert_message(-1, Agent, "migration finished, tests green");

    let command = result
        .conversation()
        .messages()
        .iter()
        .find(|message| message.as_concat_text() == "/goal finish the migration")
        .expect("persisted goal command");
    assert!(command.is_user_visible());
    assert!(!command.is_agent_visible());

    let nudges: Vec<_> = result
        .conversation()
        .messages()
        .iter()
        .filter(|message| message.metadata.operation_note("retry", NUDGED).is_some())
        .collect();
    assert_eq!(nudges.len(), 1);
    assert!(nudges[0]
        .as_concat_text()
        .contains("run the migration tests"));
    assert!(!nudges[0].is_user_visible() && nudges[0].is_agent_visible());

    Ok(())
}

#[tokio::test]
async fn goal_judged_impossible_is_cleared() -> Result<()> {
    let (pipeline, api) = test_pipeline().await?;
    api.on("Start working toward this goal now")
        .reply("there is no network here");
    api.on_system(EVALUATOR)
        .reply(r#"{"verdict":"impossible","reason":"needs network access"}"#);

    pipeline.run(["/goal download the dataset"]).await?;

    assert_eq!(api.call_count(), 2);
    assert!(pipeline.get_goal().await.is_none());
    let outcome = crate::session::GoalState::of(&pipeline.session().await?)
        .last_outcome
        .expect("goal outcome recorded");
    assert!(!outcome.achieved);
    assert_eq!(outcome.reason, "needs network access");
    let status = pipeline.run(["/goal"]).await?;
    status.assert_message(-1, Agent, "judged impossible");
    Ok(())
}

#[tokio::test]
async fn goal_loop_stops_when_turns_call_no_tools() -> Result<()> {
    let (pipeline, api) = test_pipeline().await?;
    api.on("Start working toward this goal now")
        .reply("thinking about it");
    api.on("independent check says").reply("still thinking");
    api.on_system(EVALUATOR)
        .reply(r#"{"verdict":"not_met","reason":"do the work"}"#);

    pipeline.run(["/goal ship it"]).await?;

    // Three idle turns, each judged, then rabies hands control back.
    assert_eq!(api.call_count(), 6);
    assert_eq!(pipeline.get_goal().await.as_deref(), Some("ship it"));
    let progress = crate::session::GoalState::of(&pipeline.session().await?)
        .progress
        .expect("goal progress recorded");
    assert_eq!(progress.checks, 3);
    assert_eq!(progress.last_reason.as_deref(), Some("do the work"));
    Ok(())
}

#[tokio::test]
async fn goal_check_that_cannot_be_read_keeps_the_goal_and_stops() -> Result<()> {
    let (pipeline, api) = test_pipeline().await?;
    api.on("Start working toward this goal now").reply("did it");
    api.on_system(EVALUATOR).reply("looks good to me");

    pipeline.run(["/goal tidy the readme"]).await?;

    assert_eq!(api.call_count(), 2);
    assert_eq!(
        pipeline.get_goal().await.as_deref(),
        Some("tidy the readme")
    );

    let rejected = pipeline.run(["/goal \u{200B}\u{2060}"]).await?;
    rejected.assert_message(-1, Agent, "empty once invisible characters are removed");
    assert_eq!(
        pipeline.get_goal().await.as_deref(),
        Some("tidy the readme")
    );
    assert_eq!(api.call_count(), 2);
    Ok(())
}

#[tokio::test]
async fn rewind_restores_files_and_conversation_and_can_be_undone() -> Result<()> {
    let (base, api) = test_pipeline().await?;
    let work = tempfile::tempdir()?;
    let notes = work.path().join("notes.txt");
    let extra = work.path().join("extra.txt");
    let pipeline = base.new_user_session(work.path().to_path_buf()).await?;
    api.on("first prompt").reply("first answer");
    api.on("second prompt").reply("second answer");

    std::fs::write(&notes, "v1")?;
    pipeline.run(["first prompt"]).await?;
    std::fs::write(&notes, "v2")?; // what the first turn changed
    pipeline.run(["second prompt"]).await?;
    std::fs::write(&notes, "v3")?; // and the second
    std::fs::write(&extra, "new")?;

    let listed = pipeline.run(["/rewind"]).await?;
    listed.assert_message(-1, Agent, "1. ");
    listed.assert_message(-1, Agent, "second prompt");
    listed.assert_message(-1, Agent, "2 files changed: extra.txt, notes.txt");
    listed.assert_message(-1, Agent, "1 file changed: notes.txt");

    let rewound = pipeline.run(["/rewind 1"]).await?;
    rewound.assert_message(-1, Agent, "back to before");
    assert_eq!(std::fs::read_to_string(&notes)?, "v2");
    assert!(!extra.exists());
    let agent_text: Vec<String> = rewound
        .conversation()
        .messages()
        .iter()
        .filter(|m| m.is_agent_visible())
        .map(|m| m.as_concat_text())
        .collect();
    assert!(agent_text.iter().any(|t| t.contains("first answer")));
    assert!(!agent_text.iter().any(|t| t.contains("second")));
    assert_eq!(api.call_count(), 2, "rewinding asks no model");

    pipeline.run(["/rewind undo"]).await?;
    assert_eq!(std::fs::read_to_string(&notes)?, "v3");
    assert!(extra.exists());

    // Code only: the conversation stays, the files go back to before the first prompt.
    let code_only = pipeline.run(["/rewind 1 code"]).await?;
    code_only.assert_message(-1, Agent, "Files are back");
    assert_eq!(std::fs::read_to_string(&notes)?, "v1");
    Ok(())
}

#[tokio::test]
async fn rewind_summarizes_part_of_the_conversation_where_it_stands() -> Result<()> {
    let (base, api) = test_pipeline().await?;
    let work = tempfile::tempdir()?;
    let pipeline = base.new_user_session(work.path().to_path_buf()).await?;
    api.on("first prompt").reply("first answer");
    api.on("second prompt").reply("second answer");
    pipeline.run(["first prompt"]).await?;
    pipeline.run(["second prompt"]).await?;

    // Up to the latest prompt: the first turn leaves the context, the second stays.
    api.on("Please summarize the conversation history")
        .reply("first turn summary");
    let up_to = pipeline
        .run(["/rewind 1 summarize-up-to keep the error messages"])
        .await?;
    up_to.assert_emitted("Compaction complete");
    up_to.assert_message(-1, Agent, "summarized up to before the prompt");
    up_to.assert_message(-1, Agent, "second prompt");
    assert_eq!(api.call_count(), 3, "the summary is the only request made");
    let calls = api.calls();
    let summary_request = &calls[2];
    assert!(summary_request.input_contains("keep the error messages"));
    assert!(summary_request.input_contains("The user asks that the summary focus this way"));
    let visible = agent_text(&up_to);
    assert!(visible.iter().any(|t| t.contains("first turn summary")));
    assert!(visible.iter().any(|t| t.contains("second answer")));
    assert!(!visible.iter().any(|t| t.contains("first answer")));
    assert!(!visible.iter().any(|t| t.contains("first prompt")));
    let shown: Vec<String> = up_to
        .conversation()
        .messages()
        .iter()
        .filter(|message| message.is_user_visible())
        .map(|message| message.as_concat_text())
        .collect();
    let marker = shown
        .iter()
        .position(|text| text.starts_with("The conversation up to here is summarized"))
        .expect("the marker where the summary stands");
    let kept_prompt = shown
        .iter()
        .position(|text| text == "second prompt")
        .expect("the prompt kept after the summary");
    assert!(marker < kept_prompt);
    let now = chrono::Utc::now().timestamp();
    assert!(
        up_to
            .conversation()
            .messages()
            .iter()
            .all(|message| message.created <= now),
        "nothing is dated ahead of now"
    );

    api.on("third prompt").reply("third answer");
    pipeline.run(["third prompt"]).await?;
    let calls = api.calls();
    let request = calls.last().expect("the request after the summary");
    assert!(request.input_orders("first turn summary", "second prompt"));
    assert!(request.input_contains("second answer"));

    // From the first prompt on: what was kept before stays, the rest is summarized.
    api.on("Please summarize the conversation history")
        .reply("the rest summary");
    let from = pipeline.run(["/rewind 3 summarize-from"]).await?;
    from.assert_message(-1, Agent, "summarized from the prompt");
    from.assert_message(-1, Agent, "first prompt");
    let visible = agent_text(&from);
    assert!(visible.iter().any(|t| t.contains("the rest summary")));
    assert!(!visible.iter().any(|t| t.contains("first turn summary")));
    assert!(!visible.iter().any(|t| t.contains("second answer")));
    assert!(!visible.iter().any(|t| t.contains("third answer")));

    api.on("fourth prompt").reply("fourth answer");
    let next = pipeline.run(["fourth prompt"]).await?;
    next.assert_message(-1, Agent, "fourth answer");
    let calls = api.calls();
    let request = calls.last().expect("the request after both summaries");
    assert!(request.input_contains("the rest summary"));
    assert!(!request.input_contains("first answer"));
    assert!(!request.input_contains("second answer"));
    assert!(!request.input_contains("third answer"));

    let earliest = pipeline.run(["/rewind 4 summarize-up-to"]).await?;
    earliest.assert_message(-1, Agent, "Nothing to summarize before that prompt yet");
    let nothing = pipeline.run(["/rewind 5 summarize-up-to"]).await?;
    nothing.assert_message(-1, Agent, "is not a checkpoint number");
    Ok(())
}

#[tokio::test]
async fn a_side_question_is_answered_from_the_conversation_and_stays_out_of_it() -> Result<()> {
    let (pipeline, api) = test_pipeline().await?;
    api.on("first prompt").reply("worked on the config");
    pipeline.run(["first prompt"]).await?;

    api.on("what was the config file").reply("notes.txt");
    let asked = pipeline.run(["/btw what was the config file"]).await?;
    asked.assert_message(-1, Agent, "notes.txt");
    assert_eq!(api.call_count(), 2);
    let visible = agent_text(&asked);
    assert!(visible.iter().any(|t| t.contains("worked on the config")));
    assert!(!visible
        .iter()
        .any(|t| t.contains("what was the config file")));
    assert!(!visible.iter().any(|t| t.contains("notes.txt")));

    api.on("and the second").reply("extra.txt");
    pipeline.run(["/btw and the second"]).await?;
    let calls = api.calls();
    let request = calls.last().expect("the second side question");
    assert!(
        request.input_contains("and the second"),
        "the question is asked"
    );
    assert!(
        request.input_contains("what was the config file"),
        "the earlier side question is asked again: {}",
        request.input()
    );
    assert!(request.input_orders("what was the config file", "and the second"));
    assert!(request.input_contains("notes.txt"));

    pipeline.run(["/btw clear"]).await?;
    let again = pipeline.run(["/btw"]).await?;
    again.assert_message(-1, Agent, "No side question has been asked yet");
    api.on("next prompt").reply("next answer");
    pipeline.run(["next prompt"]).await?;
    let calls = api.calls();
    let request = calls.last().expect("the request after the side questions");
    assert!(!request.input_contains("what was the config file"));
    assert!(!request.input_contains("notes.txt"));
    Ok(())
}

fn agent_text(result: &pipeline::TestRun) -> Vec<String> {
    result
        .conversation()
        .messages()
        .iter()
        .filter(|message| message.is_agent_visible())
        .map(|message| message.as_concat_text())
        .collect()
}

#[tokio::test]
async fn slash_commands_yield_or_fall_through_to_inference() -> Result<()> {
    let (pipeline, api) = test_pipeline().await?;

    let status = pipeline.run(["/status"]).await?;
    assert_eq!(api.call_count(), 0);
    status.assert_message(-1, Agent, &format!("Session ID: `{}`", pipeline.session_id));
    status.assert_message(-1, Agent, "Provider:");
    assert!(status
        .conversation()
        .messages()
        .iter()
        .all(|message| message.is_user_visible() && !message.is_agent_visible()));

    api.on("/not-a-command").reply("saw it");
    let unknown = pipeline.run(["/not-a-command"]).await?;
    assert_eq!(api.call_count(), 1);
    unknown.assert_message(-1, Agent, "saw it");
    let command = unknown
        .conversation()
        .messages()
        .iter()
        .find(|message| message.as_concat_text() == "/not-a-command")
        .expect("persisted user message");
    assert!(command.is_user_visible());
    assert!(command.is_agent_visible());

    pipeline
        .set_goal(Some("finish the migration".to_string()))
        .await;
    let shown = pipeline.run(["/goal"]).await?;
    shown.assert_message(-1, Agent, "Current goal: finish the migration");
    assert_eq!(
        pipeline.get_goal().await.as_deref(),
        Some("finish the migration")
    );

    let cleared = pipeline.run(["/goal clear"]).await?;
    cleared.assert_message(-1, Agent, "Goal cleared");
    assert!(pipeline.get_goal().await.is_none());
    assert_eq!(api.call_count(), 1);

    Ok(())
}
