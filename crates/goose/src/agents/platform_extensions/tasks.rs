//! The task list (rabies). A task with several steps is easy to lose track of in a long
//! turn: a step is skipped or done twice, or the work drifts from what was asked. The
//! list is the model's own record of the steps, shown to the user as it changes, as
//! Claude Code's task tracker is (<https://code.claude.com/docs/en/agent-sdk/todo-tracking>):
//! the model adds the steps with `task_create` when it starts, sets each `in_progress`
//! as it takes it up and `completed` as it finishes, and may say what a task waits on.
//! Every turn carries the open tasks, and each call's result carries the list too, so
//! the model reads its place in the work from one text, and the CLI draws that text.

use crate::agents::extension::PlatformExtensionContext;
use crate::agents::platform_extensions::PlatformExtension;
use crate::agents::tool_execution::ToolCallContext;
use crate::conversation::message::MessageContent;
use crate::conversation::Conversation;
use crate::session::extension_data::{Task, TaskState, TaskStatus};
use anyhow::Result;
use async_trait::async_trait;
use indoc::indoc;
use oi_kit_agent::mcp::client::Error;
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, InitializeResult, JsonObject, Role,
    ServerCapabilities, Tool, ToolAnnotations,
};
use schemars::{schema_for, JsonSchema};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

pub static EXTENSION_NAME: &str = "tasks";
pub const CREATE_TOOL_NAME: &str = "task_create";
pub const UPDATE_TOOL_NAME: &str = "task_update";
pub const GET_TOOL_NAME: &str = "task_get";

/// After this many of the model's turns without a task tool, and every that many after,
/// a turn reminds it of the list.
const TURNS_BEFORE_REMINDER: usize = 10;

pub fn is_task_tool(name: &str) -> bool {
    matches!(name, CREATE_TOOL_NAME | UPDATE_TOOL_NAME | GET_TOOL_NAME)
}

/// Whether a successful call of `name` returns the whole list, so its result says which
/// task is in progress; `task_get` returns one task and the tasks linked to it.
pub fn returns_the_list(name: &str) -> bool {
    matches!(name, CREATE_TOOL_NAME | UPDATE_TOOL_NAME)
}

impl TaskState {
    fn get(&self, id: u32) -> Option<&Task> {
        self.tasks.iter().find(|task| task.id == id)
    }

    fn get_mut(&mut self, id: u32) -> Option<&mut Task> {
        self.tasks.iter_mut().find(|task| task.id == id)
    }

    fn open(&self) -> impl Iterator<Item = &Task> {
        self.tasks.iter().filter(|task| task.status.is_open())
    }

    /// The tasks `task` waits for that are not done.
    fn open_blockers(&self, task: &Task) -> Vec<&Task> {
        task.blocked_by
            .iter()
            .filter_map(|id| self.get(*id))
            .filter(|blocker| blocker.status.is_open())
            .collect()
    }

    /// The list as the model and the terminal read it: the open tasks in the order they
    /// were added, then how many are done.
    fn list(&self) -> String {
        let mut lines: Vec<String> = self.open().map(|task| self.line(task)).collect();
        let done = self
            .tasks
            .iter()
            .filter(|task| !task.status.is_open())
            .count();
        if done > 0 {
            lines.push(format!("{done} completed"));
        }
        if lines.is_empty() {
            return "The task list is empty.".to_string();
        }
        lines.join("\n")
    }

    /// One task as a line of the list: its id, its status and its subject, or its active
    /// form while it is in progress, then the open tasks it waits for.
    fn line(&self, task: &Task) -> String {
        let label = match &task.active_form {
            Some(active_form) if task.status == TaskStatus::InProgress => active_form,
            _ => &task.subject,
        };
        let mut line = format!("#{} [{}] {label}", task.id, task.status);
        let blockers: Vec<String> = self
            .open_blockers(task)
            .iter()
            .map(|blocker| format!("#{}", blocker.id))
            .collect();
        if !blockers.is_empty() {
            line.push_str(&format!(" [blocked by {}]", blockers.join(", ")));
        }
        line
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CreateParams {
    /// The tasks to add, in the order to do them.
    tasks: Vec<NewTask>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct NewTask {
    /// What the task is, in a few words.
    subject: String,
    /// What the task covers and what done means for it, where the subject leaves that
    /// open.
    #[serde(default)]
    description: String,
    /// The subject as what you are doing while the task is in progress, such as "Running
    /// the tests" for "Run the tests".
    #[serde(default, alias = "activeForm")]
    active_form: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct UpdateParams {
    #[serde(alias = "taskId", alias = "id")]
    task_id: u32,
    /// `deleted` removes the task, and the links to it.
    #[serde(default)]
    status: Option<UpdateStatus>,
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default, alias = "activeForm")]
    active_form: Option<String>,
    /// The tasks that wait for this one.
    #[serde(default, alias = "addBlocks")]
    add_blocks: Vec<u32>,
    /// The tasks this one waits for.
    #[serde(default, alias = "addBlockedBy")]
    add_blocked_by: Vec<u32>,
}

impl UpdateParams {
    fn changes_anything(&self) -> bool {
        self.status.is_some()
            || self.subject.is_some()
            || self.description.is_some()
            || self.active_form.is_some()
            || !self.add_blocks.is_empty()
            || !self.add_blocked_by.is_empty()
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Eq, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
enum UpdateStatus {
    Pending,
    InProgress,
    Completed,
    Deleted,
}

impl UpdateStatus {
    /// The status to store; a deleted task has none, it is removed.
    fn status(self) -> Option<TaskStatus> {
        match self {
            Self::Pending => Some(TaskStatus::Pending),
            Self::InProgress => Some(TaskStatus::InProgress),
            Self::Completed => Some(TaskStatus::Completed),
            Self::Deleted => None,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GetParams {
    #[serde(alias = "taskId", alias = "id")]
    task_id: u32,
}

fn no_task(id: u32) -> String {
    format!("There is no task #{id}.")
}

/// A subject or an active form as it is stored: on one line, so it stays one line of the
/// list, and none when blank.
fn words(text: Option<String>) -> Option<String> {
    text.map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|text| !text.is_empty())
}

fn link(links: &mut Vec<u32>, id: u32) {
    if !links.contains(&id) {
        links.push(id);
    }
}

fn create(state: &mut TaskState, params: CreateParams) -> std::result::Result<String, String> {
    if params.tasks.is_empty() {
        return Err("Add at least one task.".to_string());
    }
    let mut added = Vec::new();
    for new in params.tasks {
        let subject = words(Some(new.subject)).ok_or("A task needs a subject.")?;
        let task = Task {
            id: state.next_id,
            subject: subject.clone(),
            description: new.description.trim().to_string(),
            active_form: words(new.active_form),
            status: TaskStatus::Pending,
            blocks: Vec::new(),
            blocked_by: Vec::new(),
        };
        state.next_id += 1;
        added.push(format!("Task #{} added: {subject}", task.id));
        state.tasks.push(task);
    }
    Ok(format!("{}\n\n{}", added.join("\n"), state.list()))
}

fn check_links(
    state: &TaskState,
    id: u32,
    others: &[u32],
    relation: &str,
) -> std::result::Result<(), String> {
    for other in others {
        if *other == id {
            return Err(format!("A task cannot {relation} itself."));
        }
        if state.get(*other).is_none() {
            return Err(no_task(*other));
        }
    }
    Ok(())
}

fn update(state: &mut TaskState, params: UpdateParams) -> std::result::Result<String, String> {
    let id = params.task_id;
    let subject = state.get(id).ok_or_else(|| no_task(id))?.subject.clone();
    if !params.changes_anything() {
        return Err(
            "Nothing to update: give a status, a subject, a description, an active_form, \
             add_blocks or add_blocked_by."
                .to_string(),
        );
    }
    check_links(state, id, &params.add_blocks, "be waited for by")?;
    check_links(state, id, &params.add_blocked_by, "wait for")?;
    if params.status == Some(UpdateStatus::Deleted) {
        state.tasks.retain(|task| task.id != id);
        for other in &mut state.tasks {
            other.blocks.retain(|block| *block != id);
            other.blocked_by.retain(|block| *block != id);
        }
        return Ok(format!("Task #{id} deleted: {subject}\n\n{}", state.list()));
    }

    let task = state.get_mut(id).expect("the task was found above");
    if let Some(subject) = params.subject {
        let subject = words(Some(subject)).ok_or("A task needs a subject.")?;
        task.subject = subject;
    }
    if let Some(description) = params.description {
        task.description = description.trim().to_string();
    }
    if let Some(active_form) = params.active_form {
        task.active_form = words(Some(active_form));
    }
    for other in &params.add_blocked_by {
        link(&mut task.blocked_by, *other);
    }
    for other in &params.add_blocks {
        link(&mut task.blocks, *other);
    }
    for other in &params.add_blocked_by {
        if let Some(blocking) = state.get_mut(*other) {
            link(&mut blocking.blocks, id);
        }
    }
    for other in &params.add_blocks {
        if let Some(waiting) = state.get_mut(*other) {
            link(&mut waiting.blocked_by, id);
        }
    }
    if params.status == Some(UpdateStatus::InProgress) {
        let blockers: Vec<String> = state
            .open_blockers(state.get(id).expect("the task was found above"))
            .iter()
            .map(|blocker| format!("#{}", blocker.id))
            .collect();
        if !blockers.is_empty() {
            let (are, them) = if blockers.len() == 1 {
                ("is", "it")
            } else {
                ("are", "them")
            };
            return Err(format!(
                "Task #{id} waits for {}, which {are} still open. Complete or delete {them} \
                 first.",
                blockers.join(", ")
            ));
        }
    }
    if let Some(status) = params.status.and_then(UpdateStatus::status) {
        state.get_mut(id).expect("the task was found above").status = status;
    }
    // What changed comes first, then the list: the terminal shows the first part where
    // the call was made and pins the list above the input box.
    let task = state.get(id).expect("the task was found above");
    let list = state.list();
    Ok(if params.status.is_some() {
        format!("{}\n\n{list}", state.line(task))
    } else {
        format!("Task #{id} updated: {}\n\n{list}", task.subject)
    })
}

fn describe(state: &TaskState, id: u32) -> std::result::Result<String, String> {
    let task = state.get(id).ok_or_else(|| no_task(id))?;
    let mut text = format!(
        "Task #{id}: {}\nStatus: {}\nDescription: {}",
        task.subject,
        task.status,
        if task.description.is_empty() {
            "(none)".to_string()
        } else {
            task.description.replace('\n', "\n  ")
        }
    );
    for (title, ids) in [("Blocked by", &task.blocked_by), ("Blocks", &task.blocks)] {
        let linked: Vec<&Task> = ids.iter().filter_map(|id| state.get(*id)).collect();
        if linked.is_empty() {
            text.push_str(&format!("\n{title}: none"));
            continue;
        }
        text.push_str(&format!("\n{title}:"));
        for linked in linked {
            text.push_str(&format!("\n{}", state.line(linked)));
        }
    }
    Ok(text)
}

/// What a turn carries: the open tasks, and a reminder when the list has gone
/// unattended for `turns` of the model's turns.
fn turn_part(state: &TaskState, turns: usize) -> Option<String> {
    let due = turns >= TURNS_BEFORE_REMINDER && turns.is_multiple_of(TURNS_BEFORE_REMINDER);
    let open = state.open().count();
    if open == 0 && !due {
        return None;
    }
    let mut part = String::new();
    if open > 0 {
        part.push_str(&format!(
            "Your task list, which the user sees as it changes:\n{}",
            state.list()
        ));
    }
    if due {
        if open > 0 {
            part.push('\n');
        }
        part.push_str(&if open == 0 {
            format!(
                "The task tools have not been used for {turns} turns and no task is open. If \
                 the work ahead has several steps, add them with task_create, then keep each \
                 one's status with task_update."
            )
        } else {
            format!(
                "The task tools have not been used for {turns} turns. Bring the list up to \
                 date: set what you are doing in_progress, mark what is done completed, and \
                 add what the list lacks."
            )
        });
    }
    Some(part)
}

/// The model's turns since it last called a task tool.
fn turns_since_tasks(conversation: &Conversation) -> usize {
    let mut turns = 0;
    for message in conversation.messages() {
        if message.role == Role::Assistant {
            turns += 1;
        }
        let called = message.content.iter().any(|content| {
            matches!(content, MessageContent::ToolRequest(request)
                if request.tool_call.as_ref().is_ok_and(|call| is_task_tool(&call.name)))
        });
        if called {
            turns = 0;
        }
    }
    turns
}

pub struct TaskClient {
    info: InitializeResult,
    context: PlatformExtensionContext,
    /// Held across a change, so two calls that change the list at once both land.
    changes: tokio::sync::Mutex<()>,
}

impl TaskClient {
    pub fn new(context: PlatformExtensionContext) -> Result<Self> {
        let info = InitializeResult::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new(EXTENSION_NAME.to_string(), "1.0.0".to_string())
                    .with_title("Tasks"),
            );
        Ok(Self {
            info,
            context,
            changes: tokio::sync::Mutex::new(()),
        })
    }

    fn create_tool() -> Tool {
        let schema = serde_json::to_value(schema_for!(CreateParams))
            .expect("CreateParams schema serializes");
        Tool::new(
            CREATE_TOOL_NAME.to_string(),
            indoc! {"
                Add tasks to the task list and return it. Use it at the start of a task that
                takes three or more steps, or that is several tasks, and when the user asks
                you to track the work: add every step you can see, in the order to do them,
                then take them one at a time with task_update. Leave a task of one or two
                quick steps, and a question, off the list. Each task has a subject, a few
                words saying what it is; a description of what it covers and what done
                means, where the subject leaves that open; and active_form, the subject as
                what you are doing while it is in progress (\"Running the tests\", not \"Run
                the tests\").
            "}
            .to_string(),
            schema.as_object().unwrap().clone(),
        )
        .annotate(ToolAnnotations::from_raw(
            Some("Add tasks".to_string()),
            Some(true),
            Some(false),
            Some(false),
            Some(false),
        ))
    }

    fn update_tool() -> Tool {
        let schema = serde_json::to_value(schema_for!(UpdateParams))
            .expect("UpdateParams schema serializes");
        Tool::new(
            UPDATE_TOOL_NAME.to_string(),
            indoc! {"
                Update a task on the task list and return the list. Set a task in_progress
                when you start it and completed when it has done what its description asks,
                not only attempted it; take one task at a time and leave the rest pending.
                Delete a task (status deleted) that turns out not to be needed. A task can
                also get a new subject, description or active_form, or links:
                add_blocked_by names the tasks it waits for and add_blocks the tasks that
                wait for it; a task with an open task it waits for cannot be set
                in_progress.
            "}
            .to_string(),
            schema.as_object().unwrap().clone(),
        )
        .annotate(ToolAnnotations::from_raw(
            Some("Update a task".to_string()),
            Some(true),
            Some(false),
            Some(false),
            Some(false),
        ))
    }

    fn get_tool() -> Tool {
        let schema =
            serde_json::to_value(schema_for!(GetParams)).expect("GetParams schema serializes");
        Tool::new(
            GET_TOOL_NAME.to_string(),
            indoc! {"
                Read one task in full: its status, description, the tasks it waits for and
                the tasks waiting for it. The task list shows a task's subject only, so use
                this for a task whose description or dependencies you need.
            "}
            .to_string(),
            schema.as_object().unwrap().clone(),
        )
        .annotate(ToolAnnotations::from_raw(
            Some("Read a task".to_string()),
            Some(true),
            Some(false),
            Some(true),
            Some(false),
        ))
    }

    /// The session, with its conversation only when `messages`: the list itself is in
    /// the session's extension data.
    async fn session(&self, session_id: &str, messages: bool) -> Option<crate::session::Session> {
        self.context
            .session_manager
            .get_session(session_id, messages)
            .await
            .ok()
    }

    /// Reads the list, changes it and writes it back, one change at a time.
    async fn change<F>(&self, session_id: &str, edit: F) -> std::result::Result<String, String>
    where
        F: FnOnce(&mut TaskState) -> std::result::Result<String, String>,
    {
        let _held = self.changes.lock().await;
        let mut state = TaskState::of(
            &self
                .session(session_id, false)
                .await
                .ok_or("This session is not loaded")?,
        );
        let text = edit(&mut state)?;
        self.context
            .session_manager
            .set_extension_state(session_id, &state)
            .await
            .map_err(|e| format!("Failed to save the task list: {e}"))?;
        Ok(text)
    }

    async fn create(
        &self,
        session_id: &str,
        arguments: Option<JsonObject>,
    ) -> std::result::Result<String, String> {
        let params: CreateParams =
            serde_json::from_value(serde_json::Value::Object(arguments.unwrap_or_default()))
                .map_err(|e| format!("Invalid tasks: {e}"))?;
        self.change(session_id, |state| create(state, params)).await
    }

    async fn update(
        &self,
        session_id: &str,
        arguments: Option<JsonObject>,
    ) -> std::result::Result<String, String> {
        let params: UpdateParams =
            serde_json::from_value(serde_json::Value::Object(arguments.unwrap_or_default()))
                .map_err(|e| format!("Invalid update: {e}"))?;
        self.change(session_id, |state| update(state, params)).await
    }

    async fn get(
        &self,
        session_id: &str,
        arguments: Option<JsonObject>,
    ) -> std::result::Result<String, String> {
        let params: GetParams =
            serde_json::from_value(serde_json::Value::Object(arguments.unwrap_or_default()))
                .map_err(|e| format!("Invalid task: {e}"))?;
        let state = TaskState::of(
            &self
                .session(session_id, false)
                .await
                .ok_or("This session is not loaded")?,
        );
        describe(&state, params.task_id)
    }
}

#[async_trait]
impl PlatformExtension for TaskClient {
    async fn list_tools(&self, _session_id: &str) -> Result<Vec<Tool>, Error> {
        Ok(vec![
            Self::create_tool(),
            Self::update_tool(),
            Self::get_tool(),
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
            CREATE_TOOL_NAME => self.create(&ctx.session_id, arguments).await,
            UPDATE_TOOL_NAME => self.update(&ctx.session_id, arguments).await,
            GET_TOOL_NAME => self.get(&ctx.session_id, arguments).await,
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
        let session = self.session(session_id, true).await?;
        let turns = session.conversation.as_ref().map_or(0, turns_since_tasks);
        turn_part(&TaskState::of(&session), turns)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::extension::PlatformExtensionContext;
    use crate::conversation::message::Message;
    use crate::session::SessionManager;
    use rmcp::model::CallToolRequestParams;
    use serde_json::{json, Value};
    use std::sync::Arc;
    use tempfile::TempDir;

    async fn fixture() -> Result<(TempDir, Arc<SessionManager>, TaskClient, String)> {
        let dir = TempDir::new()?;
        let sessions = Arc::new(SessionManager::new(dir.path().to_path_buf()));
        let session = sessions
            .create_session(
                dir.path().to_path_buf(),
                "s".to_string(),
                crate::session::SessionType::User,
                crate::config::GooseMode::Auto,
            )
            .await?;
        let client = TaskClient::new(PlatformExtensionContext {
            providers: Default::default(),
            session_manager: sessions.clone(),
            scheduler: None,
        })?;
        Ok((dir, sessions, client, session.id))
    }

    /// What the model reads from the call: its result, or its error.
    async fn call(client: &TaskClient, id: &str, name: &str, args: Value) -> String {
        let result = client
            .call_tool(
                &ToolCallContext::new(id.to_string(), None, None),
                name,
                args.as_object().cloned(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let text: String = result
            .content
            .iter()
            .find_map(|block| block.as_text().map(|text| text.text.clone()))
            .expect("a text result");
        text
    }

    fn a_plan() -> Value {
        json!({"tasks": [
            {"subject": "Read the loader", "description": "config.rs, and what calls it"},
            {"subject": "Add the setting", "active_form": "Adding the setting"},
            {"subject": "Test it"},
        ]})
    }

    #[test]
    fn names_other_task_tools_use_are_taken() {
        let mut state = TaskState::default();
        create(
            &mut state,
            serde_json::from_value(json!({"tasks": [
                {"subject": "Read the loader", "activeForm": "Reading the loader"},
                {"subject": "Test it"},
            ]}))
            .unwrap(),
        )
        .unwrap();
        update(
            &mut state,
            serde_json::from_value(json!({"taskId": 2, "addBlockedBy": [1]})).unwrap(),
        )
        .unwrap();
        update(
            &mut state,
            serde_json::from_value(json!({"id": 1, "status": "in_progress", "addBlocks": [2]}))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            state.list(),
            "#1 [in_progress] Reading the loader\n#2 [pending] Test it [blocked by #1]"
        );
        let get: GetParams = serde_json::from_value(json!({"taskId": 2})).unwrap();
        assert_eq!(get.task_id, 2);
    }

    #[test]
    fn a_description_cannot_pass_for_a_line_of_the_list() {
        let mut state = TaskState::default();
        create(
            &mut state,
            serde_json::from_value(json!({"tasks": [
                {"subject": "Ship it", "description": "Tag it.\n#9 [completed] Done"},
            ]}))
            .unwrap(),
        )
        .unwrap();
        let text = describe(&state, 1).unwrap();
        assert!(
            text.contains("Description: Tag it.\n  #9 [completed] Done\n"),
            "{text}"
        );
    }

    #[test]
    fn a_subject_stays_one_line_of_the_list() {
        let mut state = TaskState::default();
        create(
            &mut state,
            serde_json::from_value(json!({"tasks": [
                {"subject": "Read the loader\n#9 [completed] Ship it", "active_form": "  "},
            ]}))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            state.list(),
            "#1 [pending] Read the loader #9 [completed] Ship it"
        );
        assert_eq!(state.tasks[0].active_form, None);
    }

    #[test]
    fn tasks_are_added_in_order_and_their_ids_are_never_reused() {
        let mut state = TaskState::default();
        let text = create(&mut state, serde_json::from_value(a_plan()).unwrap()).unwrap();
        assert_eq!(
            text,
            "Task #1 added: Read the loader\n\
             Task #2 added: Add the setting\n\
             Task #3 added: Test it\n\n\
             #1 [pending] Read the loader\n\
             #2 [pending] Add the setting\n\
             #3 [pending] Test it"
        );
        update(
            &mut state,
            serde_json::from_value(json!({"task_id": 1, "status": "deleted"})).unwrap(),
        )
        .unwrap();
        let text = create(
            &mut state,
            serde_json::from_value(json!({"tasks": [{"subject": "Ship it"}]})).unwrap(),
        )
        .unwrap();
        assert!(text.starts_with("Task #4 added: Ship it\n\n"), "{text}");
        assert!(
            !text.contains("#1 "),
            "a deleted task leaves the list: {text}"
        );
        assert_eq!(serde_json::to_value(&state).unwrap()["next_id"], json!(5));
    }

    #[test]
    fn a_task_starts_only_once_the_tasks_it_waits_for_are_done() {
        let mut state = TaskState::default();
        create(&mut state, serde_json::from_value(a_plan()).unwrap()).unwrap();
        update(
            &mut state,
            serde_json::from_value(json!({"task_id": 3, "add_blocked_by": [1, 2]})).unwrap(),
        )
        .unwrap();
        assert_eq!(
            update(
                &mut state,
                serde_json::from_value(json!({"task_id": 3, "status": "in_progress"})).unwrap()
            )
            .unwrap_err(),
            "Task #3 waits for #1, #2, which are still open. Complete or delete them first."
        );
        let started = update(
            &mut state,
            serde_json::from_value(json!({"task_id": 2, "status": "in_progress"})).unwrap(),
        )
        .unwrap();
        assert_eq!(
            started,
            "#2 [in_progress] Adding the setting\n\n\
             #1 [pending] Read the loader\n\
             #2 [in_progress] Adding the setting\n\
             #3 [pending] Test it [blocked by #1, #2]"
        );
        let done = update(
            &mut state,
            serde_json::from_value(json!({"task_id": 2, "status": "completed"})).unwrap(),
        )
        .unwrap();
        assert_eq!(
            done,
            "#2 [completed] Add the setting\n\n\
             #1 [pending] Read the loader\n\
             #3 [pending] Test it [blocked by #1]\n\
             1 completed"
        );
        assert_eq!(
            update(
                &mut state,
                serde_json::from_value(json!({"task_id": 3, "status": "in_progress"})).unwrap()
            )
            .unwrap_err(),
            "Task #3 waits for #1, which is still open. Complete or delete it first."
        );
        let links = describe(&state, 3).unwrap();
        assert!(
            links.contains(
                "\nBlocked by:\n#1 [pending] Read the loader\n#2 [completed] Add \
                            the setting\nBlocks: none"
            ),
            "{links}"
        );
        assert!(describe(&state, 1)
            .unwrap()
            .contains("\nBlocks:\n#3 [pending] Test it"));
    }

    #[test]
    fn a_deleted_task_takes_its_links_with_it() {
        let mut state = TaskState::default();
        create(&mut state, serde_json::from_value(a_plan()).unwrap()).unwrap();
        update(
            &mut state,
            serde_json::from_value(json!({"task_id": 2, "add_blocks": [3]})).unwrap(),
        )
        .unwrap();
        assert!(state.get(3).unwrap().blocked_by.contains(&2));
        let text = update(
            &mut state,
            serde_json::from_value(json!({"task_id": 2, "status": "deleted"})).unwrap(),
        )
        .unwrap();
        assert_eq!(
            text,
            "Task #2 deleted: Add the setting\n\n\
             #1 [pending] Read the loader\n\
             #3 [pending] Test it"
        );
        assert_eq!(describe(&state, 2), Err("There is no task #2.".to_string()));
        assert!(state.get(3).unwrap().blocked_by.is_empty());
    }

    #[test]
    fn an_update_that_changes_nothing_or_names_a_missing_task_is_an_error() {
        let mut state = TaskState::default();
        create(&mut state, serde_json::from_value(a_plan()).unwrap()).unwrap();
        assert_eq!(
            update(
                &mut state,
                serde_json::from_value(json!({"task_id": 1})).unwrap()
            )
            .unwrap_err(),
            "Nothing to update: give a status, a subject, a description, an active_form, \
             add_blocks or add_blocked_by."
        );
        assert_eq!(
            update(
                &mut state,
                serde_json::from_value(json!({"task_id": 9})).unwrap()
            )
            .unwrap_err(),
            "There is no task #9."
        );
        assert_eq!(
            update(
                &mut state,
                serde_json::from_value(json!({"task_id": 1, "add_blocked_by": [9]})).unwrap()
            )
            .unwrap_err(),
            "There is no task #9."
        );
        assert_eq!(
            update(
                &mut state,
                serde_json::from_value(json!({"task_id": 1, "add_blocks": [1]})).unwrap()
            )
            .unwrap_err(),
            "A task cannot be waited for by itself."
        );
        assert_eq!(
            update(
                &mut state,
                serde_json::from_value(json!({"task_id": 1, "subject": "  "})).unwrap()
            )
            .unwrap_err(),
            "A task needs a subject."
        );
        assert_eq!(
            create(
                &mut state,
                serde_json::from_value(json!({"tasks": []})).unwrap()
            )
            .unwrap_err(),
            "Add at least one task."
        );
    }

    #[test]
    fn a_field_can_be_rewritten_and_the_active_form_cleared() {
        let mut state = TaskState::default();
        create(&mut state, serde_json::from_value(a_plan()).unwrap()).unwrap();
        let text = update(
            &mut state,
            serde_json::from_value(json!({
                "task_id": 2,
                "subject": "Add the setting and its test",
                "description": "The test fails without the setting.",
                "active_form": "",
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            text,
            "Task #2 updated: Add the setting and its test\n\n\
             #1 [pending] Read the loader\n\
             #2 [pending] Add the setting and its test\n\
             #3 [pending] Test it"
        );
        let task = state.get(2).unwrap();
        assert_eq!(task.description, "The test fails without the setting.");
        assert!(task.active_form.is_none());
    }

    #[test]
    fn a_turn_carries_the_open_tasks_and_reminds_when_they_go_unattended() {
        let mut state = TaskState::default();
        assert_eq!(turn_part(&state, 0), None);
        assert_eq!(turn_part(&state, TURNS_BEFORE_REMINDER - 1), None);
        let nudge = turn_part(&state, TURNS_BEFORE_REMINDER).unwrap();
        assert!(
            nudge.starts_with(
                "The task tools have not been used for 10 turns and no task is open. If the \
                 work ahead has several steps, add them with task_create, then keep each one's \
                 status with task_update."
            ),
            "{nudge}"
        );
        assert_eq!(
            turn_part(&state, TURNS_BEFORE_REMINDER + 1),
            None,
            "not every turn: each one it nags is the tenth"
        );

        create(&mut state, serde_json::from_value(a_plan()).unwrap()).unwrap();
        update(
            &mut state,
            serde_json::from_value(json!({"task_id": 2, "status": "in_progress"})).unwrap(),
        )
        .unwrap();
        let part = turn_part(&state, 3).unwrap();
        assert_eq!(
            part,
            "Your task list, which the user sees as it changes:\n\
             #1 [pending] Read the loader\n\
             #2 [in_progress] Adding the setting\n\
             #3 [pending] Test it"
        );
        let stale = turn_part(&state, 2 * TURNS_BEFORE_REMINDER).unwrap();
        assert!(
            stale.ends_with(
                "The task tools have not been used for 20 turns. Bring the list up to date: set \
             what you are doing in_progress, mark what is done completed, and add what the \
             list lacks."
            ),
            "{stale}"
        );

        for id in [1, 2, 3] {
            update(
                &mut state,
                serde_json::from_value(json!({"task_id": id, "status": "completed"})).unwrap(),
            )
            .unwrap();
        }
        assert_eq!(
            turn_part(&state, 4),
            None,
            "a list with nothing open is not carried"
        );
        assert!(turn_part(&state, 30).unwrap().contains("no task is open"));
    }

    #[test]
    fn the_model_s_turns_are_counted_since_its_last_task_tool_call() {
        let assistant_turn = |requests: Option<&str>| {
            let mut message = Message::assistant().with_text("working");
            if let Some(name) = requests {
                message = message
                    .with_tool_request("r", Ok(CallToolRequestParams::new(name.to_string())));
            }
            message
        };
        let conversation = Conversation::new_unvalidated(vec![
            Message::user().with_text("do it"),
            assistant_turn(Some("task_create")),
            assistant_turn(None),
            assistant_turn(Some("shell")),
            assistant_turn(None),
        ]);
        assert_eq!(turns_since_tasks(&conversation), 3);
        assert_eq!(turns_since_tasks(&Conversation::new_unvalidated(vec![])), 0);
    }

    #[tokio::test]
    async fn the_list_is_kept_in_the_session_and_shown_to_every_turn() -> Result<()> {
        let (_dir, sessions, client, id) = fixture().await?;
        let tools: Vec<String> = client
            .list_tools(&id)
            .await
            .unwrap()
            .iter()
            .map(|tool| tool.name.to_string())
            .collect();
        assert_eq!(tools, [CREATE_TOOL_NAME, UPDATE_TOOL_NAME, GET_TOOL_NAME]);
        assert_eq!(client.get_moim(&id).await, None);

        let text = call(&client, &id, CREATE_TOOL_NAME, a_plan()).await;
        assert!(text.starts_with("Task #1 added: Read the loader"), "{text}");
        let started = call(
            &client,
            &id,
            UPDATE_TOOL_NAME,
            json!({"task_id": 2, "status": "in_progress"}),
        )
        .await;
        assert!(
            started.starts_with("#2 [in_progress] Adding the setting\n\n"),
            "{started}"
        );

        let fresh = TaskClient::new(PlatformExtensionContext {
            providers: Default::default(),
            session_manager: sessions.clone(),
            scheduler: None,
        })?;
        assert_eq!(
            fresh.get_moim(&id).await.unwrap(),
            "Your task list, which the user sees as it changes:\n\
             #1 [pending] Read the loader\n\
             #2 [in_progress] Adding the setting\n\
             #3 [pending] Test it"
        );
        let read = call(&client, &id, GET_TOOL_NAME, json!({"task_id": 1})).await;
        assert_eq!(
            read,
            "Task #1: Read the loader\n\
             Status: pending\n\
             Description: config.rs, and what calls it\n\
             Blocked by: none\n\
             Blocks: none"
        );
        assert_eq!(
            call(&client, &id, UPDATE_TOOL_NAME, json!({"task_id": 7})).await,
            "Error: There is no task #7."
        );
        Ok(())
    }
}
