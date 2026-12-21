mod code_tools;
mod edit;
pub mod image;
pub mod reads;
pub mod sandbox;
pub mod shell;
mod shell_output_streaming;
mod shell_process;
pub mod tree;

use crate::agents::platform_extensions::PlatformExtension;
use crate::agents::ToolCallContext;
use anyhow::Result;
use async_trait::async_trait;
use edit::{EditTools, FileEditParams, FileWriteParams};
use image::{ImageReadParams, ImageTool};
use indoc::indoc;
use oi_kit_agent::mcp::client::Error;
use rmcp::model::{
    Annotations, CallToolResult, ContentBlock, Implementation, InitializeResult, JsonObject,
    ServerCapabilities, TextContent, Tool, ToolAnnotations,
};
use schemars::{schema_for, JsonSchema};
use serde_json::Value;
use shell::{shell_display_name, ShellOutput, ShellParams, ShellTool};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tree::{TreeParams, TreeTool};

pub static EXTENSION_NAME: &str = "developer";

/// rabies: the tool calls of one turn run at the same time, so the ones that
/// change files take turns, and two edits to one file both land.
static WRITING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn visible_text(text: impl Into<String>) -> ContentBlock {
    ContentBlock::Text(
        TextContent::new(text).with_annotations(Annotations::default().with_priority(0.0)),
    )
}

pub struct DeveloperClient {
    info: InitializeResult,
    shell_tool: Arc<ShellTool>,
    edit_tools: Arc<EditTools>,
    tree_tool: Arc<TreeTool>,
    image_tool: Arc<ImageTool>,
    /// Lets a tool see its session's mode: plan mode shells run read-only, and plan
    /// mode refuses writes here even if an approval rule would let one through.
    sessions: Option<Arc<crate::session::SessionManager>>,
}

fn developer_instructions() -> &'static str {
    if cfg!(windows) {
        indoc! {"
            Use the developer extension to build software and operate a terminal.

            Make sure to use the tools *efficiently* - reading all the content you need in as few
            iterations as possible and then making the requested edits or running commands. You are
            responsible for managing your context window, and to minimize unnecessary turns which
            cost the user money.

            For editing software, prefer the flow of using tree to understand the codebase structure
            and file sizes. When you need to search, prefer findstr or Select-String (via shell).
            Then use type or Get-Content to gather the context you need, always reading before
            editing. Use write and edit to efficiently make changes. Test and verify as appropriate.
        "}
    } else {
        indoc! {"
            Use the developer extension to build software and operate a terminal.

            Make sure to use the tools *efficiently* - reading all the content you need in as few
            iterations as possible and then making the requested edits or running commands. You are
            responsible for managing your context window, and to minimize unnecessary turns which
            cost the user money.

            For editing software, prefer the flow of using tree to understand the codebase structure
            and file sizes. When you need to search, prefer rg which correctly respects gitignored
            content. Read Rust and TypeScript by item with excerpt (outline, show, uses), and other
            files through the shell, always reading before editing. Use edit for one replacement,
            splice for several hunks or files at once, and write for a new file. Test and verify as
            appropriate.

            When running Python scripts or commands, always use `python3` instead of `python`.
        "}
    }
}

impl DeveloperClient {
    pub fn new() -> Result<Self> {
        let info = InitializeResult::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(EXTENSION_NAME, "1.0.0").with_title("Developer"))
            .with_instructions(developer_instructions());

        Ok(Self {
            info,
            shell_tool: Arc::new(ShellTool::new()),
            edit_tools: Arc::new(EditTools::new()),
            tree_tool: Arc::new(TreeTool::new()),
            image_tool: Arc::new(ImageTool::new()),
            sessions: None,
        })
    }

    pub fn with_context(
        context: crate::agents::extension::PlatformExtensionContext,
    ) -> Result<Self> {
        Ok(Self {
            sessions: Some(context.session_manager),
            ..Self::new()?
        })
    }

    /// The sandbox the shell runs in during plan mode, or `None` outside it: read-only,
    /// with the network to read from, whichever mode the session came from (Eli: plan
    /// mode needs the web to build a plan, and is the same mode wherever it starts).
    async fn plan_sandbox(&self, session_id: &str) -> Option<sandbox::SandboxPolicy> {
        let sessions = self.sessions.as_ref()?;
        let session = sessions.get_session(session_id, false).await.ok()?;
        (session.goose_mode == crate::config::GooseMode::Plan)
            .then_some(sandbox::SandboxPolicy::ReadOnly { network: true })
    }

    fn schema<T: JsonSchema>() -> JsonObject {
        serde_json::to_value(schema_for!(T))
            .expect("schema serialization should succeed")
            .as_object()
            .expect("schema should serialize to an object")
            .clone()
    }

    fn parse_args<T: serde::de::DeserializeOwned>(
        arguments: Option<JsonObject>,
    ) -> Result<T, String> {
        let value = arguments
            .map(Value::Object)
            .ok_or_else(|| "Missing arguments".to_string())?;
        serde_json::from_value(value).map_err(|e| format!("Failed to parse arguments: {e}"))
    }

    pub(crate) fn get_tools() -> Vec<Tool> {
        vec![
            Tool::new(
                "write".to_string(),
                "Create a new file or overwrite an existing file. Creates parent directories if needed.".to_string(),
                Self::schema::<FileWriteParams>(),
            )
            .annotate(ToolAnnotations::from_raw(
                Some("Write".to_string()),
                Some(false),
                Some(true),
                Some(false),
                Some(false),
            )),
            Tool::new(
                "edit".to_string(),
                "Edit a file by finding and replacing text. The before text must match exactly and uniquely. Use empty after text to delete.".to_string(),
                Self::schema::<FileEditParams>(),
            )
            .annotate(ToolAnnotations::from_raw(
                Some("Edit".to_string()),
                Some(false),
                Some(true),
                Some(false),
                Some(false),
            )),
            {
                let shell = shell_display_name();
                let newline_note = if shell == "cmd" {
                    " Commands must be on a single line — cmd.exe silently truncates at the \
                     first newline. Use `&` to chain (e.g. `echo a & echo b`) or set \
                     GOOSE_SHELL=powershell for multi-line support."
                } else {
                    ""
                };
                let description = format!(
                    "Execute a shell command in the current dir. Commands run under `{shell}` \
                     (set GOOSE_SHELL to override) - write command strings in that shell's \
                     syntax.{newline_note} Returns an object with stdout and stderr as separate \
                     fields. The output of each stream is limited to up to 2000 lines, and \
                     longer outputs will be saved to a temporary file.",
                );
                Tool::new("shell".to_string(), description, Self::schema::<ShellParams>())
            }
            .with_output_schema::<ShellOutput>()
            .annotate(ToolAnnotations::from_raw(
                Some("Shell".to_string()),
                Some(false),
                Some(true),
                Some(false),
                Some(true),
            )),
            Tool::new(
                "tree".to_string(),
                "List a directory tree with line counts. Traversal respects .gitignore rules. \
                 Cloud-storage placeholders that are not downloaded to this machine are listed \
                 by size instead of being read."
                    .to_string(),
                Self::schema::<TreeParams>(),
            )
            .annotate(ToolAnnotations::from_raw(
                Some("Tree".to_string()),
                Some(true),
                Some(false),
                Some(true),
                Some(false),
            )),
            Tool::new(
                "read_image".to_string(),
                "Read IMAGE FILES ONLY (png, jpeg, gif, and webp) from a local file path or http(s) URL and return image content for inspection. To read code, use excerpt; read other text files through the shell tool.".to_string(),
                Self::schema::<ImageReadParams>(),
            )
            .annotate(ToolAnnotations::from_raw(
                Some("Read Image".to_string()),
                Some(false),
                Some(false),
                Some(true),
                Some(true),
            )),
            Tool::new(
                code_tools::EXCERPT.to_string(),
                code_tools::EXCERPT_DESCRIPTION.to_string(),
                Self::schema::<code_tools::ExcerptParams>(),
            )
            .annotate(ToolAnnotations::from_raw(
                Some("Excerpt".to_string()),
                Some(true),
                Some(false),
                Some(true),
                Some(false),
            )),
            Tool::new(
                code_tools::SPLICE.to_string(),
                code_tools::SPLICE_DESCRIPTION.to_string(),
                Self::schema::<code_tools::SpliceParams>(),
            )
            .annotate(ToolAnnotations::from_raw(
                Some("Splice".to_string()),
                Some(false),
                Some(true),
                Some(false),
                Some(false),
            )),
        ]
    }
}

#[async_trait]
impl PlatformExtension for DeveloperClient {
    async fn list_tools(&self, _session_id: &str) -> Result<Vec<Tool>, Error> {
        Ok(Self::get_tools())
    }

    async fn call_tool(
        &self,
        ctx: &ToolCallContext,
        name: &str,
        arguments: Option<JsonObject>,
        cancel_token: CancellationToken,
    ) -> Result<CallToolResult, Error> {
        let working_dir = ctx.working_dir.as_deref();
        let plan_sandbox = self.plan_sandbox(&ctx.session_id).await;
        // rabies: the file tools keep out of the places the shell may neither read nor
        // write, under the same policy.
        let policy = plan_sandbox.unwrap_or_else(sandbox::SandboxPolicy::configured);
        let private = || sandbox::Private::under(policy, working_dir);
        let refused = |refusal: String| Ok(CallToolResult::error(vec![visible_text(refusal)]));
        if plan_sandbox.is_some() && matches!(name, "write" | "edit" | "splice") {
            return Ok(CallToolResult::error(vec![visible_text(
                "Plan mode is read-only: no files were changed. Present the plan with \
                 present_plan; once it is approved, make the change.",
            )]));
        }
        match name {
            "shell" => match Self::parse_args::<ShellParams>(arguments) {
                Ok(params) => {
                    // rabies: excerpt's and splice's guards see the command first.
                    if let Some(reason) = code_tools::refusal(&params.command, working_dir).await {
                        return Ok(ShellTool::error_result(&reason, None));
                    }
                    Ok(self
                        .shell_tool
                        .shell_with_policy(
                            params,
                            working_dir,
                            Some(&ctx.session_id),
                            ctx.notification_emitter().cloned(),
                            cancel_token,
                            policy,
                        )
                        .await)
                }
                Err(error) => Ok(ShellTool::error_result(&format!("Error: {error}"), None)),
            },
            "write" => match Self::parse_args::<FileWriteParams>(arguments) {
                Ok(params) => {
                    let path = edit::resolve_path(&params.path, working_dir);
                    if let Some(refusal) = private().write_refusal(&path) {
                        return refused(refusal);
                    }
                    let _writing = WRITING.lock().await;
                    // rabies: a file changed since the session saw it is not written whole.
                    if path.exists() {
                        if let Some(reason) = reads::stale_write(&ctx.session_id, &path) {
                            return Ok(CallToolResult::error(vec![visible_text(reason)]));
                        }
                    }
                    let result = self.edit_tools.file_write_with_cwd(params, working_dir);
                    reads::keep(&ctx.session_id, &path, &result);
                    Ok(result)
                }
                Err(error) => Ok(CallToolResult::error(vec![visible_text(format!(
                    "Error: {error}"
                ))])),
            },
            "edit" => match Self::parse_args::<FileEditParams>(arguments) {
                Ok(params) => {
                    let path = edit::resolve_path(&params.path, working_dir);
                    if let Some(refusal) = private().write_refusal(&path) {
                        return refused(refusal);
                    }
                    let _writing = WRITING.lock().await;
                    let result = self.edit_tools.file_edit_with_cwd(params, working_dir);
                    reads::keep(&ctx.session_id, &path, &result);
                    Ok(result)
                }
                Err(error) => Ok(CallToolResult::error(vec![visible_text(format!(
                    "Error: {error}"
                ))])),
            },
            "tree" => match Self::parse_args::<TreeParams>(arguments) {
                Ok(params) => Ok(self
                    .tree_tool
                    .tree_with_cwd(params, working_dir, &private())),
                Err(error) => Ok(CallToolResult::error(vec![visible_text(format!(
                    "Error: {error}"
                ))])),
            },
            "read_image" => match Self::parse_args::<ImageReadParams>(arguments) {
                Ok(params) => {
                    if let Some(refusal) = image::local_path(&params.source, working_dir)
                        .and_then(|path| private().refusal(&path))
                    {
                        return refused(refusal);
                    }
                    Ok(self
                        .image_tool
                        .image_read_with_cwd(params, working_dir)
                        .await)
                }
                Err(error) => Ok(CallToolResult::error(vec![visible_text(format!(
                    "Error: {error}"
                ))])),
            },
            code_tools::EXCERPT => match Self::parse_args::<code_tools::ExcerptParams>(arguments) {
                Ok(params) => {
                    let shown = params.op == code_tools::ExcerptOp::Show;
                    if let Some(refusal) = params
                        .path
                        .as_deref()
                        .and_then(|path| private().refusal(&edit::resolve_path(path, working_dir)))
                    {
                        return refused(refusal);
                    }
                    // excerpt walks directories itself, so it reads only where the shell
                    // may: under the read-only sandbox, while the shell is confined.
                    let confined = policy != sandbox::SandboxPolicy::Off;
                    let result =
                        code_tools::excerpt(params, working_dir, confined, cancel_token).await;
                    if shown && result.is_error != Some(true) {
                        for path in code_tools::shown_paths(&result) {
                            reads::record(&ctx.session_id, &edit::resolve_path(&path, working_dir));
                        }
                    }
                    Ok(result)
                }
                Err(error) => Ok(CallToolResult::error(vec![visible_text(format!(
                    "Error: {error}"
                ))])),
            },
            code_tools::SPLICE => match Self::parse_args::<code_tools::SpliceParams>(arguments) {
                Ok(params) => {
                    let private = private();
                    if let Some(refusal) =
                        code_tools::changed_paths(&params.script).find_map(|path| {
                            private.write_refusal(&edit::resolve_path(path, working_dir))
                        })
                    {
                        return refused(refusal);
                    }
                    let _writing = WRITING.lock().await;
                    let script = (!params.dry_run).then(|| params.script.clone());
                    let result = code_tools::splice(params, working_dir, cancel_token).await;
                    if let Some(script) = script.filter(|_| result.is_error != Some(true)) {
                        for path in code_tools::changed_paths(&script) {
                            reads::record(&ctx.session_id, &edit::resolve_path(path, working_dir));
                        }
                    }
                    Ok(result)
                }
                Err(error) => Ok(CallToolResult::error(vec![visible_text(format!(
                    "Error: {error}"
                ))])),
            },
            _ => Ok(CallToolResult::error(vec![visible_text(format!(
                "Error: Unknown tool: {name}"
            ))])),
        }
    }

    fn get_info(&self) -> Option<&InitializeResult> {
        Some(&self.info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::ContentBlock;
    use rmcp::object;
    use std::fs;

    #[test]
    fn developer_tools_are_flat() {
        let names: Vec<String> = DeveloperClient::get_tools()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();

        assert_eq!(
            names,
            vec![
                "write",
                "edit",
                "shell",
                "tree",
                "read_image",
                "excerpt",
                "splice"
            ]
        );
    }

    #[test]
    fn read_image_annotations_reflect_network_access() {
        let read_image = DeveloperClient::get_tools()
            .into_iter()
            .find(|tool| tool.name == "read_image")
            .unwrap();
        let annotations = read_image.annotations.unwrap();

        assert_eq!(annotations.read_only_hint, Some(false));
        assert_eq!(annotations.open_world_hint, Some(true));
    }

    #[test]
    fn read_image_description_identifies_its_image_only_purpose() {
        let read_image = DeveloperClient::get_tools()
            .into_iter()
            .find(|tool| tool.name == "read_image")
            .unwrap();

        assert_eq!(
            read_image.description.as_deref(),
            Some("Read IMAGE FILES ONLY (png, jpeg, gif, and webp) from a local file path or http(s) URL and return image content for inspection. To read code, use excerpt; read other text files through the shell tool.")
        );
    }

    fn first_text(result: &CallToolResult) -> &str {
        match &result.content[0] {
            ContentBlock::Text(text) => &text.text,
            _ => panic!("expected text content"),
        }
    }

    /// rabies: where the shell is confined, the file tools keep out of the private places
    /// too: no edit preview of a private file, no write into one, no listing of one.
    #[tokio::test]
    async fn file_tools_keep_out_of_private_places_as_the_shell_does() {
        if !sandbox::available() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let secret = root.join("secret");
        let cwd = root.join("workspace");
        fs::create_dir_all(&secret).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        fs::write(
            secret.join("id_ed25519"),
            "-----BEGIN OPENSSH PRIVATE KEY-----\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(&secret, cwd.join("link")).unwrap();
        let private = secret.display().to_string();
        let _guard = env_lock::lock_env([
            ("GOOSE_SHELL_SANDBOX_PRIVATE", Some(private.as_str())),
            ("GOOSE_SHELL_SANDBOX", Some("workspace")),
        ]);
        let client = DeveloperClient::new().unwrap();
        let ctx = ToolCallContext::new("session".to_owned(), Some(cwd.clone()), None);
        let call = |name: &'static str, arguments: rmcp::model::JsonObject| {
            let (client, ctx) = (&client, &ctx);
            async move {
                client
                    .call_tool(ctx, name, Some(arguments), CancellationToken::new())
                    .await
                    .unwrap()
            }
        };

        let key = secret.join("id_ed25519").display().to_string();
        for path in [
            key.clone(),
            "link/id_ed25519".into(),
            "../secret/id_ed25519".into(),
        ] {
            let edit = call(
                "edit",
                object!({"path": path.clone(), "before": "no such text", "after": "x"}),
            )
            .await;
            let said = first_text(&edit);
            assert_eq!(edit.is_error, Some(true), "{path}");
            assert!(said.ends_with("Operation not permitted"), "{path}: {said}");
            assert!(!said.contains("PRIVATE KEY"), "{path}: {said}");
        }
        let write = call("write", object!({"path": "link/planted", "content": "x"})).await;
        assert_eq!(write.is_error, Some(true));
        assert!(!secret.join("planted").exists());
        let tree = call("tree", object!({"path": ".."})).await;
        let listed = first_text(&tree);
        assert!(
            listed.contains("workspace") && !listed.contains("id_ed25519"),
            "{listed}"
        );
    }

    #[tokio::test]
    async fn developer_client_uses_working_dir_for_file_tools() {
        let temp = tempfile::tempdir().unwrap();
        let client = DeveloperClient::new().unwrap();
        let cwd = temp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();

        let ctx = ToolCallContext::new("session".to_owned(), Some(cwd.clone()), None);
        let write = client
            .call_tool(
                &ctx,
                "write",
                Some(object!({
                    "path": "notes.txt",
                    "content": "first line"
                })),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(write.is_error, Some(false));
        assert_eq!(
            fs::read_to_string(cwd.join("notes.txt")).unwrap(),
            "first line"
        );

        let edit = client
            .call_tool(
                &ctx,
                "edit",
                Some(object!({
                    "path": "notes.txt",
                    "before": "first",
                    "after": "updated"
                })),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(edit.is_error, Some(false));
        assert_eq!(
            fs::read_to_string(cwd.join("notes.txt")).unwrap(),
            "updated line"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn edits_made_together_to_one_file_all_land() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        fs::write(
            cwd.join("notes.txt"),
            format!("one\n{}\ntwo\n", "x".repeat(2_000_000)),
        )
        .unwrap();
        let client = Arc::new(DeveloperClient::new().unwrap());
        let edit = |before: &'static str, after: &'static str| {
            let client = client.clone();
            let ctx = ToolCallContext::new("together".to_owned(), Some(cwd.clone()), None);
            tokio::spawn(async move {
                client
                    .call_tool(
                        &ctx,
                        "edit",
                        Some(object!({
                            "path": "notes.txt",
                            "before": before,
                            "after": after
                        })),
                        CancellationToken::new(),
                    )
                    .await
                    .unwrap()
            })
        };

        let (first, second) = tokio::join!(edit("one", "ONE"), edit("two", "TWO"));
        assert_eq!(first.unwrap().is_error, Some(false));
        assert_eq!(second.unwrap().is_error, Some(false));
        let notes = fs::read_to_string(cwd.join("notes.txt")).unwrap();
        assert!(notes.starts_with("ONE\n"), "the first edit was lost");
        assert!(notes.ends_with("TWO\n"), "the second edit was lost");
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn developer_client_passes_session_id_to_shell_tool() {
        let client = DeveloperClient::new().unwrap();
        let ctx = ToolCallContext::new("session-789".to_owned(), None, None);

        let result = client
            .call_tool(
                &ctx,
                "shell",
                Some(object!({
                    "command": "printenv AGENT_SESSION_ID"
                })),
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert_eq!(result.is_error, Some(false));
        assert_eq!(first_text(&result), "session-789");
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn developer_client_sets_agent_environment_for_shell_tool() {
        let client = DeveloperClient::new().unwrap();
        let ctx = ToolCallContext::new("session".to_owned(), None, None);

        let result = client
            .call_tool(
                &ctx,
                "shell",
                Some(object!({
                    "command": "printf '%s %s' \"$AGENT\" \"$GOOSE_TERMINAL\""
                })),
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert_eq!(result.is_error, Some(false));
        assert_eq!(first_text(&result), "goose 1");
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn developer_client_uses_working_dir_for_shell_tool() {
        let temp = tempfile::tempdir().unwrap();
        let client = DeveloperClient::new().unwrap();
        let cwd = temp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();

        let ctx = ToolCallContext::new("session".to_owned(), Some(cwd.clone()), None);
        let result = client
            .call_tool(
                &ctx,
                "shell",
                Some(object!({
                    "command": "pwd"
                })),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(false));
        let observed = std::fs::canonicalize(first_text(&result)).unwrap();
        let expected = std::fs::canonicalize(&cwd).unwrap();
        assert_eq!(observed, expected);
    }
}
