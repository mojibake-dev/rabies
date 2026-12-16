use crate::conversation::message::{Message, MessageContent};
use anyhow::Result;
use tokio_util::sync::CancellationToken;

use super::pipeline::{self, test_pipeline, MessageKind::Agent};

const SUMMARIZE_HISTORY: &str = "Please summarize the conversation history";
const WRITE_SUMMARY: &str = "write a structured summary of the conversation so far";

/// A message sent now while a tool runs: the tool is stopped and comes back with what it
/// produced, the message reaches the model next, and the turn goes on to its reply.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sending_now_stops_the_running_tool_and_the_turn_goes_on() -> Result<()> {
    let (pipeline, api) = test_pipeline().await?;
    let pipeline = pipeline
        .with_goose_mode(crate::config::GooseMode::Auto)
        .await;
    pipeline.add_extension("developer").await?;
    let marker = pipeline.working_dir().join("started");
    api.on("run the tests").calls([(
        "call_tests",
        "shell",
        serde_json::json!({
            "command": format!("echo started > {}; sleep 30", marker.display())
        }),
    )]);
    api.on("stop, use blue").reply("done with blue");
    let cancel = CancellationToken::new();

    let send_now = async {
        while !marker.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        pipeline
            .steer(Message::user().with_text("stop, use blue"))
            .await;
        pipeline
            .services()
            .await
            .interrupt_tools(&pipeline.session_id);
    };

    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(
            pipeline.run_with_cancel("run the tests", cancel.clone()),
            send_now
        )
    })
    .await?;
    let result = result?;

    result.assert_message(-1, Agent, "done with blue");
    let response_text = |message: &Message| {
        message.content.iter().find_map(|content| {
            let MessageContent::ToolResponse(response) = content else {
                return None;
            };
            let result = response.tool_result.as_ref().ok()?;
            Some(
                result
                    .content
                    .iter()
                    .filter_map(|block| block.as_text().map(|text| text.text.clone()))
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        })
    };
    let messages = result.conversation().messages();
    let stopped = messages
        .iter()
        .position(|message| {
            response_text(message).is_some_and(|text| text.contains("Stopped when the user sent"))
        })
        .expect("the command came back stopped");
    let steered = messages
        .iter()
        .position(|message| message.as_concat_text() == "stop, use blue")
        .expect("the message was steered");
    assert!(
        stopped < steered,
        "the stopped command precedes the message"
    );
    let calls = api.calls();
    assert!(calls[1].input_contains("Stopped when the user sent"));
    assert!(calls[1].input_contains("stop, use blue"));
    assert!(!pipeline.has_pending_steers().await);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steering_is_fifo_during_inference_and_survives_compaction() -> Result<()> {
    let (pipeline, api) = test_pipeline().await?;
    let first_response = api.on("paint it").hold_reply("starting");
    api.on("then make it matte").reply("followed both changes");

    let run = pipeline.run(["paint it"]);
    let steer = async {
        first_response.entered().await;
        pipeline
            .steer(Message::user().with_text("first use blue"))
            .await;
        pipeline
            .steer(Message::user().with_text("then make it matte"))
            .await;
        first_response.release();
    };
    let (result, ()) = tokio::join!(run, steer);
    let result = result?;

    result.assert_message(-1, Agent, "followed both changes");
    let messages = result.conversation().messages();
    let first = messages
        .iter()
        .position(|message| message.as_concat_text() == "first use blue")
        .expect("first steer was persisted");
    let second = messages
        .iter()
        .position(|message| message.as_concat_text() == "then make it matte")
        .expect("second steer was persisted");
    assert!(first < second);
    assert!(messages[first].metadata.steer);
    assert!(messages[second].metadata.steer);
    assert!(!pipeline.has_pending_steers().await);
    let calls = api.calls();
    assert!(calls[1].input_contains("first use blue"));
    assert!(calls[1].input_contains("then make it matte"));

    let large_response = "x"
        .repeat((pipeline.context_limit() as f64 * pipeline::COMPACTION_THRESHOLD * 1.01) as usize);
    let held_response = api.on("continue near the limit").hold_reply(large_response);
    api.on(SUMMARIZE_HISTORY).reply("steered work summarized");
    api.on(WRITE_SUMMARY).reply("steered work summarized");
    api.on("Your context was compacted")
        .reply("continued after steering compaction");

    let run = pipeline.run(["continue near the limit"]);
    let steer = async {
        held_response.entered().await;
        pipeline
            .steer(Message::user().with_text("redirect before compaction"))
            .await;
        held_response.release();
    };
    let (result, ()) = tokio::join!(run, steer);
    let result = result?;

    result.assert_message(-1, Agent, "continued after steering compaction");
    assert_eq!(result.history_replacements(), 1);
    assert!(!pipeline.has_pending_steers().await);
    let calls = api.calls();
    assert!(calls.iter().any(|call| {
        call.input_contains(SUMMARIZE_HISTORY) || call.input_contains(WRITE_SUMMARY)
    }));
    let continuation = calls.last().expect("continuation request");
    assert!(continuation.input_contains("steered work summarized"));
    assert!(continuation.input_contains("redirect before compaction"));

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_preserves_queued_steering_for_resume() -> Result<()> {
    let (pipeline, api) = test_pipeline().await?;
    let held_response = api
        .on("cancel current work")
        .hold_reply("current work finished");
    api.on("use the queued direction")
        .reply("queued direction applied");
    let cancel = CancellationToken::new();

    let run = pipeline.run_with_cancel("cancel current work", cancel.clone());
    let steer = async {
        held_response.entered().await;
        pipeline
            .steer(Message::user().with_text("use the queued direction"))
            .await;
        cancel.cancel();
        held_response.release();
    };
    let (cancelled, ()) = tokio::join!(run, steer);
    let cancelled = cancelled?;
    assert!(pipeline.has_pending_steers().await);
    assert!(!cancelled
        .conversation()
        .messages()
        .iter()
        .any(|message| message.as_concat_text() == "use the queued direction"));

    let resumed = pipeline.resume().await?;
    resumed.assert_message(-1, Agent, "queued direction applied");
    assert!(!pipeline.has_pending_steers().await);
    let steers = resumed
        .conversation()
        .messages()
        .iter()
        .filter(|message| message.as_concat_text() == "use the queued direction")
        .collect::<Vec<_>>();
    assert_eq!(steers.len(), 1);
    assert!(steers[0].metadata.steer);
    assert!(api
        .calls()
        .last()
        .expect("resumed inference request")
        .input_contains("use the queued direction"));

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steer_taken_back_before_the_model_reads_it_never_reaches_it() -> Result<()> {
    let (pipeline, api) = test_pipeline().await?;
    let first_response = api.on("paint it").hold_reply("starting");

    let run = pipeline.run(["paint it"]);
    let take_back = async {
        first_response.entered().await;
        pipeline
            .steer(Message::user().with_text("first use blue"))
            .await;
        assert!(pipeline.has_pending_steers().await);
        pipeline
            .services()
            .await
            .clear_steers(&pipeline.session_id)
            .await;
        assert!(!pipeline.has_pending_steers().await);
        first_response.release();
    };
    let (result, ()) = tokio::join!(run, take_back);
    let result = result?;

    // With nothing steered, the turn ends at that reply instead of going on to read it.
    result.assert_message(-1, Agent, "starting");
    assert!(!pipeline.has_pending_steers().await);
    let calls = api.calls();
    assert_eq!(calls.len(), 1);
    assert!(!calls[0].input_contains("first use blue"));

    Ok(())
}
