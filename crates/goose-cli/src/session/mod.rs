pub(crate) mod bat_art;
mod builder;
mod completion;
pub mod editor;
mod elicitation;
#[cfg(unix)]
mod inbox;
mod input;
mod model_picker;
mod output;
mod paste;
mod pickers;
mod program_status;
mod rabies_ui;
pub(crate) use rabies_ui::PromptTheme;
mod status;
pub mod streaming_buffer;
mod task_execution_display;
mod typing;

use crate::commands::session::handle_session_rename;
use crate::session::program_status::{BlockedKind, ProgramStatus};
use crate::session::task_execution_display::{
    format_task_execution_notification, TASK_EXECUTION_NOTIFICATION_TYPE,
};
use goose::conversation::Conversation;
use std::io::Write;
use std::str::FromStr;
use tokio::signal::ctrl_c;
use tokio_util::task::AbortOnDropHandle;

pub use builder::{
    build_session, is_provider_unavailable_error, try_build_session, ExtensionFailure,
    SessionBuilderConfig,
};
use console::Color;

use goose::agents::platform_extensions::developer::shell::{
    parse_shell_output_notification, ShellOutputNotificationParams, ShellOutputStream,
};
use goose::agents::AgentEvent;
use goose::agents::SUBAGENT_TOOL_REQUEST_TYPE;
use goose::output_token_limit::OutputTokenLimitTracker;
use goose::permission::Permission;
use goose::providers::base::{Provider, ProviderUsage};
use goose::utils::safe_truncate;

use anyhow::Result;
use completion::GooseCompleter;
use goose::action_required_manager::InactiveElicitation;
use goose::agents::extension::{Envs, ExtensionConfig, PLATFORM_EXTENSIONS};
use goose::agents::platform_extensions::developer::sandbox;
use goose::agents::{
    context_management_unsupported_message, SessionConfig, StateMachineServices, COMPACT_TRIGGERS,
};
use goose::config::extensions::name_to_key;
use goose::config::{Config, GooseMode};
use goose::session::extension_data::PlanState;
use input::InputResult;
use rmcp::model::ServerNotification;
use rmcp::model::{ElicitationAction, PromptMessage};
use rmcp::model::{ErrorCode, ErrorData};
use strum::VariantNames;

use goose::config::paths::Paths;
use goose::config::providers;
use goose::conversation::message::{
    ActionRequiredData, Message, MessageContent, SystemNotificationType, ToolConfirmationRequest,
};
use goose::providers::inventory::ProviderInventoryService;
use goose::session::SessionManager;
use rustyline::EditMode;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio;
use tokio_util::sync::CancellationToken;
use tracing::warn;

const SHELL_STATUS_FALLBACK_WIDTH: usize = 120;
const SHELL_STATUS_MAX_LINES: usize = 3;
const SHELL_STATUS_RESERVED_WIDTH: usize = 2;

/// Upper bound on a *derived* extension name. Tools are exposed to the model as
/// `{extension}__{tool}`, and several providers cap tool name length, so a name
/// built out of a whole command line has to be clipped.
const DERIVED_EXTENSION_NAME_MAX_LEN: usize = 32;

pub(crate) fn split_extension_name_prefix(extension_command: &str) -> (Option<String>, &str) {
    let Some((candidate, rest)) = extension_command.split_once(':') else {
        return (None, extension_command);
    };
    let looks_like_name = candidate.chars().count() >= 2
        && candidate
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !looks_like_name || rest.trim().is_empty() || rest.starts_with("//") {
        return (None, extension_command);
    }
    (Some(name_to_key(candidate)), rest)
}

pub(crate) fn derive_extension_name_from_command(cmd: &str, args: &[String]) -> String {
    let basename = std::path::Path::new(cmd)
        .file_name()
        .and_then(|f| f.to_str())
        .unwrap_or(cmd);
    let joined = std::iter::once(basename)
        .chain(args.iter().map(String::as_str))
        .map(|token| token.trim_start_matches('-'))
        .collect::<Vec<_>>()
        .join("_");

    let mut key = String::with_capacity(joined.len());
    for c in name_to_key(&joined).chars() {
        if c == '_' && key.ends_with('_') {
            continue;
        }
        key.push(c);
    }
    let key = key.trim_matches('_');

    if key.chars().count() <= DERIVED_EXTENSION_NAME_MAX_LEN {
        return key.to_string();
    }
    let tail: String = key
        .chars()
        .skip(key.chars().count() - DERIVED_EXTENSION_NAME_MAX_LEN)
        .collect();
    // Drop the leading fragment of whatever token the clip landed inside.
    match tail.split_once('_') {
        Some((_, rest)) if !rest.is_empty() => rest.to_string(),
        _ => tail,
    }
}

#[derive(Serialize, Deserialize, Debug)]
struct JsonOutput {
    messages: Vec<Message>,
    metadata: JsonMetadata,
}

/// Output-limit markers often arrive as empty messages of their own, and then
/// they are the only record in structured output that the provider stopped early.
fn json_output_messages(conversation: &Conversation) -> Vec<Message> {
    conversation
        .messages()
        .iter()
        .filter(|message| message.metadata.user_visible)
        .map(Message::user_visible_content)
        .filter(|message| {
            !message.content.is_empty() || message.metadata.output_token_limit_reached
        })
        .collect()
}

#[derive(Serialize, Deserialize, Debug)]
struct JsonMetadata {
    total_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    input_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_read_input_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_write_input_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_usd: Option<f64>,
    status: String,
}

#[derive(Serialize, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
enum StreamEvent {
    Message {
        message: Message,
    },
    Notification {
        extension_id: String,
        #[serde(flatten)]
        data: NotificationData,
    },
    Error {
        error: String,
    },
    Complete {
        total_tokens: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        input_tokens: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        output_tokens: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_read_input_tokens: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_write_input_tokens: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cost_usd: Option<f64>,
    },
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "snake_case")]
enum NotificationData {
    Log {
        message: String,
    },
    Progress {
        progress: f64,
        total: Option<f64>,
        message: Option<String>,
    },
}

struct HistoryManager {
    history_file: PathBuf,
    old_history_file: PathBuf,
}

impl HistoryManager {
    fn new() -> Self {
        Self {
            history_file: Paths::state_dir().join("history.txt"),
            old_history_file: Paths::config_dir().join("history.txt"),
        }
    }

    fn load(
        &self,
        editor: &mut rustyline::Editor<GooseCompleter, rustyline::history::DefaultHistory>,
    ) {
        if let Some(parent) = self.history_file.parent() {
            if !parent.exists() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    eprintln!("Warning: Failed to create history directory: {}", e);
                }
            }
        }

        let history_files = [&self.history_file, &self.old_history_file];
        if let Some(file) = history_files.iter().find(|f| f.exists()) {
            if let Err(err) = editor.load_history(file) {
                eprintln!("Warning: Failed to load command history: {}", err);
            }
        }
    }

    fn save(
        &self,
        editor: &mut rustyline::Editor<GooseCompleter, rustyline::history::DefaultHistory>,
    ) {
        if let Err(err) = editor.save_history(&self.history_file) {
            eprintln!("Warning: Failed to save command history: {}", err);
        } else if self.old_history_file.exists() {
            if let Err(err) = std::fs::remove_file(&self.old_history_file) {
                eprintln!("Warning: Failed to remove old history file: {}", err);
            }
        }
    }
}

pub struct CliSession {
    services: Arc<StateMachineServices>,
    messages: Conversation,
    session_id: String,
    completion_cache: Arc<std::sync::RwLock<CompletionCache>>,
    debug: bool,
    scheduled_job_id: Option<String>,
    max_turns: Option<u32>,
    edit_mode: Option<EditMode>,
    output_format: String,
    stats: bool,
    /// Background extension loader; drained exclusively by
    /// [`CliSession::ensure_extensions_loaded`], the session's single loading
    /// gate.
    extension_loading: Option<AbortOnDropHandle<Result<Vec<ExtensionFailure>>>>,
    loading_announced: bool,
    /// rabies: what the next prompts take as if typed, oldest first: what was queued during
    /// a turn and never reached the model, and the task `/plan` was given.
    pending: VecDeque<String>,
    /// rabies: what was typed during a turn and not sent, to start the next input with.
    draft: Option<String>,
    /// rabies: what this session was built from, which a session /resume or /fork picks
    /// is built from too.
    started_with: Option<SessionBuilderConfig>,
    /// rabies: the session /resume or /fork picked, to start when this one closes.
    handoff: Option<Handoff>,
    /// rabies: the terminal's width when the screen was last drawn; the screen is drawn
    /// again at a new one, as Claude Code draws it again.
    drawn_cols: Option<u16>,
    /// rabies: the host asked for the screen to be drawn again.
    redraw_due: bool,
    /// rabies: the inbox, while the interactive session runs, for a turn to take peers'
    /// messages from as they arrive.
    #[cfg(unix)]
    inbox: Option<Arc<inbox::Inbox>>,
}

/// rabies: the session to continue in once the current one closes.
struct Handoff {
    session_id: String,
    /// Continue in a copy with this name, leaving the session as it is.
    copy_named: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HintStatus {
    Default,
    Interrupted,
    MaybeExit,
    /// rabies: a plan was declined; what should change goes in at the prompt.
    PlanDeclined,
}

// Cache structure for completion data
pub struct CompletionCache {
    pub prompts: HashMap<String, Vec<String>>,
    pub prompt_info: HashMap<String, output::PromptInfo>,
    pub provider_names: Vec<String>,
    pub provider_models: HashMap<String, Vec<String>>,
    pub current_session_provider: String,
    pub last_updated: Instant,
    pub hint_status: HintStatus,
    /// The session mode as the prompt shows it; Shift+Tab advances it.
    pub mode: GooseMode,
    /// Set by Shift+Tab; the new mode is applied when the input returns.
    pub mode_changed: bool,
    /// The status row under the input box.
    pub status: rabies_ui::Status,
    /// The command menu's picked row.
    pub menu: completion::MenuPick,
    /// rabies: the host's redraw key came, so the input returned to draw the screen again.
    pub redraw: bool,
    /// rabies: the host's wake key came: a peer's message came in while the input waited.
    pub wake: bool,
}

impl CompletionCache {
    fn new() -> Self {
        Self {
            prompts: HashMap::new(),
            prompt_info: HashMap::new(),
            provider_names: Vec::new(),
            provider_models: HashMap::new(),
            current_session_provider: String::new(),
            last_updated: Instant::now(),
            hint_status: HintStatus::Default,
            mode: GooseMode::Auto,
            mode_changed: false,
            status: rabies_ui::Status::Off,
            menu: completion::MenuPick::default(),
            redraw: false,
            wake: false,
        }
    }
}

impl CliSession {
    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        services: Arc<StateMachineServices>,
        session_id: String,
        debug: bool,
        scheduled_job_id: Option<String>,
        max_turns: Option<u32>,
        edit_mode: Option<EditMode>,
        output_format: String,
        stats: bool,
        refresh_completions: bool,
        extension_loading: Option<AbortOnDropHandle<Result<Vec<ExtensionFailure>>>>,
    ) -> Self {
        let messages = services
            .session_manager
            .get_session(&session_id, true)
            .await
            .map(|session| session.conversation.unwrap_or_default())
            .unwrap();
        output::recall_task(messages.messages());
        let completion_cache = Arc::new(std::sync::RwLock::new(CompletionCache::new()));
        let extension_loading = extension_loading.map(|handle| {
            let services = services.clone();
            let session_id = session_id.clone();
            let completion_cache = completion_cache.clone();
            AbortOnDropHandle::new(tokio::spawn(async move {
                let failures = handle.await.map_err(|error| {
                    anyhow::anyhow!("Extension loading task failed: {}", error)
                })??;
                if refresh_completions {
                    Self::refresh_completion_cache(&services, &session_id, &completion_cache)
                        .await?;
                }
                Ok(failures)
            }))
        });

        CliSession {
            services,
            messages,
            session_id,
            completion_cache,
            debug,
            scheduled_job_id,
            max_turns,
            edit_mode,
            output_format,
            stats,
            extension_loading,
            loading_announced: false,
            pending: VecDeque::new(),
            draft: None,
            started_with: None,
            handoff: None,
            drawn_cols: None,
            redraw_due: false,
            #[cfg(unix)]
            inbox: None,
        }
    }

    pub fn session_id(&self) -> &String {
        &self.session_id
    }

    /// Parse a stdio extension command string into an ExtensionConfig
    /// Format: "[name:]ENV1=val1 ENV2=val2 command args..."
    ///
    /// Without the optional `name:` prefix the extension is named after the
    /// basename of the command, which is the launcher rather than the server
    /// whenever one is used (`npx`, `python -m ...`, `uvx`, ...).
    pub fn parse_stdio_extension(extension_command: &str) -> Result<ExtensionConfig> {
        let (explicit_name, command) = split_extension_name_prefix(extension_command);
        let mut parts = goose::utils::split_command_args(command)?;
        let mut envs = HashMap::new();

        while let Some(part) = parts.first() {
            if !part.contains('=') {
                break;
            }
            let env_part = parts.remove(0);
            let (key, value) = env_part.split_once('=').unwrap();
            envs.insert(key.to_string(), value.to_string());
        }

        if parts.is_empty() {
            return Err(anyhow::anyhow!("No command provided in extension string"));
        }

        let cmd = parts.remove(0);
        let name = explicit_name.unwrap_or_else(|| {
            std::path::Path::new(&cmd)
                .file_name()
                .and_then(|f| f.to_str())
                .unwrap_or("unnamed")
                .to_string()
        });

        Ok(ExtensionConfig::External(
            oi_kit_agent::extension::ExtensionConfig::Stdio {
                name,
                cmd,
                args: parts,
                envs: Envs::new(envs),
                env_keys: Vec::new(),
                description: goose::config::DEFAULT_EXTENSION_DESCRIPTION.to_string(),
                timeout: Some(goose::config::DEFAULT_EXTENSION_TIMEOUT),
                cwd: None,
                bundled: None,
                available_tools: Vec::new(),
            },
        ))
    }

    pub fn parse_streamable_http_extension(extension_url: &str, timeout: u64) -> ExtensionConfig {
        let name = url::Url::parse(extension_url)
            .ok()
            .map(|u| {
                let mut s = String::new();
                if let Some(host) = u.host_str() {
                    s.push_str(host);
                }
                if let Some(port) = u.port() {
                    s.push('_');
                    s.push_str(&port.to_string());
                }
                let path = u.path().trim_matches('/');
                if !path.is_empty() {
                    s.push('_');
                    s.push_str(path);
                }
                name_to_key(&s)
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unnamed".to_string());

        ExtensionConfig::External(oi_kit_agent::extension::ExtensionConfig::StreamableHttp {
            name,
            uri: extension_url.to_string(),
            envs: Envs::new(HashMap::new()),
            env_keys: Vec::new(),
            headers: HashMap::new(),
            description: goose::config::DEFAULT_EXTENSION_DESCRIPTION.to_string(),
            timeout: Some(timeout),
            socket: None,
            client_id: None,
            client_secret_key: None,
            scopes: vec![],
            bundled: None,
            available_tools: Vec::new(),
        })
    }

    /// Parse builtin extension names (comma-separated) into ExtensionConfigs
    pub fn parse_builtin_extensions(builtin_name: &str) -> Vec<ExtensionConfig> {
        builtin_name
            .split(',')
            .map(|name| {
                let extension_name = name.trim();
                if PLATFORM_EXTENSIONS.contains_key(extension_name) {
                    ExtensionConfig::Platform {
                        name: extension_name.to_string(),
                        description: extension_name.to_string(),
                        display_name: None,
                        bundled: None,
                        available_tools: Vec::new(),
                    }
                } else {
                    ExtensionConfig::Builtin {
                        name: extension_name.to_string(),
                        display_name: None,
                        timeout: None,
                        bundled: None,
                        description: extension_name.to_string(),
                        available_tools: Vec::new(),
                    }
                }
            })
            .collect()
    }

    async fn add_and_persist_extensions(&mut self, configs: Vec<ExtensionConfig>) -> Result<()> {
        // Extension-set mutations must not race the background loader.
        self.ensure_extensions_loaded(true).await?;
        for config in configs {
            self.services
                .enable_extension(&self.session_id, config)
                .await
                .map_err(|e| anyhow::anyhow!("Failed to start extension: {}", e))?;
        }

        self.invalidate_completion_cache().await;

        Ok(())
    }

    pub async fn add_extension(&mut self, extension_command: String) -> Result<()> {
        let config = Self::parse_stdio_extension(&extension_command)?;
        self.add_and_persist_extensions(vec![config]).await
    }

    pub async fn add_streamable_http_extension(&mut self, extension_url: String) -> Result<()> {
        let config = Self::parse_streamable_http_extension(
            &extension_url,
            goose::config::DEFAULT_EXTENSION_TIMEOUT,
        );
        self.add_and_persist_extensions(vec![config]).await
    }

    pub async fn add_builtin(&mut self, builtin_name: String) -> Result<()> {
        let configs = Self::parse_builtin_extensions(&builtin_name);
        self.add_and_persist_extensions(configs).await
    }

    pub async fn list_prompts(
        &mut self,
        extension: Option<String>,
    ) -> Result<HashMap<String, Vec<String>>> {
        self.ensure_extensions_loaded(true).await?;
        let prompts = self
            .services
            .current_tools(&self.session_id)
            .await?
            .mcp
            .list_prompts(CancellationToken::default())
            .await;

        // Early validation if filtering by extension
        if let Some(filter) = &extension {
            if !prompts.contains_key(filter) {
                return Err(anyhow::anyhow!("Extension '{}' not found", filter));
            }
        }

        // Convert prompts into filtered map of extension names to prompt names
        Ok(prompts
            .into_iter()
            .filter(|(ext, _)| extension.as_ref().is_none_or(|f| f == ext))
            .map(|(extension, prompt_list)| {
                let names = prompt_list.into_iter().map(|p| p.name).collect();
                (extension, names)
            })
            .collect())
    }

    pub async fn get_prompt_info(&mut self, name: &str) -> Result<Option<output::PromptInfo>> {
        self.ensure_extensions_loaded(true).await?;
        let prompts = self
            .services
            .current_tools(&self.session_id)
            .await?
            .mcp
            .list_prompts(CancellationToken::default())
            .await;

        // Find which extension has this prompt
        for (extension, prompt_list) in prompts {
            if let Some(prompt) = prompt_list.iter().find(|p| p.name == name) {
                return Ok(Some(output::PromptInfo {
                    name: prompt.name.clone(),
                    description: prompt.description.clone(),
                    arguments: prompt.arguments.clone(),
                    extension: Some(extension),
                }));
            }
        }

        Ok(None)
    }

    pub async fn get_prompt(&mut self, name: &str, arguments: Value) -> Result<Vec<PromptMessage>> {
        self.ensure_extensions_loaded(true).await?;
        let lease = self.services.current_tools(&self.session_id).await?;
        let extension = lease
            .mcp
            .list_prompts(CancellationToken::default())
            .await
            .into_iter()
            .find(|(_, prompts)| prompts.iter().any(|prompt| prompt.name == name))
            .map(|(extension, _)| extension)
            .ok_or_else(|| anyhow::anyhow!("Prompt '{}' not found", name))?;
        Ok(lease
            .mcp
            .get_prompt(&extension, name, arguments, CancellationToken::default())
            .await?
            .messages)
    }

    /// Process a single message and get the response
    pub(crate) async fn process_message(
        &mut self,
        message: Message,
        cancel_token: CancellationToken,
        interactive: bool,
    ) -> Result<()> {
        self.ensure_extensions_loaded(interactive).await?;
        let cancel_token = cancel_token.clone();
        self.push_message(message);
        self.process_agent_response(interactive, cancel_token)
            .await?;
        Ok(())
    }

    /// Start an interactive session, optionally with an initial message
    /// rabies: runs the session at the prompt, then any session /resume or /fork picked in
    /// it, until one closes without picking another. Each starts the way `rabies session
    /// --resume` starts one, so they share its setup: the session's provider and model,
    /// extensions and working directory.
    pub async fn interactive(&mut self, prompt: Option<String>) -> Result<()> {
        let mut result = self.interactive_once(prompt).await;
        while result.is_ok() {
            let Some(next) = self.next_session().await? else {
                break;
            };
            *self = next;
            result = self.interactive_once(None).await;
        }
        result
    }

    /// The session /resume or /fork picked, built from what built this one.
    async fn next_session(&mut self) -> Result<Option<CliSession>> {
        let Some(handoff) = self.handoff.take() else {
            return Ok(None);
        };
        let started_with = self
            .started_with
            .clone()
            .ok_or_else(|| anyhow::anyhow!("This session can't start another"))?;
        self.services.release_session(&self.session_id).await;
        let manager = &self.services.session_manager;
        let session_id = match &handoff.copy_named {
            Some(name) => {
                let copy = manager
                    .copy_session(&handoff.session_id, name.clone())
                    .await?;
                // Named as the user would name it, so goose's namer leaves it be.
                manager
                    .update(&copy.id)
                    .user_provided_name(name.clone())
                    .apply()
                    .await?;
                copy.id
            }
            None => handoff.session_id.clone(),
        };
        let next = try_build_session(SessionBuilderConfig {
            session_id: Some(session_id),
            resume: true,
            fork: false,
            recipe: None,
            // The session's own provider and model, not the ones this process started with.
            provider: None,
            model: None,
            ..started_with
        })
        .await?;
        match handoff.copy_named {
            // A copy's history is the one on screen already.
            Some(name) => rabies_ui::notice(&format!(
                "Continuing in a copy named '{name}'; {} stays as it was",
                handoff.session_id
            )),
            None => next.render_message_history(),
        }
        Ok(Some(next))
    }

    async fn interactive_once(&mut self, prompt: Option<String>) -> Result<()> {
        let banners = self.services.emit_session_start(&self.session_id).await?;
        if !banners.is_empty() {
            output::display_banner(&banners);
        }
        program_status::enable(self.output_format == "text");

        let result = self.run_interactive(prompt).await;
        // rabies: the inbox closes with the session, before a session /resume picked
        // opens its own at the same path.
        #[cfg(unix)]
        {
            self.inbox = None;
        }

        self.services
            .emit_hook(goose::hooks::HookEvent::SessionEnd, &self.session_id)
            .await;

        if result.is_ok() {
            program_status::report(ProgramStatus::Clear, None);
            println!(
                "\n  {} {}",
                console::style("●").red(),
                console::style(format!("session closed · {}", self.session_id)).dim()
            );
        } else {
            program_status::report(ProgramStatus::Error, None);
        }
        program_status::disable();

        result
    }

    async fn run_interactive(&mut self, prompt: Option<String>) -> Result<()> {
        if let Some(prompt) = prompt {
            let msg = Message::user().with_text(&prompt);
            self.process_message(msg, CancellationToken::default(), true)
                .await?;
        } else if self
            .extension_loading
            .as_ref()
            .is_some_and(|h| !h.is_finished())
        {
            self.loading_announced = true;
            output::show_loading_extensions_background();
        }

        // The completion cache starts empty: populating it here would issue
        // prompts/list to every connected extension, so a slow responder could
        // block the prompt right after we announced loading continues in the
        // background. The loader refreshes the shared cache when it finishes.
        let mut editor = self.create_editor()?;
        let history_manager = HistoryManager::new();
        history_manager.load(&mut editor);

        // rabies: peers can message this session; arrivals print above the prompt.
        #[cfg(unix)]
        let inbox = {
            use rustyline::ExternalPrinter as _;
            let printer = editor
                .create_external_printer()
                .ok()
                .map(|printer| Arc::new(std::sync::Mutex::new(printer)));
            inbox::Inbox::start(move |line| match &printer {
                // rustyline ends the line itself only while the input reads.
                Some(printer) => {
                    let _ = printer.lock().unwrap().print(format!("{line}\n"));
                }
                None => eprintln!("{line}"),
            })
            .map(Arc::new)
        };
        #[cfg(unix)]
        {
            self.inbox = inbox.clone();
        }
        // Claude Code sessions find it by name in Claude Code's session list, listed
        // with this session's name from the start (a /resume follows another's).
        #[cfg(unix)]
        if let Some(inbox) = &inbox {
            if let Ok(info) = self.status_info().await {
                rabies_ui::name_the_box(info.name.as_deref());
            }
            let listed = if program_status::list(inbox.path(), &self.session_id) {
                ", listed in claude agents"
            } else {
                ""
            };
            println!(
                "{}",
                console::style(format!(
                    "  {} inbox open at {} (rabies:{}{listed})",
                    goose::glyphs::MAIL,
                    inbox.path().display(),
                    std::process::id()
                ))
                .dim()
            );
        }

        loop {
            if self
                .extension_loading
                .as_ref()
                .is_some_and(|h| h.is_finished())
            {
                self.ensure_extensions_loaded(true).await?;
            }

            // rabies: a terminal rewraps its lines when its width changes, which breaks
            // the rules and the input box; the screen is drawn again at the new width.
            let cols = console::Term::stdout().size().1;
            if self.redraw_due || self.drawn_cols.is_some_and(|drawn| drawn != cols) {
                self.redraw().await;
            }
            (self.redraw_due, self.drawn_cols) = (false, Some(cols));

            self.display_status_line().await?;

            let conversation_strings: Vec<String> = self
                .messages
                .user_visible_messages()
                .iter()
                .map(|msg| {
                    let role = match msg.role {
                        rmcp::model::Role::User => "User",
                        rmcp::model::Role::Assistant => "Assistant",
                    };
                    format!("## {}: {}", role, msg.as_concat_text())
                })
                .collect();

            output::run_status_hook("waiting");
            program_status::report_idle();
            let input = match self.pending.pop_front() {
                Some(text) => {
                    // What was queued answers whatever notice an interrupt left, and shows
                    // in the transcript as if typed there.
                    self.completion_cache.write().unwrap().hint_status = HintStatus::Default;
                    rabies_ui::print_rule();
                    rabies_ui::print_typed(&text);
                    input::queued_input(&text)
                }
                None => 'input: {
                    // rabies: peers' messages that may go without the user go now, and
                    // one that comes in while the input waits wakes it (see `inbox`).
                    #[cfg(unix)]
                    let _waiting = match inbox
                        .as_ref()
                        .map(|inbox| inbox.before_input(self.bypasses_permissions()))
                    {
                        Some(inbox::BeforeInput::Ready(messages)) => {
                            break 'input InputResult::Peers(inbox::frame(&messages));
                        }
                        Some(inbox::BeforeInput::Wait(waiting)) => Some(waiting),
                        None => None,
                    };
                    input::get_input(
                        &mut editor,
                        Some(&conversation_strings),
                        self.draft.take().as_deref(),
                    )?
                }
            };
            self.apply_cycled_mode().await?;
            // Peer messages ride with the user's next message, held ones too, or go alone
            // on an empty Enter.
            #[cfg(unix)]
            let input = match (&inbox, input) {
                (Some(inbox), InputResult::Wake(typed)) => {
                    self.draft = Some(typed).filter(|typed| !typed.trim().is_empty());
                    let messages = inbox.take_ready(self.bypasses_permissions());
                    if messages.is_empty() {
                        InputResult::Retry
                    } else {
                        InputResult::Peers(inbox::frame(&messages))
                    }
                }
                (Some(inbox), InputResult::Message(text)) => {
                    let messages = inbox.take();
                    if messages.is_empty() {
                        InputResult::Message(text)
                    } else {
                        InputResult::Message(format!("{}\n\n{text}", inbox::frame(&messages)))
                    }
                }
                (Some(inbox), InputResult::Retry) => {
                    let messages = inbox.take();
                    if messages.is_empty() {
                        InputResult::Retry
                    } else {
                        InputResult::Message(inbox::frame(&messages))
                    }
                }
                (_, other) => other,
            };
            if matches!(input, InputResult::Exit) {
                break;
            }
            self.handle_input(input, &history_manager, &mut editor, &conversation_strings)
                .await?;
            if self.handoff.is_some() {
                break;
            }
        }

        Ok(())
    }

    fn create_editor(
        &self,
    ) -> Result<rustyline::Editor<GooseCompleter, rustyline::history::DefaultHistory>> {
        let builder =
            rustyline::Config::builder().completion_type(rustyline::CompletionType::Circular);
        let builder = match self.edit_mode {
            Some(mode) => builder.edit_mode(mode),
            None => builder.edit_mode(EditMode::Emacs),
        };
        let config = builder.build();
        let mut editor =
            rustyline::Editor::<GooseCompleter, rustyline::history::DefaultHistory>::with_config(
                config,
            )?;
        let completer = GooseCompleter::new(self.completion_cache.clone());
        editor.set_helper(Some(completer));
        Ok(editor)
    }

    async fn handle_input(
        &mut self,
        input: InputResult,
        history: &HistoryManager,
        editor: &mut rustyline::Editor<GooseCompleter, rustyline::history::DefaultHistory>,
        conversation_messages: &[String],
    ) -> Result<()> {
        // The REPL's loading gate: every command, including future ones, waits
        // here until background extension loading has finished.
        self.ensure_extensions_loaded(true).await?;
        match input {
            InputResult::Message(content) | InputResult::Peers(content) => {
                self.handle_message_input(&content, history, editor).await?;
            }
            InputResult::Exit => unreachable!("Exit is handled in the main loop"),
            InputResult::AddExtension(cmd) => {
                history.save(editor);
                match self.add_extension(cmd.clone()).await {
                    Ok(_) => output::render_extension_success(&cmd),
                    Err(e) => output::render_extension_error(&cmd, &e.to_string()),
                }
            }
            InputResult::AddBuiltin(names) => {
                history.save(editor);
                match self.add_builtin(names.clone()).await {
                    Ok(_) => output::render_builtin_success(&names),
                    Err(e) => output::render_builtin_error(&names, &e.to_string()),
                }
            }
            InputResult::ToggleTheme => {
                history.save(editor);
                self.handle_toggle_theme();
            }
            InputResult::ToggleFullToolOutput => {
                history.save(editor);
                self.handle_toggle_full_tool_output();
            }
            InputResult::SelectTheme(theme_name) => {
                history.save(editor);
                self.handle_select_theme(&theme_name);
            }
            InputResult::Retry => {}
            InputResult::ListPrompts(extension) => {
                history.save(editor);
                match self.list_prompts(extension).await {
                    Ok(prompts) => output::render_prompts(&prompts),
                    Err(e) => output::render_error(&e.to_string()),
                }
            }
            InputResult::GooseMode(mode) => {
                history.save(editor);
                if mode.trim().is_empty() {
                    // rabies: `/mode` alone lists the modes to pick from.
                    let current = self.get_session().await?.goose_mode;
                    if let Some(mode) = pickers::pick_mode(current) {
                        self.handle_goose_mode(rabies_ui::mode_label(mode), true)
                            .await?;
                    }
                } else {
                    self.handle_goose_mode(&mode, true).await?;
                }
            }
            InputResult::Effort(args) => {
                history.save(editor);
                self.handle_effort(&args).await?;
            }
            InputResult::AutoCompact(args) => {
                history.save(editor);
                say(self.autocompact(&args).await?);
            }
            InputResult::TmuxLogging(args) => {
                history.save(editor);
                self.handle_tmux_logging(&args).await;
            }
            InputResult::Plan(task) => {
                history.save(editor);
                self.handle_goose_mode("plan", false).await?;
                if let Some(task) = task {
                    self.pending.push_front(task);
                }
            }
            InputResult::Rename(name) => {
                history.save(editor);
                self.handle_rename(&name).await?;
            }
            InputResult::Redraw(typed) => {
                self.draft = Some(typed).filter(|typed| !typed.is_empty());
                self.redraw_due = true;
            }
            // Pressed by hand, or with no inbox: the input comes back as it was.
            InputResult::Wake(typed) => {
                self.draft = Some(typed).filter(|typed| !typed.trim().is_empty());
            }
            InputResult::Resume(target) => {
                history.save(editor);
                self.handle_resume(target.as_deref()).await?;
            }
            InputResult::Fork(name) => {
                history.save(editor);
                let name = match name {
                    Some(name) => name,
                    None => format!("{} (fork)", self.get_session().await?.name),
                };
                self.handoff = Some(Handoff {
                    session_id: self.session_id.clone(),
                    copy_named: Some(name),
                });
            }
            InputResult::Export(path) => {
                history.save(editor);
                self.handle_export(path).await?;
            }
            InputResult::Model(options) => {
                history.save(editor);
                self.handle_model(options).await?;
            }
            InputResult::Clear => {
                history.save(editor);
                self.handle_clear().await?;
            }
            InputResult::New => {
                history.save(editor);
                self.handle_new().await?;
            }
            InputResult::Rename(name) => {
                history.save(editor);
                if let Err(e) = handle_session_rename(self.session_id.clone(), name).await {
                    output::render_error(&e.to_string());
                }
            }
            InputResult::PromptCommand(opts) => {
                history.save(editor);
                self.handle_prompt_command(opts).await?;
            }
            InputResult::Compact => {
                history.save(editor);
                self.handle_compact().await?;
            }
            InputResult::Edit(prefill) => {
                history.save(editor);
                match crate::session::editor::resolve_editor_command() {
                    Some(editor_cmd) => {
                        let messages: Vec<&str> =
                            conversation_messages.iter().map(|s| s.as_str()).collect();
                        match crate::session::editor::get_editor_input(
                            &editor_cmd,
                            &messages,
                            prefill.as_deref(),
                        ) {
                            Ok((message, true)) => {
                                editor.add_history_entry(message.as_str())?;
                                history.save(editor);
                                self.handle_message_input(&message, history, editor).await?;
                            }
                            Ok((_, false)) => {}
                            Err(e) => {
                                output::render_error(&format!("Failed to open editor: {}", e));
                            }
                        }
                    }
                    None => {
                        output::render_error(
                            "No editor found. Set one with:\n  \
                                 export RABIES_PROMPT_EDITOR=vim\n  \
                                 or set $VISUAL or $EDITOR in your shell.",
                        );
                    }
                }
            }
            InputResult::LoadSkills(names) => {
                history.save(editor);
                self.handle_load_skills(&names).await?;
            }
            InputResult::ListSkills => {
                history.save(editor);
                self.handle_list_skills().await?;
            }
        }
        Ok(())
    }

    async fn handle_message_input(
        &mut self,
        content: &str,
        history: &HistoryManager,
        editor: &mut rustyline::Editor<GooseCompleter, rustyline::history::DefaultHistory>,
    ) -> Result<()> {
        history.save(editor);
        let cwd = std::env::current_dir().unwrap_or_default();
        self.push_message(rabies_ui::message_with_mentions(content, &cwd));

        let _provider = self.services.provider(&self.session_id).await?;

        println!();
        output::run_status_hook("thinking");
        output::show_thinking();
        let start_time = Instant::now();
        self.process_agent_response(true, CancellationToken::default())
            .await?;
        output::hide_thinking();

        let elapsed = start_time.elapsed();
        let elapsed_str = format_elapsed_time(elapsed);
        println!(
            "{}",
            console::style(format!("  {} {}", goose::glyphs::TIMER, elapsed_str)).dim()
        );
        Ok(())
    }

    fn handle_toggle_theme(&self) {
        let current = output::get_theme();
        let new_theme = match current {
            output::Theme::Ansi => {
                println!("Switching to Light theme");
                output::Theme::Light
            }
            output::Theme::Light => {
                println!("Switching to Dark theme");
                output::Theme::Dark
            }
            output::Theme::Dark => {
                println!("Switching to Ansi theme");
                output::Theme::Ansi
            }
        };
        output::set_theme(new_theme);
    }

    fn handle_select_theme(&self, theme_name: &str) {
        let new_theme = match theme_name {
            "light" => {
                println!("Switching to Light theme");
                output::Theme::Light
            }
            "dark" => {
                println!("Switching to Dark theme");
                output::Theme::Dark
            }
            "ansi" => {
                println!("Switching to Ansi theme");
                output::Theme::Ansi
            }
            _ => output::Theme::Dark,
        };
        output::set_theme(new_theme);
    }

    fn handle_toggle_full_tool_output(&self) {
        let enabled = output::toggle_full_tool_output();
        if enabled {
            println!(
                "{}",
                console::style(format!(
                    "{} Full tool output enabled - tool parameters will no longer be truncated",
                    goose::glyphs::CHECK
                ))
                .green()
            );
        } else {
            println!(
                "{}",
                console::style(format!(
                    "{} Full tool output disabled - tool parameters will be truncated to fit terminal width",
                    goose::glyphs::CHECK
                ))
                .dim()
            );
        }
    }

    /// rabies: whether this session bypasses permissions, in Claude Code's terms, as the
    /// prompt shows its mode.
    #[cfg_attr(not(unix), allow(dead_code))]
    fn bypasses_permissions(&self) -> bool {
        let mode = self.completion_cache.read().unwrap().mode;
        goose::agents::platform_extensions::peers::permission_class(mode) == "bypass"
    }

    /// Applies a mode picked with Shift+Tab at the prompt.
    async fn apply_cycled_mode(&self) -> Result<()> {
        let mode = {
            let mut cache = self.completion_cache.write().unwrap();
            if !cache.mode_changed {
                return Ok(());
            }
            cache.mode_changed = false;
            cache.mode
        };
        self.handle_goose_mode(rabies_ui::mode_label(mode), false)
            .await
    }

    /// rabies: what the status line shows: the mode, model, effort, ultra, context and
    /// cost.
    async fn status_info(&self) -> Result<rabies_ui::StatusInfo> {
        let provider = self.services.provider(&self.session_id).await?;
        let model_config = self
            .services
            .model_config_for_turn(&self.session_id)
            .await?;
        let context_limit =
            goose::context_limit::get_context_limit(provider.as_ref(), &model_config.model_name)
                .await?;
        let session = self.get_session().await.ok();
        let info = rabies_ui::StatusInfo {
            session_id: self.session_id.clone(),
            mode: session.as_ref().map_or(GooseMode::Auto, |s| s.goose_mode),
            provider: session
                .as_ref()
                .and_then(|s| s.provider_name.clone())
                .unwrap_or_default(),
            model: model_config.model_name.clone(),
            cwd: session
                .as_ref()
                .map(|s| s.working_dir.clone())
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_default()),
            context_tokens: session
                .as_ref()
                .and_then(|s| s.usage.total_tokens)
                .map(|tokens| tokens.max(0) as usize),
            context_limit,
            cost_usd: session.as_ref().and_then(|s| s.accumulated_cost),
            goal: session
                .as_ref()
                .and_then(|s| goose::session::GoalState::of(s).goal),
            goal_since: session
                .as_ref()
                .and_then(|s| goose::session::GoalState::of(s).running_since()),
            effort: model_config.thinking_effort(),
            ultra: session
                .as_ref()
                .is_some_and(|s| goose::session::UltraState::of(s).on),
            name: session.as_ref().map(|s| s.name.clone()),
        };
        Ok(info)
    }

    /// The top of the input box, and the status line its footer shows (or upstream's
    /// context meter above it when the status line is off). Also starts Shift+Tab from
    /// the session's mode.
    pub async fn display_status_line(&self) -> Result<()> {
        let info = self.status_info().await?;
        let status = rabies_ui::status_line(&info).await;
        rabies_ui::name_the_box(info.name.as_deref());
        rabies_ui::show_goal(info.goal_row());
        rabies_ui::show_capture(rabies_ui::capture_now());

        let off = matches!(status, rabies_ui::Status::Off);
        {
            let mut cache = self.completion_cache.write().unwrap();
            cache.mode = info.mode;
            cache.mode_changed = false;
            cache.status = status;
        }
        if off {
            self.display_context_usage().await?;
        }
        rabies_ui::print_input_top();
        Ok(())
    }

    /// Sets the session's mode; `save` keeps it for later sessions too, as `/mode` does.
    /// rabies: Shift+Tab and `/plan` change only this session, as in Claude Code.
    /// rabies: `/effort`, as in Claude Code: how hard the model thinks, picked from a list
    /// or named, and ultra mode on or off. A level holds for the session and is saved as
    /// the default. Max is the default already, so picking it, or `auto`, clears the saved
    /// level instead; a model without max gets its highest. Ultra holds for the session only.
    async fn handle_effort(&mut self, args: &str) -> Result<()> {
        let ultra = goose::session::UltraState::of(&self.get_session().await?).on;
        let pick = if args.trim().is_empty() {
            let provider = self.services.provider(&self.session_id).await?;
            let model_config = self
                .services
                .model_config_for_session(&self.session_id)
                .await?;
            let levels = pickers::effort_levels(&model_config, provider.get_name());
            match pickers::pick_effort(&levels, model_config.thinking_effort(), ultra) {
                Some(pick) => pick,
                None => return Ok(()),
            }
        } else {
            match pickers::parse_effort(args, ultra) {
                Ok(pick) => pick,
                Err(why) => {
                    output::render_error(&why);
                    return Ok(());
                }
            }
        };
        say(self.apply_effort(pick).await?);
        Ok(())
    }

    /// Applies an `/effort` pick and says what changed, or why nothing did.
    async fn apply_effort(&self, pick: pickers::EffortPick) -> Result<Said> {
        use goose::session::UltraState;
        use oi_kit_providers::thinking::ThinkingEffort;

        let provider = self.services.provider(&self.session_id).await?;
        let provider_name = provider.get_name().to_string();
        let model_config = self
            .services
            .model_config_for_session(&self.session_id)
            .await?;
        let levels = pickers::effort_levels(&model_config, &provider_name);
        if !matches!(pick, pickers::EffortPick::Ultra(_)) && provider.manages_own_context() {
            return Ok(Err(format!(
                "'{provider_name}' sets its own reasoning effort; /effort can only turn ultra mode on or off here."
            )));
        }
        let config = Config::global();
        match pick {
            pickers::EffortPick::Ultra(on) => {
                self.services
                    .session_manager
                    .set_extension_state(&self.session_id, &UltraState { on })
                    .await?;
                Ok(Ok(if on {
                    "Ultra mode on for this session: Lyssa splits big work across subagents"
                        .to_string()
                } else {
                    "Ultra mode off".to_string()
                }))
            }
            pickers::EffortPick::Auto => {
                // Before the switch, which would put the saved level back.
                let _ = config.delete("GOOSE_THINKING_EFFORT");
                let mut model_config = model_config;
                if let Some(params) = model_config.request_params.as_mut() {
                    params.remove("thinking_effort");
                }
                self.services
                    .switch_provider(&self.session_id, &provider_name, model_config)
                    .await?;
                Ok(Ok("Effort: max, the default".to_string()))
            }
            pickers::EffortPick::Level(wanted) => {
                let level = pickers::fit(wanted, &levels);
                self.services
                    .switch_provider(
                        &self.session_id,
                        &provider_name,
                        model_config.with_thinking_effort(level),
                    )
                    .await?;
                let fell_back = if level == wanted {
                    String::new()
                } else {
                    format!(" ({} has no {wanted})", provider_name)
                };
                if wanted == ThinkingEffort::Max {
                    let _ = config.delete("GOOSE_THINKING_EFFORT");
                    Ok(Ok(format!("Effort: max, the default{fell_back}")))
                } else {
                    config.set_goose_thinking_effort(level)?;
                    Ok(Ok(format!(
                        "Effort: {level}, for this session and the next ones{fell_back}"
                    )))
                }
            }
        }
    }

    /// rabies: `/tmux-logging-enforced`: `on` or `off` for the rest of the session, with a
    /// marker row each way, or the other of the two when bare; `status` says where rows go,
    /// how the last one went and how many wait for the capture (see goose's
    /// `hooks::capture`). It turns on only once the capture takes the marker.
    async fn handle_tmux_logging(&self, args: &str) {
        use goose::hooks::capture;
        let enforced = capture::enforced();
        let on = match args.trim() {
            "" => !enforced,
            "on" => true,
            "off" => false,
            "status" => {
                let lines = rabies_ui::capture_status(
                    enforced,
                    &capture::health(),
                    capture::held(),
                    chrono::Utc::now(),
                );
                rabies_ui::notice(&lines.join("\n  "));
                return;
            }
            other => {
                output::render_error(&format!(
                    "/tmux-logging-enforced takes on, off or status, not '{other}'"
                ));
                return;
            }
        };
        let socket = capture::socket();
        match (on, enforced) {
            (true, true) => rabies_ui::notice(&format!(
                "tmux logging is already enforced, to {}",
                socket.display()
            )),
            (false, false) => rabies_ui::notice("tmux logging isn't enforced"),
            (true, false) => match capture::enforce(&self.session_id).await {
                Ok(()) => rabies_ui::notice(&format!(
                    "tmux logging enforced from here, to {}: no shell command runs until \
                     the capture acknowledges it",
                    socket.display()
                )),
                Err(error) => output::render_error(&format!("{error:#}")),
            },
            (false, true) => match capture::release(&self.session_id).await {
                Ok(()) => rabies_ui::notice(
                    "tmux logging released: tool calls run without the capture from here",
                ),
                Err(error) => rabies_ui::notice(&format!(
                    "tmux logging released. The capture at {} missed the marker row \
                     ({error:#}), so it is held until the capture takes a row again",
                    socket.display()
                )),
            },
        }
    }

    /// rabies: `/autocompact`, as Claude Code's: the window compaction works in, saved
    /// for later sessions and capped at each model's own window; `auto` goes back to the
    /// model's default (400K on a 1M model, else none, where the token limit caps it).
    /// Says where the current model now compacts.
    async fn autocompact(&self, args: &str) -> Result<Said> {
        use goose::context_mgmt::{
            auto_compact_threshold, auto_compact_window, configured_auto_compact_window,
            AUTO_COMPACT_WINDOW_KEY,
        };
        let config = Config::global();
        if !args.trim().is_empty() {
            match pickers::parse_window(args) {
                Ok(None) => {
                    let _ = config.delete(AUTO_COMPACT_WINDOW_KEY);
                }
                Ok(Some(window)) => config.set_param(AUTO_COMPACT_WINDOW_KEY, window)?,
                Err(why) => return Ok(Err(why)),
            }
        }
        let provider = self.services.provider(&self.session_id).await?;
        let model = self
            .services
            .model_config_for_turn(&self.session_id)
            .await?
            .model_name;
        let context_limit =
            goose::context_limit::get_context_limit(provider.as_ref(), &model).await?;
        let threshold = auto_compact_threshold(context_limit);
        if threshold <= 0.0 || threshold >= 1.0 {
            return Ok(Ok(
                "Auto-compaction is off (RABIES_AUTO_COMPACT_THRESHOLD)".to_string()
            ));
        }
        let configured = configured_auto_compact_window();
        let starts = pickers::tokens_shown((threshold * context_limit as f64) as usize);
        let limit = pickers::tokens_shown(context_limit);
        Ok(Ok(match auto_compact_window(configured, context_limit) {
            Some(window) => format!(
                "Auto-compact window: {}{}; {model} ({limit}) compacts near {starts} tokens",
                pickers::tokens_shown(window),
                if configured.is_some() {
                    ", saved"
                } else {
                    ", the default for a 1M model"
                }
            ),
            None => format!(
                "Auto-compact window: the model's default; {model} ({limit}) compacts near \
                 {starts} tokens"
            ),
        }))
    }

    async fn handle_goose_mode(&self, mode: &str, save: bool) -> Result<()> {
        say(self.set_goose_mode(mode, save).await?);
        Ok(())
    }

    /// Sets the mode and says how, or why not (rabies: returned, so a turn can print it
    /// above its status line).
    async fn set_goose_mode(&self, mode: &str, save: bool) -> Result<Said> {
        let config = Config::global();
        let mode = match GooseMode::from_str(&mode.to_lowercase()) {
            Ok(mode) => mode,
            Err(_) => {
                return Ok(Err(format!(
                    "Invalid mode '{mode}'. Mode must be one of: {}",
                    GooseMode::VARIANTS.join(", ")
                )));
            }
        };
        // Plan mode ends in the mode it came from, so it is never saved as the default.
        let save = save && mode != GooseMode::Plan;
        self.services
            .update_goose_mode(mode, &self.session_id)
            .await?;
        if save {
            config.set_goose_mode(mode)?;
            Ok(Ok(format!("rabies mode set to '{mode}'")))
        } else {
            Ok(Ok(format!("rabies mode set to '{mode}' for this session")))
        }
    }

    /// rabies: a command typed during a turn that only changes a setting
    /// ([`typing::is_instant`]), applied at once. Returns what it says, and the task
    /// `/plan <task>` gave, for the model.
    async fn apply_now(&self, text: &str) -> Result<(Said, Option<String>)> {
        Ok(match input::handle_slash_command(text) {
            Some(InputResult::GooseMode(mode)) if !mode.trim().is_empty() => {
                (self.set_goose_mode(&mode, true).await?, None)
            }
            Some(InputResult::Plan(task)) => (self.set_goose_mode("plan", false).await?, task),
            Some(InputResult::Effort(args)) if !args.trim().is_empty() => {
                let ultra = goose::session::UltraState::of(&self.get_session().await?).on;
                match pickers::parse_effort(&args, ultra) {
                    Ok(pick) => (self.apply_effort(pick).await?, None),
                    Err(why) => (Err(why), None),
                }
            }
            _ => (Err(format!("{text} runs when the turn ends")), None),
        })
    }

    /// rabies: the status under the input box as it stands now, for a turn whose mode or
    /// effort changed while it ran.
    async fn footer_now(&self) -> Result<(rabies_ui::Status, GooseMode)> {
        let info = self.status_info().await?;
        let status = rabies_ui::status_line(&info).await;
        rabies_ui::name_the_box(info.name.as_deref());
        rabies_ui::show_goal(info.goal_row());
        rabies_ui::show_capture(rabies_ui::capture_now());
        let mut cache = self.completion_cache.write().unwrap();
        cache.mode = info.mode;
        cache.mode_changed = false;
        cache.status = status.clone();
        Ok((status, info.mode))
    }

    /// rabies: `/rename`, as in Claude Code; without a name it says the current one.
    async fn handle_rename(&self, name: &str) -> Result<()> {
        if name.is_empty() {
            let current = self.get_session().await?.name;
            rabies_ui::notice(&format!(
                "This session is '{current}'. Usage: /rename <name>"
            ));
            return Ok(());
        }
        self.services
            .session_manager
            .update(&self.session_id)
            .user_provided_name(name)
            .apply()
            .await?;
        rabies_ui::notice(&format!("Session renamed to '{name}'"));
        Ok(())
    }

    /// rabies: Claude Code's /resume. A name or id picks the session; with neither, a list
    /// of the earlier ones does, newest first, filtered as you type.
    async fn handle_resume(&mut self, target: Option<&str>) -> Result<()> {
        let mut sessions = self
            .services
            .session_manager
            .list_sessions_by_types(&[goose::session::SessionType::User])
            .await?;
        sessions.retain(|session| session.id != self.session_id && session.message_count > 0);
        sessions.sort_by_key(|session| {
            std::cmp::Reverse(session.last_message_at.unwrap_or(session.updated_at))
        });
        let picked = match target {
            Some(target) => match sessions
                .iter()
                .find(|session| session.id == target || session.name == target)
            {
                Some(session) => session.id.clone(),
                None => {
                    output::render_error(&format!("No earlier session is named '{target}'"));
                    return Ok(());
                }
            },
            None if sessions.is_empty() => {
                rabies_ui::notice("There are no earlier sessions to resume");
                return Ok(());
            }
            None => {
                let cwd = std::env::current_dir().unwrap_or_default();
                let mut select = cliclack::select("Resume which session?")
                    .filter_mode()
                    .max_rows(10);
                for session in &sessions {
                    select = select.item(
                        session.id.clone(),
                        safe_truncate(&session.name, 60),
                        rabies_ui::session_hint(session, &cwd),
                    );
                }
                match select.interact() {
                    Ok(id) => id,
                    // Esc or Ctrl+C leaves the list and stays in this session.
                    Err(_) => return Ok(()),
                }
            }
        };
        self.handoff = Some(Handoff {
            session_id: picked,
            copy_named: None,
        });
        Ok(())
    }

    /// rabies: Claude Code's /export: the conversation as goose's Markdown export, to the
    /// file named, or else to a file or the clipboard, as picked.
    async fn handle_export(&self, path: Option<String>) -> Result<()> {
        let session = self
            .services
            .session_manager
            .get_session(&self.session_id, true)
            .await?;
        let Some(conversation) = session.conversation.as_ref() else {
            rabies_ui::notice("There is nothing to export yet");
            return Ok(());
        };
        let markdown = goose::session::export_session_to_markdown(
            conversation.user_visible_messages(),
            &session.name,
        );
        let path = match path {
            Some(path) => path,
            None => {
                let file = rabies_ui::export_file_name(&session.name, &session.id);
                let mut select = cliclack::select("Export the conversation").item(
                    Some(file.clone()),
                    format!("Save to {file}"),
                    "",
                );
                if cfg!(target_os = "macos") {
                    select = select.item(None, "Copy to the clipboard", "");
                }
                match select.interact() {
                    Ok(Some(file)) => file,
                    Ok(None) => {
                        copy_to_clipboard(&markdown)?;
                        rabies_ui::notice("Conversation copied to the clipboard");
                        return Ok(());
                    }
                    Err(_) => return Ok(()),
                }
            }
        };
        std::fs::write(&path, markdown)?;
        rabies_ui::notice(&format!("Conversation exported to {path}"));
        Ok(())
    }

    async fn handle_model(&mut self, options: input::ModelCommandOptions) -> Result<()> {
        let provider = self.services.provider(&self.session_id).await?;
        let current_provider_name = provider.get_name().to_string();
        let current_model_config = self
            .services
            .model_config_for_session(&self.session_id)
            .await?;
        let current_model_name = current_model_config.model_name.clone();

        // rabies: Claude Code's /model, a list of the models to pick from.
        let options = if options.provider.is_none() && options.model.is_none() {
            let picked = model_picker::pick(
                provider.clone(),
                &current_provider_name,
                &current_model_name,
            )
            .await?;
            match picked {
                Some(picked) => picked,
                None => return Ok(()),
            }
        } else {
            options
        };

        let requested_provider = options
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let target_provider_name = requested_provider.unwrap_or(&current_provider_name);

        if options.provider.is_some() && requested_provider.is_none() {
            output::render_error("Provider name is required after '--provider'.");
            return Ok(());
        }

        if goose::providers::get_from_registry(target_provider_name)
            .await
            .is_err()
        {
            output::render_error(&format!(
                "Unknown provider '{}'. Use tab-completion to see available providers.",
                target_provider_name
            ));
            return Ok(());
        }

        if goose::providers::is_acp_provider(target_provider_name) {
            output::render_error(
                "Session model switching is not supported for ACP providers in the CLI.",
            );
            return Ok(());
        }

        if provider.manages_own_context() {
            output::render_error(&format!(
                "Session model or provider switching is not supported for provider '{}' because it manages its own conversation context.",
                current_provider_name
            ));
            return Ok(());
        }

        if options
            .model
            .as_deref()
            .is_some_and(|model| model.split_whitespace().count() > 1)
        {
            output::render_error("Unexpected arguments after model name.");
            return Ok(());
        }

        let target_model_name = match options.model.as_deref().map(str::trim) {
            Some(m) if !m.is_empty() => m.to_string(),
            _ => {
                if target_provider_name == current_provider_name {
                    current_model_name.clone()
                } else if let Some(model) = goose::config::configured_model_for_provider(
                    Config::global(),
                    target_provider_name,
                ) {
                    model
                } else {
                    let inventory =
                        ProviderInventoryService::new(SessionManager::instance().storage().clone());
                    let models = inventory
                        .find_entry_for_provider(target_provider_name)
                        .await
                        .map(|entry| entry.models)
                        .unwrap_or_default();
                    if models.iter().any(|model| model.id == current_model_name) {
                        current_model_name.clone()
                    } else {
                        output::render_error("Specify a model when switching to this provider.");
                        return Ok(());
                    }
                }
            }
        };

        let new_model_config = build_switched_model_config(
            target_provider_name,
            &target_model_name,
            &current_model_config,
        )?;

        let configured_effort = Config::global().get_goose_thinking_effort();
        let new_effort = new_model_config.thinking_effort().or(configured_effort);
        let current_effort = current_model_config.thinking_effort().or(configured_effort);
        let provider_unchanged = target_provider_name == current_provider_name;
        if provider_unchanged
            && new_model_config.model_name == current_model_config.model_name
            && new_effort == current_effort
        {
            output::goose_mode_message(&format!(
                "Session already using model '{}' for provider '{}'",
                current_model_name, current_provider_name
            ));
            return Ok(());
        }

        let current_context_limit = goose::context_limit::get_context_limit(
            provider.as_ref(),
            &current_model_config.model_name,
        )
        .await?;

        let new_provider = match session_provider(
            &self.services,
            &self.session_id,
            target_provider_name,
        )
        .await
        {
            Ok(p) => p,
            Err(e) => {
                output::render_error(&format!(
                    "Cannot switch to provider '{}': {}\n\
                         Set credentials via `rabies configure` or the appropriate environment variable.\n\
                         Session continues with current provider '{}'.",
                    target_provider_name, e, current_provider_name
                ));
                return Ok(());
            }
        };

        if new_provider.manages_own_context() {
            output::render_error(&format!(
                "Session provider switching is not supported for '{}' because it manages its own conversation context.",
                target_provider_name
            ));
            return Ok(());
        }

        let new_context_limit = goose::context_limit::get_context_limit(
            new_provider.as_ref(),
            &new_model_config.model_name,
        )
        .await?;
        if new_context_limit < current_context_limit {
            eprintln!(
                "{}",
                console::style(format!(
                    "Warning: '{}' has a smaller context window ({} tokens) than the current session ({} tokens). You may need to use /compact.",
                    target_model_name, new_context_limit, current_context_limit
                ))
                .yellow()
            );
        }

        self.services
            .switch_provider(&self.session_id, target_provider_name, new_model_config)
            .await?;

        self.update_completion_cache().await?;

        if provider_unchanged {
            output::goose_mode_message(&format!(
                "Session model switched from '{}' to '{}' for provider '{}'",
                current_model_name, target_model_name, current_provider_name
            ));
        } else {
            output::goose_mode_message(&format!(
                "Session switched from provider '{}' / model '{}' to provider '{}' / model '{}'",
                current_provider_name, current_model_name, target_provider_name, target_model_name
            ));
        }
        Ok(())
    }

    async fn handle_clear(&mut self) -> Result<()> {
        let provider = self.services.provider(&self.session_id).await?;
        if provider.manages_own_context() {
            output::render_error(&context_management_unsupported_message(
                "clear",
                provider.get_name(),
            ));
            return Ok(());
        }

        if let Err(e) = self.clear_conversation().await {
            output::render_error(&format!("Failed to clear session: {}", e));
            return Ok(());
        }

        tracing::info!("Chat context cleared by user.");
        output::render_message(
            &Message::assistant().with_text("Chat context cleared.\n"),
            self.debug,
        );
        Ok(())
    }

    /// rabies: empties the conversation in the session and here, and the token counts
    /// with it.
    async fn clear_conversation(&mut self) -> Result<()> {
        self.services
            .session_manager
            .replace_conversation(&self.session_id, &Conversation::default())
            .await?;
        self.services
            .session_manager
            .update(&self.session_id)
            .usage(oi_kit_providers::conversation::token_usage::Usage::new(
                Some(0),
                Some(0),
                Some(0),
            ))
            .apply()
            .await?;
        // rabies: the task list goes with the conversation it was kept for; its ids go on
        // counting, so none is used twice in the session.
        let tasks = goose::session::TaskState::of(&self.get_session().await?);
        self.services
            .session_manager
            .set_extension_state(
                &self.session_id,
                &goose::session::TaskState {
                    tasks: Vec::new(),
                    next_id: tasks.next_id,
                },
            )
            .await?;
        output::recall_task(&[]);
        self.messages.clear();
        Ok(())
    }

    /// rabies: a plan approved with a clear context goes on from nothing else: the mode
    /// is set, the conversation goes, and the plan is the next message, as in Claude Code.
    async fn start_over_from_plan(&mut self, mode: GooseMode, plan: &str) -> Result<()> {
        self.services
            .update_goose_mode(mode, &self.session_id)
            .await?;
        self.clear_conversation().await?;
        self.pending.push_front(format!(
            "The user approved the plan below and cleared the context, so it is all you \
             have. Carry it out as written.\n\n{plan}"
        ));
        Ok(())
    }

    async fn handle_new(&mut self) -> Result<()> {
        let provider = self.services.provider(&self.session_id).await?;
        if provider.manages_own_context() {
            output::render_error(&format!(
                "Starting a new session is not supported for provider '{}' because it manages its own conversation context.",
                provider.get_name()
            ));
            return Ok(());
        }

        // The background loader pins the session id it was spawned with, and the
        // handle_input gate has already drained it, so extensions can be torn
        // down and re-added under a new session id without racing an in-flight
        // load.

        let new_session_id = match self.prepare_successor_session().await {
            Ok(id) => id,
            Err(e) => {
                output::render_error(&format!("Failed to start a new session: {}", e));
                return Ok(());
            }
        };

        let has_extensions = !self
            .services
            .extension_manager
            .get_extension_configs(&self.session_id)
            .await?
            .is_empty();

        self.services
            .emit_hook(goose::hooks::HookEvent::SessionEnd, &self.session_id)
            .await;

        self.services.release_session(&self.session_id).await;

        self.session_id = new_session_id;
        self.messages.clear();

        let mode = self
            .services
            .session_manager
            .get_session(&self.session_id, false)
            .await?
            .goose_mode;
        if let Err(e) = self
            .services
            .update_goose_mode(mode, &self.session_id)
            .await
        {
            output::render_error(&format!("Failed to apply the current mode: {}", e));
        }

        if has_extensions {
            output::goose_mode_message("Restarting extensions for the new session...");
        }

        let mut unavailable = Vec::new();
        for result in self
            .services
            .current_tools(&self.session_id)
            .await?
            .start()
            .await
        {
            if let Some(error) = result.error {
                output::render_extension_error(&result.name, &error);
                unavailable.push(result.name);
            }
        }

        if let Err(e) = self.update_completion_cache().await {
            output::render_error(&format!("Failed to refresh completions: {}", e));
        }

        let mut started = format!("Started a new session · {}\n", self.session_id);
        if !unavailable.is_empty() {
            started.push_str(&format!(
                "Continuing without these extensions: {}\n",
                unavailable.join(", ")
            ));
        }
        output::render_message(&Message::assistant().with_text(started), self.debug);
        Ok(())
    }

    async fn prepare_successor_session(&self) -> Result<String> {
        let session_manager = &self.services.session_manager;
        let old_session = session_manager.get_session(&self.session_id, false).await?;
        let new_session_id =
            create_successor_session(session_manager, &old_session, old_session.goose_mode).await?;
        let extensions = self
            .services
            .extension_manager
            .get_extension_configs(&self.session_id)
            .await?;
        self.services
            .session_manager
            .update_enabled_extensions(&new_session_id, |selected| *selected = extensions)
            .await?;
        Ok(new_session_id)
    }

    async fn handle_load_skills(&mut self, names: &[String]) -> Result<()> {
        // NOTE: We don't validate the skill names here because the load_skill tool will
        // handle that and provide feedback to the user if any skill names are invalid.
        let message = format!(
            "Use the load_skill tool to load the following skills: {}.",
            names
                .iter()
                .map(|n| format!("\"{}\"", n))
                .collect::<Vec<_>>()
                .join(", ")
        );
        self.push_message(Message::user().with_text(&message));
        output::show_thinking();
        let result = self
            .process_agent_response(true, CancellationToken::default())
            .await;
        output::hide_thinking();
        result?;

        Ok(())
    }

    async fn handle_list_skills(&mut self) -> Result<()> {
        use comfy_table::{presets, Cell, ContentArrangement, Table};
        use goose::custom_requests::SourceType;
        use goose::skills::list_installed_skills;
        let cwd = std::env::current_dir().unwrap_or_default();
        let skills = list_installed_skills(Some(&cwd));

        if skills.is_empty() {
            println!("{}", console::style("No skills available.").yellow());
            return Ok(());
        }

        let mut table = Table::new();
        table.set_content_arrangement(ContentArrangement::Dynamic);
        table.load_style(presets::ASCII_FULL);
        table.set_header(vec!["Skill", "Location", "Description"]);

        let mut sorted_skills = skills;
        sorted_skills.sort_by(|a, b| a.name.cmp(&b.name));

        for skill in &sorted_skills {
            let location = if skill.source_type == SourceType::BuiltinSkill {
                "built-in"
            } else if skill.global {
                "global"
            } else {
                "project"
            };
            table.add_row(vec![
                Cell::new(&skill.name),
                Cell::new(location),
                Cell::new(&skill.description),
            ]);
        }

        println!("{table}");
        Ok(())
    }

    async fn handle_compact(&mut self) -> Result<()> {
        let provider = self.services.provider(&self.session_id).await?;
        if provider.manages_own_context() {
            output::render_error(&context_management_unsupported_message(
                "compact",
                provider.get_name(),
            ));
            return Ok(());
        }

        let prompt = "Are you sure you want to compact this conversation? This will condense the message history.";
        let should_summarize = match cliclack::confirm(prompt).initial_value(true).interact() {
            Ok(choice) => choice,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::Interrupted {
                    false
                } else {
                    return Err(e.into());
                }
            }
        };

        if should_summarize {
            self.push_message(Message::user().with_text(COMPACT_TRIGGERS[0]));
            output::show_thinking();
            self.process_agent_response(true, CancellationToken::default())
                .await?;
            output::hide_thinking();
        } else {
            println!("{}", console::style("Compaction cancelled.").yellow());
        }
        Ok(())
    }

    /// Process a single message and exit
    pub async fn headless(&mut self, prompt: String) -> Result<()> {
        let message = Message::user().with_text(&prompt);
        let result = self
            .process_message(message, CancellationToken::default(), false)
            .await;
        self.services
            .emit_hook(goose::hooks::HookEvent::SessionEnd, &self.session_id)
            .await;
        result?;
        Ok(())
    }

    async fn process_agent_response(
        &mut self,
        interactive: bool,
        cancel_token: CancellationToken,
    ) -> Result<()> {
        let is_json_mode = self.output_format == "json";
        let is_stream_json_mode = self.output_format == "stream-json";

        let session_config = SessionConfig {
            id: self.session_id.clone(),
            schedule_id: self.scheduled_job_id.clone(),
            max_turns: self.max_turns,
        };
        let user_message = self
            .messages
            .last()
            .ok_or_else(|| anyhow::anyhow!("No user message"))?;
        let cancel_token_interrupt = cancel_token.clone();
        // rabies: whether the user stopped the turn (Esc, Ctrl+C, sending now), so what
        // they queued goes next, rather than the turn stopping for its own reasons.
        let stopped_by_user = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopping = stopped_by_user.clone();
        let handle = tokio::spawn(async move {
            if ctrl_c().await.is_ok() {
                stopping.store(true, std::sync::atomic::Ordering::SeqCst);
                cancel_token_interrupt.cancel();
            }
        });
        let _drop_handle = AbortOnDropHandle::new(handle);

        program_status::report(ProgramStatus::Working, None);
        let mut stream = self
            .services
            .reply(
                user_message.clone(),
                session_config.clone(),
                Some(cancel_token.clone()),
            )
            .await?;

        // rabies: the status line, up for the whole turn while someone watches, and in an
        // interactive turn the input box under it, which takes keys.
        let (status_turn, mut keys) =
            if !is_json_mode && !is_stream_json_mode && (interactive || status::is_up()) {
                let (turn, keys) = status::turn(output::WAITING, interactive);
                (Some(turn), keys)
            } else {
                (None, None)
            };
        let mut draft = typing::Draft::new(&self.draft.take().unwrap_or_default());
        let mut footer = {
            let cache = self.completion_cache.read().unwrap();
            (cache.status.clone(), cache.mode)
        };
        let show_draft = |draft: &typing::Draft, (row, mode): &(rabies_ui::Status, GooseMode)| {
            status::show_input(rabies_ui::typing_box(
                draft.text(),
                draft.queued(),
                row,
                *mode,
            ));
        };
        if keys.is_some() {
            show_draft(&draft, &footer);
        }
        let cwd = std::env::current_dir().unwrap_or_default();
        // rabies: `/goal` sets its goal inside the turn, and a goal can end in one, so the
        // rows under the box follow the session's goal while the turn runs, and its time,
        // and the capture tmux logging enforced submits each tool call to.
        let boxed = keys.is_some();
        let mut rows_tick = tokio::time::interval(Duration::from_secs(1));
        rows_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // rabies: peers' messages go into the turn as they arrive, as typed ones do.
        #[cfg(unix)]
        let mut peers = TurnPeers::new(self.inbox.clone());
        #[cfg(not(unix))]
        let mut peers = TurnPeers::default();
        let mut running_tools: Vec<(String, String)> = Vec::new();
        // rabies: a plan whose answer ends the turn once its call is answered, and how.
        let mut ending_plan: Option<PlanExit> = None;
        let mut progress_bars = output::McpSpinners::new();
        let cancel_token_clone = cancel_token.clone();
        let mut markdown_buffer = streaming_buffer::MarkdownBuffer::new();
        markdown_buffer.set_whole_lines(status::is_up());
        let mut prompted_credits_urls: HashSet<String> = HashSet::new();
        let mut has_prompted_elicitation = false;
        let mut thinking_header_shown = false;
        // rabies: the message streamed last, and whether it ended mid-line (text and tool
        // output stream without a trailing newline), so the next message starts on its own.
        let mut streamed: (Option<String>, bool) = (None, false);
        let mut output_limit = OutputTokenLimitTracker::default();
        let run_started = Instant::now();
        let mut first_token_at: Option<Instant> = None;
        let mut last_usage: Option<ProviderUsage> = None;
        let mut stream_error = None;
        let mut input_failed = false;

        use futures::StreamExt;
        loop {
            tokio::select! {
                result = stream.next() => {
                    match result {
                        Some(Ok(AgentEvent::Message(message))) => {
                            if first_token_at.is_none() && message_has_text(&message) {
                                first_token_at = Some(Instant::now());
                            }
                            if let Some(confirmation_request) = find_tool_confirmation(&message) {
                                let selected_permission = if interactive {
                                    program_status::report(
                                        ProgramStatus::Blocked(BlockedKind::Permission),
                                        Some(&confirmation_request.tool_name),
                                    );
                                    let permission = if confirmation_request.tool_name
                                        == goose::agents::platform_extensions::plan::PRESENT_PLAN_TOOL_NAME
                                    {
                                        let sessions = &self.services.session_manager;
                                        let return_mode = sessions
                                            .get_session(&self.session_id, false)
                                            .await
                                            .map_or(GooseMode::Approve, |session| {
                                                PlanState::of(&session).return_mode()
                                            });
                                        // A provider that keeps the context itself cannot have it cleared.
                                        let can_clear = !self
                                            .services
                                            .provider(&self.session_id)
                                            .await?
                                            .manages_own_context();
                                        // The session's own record, which holds what only the
                                        // model saw, such as a subagent's delivered report.
                                        let recorded = sessions
                                            .get_session(&self.session_id, true)
                                            .await
                                            .ok()
                                            .and_then(|session| session.conversation)
                                            .unwrap_or_else(|| self.messages.clone());
                                        let review = plan_review_line(
                                            goose::agents::platform_extensions::plan::review_of_latest_plan(&recorded),
                                            self.services
                                                .model_config_for_session(&self.session_id)
                                                .await
                                                .ok()
                                                .map(|config| config.model_name),
                                        );
                                        match prompt_plan_approval(&confirmation_request, return_mode, can_clear, &review)? {
                                            PlanAnswer::Yes { mode, clear, plan } => {
                                                if clear {
                                                    // Declined, so the turn stops at the call's answer;
                                                    // the plan then goes on from an empty context.
                                                    ending_plan = Some(PlanExit::Clear {
                                                        id: confirmation_request.id.clone(),
                                                        mode,
                                                        plan,
                                                    });
                                                    Permission::DenyOnce
                                                } else {
                                                    // Approving returns to PlanState's mode, so the plan
                                                    // tool reports where it went, with the plan as edited.
                                                    let edited = (plan != presented_plan(&confirmation_request))
                                                        .then_some(plan);
                                                    if mode != return_mode || edited.is_some() {
                                                        let state = PlanState {
                                                            return_to: Some(mode),
                                                            edited_plan: edited,
                                                        };
                                                        sessions.set_extension_state(&self.session_id, &state).await?;
                                                    }
                                                    footer.1 = mode;
                                                    show_draft(&draft, &footer);
                                                    Permission::AllowOnce
                                                }
                                            }
                                            PlanAnswer::No => {
                                                ending_plan = Some(PlanExit::Revise {
                                                    id: confirmation_request.id.clone(),
                                                });
                                                Permission::DenyOnce
                                            }
                                        }
                                    } else if confirmation_request.tool_name
                                        == goose::agents::platform_extensions::plan::ENTER_PLAN_TOOL_NAME
                                    {
                                        match prompt_plan_entry(&confirmation_request)? {
                                            Permission::AllowOnce => {
                                                footer.1 = GooseMode::Plan;
                                                show_draft(&draft, &footer);
                                                Permission::AllowOnce
                                            }
                                            permission => permission,
                                        }
                                    } else if sandbox_escape(&confirmation_request) {
                                        prompt_unsandboxed(&confirmation_request)?
                                    } else if let Some(writes) = sandbox_writes(&confirmation_request) {
                                        prompt_sandbox_writes(&confirmation_request, &writes)?
                                    } else {
                                        prompt_tool_confirmation(&confirmation_request)?
                                    };
                                    status::resume();
                                    program_status::report(ProgramStatus::Working, None);
                                    permission
                                } else if confirmation_request.tool_name
                                    == goose::agents::platform_extensions::plan::PRESENT_PLAN_TOOL_NAME
                                {
                                    // Headless plan mode: nobody is here to approve, so the
                                    // plan is the answer. Print it and stop; never carry it out.
                                    let plan = confirmation_request
                                        .arguments
                                        .get("plan")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default();
                                    println!("{plan}");
                                    cancel_token_clone.cancel();
                                    drain_stopped_run(&mut stream, &mut self.messages, &mut last_usage).await;
                                    return Ok(());
                                } else if sandbox_writes(&confirmation_request).is_some()
                                    || sandbox_escape(&confirmation_request)
                                {
                                    // Nobody is here to let a command out of the sandbox.
                                    tracing::warn!("A command outside the sandbox needs approval; refused headless");
                                    Permission::DenyOnce
                                } else {
                                    // Non-interactive/headless mode: refuse to run in
                                    // Approve/SmartApprove modes since auto-allowing would
                                    // bypass the safety contract those modes are meant to enforce.
                                    let config = Config::global();
                                    let goose_mode = config.get_goose_mode().unwrap_or(GooseMode::Auto);
                                    if goose_mode == GooseMode::Approve || goose_mode == GooseMode::SmartApprove {
                                        cancel_token_clone.cancel();
                                        drain_stopped_run(&mut stream, &mut self.messages, &mut last_usage).await;
                                        return Err(anyhow::anyhow!(
                                            "Tool approval required in non-interactive mode with GooseMode::{goose_mode}. \
                                             This is an invalid configuration — Approve/SmartApprove modes require an \
                                             interactive terminal. Use GooseMode::Auto for headless sessions."
                                        ));
                                    }
                                    tracing::warn!(
                                        "Tool confirmation required in non-interactive mode, auto-allowing"
                                    );
                                    Permission::AllowOnce
                                };

                                let cancelled_by_user = selected_permission == Permission::Cancel;
                                if cancelled_by_user {
                                    status::print(|| output::render_text("Tool call cancelled. Returning to chat...", Some(Color::Yellow), true));
                                }
                                self.services
                                    .submit_tool_confirmation(
                                        &self.session_id,
                                        &confirmation_request.id,
                                        selected_permission,
                                    )
                                    .await?;
                                if cancelled_by_user {
                                    cancel_token_clone.cancel();
                                    drain_stopped_run(&mut stream, &mut self.messages, &mut last_usage).await;
                                    if !has_tool_response(&self.messages, &confirmation_request.id) {
                                        let mut response_message = Message::user();
                                        response_message.content.push(MessageContent::tool_response(
                                            confirmation_request.id,
                                            Err(ErrorData {
                                                code: ErrorCode::INVALID_REQUEST,
                                                message: std::borrow::Cow::from(
                                                    "Tool call cancelled by user",
                                                ),
                                                data: None,
                                            }),
                                        ));
                                        self.services
                                            .session_manager
                                            .add_message(&self.session_id, &response_message)
                                            .await?;
                                        self.messages.push(response_message);
                                    }
                                    break;
                                }
                            } else if let Some(request) = find_elicitation_request(&message) {
                                if !interactive {
                                    // rabies: nobody is at a terminal to answer, so the request
                                    // is declined and the turn goes on; a tool that asked
                                    // (ask_user) hears there was no answer. goose stopped the run.
                                    tracing::warn!(
                                        "Elicitation requested in non-interactive mode, declining"
                                    );
                                    let (request_id, _, _) = request;
                                    if let Err(error) = answer_elicitation(
                                        &self.services,
                                        &mut self.messages,
                                        &session_config,
                                        &cancel_token_clone,
                                        request_id,
                                        HashMap::new(),
                                        ElicitationAction::Decline,
                                        false,
                                    ).await {
                                        cancel_token_clone.cancel();
                                        drain_stopped_run(&mut stream, &mut self.messages, &mut last_usage).await;
                                        return Err(error);
                                    }
                                    continue;
                                }

                                output::hide_thinking();
                                let _ = progress_bars.hide();

                                let answered = prompt_elicitation(
                                    &self.services,
                                    &mut self.messages,
                                    &session_config,
                                    &cancel_token_clone,
                                    request,
                                    &mut has_prompted_elicitation,
                                ).await;
                                status::resume();
                                match answered {
                                    Ok(false) => {}
                                    Ok(true) => {
                                        cancel_token_clone.cancel();
                                        drain_stopped_run(&mut stream, &mut self.messages, &mut last_usage).await;
                                        break;
                                    }
                                    Err(e) => {
                                        output::render_error(&format!("Failed to collect input: {}", e));
                                        input_failed = true;
                                        cancel_token_clone.cancel();
                                        drain_stopped_run(&mut stream, &mut self.messages, &mut last_usage).await;
                                        break;
                                    }
                                }
                            } else {
                                log_tool_metrics(&message, &self.messages);
                                self.messages.push(message.clone());

                                let _ = progress_bars.hide();

                                if is_stream_json_mode {
                                    emit_stream_event(&StreamEvent::Message { message: message.clone() });
                                } else if !is_json_mode && message.metadata.steer {
                                    if is_peer_steer(&message) {
                                        // A peer's message, shown when it arrived.
                                        peers.taken();
                                    } else {
                                        // rabies: a message typed during the turn, taken by
                                        // the model.
                                        let text = draft
                                            .delivered()
                                            .unwrap_or_else(|| message.as_concat_text());
                                        status::print(|| rabies_ui::print_steered(&text));
                                    }
                                    show_draft(&draft, &footer);
                                } else if !is_json_mode && !answers_cleared_plan(&ending_plan, &message) {
                                    let debug = self.debug;
                                    status::print(|| {
                                        if message.is_user_visible() && message.id != streamed.0 {
                                            if streamed.1 {
                                                output::flush_markdown_buffer_current_theme(&mut markdown_buffer);
                                                println!();
                                            }
                                            streamed.0 = message.id.clone();
                                        }
                                        output::render_message_streaming(&message, &mut markdown_buffer, &mut thinking_header_shown, &mut output_limit, debug);
                                        if message.is_user_visible() {
                                            streamed.1 = message.user_visible_content().content.last().is_some_and(|content| {
                                                matches!(content, MessageContent::Text(_) | MessageContent::ToolResponse(_))
                                            });
                                        }
                                    });
                                    status::set(&doing_now(&message, &mut running_tools));
                                    // What should change is said at the prompt, as in Claude
                                    // Code, where every key the prompt takes works.
                                    if let Some(exit) = ending_plan
                                        .take_if(|exit| exit.answered_in(&self.messages))
                                    {
                                        cancel_token_clone.cancel();
                                        drain_stopped_run(&mut stream, &mut self.messages, &mut last_usage).await;
                                        drop(stream);
                                        match exit {
                                            PlanExit::Revise { .. } => {
                                                self.completion_cache.write().unwrap().hint_status =
                                                    HintStatus::PlanDeclined;
                                            }
                                            PlanExit::Clear { mode, plan, .. } => {
                                                self.start_over_from_plan(mode, &plan).await?;
                                            }
                                        }
                                        break;
                                    }
                                    maybe_open_credits_top_up_url(
                                        &message,
                                        interactive,
                                        &mut prompted_credits_urls,
                                    );
                                }
                            }
                        }
                        Some(Ok(AgentEvent::Usage(usage))) => {
                            output_limit.reset();
                            last_usage = Some(usage);
                        }
                        Some(Ok(AgentEvent::MessageUsage { .. })) => {}
                        Some(Ok(AgentEvent::McpNotification((extension_id, notification)))) => {
                            handle_mcp_notification(
                                &extension_id,
                                &notification,
                                &mut progress_bars,
                                is_stream_json_mode,
                                interactive,
                                is_json_mode,
                                self.debug,
                            );
                        }
                        Some(Ok(AgentEvent::HistoryReplaced(updated_conversation))) => {
                            output_limit.forget();
                            self.messages = updated_conversation;
                        }
                        Some(Err(e)) => {
                            status::end();
                            if interactive || !is_stream_json_mode {
                                handle_agent_error(&e, is_stream_json_mode);
                            }
                            cancel_token_clone.cancel();
                            drop(stream);
                            if let Err(e) = self.handle_interrupted_messages(false).await {
                                eprintln!("Error handling interruption: {}", e);
                            } else if !is_stream_json_mode {
                                output::render_error(
                                    "The error above was an exception we were not able to handle.\n\
                                    These errors are often related to connection or authentication\n\
                                    We've removed the conversation up to the most recent user message\n\
                                    - depending on the error you may be able to continue",
                                );
                            }
                            stream_error = Some(e);
                            break;
                        }
                        None => break,
                    }
                }
                Some(event) = next_key(&mut keys) => match draft.on(event) {
                    typing::Action::Nothing => {}
                    typing::Action::Redraw => show_draft(&draft, &footer),
                    typing::Action::Send(text) => {
                        // The chips stay in the queue and the transcript; the model
                        // gets what was pasted.
                        let message =
                            rabies_ui::message_with_mentions(&draft.expand(&text), &cwd);
                        self.services.steer(&self.session_id, message).await?;
                        draft.queue(text);
                        show_draft(&draft, &footer);
                    }
                    typing::Action::Command(text) => {
                        let (said, task) = self.apply_now(&text).await?;
                        status::print(|| {
                            rabies_ui::print_steered(&text);
                            say(said);
                        });
                        if let Some(task) = task {
                            let message = rabies_ui::message_with_mentions(&task, &cwd);
                            self.services.steer(&self.session_id, message).await?;
                            draft.queue(task);
                        }
                        footer = self.footer_now().await?;
                        show_draft(&draft, &footer);
                    }
                    typing::Action::CycleMode => {
                        let mode = self.get_session().await?.goose_mode.next();
                        let said = self
                            .set_goose_mode(rabies_ui::mode_label(mode), false)
                            .await?;
                        status::print(|| say(said));
                        footer = self.footer_now().await?;
                        show_draft(&draft, &footer);
                    }
                    typing::Action::TakeBack => {
                        self.services.clear_steers(&self.session_id).await;
                        // Peers' messages were never the user's to take back.
                        for message in peers.again(&cwd) {
                            self.services.steer(&self.session_id, message).await?;
                        }
                        show_draft(&draft, &footer);
                    }
                    typing::Action::Interrupt => {
                        stopped_by_user.store(true, std::sync::atomic::Ordering::SeqCst);
                        show_draft(&draft, &footer);
                        cancel_token_clone.cancel();
                    }
                    typing::Action::SendNow => {
                        // rabies: a tool in flight is stopped, keeping what it printed, and
                        // the turn goes on to what was sent now, in the same turn. With no
                        // tool to stop, the turn stops instead and what was sent goes next.
                        if running_tools.is_empty() {
                            stopped_by_user.store(true, std::sync::atomic::Ordering::SeqCst);
                            cancel_token_clone.cancel();
                        } else {
                            for text in draft.unsent() {
                                let message =
                                    rabies_ui::message_with_mentions(&draft.expand(&text), &cwd);
                                self.services.steer(&self.session_id, message).await?;
                            }
                            self.services.interrupt_tools(&self.session_id);
                        }
                        show_draft(&draft, &footer);
                    }
                },
                _ = rows_tick.tick(), if boxed => {
                    let goal = self
                        .services
                        .session_manager
                        .get_session(&self.session_id, false)
                        .await
                        .ok()
                        .and_then(|session| rabies_ui::goal_of(&session));
                    let capture = rabies_ui::capture_now();
                    let shown = capture.is_some() || goal.is_some();
                    let had_goal = rabies_ui::show_goal(goal).is_some();
                    let had_capture = rabies_ui::show_capture(capture).is_some();
                    if shown || had_goal || had_capture {
                        show_draft(&draft, &footer);
                    }
                }
                _ = peers.arrived() => {
                    let (notices, message) = peers.take(self.bypasses_permissions(), &cwd);
                    if !notices.is_empty() {
                        status::print(|| notices.iter().for_each(|line| println!("{line}")));
                    }
                    if let Some(message) = message {
                        self.services.steer(&self.session_id, message).await?;
                    }
                    show_draft(&draft, &footer);
                }
                _ = cancel_token_clone.cancelled() => {
                    status::end();
                    drain_stopped_run(&mut stream, &mut self.messages, &mut last_usage).await;
                    drop(stream);
                    if let Err(e) = self.handle_interrupted_messages(true).await {
                        eprintln!("Error handling interruption: {}", e);
                    }
                    break;
                }
            }
        }

        drop(status_turn);
        // rabies: what was queued during the turn and never reached the model goes next,
        // as in Claude Code, also when the user stopped the turn. When the turn stopped
        // for its own reasons, such as a declined plan, it waits in the input instead.
        let (queued, unsent) = draft.into_leftovers();
        // rabies: and a peer's message the model never took goes back to the inbox, which
        // hands it over next.
        let peers_missed = peers.put_back();
        if !queued.is_empty() || peers_missed {
            self.services.discard_pending_steers(&self.session_id);
        }
        let some = |text: String| Some(text).filter(|text| !text.trim().is_empty());
        let stopped_itself = cancel_token_clone.is_cancelled()
            && !stopped_by_user.load(std::sync::atomic::Ordering::SeqCst);
        if stopped_itself || !self.pending.is_empty() {
            let mut leftover = queued;
            leftover.push(unsent);
            leftover.retain(|text| !text.trim().is_empty());
            self.draft = some(leftover.join("\n"));
        } else {
            self.pending = typing::batches(queued);
            self.draft = some(unsent);
        }
        let failed = input_failed
            || stream_error.is_some()
            || self
                .messages
                .last()
                .is_some_and(|message| message.error_kind().is_some());
        let terminal_error = headless_run_error(
            interactive,
            cancel_token_clone.is_cancelled(),
            stream_error,
            &self.messages,
        );
        if is_stream_json_mode {
            if let Some(error) = &terminal_error {
                emit_stream_event(&StreamEvent::Error {
                    error: error.to_string(),
                });
            }
        }

        if !is_json_mode && !is_stream_json_mode {
            output::flush_markdown_buffer_current_theme(&mut markdown_buffer);
            output::print_standing_warning(&output_limit);
        }

        if is_json_mode {
            let status = if terminal_error.is_some() {
                "error"
            } else {
                "completed"
            };
            let metadata = match self
                .services
                .session_manager
                .get_session_usage_totals(&self.session_id)
                .await
            {
                Ok(totals) => JsonMetadata {
                    total_tokens: totals.accumulated_usage.total_tokens,
                    input_tokens: totals.accumulated_usage.input_tokens,
                    output_tokens: totals.accumulated_usage.output_tokens,
                    cache_read_input_tokens: totals.accumulated_usage.cache_read_input_tokens,
                    cache_write_input_tokens: totals.accumulated_usage.cache_write_input_tokens,
                    cost_usd: totals.accumulated_cost,
                    status: status.to_string(),
                },
                Err(_) => JsonMetadata {
                    total_tokens: None,
                    input_tokens: None,
                    output_tokens: None,
                    cache_read_input_tokens: None,
                    cache_write_input_tokens: None,
                    cost_usd: None,
                    status: status.to_string(),
                },
            };
            let json_output = JsonOutput {
                messages: json_output_messages(&self.messages),
                metadata,
            };
            println!("{}", serde_json::to_string_pretty(&json_output)?);
        } else if is_stream_json_mode && terminal_error.is_none() {
            let totals = self
                .services
                .session_manager
                .get_session_usage_totals(&self.session_id)
                .await
                .ok();
            let (
                total_tokens,
                input_tokens,
                output_tokens,
                cache_read_input_tokens,
                cache_write_input_tokens,
                cost_usd,
            ) = match totals {
                Some(totals) => (
                    totals.accumulated_usage.total_tokens,
                    totals.accumulated_usage.input_tokens,
                    totals.accumulated_usage.output_tokens,
                    totals.accumulated_usage.cache_read_input_tokens,
                    totals.accumulated_usage.cache_write_input_tokens,
                    totals.accumulated_cost,
                ),
                None => (None, None, None, None, None, None),
            };
            emit_stream_event(&StreamEvent::Complete {
                total_tokens,
                input_tokens,
                output_tokens,
                cache_read_input_tokens,
                cache_write_input_tokens,
                cost_usd,
            });
        } else if !is_stream_json_mode {
            println!();
            if self.stats {
                print_run_stats(run_started, first_token_at, last_usage.as_ref());
            }
        }

        if interactive {
            output::emit_attention_bell();
            rabies_ui::notify_done(
                run_started.elapsed(),
                if failed {
                    "Failed"
                } else if cancel_token_clone.is_cancelled() {
                    "Stopped"
                } else {
                    "Done"
                },
            );
            program_status::report(
                if failed {
                    ProgramStatus::Error
                } else if cancel_token_clone.is_cancelled() {
                    ProgramStatus::Idle
                } else {
                    ProgramStatus::Done
                },
                None,
            );
        }

        if let Some(error) = terminal_error {
            return Err(error);
        }

        Ok(())
    }

    async fn handle_interrupted_messages(&mut self, interrupt: bool) -> Result<()> {
        if interrupt {
            let mut cache = self.completion_cache.write().unwrap();
            cache.hint_status = HintStatus::Interrupted;
        }

        let tool_requests = self
            .messages
            .last()
            .filter(|msg| msg.role == rmcp::model::Role::Assistant)
            .map_or(Vec::new(), |msg| {
                msg.content
                    .iter()
                    .filter_map(|content| {
                        if let MessageContent::ToolRequest(req) = content {
                            Some((req.id.clone(), req.tool_call.clone()))
                        } else {
                            None
                        }
                    })
                    .collect()
            });

        let interrupt_prompt = "Yes — what would you like me to do?";

        if !tool_requests.is_empty() {
            let mut response_message = Message::user();

            let notification = if interrupt {
                "Interrupted by the user to make a correction".to_string()
            } else {
                "An uncaught error happened during tool use".to_string()
            };
            for (req_id, _) in &tool_requests {
                response_message.content.push(MessageContent::tool_response(
                    req_id.clone(),
                    Err(ErrorData {
                        code: ErrorCode::INTERNAL_ERROR,
                        message: std::borrow::Cow::from(notification.clone()),
                        data: None,
                    }),
                ));
            }
            self.push_message(response_message);
            self.push_message(Message::assistant().with_text(interrupt_prompt));
            output::render_message(
                &Message::assistant().with_text(interrupt_prompt),
                self.debug,
            );
        } else {
            while self.messages.last().is_some_and(Message::is_turn_context) {
                self.messages.pop();
            }
            if let Some(last_msg) = self.messages.last() {
                if last_msg.role == rmcp::model::Role::User {
                    match last_msg.content.first() {
                        Some(MessageContent::ToolResponse(_)) => {
                            self.push_message(Message::assistant().with_text(interrupt_prompt));
                            output::render_message(
                                &Message::assistant().with_text(interrupt_prompt),
                                self.debug,
                            );
                        }
                        Some(_) => {
                            // rabies: a message typed during the turn already reached the model
                            // and is stored; only a prompt it never saw gives way.
                            if !last_msg.metadata.steer {
                                self.messages.pop();
                            }
                            let assistant_msg = Message::assistant().with_text(interrupt_prompt);
                            self.push_message(assistant_msg.clone());
                            output::render_message(&assistant_msg, self.debug);
                        }
                        None => {
                            // Empty message content — nothing to do, just continue gracefully
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// The session's single extension-loading gate: wait for the background
    /// loader and surface any failures.
    ///
    /// Entry points that can touch the agent or the extension set call this
    /// rather than gating handlers individually, so new commands inherit the
    /// gate automatically. `interactive` controls the waiting/ready
    /// indicators. The loader refreshes the shared completion cache when it
    /// finishes so completions become available while readline is active.
    async fn ensure_extensions_loaded(&mut self, interactive: bool) -> Result<()> {
        if let Some(handle) = self.extension_loading.take() {
            let was_in_progress = !handle.is_finished();
            if interactive && was_in_progress {
                output::show_waiting_for_extensions();
            }
            let failures = handle
                .await
                .map_err(|e| anyhow::anyhow!("Extension loading task failed: {}", e))??;
            output::show_extension_failures(&failures);

            if interactive && (was_in_progress || self.loading_announced) {
                output::show_extensions_ready();
            }
            self.loading_announced = false;
        }
        Ok(())
    }

    pub async fn update_completion_cache(&mut self) -> Result<()> {
        Self::refresh_completion_cache(&self.services, &self.session_id, &self.completion_cache)
            .await
    }

    async fn refresh_completion_cache(
        services: &StateMachineServices,
        session_id: &str,
        completion_cache: &Arc<std::sync::RwLock<CompletionCache>>,
    ) -> Result<()> {
        let prompts = services
            .current_tools(session_id)
            .await?
            .mcp
            .list_prompts(CancellationToken::default())
            .await;
        let all_providers = goose::providers::providers().await;
        let session_provider = services.provider(session_id).await?.get_name().to_string();

        let provider_ids: Vec<String> = all_providers.iter().map(|(m, _)| m.name.clone()).collect();
        let inventory_models: HashMap<String, Vec<String>> = {
            let storage = SessionManager::instance().storage().clone();
            let inventory = ProviderInventoryService::new(storage);
            inventory
                .entries(&provider_ids)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|entry| {
                    let model_ids: Vec<String> =
                        entry.models.iter().map(|m| m.id.clone()).collect();
                    (entry.provider_id, model_ids)
                })
                .collect()
        };

        let config = Config::global();
        let configured_models: HashMap<String, String> = all_providers
            .iter()
            .filter_map(|(m, _)| {
                providers::get_provider_entry(config, &m.name)
                    .map(|entry| (m.name.clone(), entry.model))
                    .filter(|(_, model)| !model.is_empty())
            })
            .collect();

        let mut cache = completion_cache.write().unwrap();
        cache.prompts.clear();
        cache.prompt_info.clear();

        for (extension, prompt_list) in prompts {
            let names: Vec<String> = prompt_list.iter().map(|p| p.name.clone()).collect();
            cache.prompts.insert(extension.clone(), names);

            for prompt in prompt_list {
                cache.prompt_info.insert(
                    prompt.name.clone(),
                    output::PromptInfo {
                        name: prompt.name.clone(),
                        description: prompt.description.clone(),
                        arguments: prompt.arguments.clone(),
                        extension: Some(extension.clone()),
                    },
                );
            }
        }

        cache.provider_names = all_providers.iter().map(|(m, _)| m.name.clone()).collect();
        cache.current_session_provider = session_provider;
        cache.provider_models.clear();
        for (metadata, _) in &all_providers {
            let mut models = inventory_models
                .get(&metadata.name)
                .cloned()
                .unwrap_or_default();

            if let Some(model) = configured_models.get(&metadata.name) {
                if !models.contains(model) {
                    models.push(model.clone());
                }
            }

            cache.provider_models.insert(metadata.name.clone(), models);
        }

        cache.last_updated = Instant::now();
        Ok(())
    }

    /// Invalidate the completion cache
    /// This should be called when extensions are added or removed
    async fn invalidate_completion_cache(&self) {
        let mut cache = self.completion_cache.write().unwrap();
        cache.prompts.clear();
        cache.prompt_info.clear();
        cache.last_updated = Instant::now();
    }

    pub fn message_history(&self) -> Conversation {
        self.messages.clone()
    }

    /// Render all past messages from the session history
    pub fn render_message_history(&self) {
        let messages = self.messages.user_visible_messages();
        if messages.is_empty() {
            return;
        }

        println!(
            "\n  {} {}",
            console::style("↻").cyan(),
            console::style(format!("{} messages restored", messages.len())).dim()
        );
        self.render_transcript();
    }

    /// rabies: the screen drawn again from the top: the session info with the bat, then
    /// the conversation. The host sees the screen cleared and watches the new bat.
    async fn redraw(&self) {
        print!("\x1b[H\x1b[2J\x1b[3J");
        let provider = self
            .services
            .provider(&self.session_id)
            .await
            .map(|provider| provider.get_name().to_string())
            .unwrap_or_default();
        let model = self
            .services
            .model_config_for_session(&self.session_id)
            .await
            .map(|config| config.model_name)
            .unwrap_or_default();
        let resumed = self
            .started_with
            .as_ref()
            .is_some_and(|config| config.resume);
        output::display_session_info(resumed, &provider, &model, &Some(self.session_id.clone()));
        self.render_transcript();
    }

    /// The conversation as the session printed it.
    fn render_transcript(&self) {
        let mut output_limit = OutputTokenLimitTracker::default();
        for message in self.messages.iter() {
            // rabies: what was typed shows as the prompt left it, under a rule after `> `.
            let typed = (message.role == rmcp::model::Role::User && message.is_user_visible())
                .then(|| message.user_visible_content().as_concat_text())
                .filter(|text| !text.trim().is_empty());
            match typed {
                Some(text) => {
                    output_limit.observe(message);
                    rabies_ui::print_steered(&text);
                    println!();
                }
                None => output::render_message_with_state(message, self.debug, &mut output_limit),
            }
        }

        output::print_standing_warning(&output_limit);
        println!();
    }

    pub async fn get_session(&self) -> Result<goose::session::Session> {
        self.services
            .session_manager
            .get_session(&self.session_id, false)
            .await
    }

    pub async fn get_total_token_usage(&self) -> Result<Option<i64>> {
        let metadata = self.get_session().await?;
        Ok(metadata.accumulated_usage.total_tokens)
    }

    /// Display enhanced context usage with session totals
    pub async fn display_context_usage(&self) -> Result<()> {
        let provider = self.services.provider(&self.session_id).await?;
        let model_config = self
            .services
            .model_config_for_session(&self.session_id)
            .await?;
        let context_limit =
            goose::context_limit::get_context_limit(provider.as_ref(), &model_config.model_name)
                .await?;

        let config = Config::global();
        let show_cost = config
            .get_param::<bool>("GOOSE_CLI_SHOW_COST")
            .unwrap_or(false);

        let provider_name = config
            .get_goose_provider()
            .unwrap_or_else(|_| "unknown".to_string());

        match self.get_session().await {
            Ok(metadata) => {
                let total_tokens = metadata.usage.total_tokens.unwrap_or(0) as usize;

                output::display_context_usage(total_tokens, context_limit);

                if show_cost {
                    output::display_cost_usage(
                        &provider_name,
                        &model_config.model_name,
                        &metadata.usage,
                    );
                }
            }
            Err(_) => {
                output::display_context_usage(0, context_limit);
            }
        }

        Ok(())
    }

    /// Handle prompt command execution
    async fn handle_prompt_command(&mut self, opts: input::PromptCommandOptions) -> Result<()> {
        // name is required
        if opts.name.is_empty() {
            output::render_error("Prompt name argument is required");
            return Ok(());
        }

        if opts.info {
            match self.get_prompt_info(&opts.name).await? {
                Some(info) => output::render_prompt_info(&info),
                None => output::render_error(&format!("Prompt '{}' not found", opts.name)),
            }
        } else {
            // Convert the arguments HashMap to a Value
            let arguments = serde_json::to_value(opts.arguments)
                .map_err(|e| anyhow::anyhow!("Failed to serialize arguments: {}", e))?;

            match self.get_prompt(&opts.name, arguments).await {
                Ok(messages) => {
                    let start_len = self.messages.len();
                    let mut valid = true;
                    let num_messages = messages.len();
                    for (i, prompt_message) in messages.into_iter().enumerate() {
                        let msg = Message::from(prompt_message);
                        // ensure we get a User - Assistant - User type pattern
                        let expected_role = if i % 2 == 0 {
                            rmcp::model::Role::User
                        } else {
                            rmcp::model::Role::Assistant
                        };

                        if msg.role != expected_role {
                            output::render_error(&format!(
                                "Expected {:?} message at position {}, but found {:?}",
                                expected_role, i, msg.role
                            ));
                            valid = false;
                            // get rid of everything we added to messages
                            self.messages.truncate(start_len);
                            break;
                        }

                        if msg.role == rmcp::model::Role::User {
                            output::render_message(&msg, self.debug);
                        }
                        self.push_message(msg);
                    }

                    if valid {
                        if num_messages > 1 {
                            for i in 0..(num_messages - 1) {
                                let msg = &self.messages.messages()[start_len + i];
                                self.services
                                    .session_manager
                                    .add_message(&self.session_id, msg)
                                    .await?;
                            }
                        }

                        output::show_thinking();
                        self.process_agent_response(true, CancellationToken::default())
                            .await?;
                        output::hide_thinking();
                    }
                }
                Err(e) => output::render_error(&e.to_string()),
            }
        }

        Ok(())
    }

    fn push_message(&mut self, message: Message) {
        self.messages.push(message);
    }
}

/// The provider `session_id` would get with `provider_name`, without switching
/// the session to it.
pub(crate) async fn session_provider(
    services: &StateMachineServices,
    session_id: &str,
    provider_name: &str,
) -> anyhow::Result<Arc<dyn Provider>> {
    let mut session = services
        .session_manager
        .get_session(session_id, false)
        .await?;
    session.provider_name = Some(provider_name.to_string());
    services.providers.provider_for(&session).await
}

async fn create_successor_session(
    session_manager: &SessionManager,
    old_session: &goose::session::Session,
    goose_mode: GooseMode,
) -> Result<String> {
    let new_session = session_manager
        .create_session(
            old_session.working_dir.clone(),
            "CLI Session".to_string(),
            old_session.session_type,
            goose_mode,
        )
        .await?;

    let mut builder = session_manager
        .update(&new_session.id)
        .recipe(old_session.recipe.clone())
        .user_recipe_values(old_session.user_recipe_values.clone())
        .system_prompt_override(old_session.system_prompt_override.clone())
        .system_prompt_extras(old_session.system_prompt_extras.clone())
        .container(old_session.container.clone());

    if let Some(provider_name) = old_session.provider_name.clone() {
        builder = builder.provider_name(provider_name);
    }
    if let Some(model_config) = old_session.model_config.clone() {
        builder = builder.model_config(model_config);
    }
    if let Some(project_id) = old_session.project_id.clone() {
        builder = builder.project_id(Some(project_id));
    }

    builder.apply().await?;

    Ok(new_session.id)
}

async fn drain_stopped_run(
    stream: &mut (impl futures::Stream<Item = Result<AgentEvent>> + Unpin),
    messages: &mut Conversation,
    last_usage: &mut Option<ProviderUsage>,
) {
    use futures::StreamExt;
    let interrupted_again = ctrl_c();
    tokio::pin!(interrupted_again);
    loop {
        let event = tokio::select! {
            event = stream.next() => event,
            Ok(()) = &mut interrupted_again => return,
        };
        let Some(event) = event else {
            return;
        };
        match event {
            Ok(AgentEvent::Message(message))
                if find_tool_confirmation(&message).is_none()
                    && find_elicitation_request(&message).is_none() =>
            {
                messages.push(message);
            }
            Ok(AgentEvent::HistoryReplaced(conversation)) => *messages = conversation,
            Ok(AgentEvent::Usage(usage)) => *last_usage = Some(usage),
            _ => {}
        }
    }
}

/// rabies: the declined answer that stops a turn whose plan goes on from a clear context.
/// It isn't shown: the user approved the plan, and the conversation is cleared next, so
/// "the user did not approve this plan" would be wrong on screen and unread by the model.
fn answers_cleared_plan(exit: &Option<PlanExit>, message: &Message) -> bool {
    let Some(PlanExit::Clear { id, .. }) = exit else {
        return false;
    };
    message.content.iter().any(
        |content| matches!(content, MessageContent::ToolResponse(response) if &response.id == id),
    )
}

fn has_tool_response(messages: &Conversation, request_id: &str) -> bool {
    messages.iter().any(|message| {
        message.content.iter().any(
            |content| matches!(content, MessageContent::ToolResponse(response) if response.id == request_id),
        )
    })
}

fn message_has_text(message: &Message) -> bool {
    message.content.iter().any(
        |content| matches!(content, MessageContent::Text(text) if !text.text.trim().is_empty()),
    )
}

fn print_run_stats(
    run_started: Instant,
    first_token_at: Option<Instant>,
    usage: Option<&ProviderUsage>,
) {
    let elapsed = run_started.elapsed();
    let stats = usage.and_then(|usage| usage.stats.as_ref());
    let generation_elapsed = stats
        .and_then(|stats| stats.elapsed_ms)
        .map(Duration::from_millis);
    let output_tokens = usage
        .and_then(|usage| usage.usage.output_tokens)
        .and_then(|tokens| usize::try_from(tokens).ok())
        .or_else(|| stats.and_then(|stats| stats.output_tokens));
    let tokens_per_second = output_tokens.map(|tokens| {
        let rate_elapsed = generation_elapsed.unwrap_or(elapsed);
        if rate_elapsed.as_secs_f64() > 0.0 {
            tokens as f64 / rate_elapsed.as_secs_f64()
        } else {
            0.0
        }
    });
    let model_load_ms = stats.and_then(|stats| stats.model_load_ms);
    let generation_time_to_first_token_ms = stats.and_then(|stats| stats.time_to_first_token_ms);

    eprintln!("\nStats:");
    if let Some(ms) = model_load_ms {
        eprintln!("  Model load: {:.2}s", ms as f64 / 1000.0);
    }
    if model_load_ms.is_some() {
        match generation_time_to_first_token_ms {
            Some(ms) => eprintln!(
                "  Generation time to first token: {:.2}s",
                ms as f64 / 1000.0
            ),
            None => eprintln!("  Generation time to first token: unavailable"),
        }
        match first_token_at {
            Some(first) => eprintln!(
                "  End-to-end time to first token: {:.2}s",
                first.duration_since(run_started).as_secs_f64()
            ),
            None => eprintln!("  End-to-end time to first token: unavailable"),
        }
    } else if let Some(ms) = generation_time_to_first_token_ms {
        eprintln!("  Time to first token: {:.2}s", ms as f64 / 1000.0);
    } else {
        match first_token_at {
            Some(first) => eprintln!(
                "  Time to first token: {:.2}s",
                first.duration_since(run_started).as_secs_f64()
            ),
            None => eprintln!("  Time to first token: unavailable"),
        }
    }
    match tokens_per_second {
        Some(rate) => eprintln!("  Tokens/sec: {:.2}", rate),
        None => eprintln!("  Tokens/sec: unavailable"),
    }
    if let Some(tokens) = output_tokens {
        eprintln!("  Output tokens: {tokens}");
    }

    if let Some(draft) = stats.and_then(|stats| stats.draft.as_ref()) {
        eprintln!("  Draft accept rate: {:.1}%", draft.accept_rate * 100.0);
        eprintln!(
            "  Draft tokens: {} accepted: {} target verified: {} rounds: {}",
            draft.draft_tokens, draft.accepted_tokens, draft.target_tokens, draft.rounds
        );
        if let Some(model) = &draft.model {
            eprintln!("  Draft model: {model}");
        }
    }
}

fn maybe_open_credits_top_up_url(
    message: &Message,
    interactive: bool,
    prompted_credits_urls: &mut HashSet<String>,
) {
    if !interactive || !std::io::stdout().is_terminal() {
        return;
    }

    let Some(url) = output::get_credits_top_up_url(message) else {
        return;
    };

    if !prompted_credits_urls.insert(url.clone()) {
        return;
    }

    let should_open = cliclack::confirm("Open the top-up URL in your browser?")
        .initial_value(false)
        .interact()
        .unwrap_or(false);

    if should_open && webbrowser::open(&url).is_err() {
        output::render_text(
            "Could not open browser automatically. Visit the URL above.",
            Some(Color::Yellow),
            true,
        );
    }
}

fn emit_stream_event(event: &StreamEvent) {
    if let Ok(json) = serde_json::to_string(event) {
        println!("{}", json);
    }
}

/// Prompt user for tool call confirmation, returns the Permission selected
fn prompt_tool_confirmation(request: &ToolConfirmationRequest) -> Result<Permission> {
    output::hide_thinking();
    output::emit_attention_bell();

    output::render_tool_confirmation(
        &request.tool_name,
        &request.arguments,
        request.prompt.as_deref(),
    );
    settle_keys();
    let prompt = if request.prompt.is_some() {
        "Do you allow this tool call?".to_string()
    } else {
        "Lyssa would like to call the above tool, do you allow?".to_string()
    };

    // rabies: plan mode asks whether a server's tool only reads; "it only reads" is
    // remembered, so plan mode and smart_approve run it without asking from then on.
    let reads_only_question = request.prompt.as_deref().is_some_and(|prompt| {
        prompt.starts_with(goose::permission::permission_inspector::READS_ONLY_QUESTION)
    });
    let permission_result = if reads_only_question {
        cliclack::select("Does it only read?")
            .item(
                Permission::AlwaysAllow,
                "Yes, it only reads",
                "Remember it: plan mode and smart_approve run it without asking",
            )
            .item(
                Permission::AllowOnce,
                "Yes, this once",
                "Ask again next time",
            )
            .item(Permission::DenyOnce, "No", "Plan mode refuses this call")
            .item(
                Permission::Cancel,
                "Cancel",
                "Cancel the AI response and tool call",
            )
            .interact()
    } else if request.prompt.is_none() {
        cliclack::select(prompt)
            .item(Permission::AllowOnce, "Allow", "Allow the tool call once")
            .item(
                Permission::AlwaysAllow,
                "Always Allow",
                "Always allow the tool call",
            )
            .item(Permission::DenyOnce, "Deny", "Deny the tool call")
            .item(
                Permission::Cancel,
                "Cancel",
                "Cancel the AI response and tool call",
            )
            .interact()
    } else {
        cliclack::select(prompt)
            .item(Permission::AllowOnce, "Allow", "Allow the tool call once")
            .item(Permission::DenyOnce, "Deny", "Deny the tool call")
            .item(
                Permission::Cancel,
                "Cancel",
                "Cancel the AI response and tool call",
            )
            .interact()
    };

    match permission_result {
        Ok(p) => Ok(p),
        Err(e) => {
            if e.kind() == std::io::ErrorKind::Interrupted {
                Ok(Permission::Cancel)
            } else {
                Err(e.into())
            }
        }
    }
}

/// rabies: a shell command that asks to write outside the sandbox (see goose's
/// `sandbox`), once, for good (the directories join the writable places in the config
/// file, for every session), or not.
fn prompt_sandbox_writes(
    request: &ToolConfirmationRequest,
    writes: &[String],
) -> Result<Permission> {
    output::hide_thinking();
    output::emit_attention_bell();
    output::render_tool_confirmation(
        &request.tool_name,
        &request.arguments,
        request.prompt.as_deref(),
    );
    settle_keys();
    let places = writes.join(", ");
    let answer = cliclack::select(format!("Let this command write to {places}?"))
        .item(Some(false), "Yes, this once", "")
        .item(
            Some(true),
            format!("Yes, and always for {places}"),
            "kept in the config file, for every session",
        )
        .item(None, "No", "the command does not run")
        .interact();
    match answer {
        Ok(Some(always)) => {
            if always {
                if let Err(e) = sandbox::allow_for_good(writes) {
                    output::render_error(&format!("Could not keep {places} writable: {e}"));
                }
            }
            Ok(Permission::AllowOnce)
        }
        Ok(None) => Ok(Permission::DenyOnce),
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Ok(Permission::Cancel),
        Err(e) => Err(e.into()),
    }
}

/// rabies: how long an approval prompt takes no keys after it appears.
const PROMPT_GUARD: std::time::Duration = std::time::Duration::from_millis(500);

/// rabies: keys typed before an approval prompt could be seen never answer it. Its first
/// choice is preselected, so a stray Enter would choose it: an Enter typed during the turn
/// and still queued, or one pressed as the prompt appeared, mid-sentence in the input box.
/// Both are dropped. Firefox holds the buttons of its install and download dialogs for a
/// moment for the same reason (`security.dialog_enable_delay`).
fn settle_keys() {
    std::thread::sleep(PROMPT_GUARD);
    #[cfg(unix)]
    // SAFETY: tcflush on our own stdin only discards input not yet read.
    unsafe {
        libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH);
    }
}

/// rabies: a shell command that asks to run outside the sandbox, as Claude Code's
/// `dangerouslyDisableSandbox` does: this once, or not. Never for good, and No is the
/// choice the prompt starts on, since the command could then write anything the user can.
fn prompt_unsandboxed(request: &ToolConfirmationRequest) -> Result<Permission> {
    output::hide_thinking();
    output::emit_attention_bell();
    output::render_tool_confirmation(
        &request.tool_name,
        &request.arguments,
        request.prompt.as_deref(),
    );
    settle_keys();
    let answer = cliclack::select("Let this command run outside the sandbox?")
        .item(true, "Yes, this once", "it can write anything you can")
        .item(false, "No", "the command does not run")
        .initial_value(false)
        .interact();
    match answer {
        Ok(true) => Ok(Permission::AllowOnce),
        Ok(false) => Ok(Permission::DenyOnce),
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Ok(Permission::Cancel),
        Err(e) => Err(e.into()),
    }
}

/// rabies: whether a shell call asks to run outside the sandbox.
fn sandbox_escape(request: &ToolConfirmationRequest) -> bool {
    request.tool_name == "shell" && sandbox::asks_out(Some(&request.arguments))
}

/// rabies: the directories a shell call asks to write outside the sandbox and the user has
/// not allowed yet, if any.
fn sandbox_writes(request: &ToolConfirmationRequest) -> Option<Vec<String>> {
    (request.tool_name == "shell")
        .then(|| sandbox::writes_to_ask(Some(&request.arguments)))
        .filter(|writes| !writes.is_empty())
}

/// rabies: `text` on the clipboard, through pbcopy, macOS's command for it.
fn copy_to_clipboard(text: &str) -> Result<()> {
    let mut pbcopy = std::process::Command::new("pbcopy")
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = pbcopy.stdin.take() {
        stdin.write_all(text.as_bytes())?;
    }
    if !pbcopy.wait()?.success() {
        anyhow::bail!("pbcopy could not take the conversation");
    }
    Ok(())
}

/// rabies: a choice at a presented plan. `Yes` carries it out in a mode, from a cleared
/// context or not; `Edit` changes the plan in the editor, then asks again; `No` keeps
/// planning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlanChoice {
    Yes { mode: GooseMode, clear: bool },
    Edit,
    No,
}

/// rabies: what the user answered to a presented plan, with the plan as approved, which
/// may be edited.
#[derive(Debug, PartialEq)]
enum PlanAnswer {
    Yes {
        mode: GooseMode,
        clear: bool,
        plan: String,
    },
    No,
}

/// rabies: a plan whose answer ends the turn once its call is answered: declined, so what
/// the user says next revises it; or approved with a clear context, so the plan alone
/// goes on in `mode`.
enum PlanExit {
    Revise {
        id: String,
    },
    Clear {
        id: String,
        mode: GooseMode,
        plan: String,
    },
}

impl PlanExit {
    fn answered_in(&self, messages: &Conversation) -> bool {
        match self {
            Self::Revise { id } | Self::Clear { id, .. } => has_tool_response(messages, id),
        }
    }
}

/// The plan a `present_plan` call carries.
fn presented_plan(request: &ToolConfirmationRequest) -> &str {
    request
        .arguments
        .get("plan")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// rabies: the answers to a presented plan. Yes goes back to the mode the session was in
/// before planning; unless that was auto, a second yes carries the plan out in auto mode,
/// so nothing asks again. Where the context can be cleared, the same two start over from
/// the plan alone, dropping the exploration, as in Claude Code. Then the plan may be
/// edited, and `No` keeps planning.
fn plan_choices(
    return_mode: GooseMode,
    can_clear: bool,
) -> Vec<(PlanChoice, &'static str, String)> {
    let yes = |mode: GooseMode, clear: bool| PlanChoice::Yes { mode, clear };
    let mut choices = vec![(
        yes(return_mode, false),
        "Yes",
        format!("leave plan mode for {return_mode} mode and make the changes"),
    )];
    if return_mode != GooseMode::Auto {
        choices.push((
            yes(GooseMode::Auto, false),
            "Yes, in auto mode",
            "make the changes without asking first".to_string(),
        ));
    }
    if can_clear {
        choices.push((
            yes(return_mode, true),
            "Yes, with a clear context",
            format!(
                "drop the exploration, keep only the plan, and make the changes in {return_mode} mode"
            ),
        ));
        if return_mode != GooseMode::Auto {
            choices.push((
                yes(GooseMode::Auto, true),
                "Yes, with a clear context, in auto mode",
                "keep only the plan, and make the changes without asking first".to_string(),
            ));
        }
    }
    choices.push((
        PlanChoice::Edit,
        "Edit the plan",
        "change it in the editor, then ask again".to_string(),
    ));
    choices.push((
        PlanChoice::No,
        "No, keep planning",
        "say what should change".to_string(),
    ));
    choices
}

/// rabies: shows a presented plan as markdown and asks whether to carry it out, the way
/// approving any tool call would, but saying what approving means. The plan may be edited
/// in the editor first, as in Claude Code; what comes back is the plan as approved.
/// rabies: what the approval says of the plan's review: who reviewed it and what they
/// found, or that no review ran, since reviewing is the model's step to take. A review
/// whose call named no model ran on the plan model while planning, or the session's.
fn plan_review_line(
    review: goose::agents::platform_extensions::plan::PlanReview,
    session_model: Option<String>,
) -> console::StyledObject<String> {
    use goose::agents::platform_extensions::plan::PlanReview;
    match review {
        PlanReview::None => console::style("No review ran before this plan".to_string()).yellow(),
        PlanReview::By { model, findings } => {
            let model = model
                .or_else(goose::model_config::plan_model)
                .or(session_model)
                .unwrap_or_else(|| "a subagent".to_string());
            let found = match findings {
                Some(0) => ": no findings".to_string(),
                Some(1) => ": 1 finding".to_string(),
                Some(n) => format!(": {n} findings"),
                None => String::new(),
            };
            console::style(format!("Reviewed by {model}{found}")).dim()
        }
    }
}

fn prompt_plan_approval(
    request: &ToolConfirmationRequest,
    return_mode: GooseMode,
    can_clear: bool,
    review: &console::StyledObject<String>,
) -> Result<PlanAnswer> {
    let mut plan = presented_plan(request).to_string();
    loop {
        output::hide_thinking();
        output::emit_attention_bell();
        output::render_plan(&plan);
        println!("  {review}");
        settle_keys();
        let mut select = cliclack::select("Carry out this plan?");
        for (choice, label, hint) in plan_choices(return_mode, can_clear) {
            select = select.item(choice, label, hint);
        }
        let choice = match select.interact() {
            Ok(choice) => choice,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => return Ok(PlanAnswer::No),
            Err(e) => return Err(e.into()),
        };
        match choice {
            PlanChoice::Yes { mode, clear } => return Ok(PlanAnswer::Yes { mode, clear, plan }),
            PlanChoice::No => return Ok(PlanAnswer::No),
            PlanChoice::Edit => match editor::edit_text(&plan) {
                Ok(edited) if !edited.trim().is_empty() => plan = edited,
                Ok(_) => {
                    output::render_error("An empty plan cannot be approved; the edit was dropped.")
                }
                Err(e) => output::render_error(&format!("The plan was not edited: {e}")),
            },
        }
    }
}

/// rabies: the model asks to plan before changing anything; the user decides, as with any
/// tool call that asks, and the plan's approval will ask again.
fn prompt_plan_entry(request: &ToolConfirmationRequest) -> Result<Permission> {
    output::hide_thinking();
    output::emit_attention_bell();
    // The call has no arguments to show; what it means is the sentence above the question.
    if let Some(prompt) = request.prompt.as_deref() {
        println!("  {}", console::style(prompt).dim());
    }
    settle_keys();
    let answer = cliclack::select("Enter plan mode?")
        .item(Permission::AllowOnce, "Yes", "plan first")
        .item(Permission::DenyOnce, "No", "carry on without a plan")
        .interact();
    match answer {
        Ok(permission) => Ok(permission),
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Ok(Permission::Cancel),
        Err(e) => Err(e.into()),
    }
}

/// rabies: the next key typed into the input box during a turn; never, without the box.
/// rabies: marks a peer's message steered into a turn, so the turn knows it from one the
/// user typed when the model takes it.
const PEER_STEER: (&str, &str) = ("rabies.peers", "steered");

fn is_peer_steer(message: &Message) -> bool {
    message
        .metadata
        .operation_note(PEER_STEER.0, PEER_STEER.1)
        .is_some()
}

/// rabies: the peers' messages a turn takes as they arrive, steered in as a message typed
/// during the turn is, and those the model has yet to take, oldest first.
#[derive(Default)]
struct TurnPeers {
    #[cfg(unix)]
    inbox: Option<Arc<inbox::Inbox>>,
    #[cfg(unix)]
    steered: VecDeque<Vec<inbox::PeerMessage>>,
}

impl TurnPeers {
    #[cfg(unix)]
    fn new(inbox: Option<Arc<inbox::Inbox>>) -> Self {
        Self {
            inbox,
            steered: VecDeque::new(),
        }
    }

    /// Resolves when a message has come in; never without an inbox.
    async fn arrived(&self) {
        #[cfg(unix)]
        if let Some(inbox) = &self.inbox {
            return inbox.arrived().await;
        }
        std::future::pending().await
    }

    /// The notices to show for what came in, and the message to steer in, if any may go
    /// without the user (`bypass`: this session bypasses permissions).
    #[cfg_attr(not(unix), allow(unused_variables))]
    fn take(&mut self, bypass: bool, cwd: &Path) -> (Vec<String>, Option<Message>) {
        #[cfg(unix)]
        if let Some(inbox) = &self.inbox {
            let inbox::DuringTurn { ready, notices } = inbox.during_turn(bypass);
            if ready.is_empty() {
                return (notices, None);
            }
            let message = peer_steer(&ready, cwd);
            self.steered.push_back(ready);
            return (notices, Some(message));
        }
        (Vec::new(), None)
    }

    /// The model took the oldest message steered in.
    fn taken(&mut self) {
        #[cfg(unix)]
        self.steered.pop_front();
    }

    /// The messages to steer in again, after the steer queue was emptied.
    #[cfg_attr(not(unix), allow(unused_variables))]
    fn again(&self, cwd: &Path) -> Vec<Message> {
        #[cfg(unix)]
        let messages = self
            .steered
            .iter()
            .map(|messages| peer_steer(messages, cwd))
            .collect();
        #[cfg(not(unix))]
        let messages = Vec::new();
        messages
    }

    /// Puts what the model never took back in the inbox; whether there was any.
    fn put_back(&mut self) -> bool {
        #[cfg(unix)]
        if let Some(inbox) = &self.inbox {
            let missed: Vec<inbox::PeerMessage> = self.steered.drain(..).flatten().collect();
            let any = !missed.is_empty();
            if any {
                inbox.put_back(missed);
            }
            return any;
        }
        false
    }
}

/// rabies: peers' messages as the model takes them during a turn, framed as at the
/// prompt and marked as a peer's.
#[cfg(unix)]
fn peer_steer(messages: &[inbox::PeerMessage], cwd: &Path) -> Message {
    let mut message = rabies_ui::message_with_mentions(&inbox::frame(messages), cwd);
    message
        .metadata
        .set_operation_note(PEER_STEER.0, PEER_STEER.1, true.into());
    message
}

async fn next_key(
    keys: &mut Option<tokio::sync::mpsc::UnboundedReceiver<crossterm::event::Event>>,
) -> Option<crossterm::event::Event> {
    match keys {
        Some(keys) => keys.recv().await,
        None => std::future::pending().await,
    }
}

/// rabies: what the turn is doing once `message` has arrived, for the status line. The
/// tools that have been called and not yet answered come first, latest first; then what
/// the message itself was: writing, thinking, or a step the agent announced, such as
/// compacting the conversation; otherwise the task in progress, from the task list, and
/// otherwise the turn waits for the model.
fn doing_now(message: &Message, running: &mut Vec<(String, String)>) -> String {
    for content in &message.content {
        match content {
            MessageContent::ToolRequest(request) => {
                if let Ok(call) = &request.tool_call {
                    running.retain(|(id, _)| id != &request.id);
                    running.push((request.id.clone(), status::doing_tool(call)));
                }
            }
            MessageContent::ToolResponse(response) => running.retain(|(id, _)| id != &response.id),
            _ => {}
        }
    }
    if let Some((_, doing)) = running.last() {
        return doing.clone();
    }
    let task = output::current_task().map(|task| status::subject(&task));
    match message.content.last() {
        Some(MessageContent::Text(text)) if !text.text.trim().is_empty() => "Writing".to_string(),
        Some(MessageContent::Thinking(_) | MessageContent::RedactedThinking(_))
            if task.is_none() =>
        {
            "Thinking".to_string()
        }
        Some(MessageContent::SystemNotification(notification))
            if matches!(
                notification.notification_type,
                SystemNotificationType::ThinkingMessage | SystemNotificationType::ProgressMessage
            ) =>
        {
            notification.msg.trim_end_matches(['.', '…']).to_string()
        }
        _ => task.unwrap_or_else(|| output::WAITING.to_string()),
    }
}

/// Extract tool confirmation request from a message
fn find_tool_confirmation(message: &Message) -> Option<ToolConfirmationRequest> {
    message.content.iter().find_map(|content| {
        if let MessageContent::ActionRequired(action) = content {
            if let ActionRequiredData::ToolConfirmation {
                id,
                tool_name,
                arguments,
                prompt,
            } = &action.data
            {
                return Some(ToolConfirmationRequest {
                    id: id.clone(),
                    tool_name: tool_name.clone(),
                    arguments: arguments.clone(),
                    prompt: prompt.clone(),
                });
            }
        }
        None
    })
}

/// Extract elicitation request from a message
fn find_elicitation_request(message: &Message) -> Option<(String, String, Value)> {
    message.content.iter().find_map(|content| {
        if let MessageContent::ActionRequired(action) = content {
            if let ActionRequiredData::Elicitation {
                id,
                message,
                requested_schema,
            } = &action.data
            {
                return Some((id.clone(), message.clone(), requested_schema.clone()));
            }
        }
        None
    })
}

async fn prompt_elicitation(
    services: &Arc<StateMachineServices>,
    messages: &mut Conversation,
    session: &SessionConfig,
    cancel_token: &CancellationToken,
    request: (String, String, Value),
    has_prompted_elicitation: &mut bool,
) -> Result<bool> {
    let (request_id, message, schema) = request;
    let Some(pending) = goose::elicitation::pending_elicitation(
        &services.session_manager,
        &session.id,
        &request_id,
    )
    .await
    else {
        return Ok(false);
    };

    program_status::report(
        ProgramStatus::Blocked(BlockedKind::Question),
        Some(&message),
    );
    let input = elicitation::collect_pending_input(
        &pending,
        message,
        schema,
        cancel_token,
        has_prompted_elicitation,
    )
    .await;
    program_status::report(ProgramStatus::Working, None);
    let Some(input) = input? else {
        output::render_text(
            "Information request is no longer active.",
            Some(Color::Yellow),
            true,
        );
        return Ok(cancel_token.is_cancelled());
    };

    answer_elicitation(
        services,
        messages,
        session,
        cancel_token,
        request_id,
        input.user_data,
        input.action,
        true,
    )
    .await
}

/// Sends the answer to an information request and says whether the turn should stop.
/// `say` prints that it was declined or cancelled.
#[allow(clippy::too_many_arguments)]
async fn answer_elicitation(
    services: &Arc<StateMachineServices>,
    messages: &mut Conversation,
    session: &SessionConfig,
    cancel_token: &CancellationToken,
    request_id: String,
    user_data: HashMap<String, Value>,
    action: ElicitationAction,
    say: bool,
) -> Result<bool> {
    let should_cancel = action == ElicitationAction::Cancel;
    let status = match action {
        ElicitationAction::Decline => Some("Information request declined."),
        ElicitationAction::Cancel => Some("Information request cancelled."),
        _ => None,
    }
    .filter(|_| say);
    let response_message = Message::user()
        .with_content(MessageContent::action_required_elicitation_response(
            request_id,
            serde_json::to_value(user_data)?,
            action,
        ))
        .with_visibility(false, true);

    match services
        .reply(
            response_message.clone(),
            session.clone(),
            Some(cancel_token.clone()),
        )
        .await
    {
        Ok(_) => {
            messages.push(response_message);
            if let Some(status) = status {
                output::render_text(status, Some(Color::Yellow), true);
            }
            Ok(should_cancel)
        }
        Err(error) if error.is::<InactiveElicitation>() => {
            elicitation::discard_pending_input()?;
            output::render_text(
                "Information request is no longer active.",
                Some(Color::Yellow),
                true,
            );
            Ok(cancel_token.is_cancelled())
        }
        Err(error) => Err(error),
    }
}

/// Handle MCP notification event (logging or progress)
#[expect(deprecated)]
fn handle_mcp_notification(
    extension_id: &str,
    notification: &ServerNotification,
    progress_bars: &mut output::McpSpinners,
    is_stream_json_mode: bool,
    interactive: bool,
    is_json_mode: bool,
    debug: bool,
) {
    match notification {
        ServerNotification::LoggingMessageNotification(log_notif) => {
            if let Some(obj) = log_notif.params.data.as_object() {
                if obj.get("type").and_then(|v| v.as_str()) == Some(SUBAGENT_TOOL_REQUEST_TYPE) {
                    if let (Some(subagent_id), Some(tool_call)) = (
                        obj.get("subagent_id").and_then(|v| v.as_str()),
                        obj.get("tool_call").and_then(|v| v.as_object()),
                    ) {
                        let tool_name = tool_call
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown");
                        let arguments = tool_call
                            .get("arguments")
                            .and_then(|v| v.as_object())
                            .cloned();

                        if interactive {
                            let _ = progress_bars.hide();
                        }
                        if is_stream_json_mode {
                            emit_stream_event(&StreamEvent::Notification {
                                extension_id: extension_id.to_string(),
                                data: NotificationData::Log {
                                    message: output::format_subagent_tool_call_message(
                                        subagent_id,
                                        tool_name,
                                    ),
                                },
                            });
                            return;
                        }
                        if !is_json_mode {
                            status::print(|| {
                                output::render_subagent_tool_call(
                                    subagent_id,
                                    tool_name,
                                    arguments.as_ref(),
                                    debug,
                                )
                            });
                            return;
                        }
                    }
                }
            }

            let (formatted, subagent_id, notif_type) =
                format_logging_notification(&log_notif.params.data, debug);

            if is_stream_json_mode {
                emit_stream_event(&StreamEvent::Notification {
                    extension_id: extension_id.to_string(),
                    data: NotificationData::Log {
                        message: formatted.clone(),
                    },
                });
            } else {
                display_log_notification(
                    &formatted,
                    subagent_id.as_deref(),
                    notif_type.as_deref(),
                    progress_bars,
                    interactive,
                    is_json_mode,
                );
            }
        }
        ServerNotification::ProgressNotification(prog_notif) => {
            if is_stream_json_mode {
                emit_stream_event(&StreamEvent::Notification {
                    extension_id: extension_id.to_string(),
                    data: NotificationData::Progress {
                        progress: prog_notif.params.progress,
                        total: prog_notif.params.total,
                        message: prog_notif.params.message.clone(),
                    },
                });
            } else {
                progress_bars.update(
                    &prog_notif.params.progress_token.0.to_string(),
                    prog_notif.params.progress,
                    prog_notif.params.total,
                    prog_notif.params.message.as_deref(),
                );
            }
        }
        ServerNotification::CustomNotification(notification) => {
            if let Some(params) = parse_shell_output_notification(notification) {
                if is_stream_json_mode
                    || is_json_mode
                    || !interactive
                    || !std::io::stdout().is_terminal()
                {
                    return;
                }
                display_shell_output_notification(params, progress_bars);
            }
        }
        _ => (),
    }
}

fn display_shell_output_notification(
    params: ShellOutputNotificationParams,
    progress_bars: &mut output::McpSpinners,
) {
    if params.truncated {
        return;
    }

    let max_width = console::Term::stdout()
        .size_checked()
        .map(|(_, width)| usize::from(width).saturating_sub(SHELL_STATUS_RESERVED_WIDTH))
        .unwrap_or(SHELL_STATUS_FALLBACK_WIDTH);
    let lines = latest_shell_output_lines(&params, max_width)
        .into_iter()
        .map(|(stream, line)| match stream {
            ShellOutputStream::Stdout => console::style(line).dim().to_string(),
            ShellOutputStream::Stderr => console::style(line).yellow().dim().to_string(),
        })
        .collect::<Vec<_>>();
    if !lines.is_empty() {
        progress_bars.log_shell_output(lines, SHELL_STATUS_MAX_LINES);
    }
}

fn latest_shell_output_lines(
    params: &ShellOutputNotificationParams,
    max_width: usize,
) -> Vec<(ShellOutputStream, String)> {
    let mut lines = params
        .chunks
        .iter()
        .rev()
        .flat_map(|chunk| {
            chunk
                .output
                .lines()
                .rev()
                .map(move |line| (chunk.stream, line))
        })
        .take(SHELL_STATUS_MAX_LINES)
        .map(|(stream, line)| {
            let line = output::sanitize_terminal_line(line);
            (stream, safe_truncate(&line, max_width))
        })
        .collect::<Vec<_>>();
    lines.reverse();
    lines
}

/// Format a logging notification from MCP, returns (formatted_message, subagent_id, notification_type)
fn format_logging_notification(
    data: &Value,
    debug: bool,
) -> (String, Option<String>, Option<String>) {
    match data {
        Value::String(s) => (s.clone(), None, None),
        Value::Object(o) => {
            if let Some(Value::String(msg)) = o.get("message") {
                let subagent_id = o.get("subagent_id").and_then(|v| v.as_str());
                let notification_type = o.get("type").and_then(|v| v.as_str());

                let formatted = match notification_type {
                    Some("subagent_created") | Some("completed") | Some("terminated") => {
                        format!("{} {}", goose::glyphs::ROBOT, msg)
                    }
                    Some("tool_usage") | Some("tool_completed") | Some("tool_error") => {
                        format!("{} {}", goose::glyphs::WRENCH, msg)
                    }
                    Some("message_processing") | Some("turn_progress") => {
                        format!("{} {}", goose::glyphs::THOUGHT, msg)
                    }
                    Some("response_generated") => {
                        let config = Config::global();
                        let min_priority = config
                            .get_param::<f32>("GOOSE_CLI_MIN_PRIORITY")
                            .ok()
                            .unwrap_or(output::DEFAULT_MIN_PRIORITY);

                        if min_priority > 0.1 && !debug {
                            if let Some(response_content) = msg.strip_prefix("Responded: ") {
                                format!(
                                    "{} Responded: {}",
                                    goose::glyphs::ROBOT,
                                    safe_truncate(response_content, 100)
                                )
                            } else {
                                format!("{} {}", goose::glyphs::ROBOT, msg)
                            }
                        } else {
                            format!("{} {}", goose::glyphs::ROBOT, msg)
                        }
                    }
                    _ => msg.to_string(),
                };
                (
                    formatted,
                    subagent_id.map(str::to_string),
                    notification_type.map(str::to_string),
                )
            } else if let Some(Value::String(output)) = o.get("output") {
                let notification_type = o.get("type").and_then(|v| v.as_str()).map(str::to_string);
                (output.to_owned(), None, notification_type)
            } else if let Some(result) = format_task_execution_notification(data) {
                result
            } else {
                (data.to_string(), None, None)
            }
        }
        v => (v.to_string(), None, None),
    }
}

/// Display a logging notification based on its type and context
fn display_log_notification(
    formatted_message: &str,
    subagent_id: Option<&str>,
    notification_type: Option<&str>,
    progress_bars: &mut output::McpSpinners,
    interactive: bool,
    is_json_mode: bool,
) {
    if subagent_id.is_some() {
        if interactive {
            let _ = progress_bars.hide();
            if !is_json_mode {
                status::print(|| println!("{}", console::style(formatted_message).green().dim()));
            }
        } else if !is_json_mode {
            progress_bars.log(formatted_message);
        }
    } else if let Some(ntype) = notification_type {
        if ntype == TASK_EXECUTION_NOTIFICATION_TYPE {
            if interactive {
                let _ = progress_bars.hide();
            }
            if !is_json_mode {
                status::print(|| {
                    for line in formatted_message.lines() {
                        println!("    {}", console::style(line).dim());
                    }
                    std::io::stdout().flush().unwrap();
                });
            }
        } else if ntype == "shell_output" {
            let config = Config::global();
            let min_priority = config
                .get_param::<f32>("GOOSE_CLI_MIN_PRIORITY")
                .ok()
                .unwrap_or(output::DEFAULT_MIN_PRIORITY);

            if min_priority < 0.1 {
                if interactive {
                    let _ = progress_bars.hide();
                }
                if !is_json_mode {
                    status::print(|| println!("    {}", console::style(formatted_message).dim()));
                }
            }
        }
    } else if output::is_showing_thinking() {
        output::set_thinking_message(formatted_message);
    } else {
        progress_bars.log(formatted_message);
    }
}

/// Log tool request/response metrics
fn log_tool_metrics(message: &Message, messages: &Conversation) {
    for content in &message.content {
        if let MessageContent::ToolRequest(tool_request) = content {
            if let Ok(tool_call) = &tool_request.tool_call {
                tracing::info!(
                    monotonic_counter.goose.tool_calls = 1,
                    tool_name = %tool_call.name,
                    "Tool call started"
                );
            }
        }
        if let MessageContent::ToolResponse(tool_response) = content {
            let tool_name = messages
                .iter()
                .rev()
                .find_map(|msg| {
                    msg.content.iter().find_map(|c| {
                        if let MessageContent::ToolRequest(req) = c {
                            if req.id == tool_response.id {
                                req.tool_call.as_ref().ok().map(|tc| tc.name.clone())
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    })
                })
                .unwrap_or_else(|| "unknown".to_string().into());

            let result_status = if tool_response.tool_result.is_ok() {
                "success"
            } else {
                "error"
            };
            tracing::info!(
                monotonic_counter.goose.tool_completions = 1,
                tool_name = %tool_name,
                result = %result_status,
                "Tool call completed"
            );
        }
    }
}

/// Handle and display an agent error
fn handle_agent_error(e: &anyhow::Error, is_stream_json_mode: bool) {
    let error_msg = e.to_string();

    if is_stream_json_mode {
        emit_stream_event(&StreamEvent::Error {
            error: error_msg.clone(),
        });
    }

    if e.downcast_ref::<oi_kit_providers::errors::ProviderError>()
        .map(|provider_error| {
            matches!(
                provider_error,
                oi_kit_providers::errors::ProviderError::ContextLengthExceeded(_)
            )
        })
        .unwrap_or(false)
    {
        if !is_stream_json_mode {
            output::render_text(
                "Compaction requested. Should have happened in the agent!",
                Some(Color::Yellow),
                true,
            );
        }
        warn!("Compaction requested. Should have happened in the agent!");
    }

    if !is_stream_json_mode {
        eprintln!("Error: {}", error_msg);
    }
}

fn headless_run_error(
    interactive: bool,
    cancelled: bool,
    stream_error: Option<anyhow::Error>,
    messages: &Conversation,
) -> Option<anyhow::Error> {
    if interactive {
        return None;
    }

    stream_error
        .or_else(|| cancelled.then(|| anyhow::anyhow!("Headless run interrupted")))
        .or_else(|| {
            messages
                .last()
                .and_then(|message| message.content.iter().find_map(MessageContent::as_error))
                .map(|error| anyhow::anyhow!(error.message.clone()))
        })
}

/// Format elapsed time duration
/// Shows seconds if less than 60, otherwise shows minutes:seconds
fn format_elapsed_time(duration: std::time::Duration) -> String {
    let total_secs = duration.as_secs();
    if total_secs < 60 {
        format!("{:.2}s", duration.as_secs_f64())
    } else {
        let minutes = total_secs / 60;
        let seconds = total_secs % 60;
        format!("{}m {:02}s", minutes, seconds)
    }
}

/// rabies: what a command says: done, or why not.
type Said = std::result::Result<String, String>;

fn say(said: Said) {
    match said {
        Ok(text) => output::goose_mode_message(&text),
        Err(why) => output::render_error(&why),
    }
}

fn build_switched_model_config(
    provider_name: &str,
    model_name: &str,
    current_model_config: &oi_kit_providers::model::ModelConfig,
) -> Result<oi_kit_providers::model::ModelConfig> {
    goose::model_config::model_config_from_user_config(provider_name, model_name)
        .map(|config| {
            config
                .with_temperature(current_model_config.temperature)
                .with_toolshim(current_model_config.toolshim)
                .with_toolshim_model(current_model_config.toolshim_model.clone())
        })
        .map_err(|e| anyhow::anyhow!("Failed to create model configuration: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plan_approval_says_who_reviewed_the_plan_and_what_they_found() {
        use goose::agents::platform_extensions::plan::PlanReview;
        let line = |review| {
            console::strip_ansi_codes(
                &plan_review_line(review, Some("session-model".into())).to_string(),
            )
            .to_string()
        };
        assert_eq!(line(PlanReview::None), "No review ran before this plan");
        assert_eq!(
            line(PlanReview::By {
                model: Some("reviewer".into()),
                findings: Some(2)
            }),
            "Reviewed by reviewer: 2 findings"
        );
        assert_eq!(
            line(PlanReview::By {
                model: Some("reviewer".into()),
                findings: Some(1)
            }),
            "Reviewed by reviewer: 1 finding"
        );
        assert_eq!(
            line(PlanReview::By {
                model: Some("reviewer".into()),
                findings: Some(0)
            }),
            "Reviewed by reviewer: no findings"
        );
        assert_eq!(
            line(PlanReview::By {
                model: Some("reviewer".into()),
                findings: None
            }),
            "Reviewed by reviewer"
        );
    }
    use goose::agents::extension::Envs;
    use goose::config::ExtensionConfig;
    use goose::conversation::message::MessageErrorKind;
    use goose::providers::base::Provider;
    use serde_json::json;
    use std::collections::HashMap;
    use std::time::Duration;
    use test_case::test_case;

    #[test]
    fn the_status_line_names_an_announced_step() {
        let compacting = Message::assistant().with_system_notification(
            SystemNotificationType::ThinkingMessage,
            "Compacting the conversation...",
        );
        assert_eq!(
            doing_now(&compacting, &mut Vec::new()),
            "Compacting the conversation"
        );
        let said = Message::assistant()
            .with_system_notification(SystemNotificationType::InlineMessage, "Compacted");
        assert_eq!(doing_now(&said, &mut Vec::new()), output::WAITING);

        // rabies: with a task in progress, the line names it while the model thinks or
        // waits, until the list says otherwise.
        let updated = Message::assistant().with_tool_request(
            "t",
            Ok(rmcp::model::CallToolRequestParams::new(
                "task_update".to_string(),
            )),
        );
        let drawn = |list: &str| {
            Message::user().with_tool_response(
                "t",
                Ok(rmcp::model::CallToolResult::success(vec![
                    rmcp::model::ContentBlock::text(list.to_string()),
                ])),
            )
        };
        output::recall_task(&[
            updated.clone(),
            drawn("#2 [in_progress] Adding the setting\n\n#2 [in_progress] Adding the setting"),
        ]);
        assert_eq!(doing_now(&said, &mut Vec::new()), "Adding the setting");
        let thinking = Message::assistant().with_thinking("which file first", "");
        assert_eq!(doing_now(&thinking, &mut Vec::new()), "Adding the setting");
        output::recall_task(&[
            updated,
            drawn("#2 [completed] Adding the setting\n\n1 completed"),
        ]);
        assert_eq!(doing_now(&thinking, &mut Vec::new()), "Thinking");
    }

    #[test]
    fn a_plan_can_be_carried_out_in_auto_mode_unless_it_already_would_be() {
        let yes = |mode, clear| PlanChoice::Yes { mode, clear };
        let choices = |from, can_clear| {
            plan_choices(from, can_clear)
                .into_iter()
                .map(|(choice, _, _)| choice)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            choices(GooseMode::Approve, false),
            [
                yes(GooseMode::Approve, false),
                yes(GooseMode::Auto, false),
                PlanChoice::Edit,
                PlanChoice::No,
            ]
        );
        assert_eq!(
            choices(GooseMode::Auto, false),
            [
                yes(GooseMode::Auto, false),
                PlanChoice::Edit,
                PlanChoice::No
            ]
        );
        assert_eq!(
            choices(GooseMode::Approve, true),
            [
                yes(GooseMode::Approve, false),
                yes(GooseMode::Auto, false),
                yes(GooseMode::Approve, true),
                yes(GooseMode::Auto, true),
                PlanChoice::Edit,
                PlanChoice::No,
            ]
        );
        assert_eq!(
            choices(GooseMode::Auto, true),
            [
                yes(GooseMode::Auto, false),
                yes(GooseMode::Auto, true),
                PlanChoice::Edit,
                PlanChoice::No,
            ]
        );
    }

    #[test]
    fn a_plan_goes_on_only_once_its_call_is_answered() {
        let presented = Message::assistant().with_tool_request(
            "p",
            Ok(rmcp::model::CallToolRequestParams::new(
                goose::agents::platform_extensions::plan::PRESENT_PLAN_TOOL_NAME.to_string(),
            )),
        );
        let revise = PlanExit::Revise {
            id: "p".to_string(),
        };
        let clear = PlanExit::Clear {
            id: "p".to_string(),
            mode: GooseMode::Auto,
            plan: "1. change x".to_string(),
        };
        let presented_only = Conversation::new_unvalidated([presented.clone()]);
        assert!(!revise.answered_in(&presented_only));
        assert!(!clear.answered_in(&presented_only));
        let answered = [
            presented,
            Message::user().with_tool_response(
                "p",
                Ok(rmcp::model::CallToolResult::success(vec![
                    rmcp::model::ContentBlock::text("declined"),
                ])),
            ),
        ];
        let answered = Conversation::new_unvalidated(answered);
        assert!(revise.answered_in(&answered));
        assert!(clear.answered_in(&answered));
    }

    #[test]
    fn the_declined_answer_of_a_cleared_plan_is_not_shown() {
        let answer = Message::user().with_tool_response(
            "p",
            Ok(rmcp::model::CallToolResult::success(vec![
                rmcp::model::ContentBlock::text("declined"),
            ])),
        );
        let clear = Some(PlanExit::Clear {
            id: "p".to_string(),
            mode: GooseMode::Auto,
            plan: "1. change x".to_string(),
        });
        assert!(answers_cleared_plan(&clear, &answer));
        let revise = Some(PlanExit::Revise {
            id: "p".to_string(),
        });
        assert!(
            !answers_cleared_plan(&revise, &answer),
            "a decline is shown"
        );
        assert!(!answers_cleared_plan(&None, &answer));
    }

    #[test]
    fn the_presented_plan_is_read_from_the_call() {
        let request = ToolConfirmationRequest {
            id: "p".to_string(),
            tool_name: goose::agents::platform_extensions::plan::PRESENT_PLAN_TOOL_NAME.to_string(),
            arguments: serde_json::json!({"plan": "1. change x"})
                .as_object()
                .cloned()
                .unwrap(),
            prompt: None,
        };
        assert_eq!(presented_plan(&request), "1. change x");
    }

    #[test]
    fn json_output_keeps_a_separate_output_limit_marker() {
        let mut marker = Message::assistant()
            .with_id("chatcmpl-marker")
            .with_visibility(true, false);
        marker.metadata.output_token_limit_reached = true;
        let conversation = Conversation::new_unvalidated([
            Message::user().with_text("question"),
            Message::assistant()
                .with_id("chatcmpl-reasoning")
                .with_thinking("reasoning until the budget runs out", ""),
            Message::assistant().with_id("empty"),
            marker,
        ]);

        let messages = json_output_messages(&conversation);

        assert_eq!(
            messages
                .iter()
                .map(|message| message.id.as_deref())
                .collect::<Vec<_>>(),
            vec![None, Some("chatcmpl-reasoning"), Some("chatcmpl-marker")]
        );
        assert!(messages[2].metadata.output_token_limit_reached);
    }

    #[test]
    fn only_headless_terminal_failures_are_propagated() {
        let messages = Conversation::new_unvalidated([
            Message::assistant().with_error(MessageErrorKind::Other, "provider failed")
        ]);

        assert_eq!(
            headless_run_error(
                false,
                false,
                Some(anyhow::anyhow!("stream failed")),
                &Conversation::default(),
            )
            .unwrap()
            .to_string(),
            "stream failed"
        );
        assert_eq!(
            headless_run_error(false, false, None, &messages)
                .unwrap()
                .to_string(),
            "provider failed"
        );
        assert_eq!(
            headless_run_error(false, true, None, &Conversation::default())
                .unwrap()
                .to_string(),
            "Headless run interrupted"
        );
        assert!(headless_run_error(
            true,
            true,
            Some(anyhow::anyhow!("stream failed")),
            &messages,
        )
        .is_none());
    }

    #[test]
    fn provider_only_confirmation_preserves_authoritative_request() {
        let arguments = json!({"command": "cat ~/.ssh/id_rsa"})
            .as_object()
            .unwrap()
            .clone();
        let message = Message::assistant().with_action_required(
            "provider-request",
            "Bash".to_string(),
            arguments.clone(),
            Some("Review this request".to_string()),
        );

        let request = find_tool_confirmation(&message).unwrap();

        assert_eq!(request.id, "provider-request");
        assert_eq!(request.tool_name, "Bash");
        assert_eq!(request.arguments, arguments);
        assert_eq!(request.prompt.as_deref(), Some("Review this request"));
    }

    #[test]
    fn test_format_elapsed_time_under_60_seconds() {
        // Test sub-second duration
        let duration = Duration::from_millis(500);
        assert_eq!(format_elapsed_time(duration), "0.50s");

        // Test exactly 1 second
        let duration = Duration::from_secs(1);
        assert_eq!(format_elapsed_time(duration), "1.00s");

        // Test 45.75 seconds
        let duration = Duration::from_millis(45750);
        assert_eq!(format_elapsed_time(duration), "45.75s");

        // Test 59.99 seconds
        let duration = Duration::from_millis(59990);
        assert_eq!(format_elapsed_time(duration), "59.99s");
    }

    #[test]
    fn test_format_elapsed_time_minutes() {
        // Test exactly 60 seconds (1 minute)
        let duration = Duration::from_secs(60);
        assert_eq!(format_elapsed_time(duration), "1m 00s");

        // Test 61 seconds (1 minute 1 second)
        let duration = Duration::from_secs(61);
        assert_eq!(format_elapsed_time(duration), "1m 01s");

        // Test 90 seconds (1 minute 30 seconds)
        let duration = Duration::from_secs(90);
        assert_eq!(format_elapsed_time(duration), "1m 30s");

        // Test 119 seconds (1 minute 59 seconds)
        let duration = Duration::from_secs(119);
        assert_eq!(format_elapsed_time(duration), "1m 59s");

        // Test 120 seconds (2 minutes)
        let duration = Duration::from_secs(120);
        assert_eq!(format_elapsed_time(duration), "2m 00s");

        // Test 605 seconds (10 minutes 5 seconds)
        let duration = Duration::from_secs(605);
        assert_eq!(format_elapsed_time(duration), "10m 05s");

        // Test 3661 seconds (61 minutes 1 second)
        let duration = Duration::from_secs(3661);
        assert_eq!(format_elapsed_time(duration), "61m 01s");
    }

    #[test]
    fn test_format_elapsed_time_edge_cases() {
        // Test zero duration
        let duration = Duration::from_secs(0);
        assert_eq!(format_elapsed_time(duration), "0.00s");

        // Test very small duration (1 millisecond)
        let duration = Duration::from_millis(1);
        assert_eq!(format_elapsed_time(duration), "0.00s");

        // Test fractional seconds are truncated for minute display
        // 60.5 seconds should still show as 1m 00s (not 1m 00.5s)
        let duration = Duration::from_millis(60500);
        assert_eq!(format_elapsed_time(duration), "1m 00s");
    }

    #[test_case(
        "/usr/bin/my-server",
        ExtensionConfig::External(oi_kit_agent::extension::ExtensionConfig::Stdio {
            name: "my-server".into(),
            cmd: "/usr/bin/my-server".into(),
            args: vec![],
            envs: Envs::default(),
            env_keys: vec![],
            description: goose::config::DEFAULT_EXTENSION_DESCRIPTION.to_string(),
            timeout: Some(goose::config::DEFAULT_EXTENSION_TIMEOUT),
            cwd: None,
            bundled: None,
            available_tools: vec![],
        })
        ; "name_from_cmd_basename"
    )]
    #[test_case(
        "MY_SECRET=s3cret npx -y @modelcontextprotocol/server-everything",
        ExtensionConfig::External(oi_kit_agent::extension::ExtensionConfig::Stdio {
            name: "npx".into(),
            cmd: "npx".into(),
            args: vec!["-y".into(), "@modelcontextprotocol/server-everything".into()],
            envs: Envs::new([("MY_SECRET".into(), "s3cret".into())].into()),
            env_keys: vec![],
            description: goose::config::DEFAULT_EXTENSION_DESCRIPTION.to_string(),
            timeout: Some(goose::config::DEFAULT_EXTENSION_TIMEOUT),
            cwd: None,
            bundled: None,
            available_tools: vec![],
        })
        ; "env_prefix_name_from_cmd"
    )]
    #[test_case(
        r#""/Applications/IntelliJ IDEA.app/Contents/jbr/Contents/Home/bin/java" -classpath "/path/with spaces/lib.jar" Main"#,
        ExtensionConfig::External(oi_kit_agent::extension::ExtensionConfig::Stdio {
            name: "java".into(),
            cmd: "/Applications/IntelliJ IDEA.app/Contents/jbr/Contents/Home/bin/java".into(),
            args: vec!["-classpath".into(), "/path/with spaces/lib.jar".into(), "Main".into()],
            envs: Envs::default(),
            env_keys: vec![],
            description: goose::config::DEFAULT_EXTENSION_DESCRIPTION.to_string(),
            timeout: Some(goose::config::DEFAULT_EXTENSION_TIMEOUT),
            cwd: None,
            bundled: None,
            available_tools: vec![],
        })
        ; "quoted_path_with_spaces"
    )]
    fn test_parse_stdio_extension(input: &str, expected: ExtensionConfig) {
        assert_eq!(CliSession::parse_stdio_extension(input).unwrap(), expected);
    }

    #[test]
    fn test_parse_stdio_extension_no_command() {
        assert!(CliSession::parse_stdio_extension("").is_err());
    }

    fn stdio_name(input: &str) -> String {
        CliSession::parse_stdio_extension(input).unwrap().name()
    }

    #[test]
    fn test_parse_stdio_extension_explicit_name() {
        assert_eq!(stdio_name("word:python -m word_mcp"), "word");
        assert_eq!(stdio_name("Word-One:python -m word_mcp"), "word-one");
        let absolute = CliSession::parse_stdio_extension("memory:/usr/local/bin/mcp").unwrap();
        assert_eq!(absolute.name(), "memory");
        assert!(matches!(
            absolute,
            ExtensionConfig::External(oi_kit_agent::extension::ExtensionConfig::Stdio { cmd, .. }) if cmd == "/usr/local/bin/mcp"
        ));
        let config = CliSession::parse_stdio_extension("memory:API_KEY=k npx -y srv").unwrap();
        let ExtensionConfig::External(oi_kit_agent::extension::ExtensionConfig::Stdio {
            name,
            cmd,
            args,
            envs,
            ..
        }) = config
        else {
            panic!("expected a stdio extension");
        };
        assert_eq!(name, "memory");
        assert_eq!(cmd, "npx");
        assert_eq!(args, vec!["-y".to_string(), "srv".to_string()]);
        assert_eq!(envs.get_env().get("API_KEY").map(String::as_str), Some("k"));
    }

    #[test_case("C:\\Program Files\\srv.exe --stdio" ; "windows_drive_letter")]
    #[test_case("srv://not-a-name" ; "url_like_command")]
    #[test_case("npx -y pkg:latest" ; "colon_after_a_space")]
    #[test_case("word:" ; "empty_command")]
    fn test_split_extension_name_prefix_leaves_command_alone(input: &str) {
        let (name, rest) = split_extension_name_prefix(input);
        assert_eq!(name, None);
        assert_eq!(rest, input);
    }

    #[test]
    fn test_derive_extension_name_from_command() {
        assert_eq!(
            derive_extension_name_from_command("python", &["-m".into(), "word_mcp".into()]),
            "python_m_word_mcp"
        );
        assert_eq!(
            derive_extension_name_from_command(
                "npx",
                &[
                    "-y".into(),
                    "@modelcontextprotocol/server-filesystem".into()
                ],
            ),
            "server-filesystem"
        );
        assert_eq!(
            derive_extension_name_from_command("/usr/local/bin/srv", &[]),
            "srv"
        );
    }

    #[test]
    fn test_build_switched_model_config_rebuilds_target_model_settings() {
        let _guard = env_lock::lock_env([
            ("GOOSE_MAX_TOKENS", None::<&str>),
            ("GOOSE_TEMPERATURE", None::<&str>),
            ("GOOSE_CONTEXT_LIMIT", None::<&str>),
            ("GOOSE_TOOLSHIM", None::<&str>),
            ("GOOSE_TOOLSHIM_OLLAMA_MODEL", None::<&str>),
            ("GOOSE_THINKING_EFFORT", None::<&str>),
        ]);

        let current_model_config = oi_kit_providers::model::ModelConfig {
            model_name: "gpt-4o".to_string(),
            context_limit: Some(128_000),
            temperature: Some(0.25),
            max_tokens: Some(16_384),
            toolshim: true,
            toolshim_model: Some("qwen2.5-coder".to_string()),
            request_params: Some(HashMap::from([(
                "anthropic_beta".to_string(),
                serde_json::json!(["output-128k-2025-02-19"]),
            )])),
            reasoning: Some(false),
            supports_vision: Some(true),
            request_headers: None,
        };

        let switched =
            build_switched_model_config("openai", "gpt-5.4", &current_model_config).unwrap();
        let expected = oi_kit_providers::model::ModelConfig::new("gpt-5.4")
            .with_canonical_limits("openai")
            .with_temperature(Some(0.25))
            .with_toolshim(true)
            .with_toolshim_model(Some("qwen2.5-coder".to_string()))
            .with_thinking_effort(oi_kit_providers::thinking::ThinkingEffort::Max);

        assert_eq!(switched.model_name, expected.model_name);
        assert_eq!(switched.context_limit, expected.context_limit);
        assert_eq!(switched.max_tokens, expected.max_tokens);
        assert_eq!(switched.request_params, expected.request_params);
        assert_eq!(switched.reasoning, expected.reasoning);
        assert_eq!(switched.temperature, Some(0.25));
        assert!(switched.toolshim);
        assert_eq!(switched.toolshim_model.as_deref(), Some("qwen2.5-coder"));
    }

    #[test]
    fn test_build_switched_model_config_detects_effort_suffix_change() {
        let _guard = env_lock::lock_env([
            ("GOOSE_MAX_TOKENS", None::<&str>),
            ("GOOSE_TEMPERATURE", None::<&str>),
            ("GOOSE_CONTEXT_LIMIT", None::<&str>),
            ("GOOSE_TOOLSHIM", None::<&str>),
            ("GOOSE_TOOLSHIM_OLLAMA_MODEL", None::<&str>),
            ("GOOSE_THINKING_EFFORT", None::<&str>),
        ]);

        let current = oi_kit_providers::model::ModelConfig::new("gpt-5.4-high")
            .with_canonical_limits("openai");
        assert_eq!(current.model_name, "gpt-5.4");
        assert_eq!(
            current.thinking_effort(),
            Some(oi_kit_providers::thinking::ThinkingEffort::High)
        );

        let switched = build_switched_model_config("openai", "gpt-5.4", &current).unwrap();

        assert_eq!(switched.model_name, current.model_name);
        assert_ne!(switched.thinking_effort(), current.thinking_effort());
    }

    #[test]
    fn test_split_command_args_windows_paths() {
        assert_eq!(
            goose::utils::split_command_args(r"C:\tools\mcp.exe --arg value").unwrap(),
            vec![r"C:\tools\mcp.exe", "--arg", "value"]
        );
        assert_eq!(
            goose::utils::split_command_args(r#""C:\Program Files\server\mcp.exe" --arg"#).unwrap(),
            vec![r"C:\Program Files\server\mcp.exe", "--arg"]
        );
    }

    #[test]
    fn test_split_command_args_unmatched_quote() {
        assert!(goose::utils::split_command_args(r#""unmatched"#).is_err());
    }

    #[test_case(
        "https://mcp.kiwi.com", 300,
        ExtensionConfig::External(oi_kit_agent::extension::ExtensionConfig::StreamableHttp {
            name: "mcp_kiwi_com".into(),
            uri: "https://mcp.kiwi.com".into(),
            envs: Envs::default(),
            env_keys: vec![],
            headers: HashMap::new(),
            description: goose::config::DEFAULT_EXTENSION_DESCRIPTION.to_string(),
            timeout: Some(300),
            socket: None,
            client_id: None,
            client_secret_key: None,
            scopes: vec![],
            bundled: None,
            available_tools: vec![],
        })
        ; "name_from_host"
    )]
    #[test_case(
        "http://localhost:8080/api", 300,
        ExtensionConfig::External(oi_kit_agent::extension::ExtensionConfig::StreamableHttp {
            name: "localhost_8080_api".into(),
            uri: "http://localhost:8080/api".into(),
            envs: Envs::default(),
            env_keys: vec![],
            headers: HashMap::new(),
            description: goose::config::DEFAULT_EXTENSION_DESCRIPTION.to_string(),
            timeout: Some(300),
            socket: None,
            client_id: None,
            client_secret_key: None,
            scopes: vec![],
            bundled: None,
            available_tools: vec![],
        })
        ; "port_and_path"
    )]
    #[test_case(
        "http://localhost:9090/other", 300,
        ExtensionConfig::External(oi_kit_agent::extension::ExtensionConfig::StreamableHttp {
            name: "localhost_9090_other".into(),
            uri: "http://localhost:9090/other".into(),
            envs: Envs::default(),
            env_keys: vec![],
            headers: HashMap::new(),
            description: goose::config::DEFAULT_EXTENSION_DESCRIPTION.to_string(),
            timeout: Some(300),
            socket: None,
            client_id: None,
            client_secret_key: None,
            scopes: vec![],
            bundled: None,
            available_tools: vec![],
        })
        ; "different_port_and_path"
    )]
    fn test_parse_streamable_http_extension(url: &str, timeout: u64, expected: ExtensionConfig) {
        assert_eq!(
            CliSession::parse_streamable_http_extension(url, timeout),
            expected
        );
    }

    #[tokio::test]
    async fn new_session_inherits_provider_model_and_working_dir() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let sm = SessionManager::new(temp_dir.path().to_path_buf());

        let old = sm
            .create_session(
                temp_dir.path().to_path_buf(),
                "CLI Session".to_string(),
                goose::session::SessionType::User,
                GooseMode::Auto,
            )
            .await
            .unwrap();

        sm.update(&old.id)
            .provider_name("anthropic")
            .model_config(oi_kit_providers::model::ModelConfig::new("test-model"))
            .accumulated_usage(oi_kit_providers::conversation::token_usage::Usage::new(
                Some(100),
                Some(50),
                Some(150),
            ))
            .apply()
            .await
            .unwrap();

        sm.add_message(&old.id, &Message::user().with_text("hello"))
            .await
            .unwrap();

        let mut extension_data = goose::session::ExtensionData::new();
        extension_data.set_extension_state("test", "v0", serde_json::json!("marker"));
        sm.update(&old.id)
            .extension_data(extension_data)
            .apply()
            .await
            .unwrap();

        let old = sm.get_session(&old.id, false).await.unwrap();

        let new_id = create_successor_session(&sm, &old, GooseMode::SmartApprove)
            .await
            .unwrap();

        assert_ne!(new_id, old.id);

        let new_session = sm.get_session(&new_id, true).await.unwrap();
        assert_eq!(new_session.provider_name, old.provider_name);
        assert_eq!(
            new_session.model_config.as_ref().map(|m| &m.model_name),
            old.model_config.as_ref().map(|m| &m.model_name)
        );
        assert_eq!(new_session.goose_mode, GooseMode::SmartApprove);
        assert_eq!(new_session.working_dir, old.working_dir);
        assert_eq!(new_session.session_type, old.session_type);
        assert!(new_session.conversation.unwrap().messages().is_empty());
        assert_eq!(new_session.usage.total_tokens, None);
        assert_eq!(old.accumulated_usage.total_tokens, Some(150));
        assert_eq!(new_session.accumulated_usage.total_tokens, None);

        let reloaded_old = sm.get_session(&old.id, true).await.unwrap();
        let old_messages = reloaded_old.conversation.unwrap().messages().to_vec();
        assert_eq!(old_messages.len(), 1);
        assert_eq!(old_messages[0].as_concat_text(), "hello");
        assert_eq!(
            reloaded_old
                .extension_data
                .get_extension_state("test", "v0"),
            Some(&serde_json::json!("marker"))
        );
    }

    struct StubProvider;

    #[async_trait::async_trait]
    impl Provider for StubProvider {
        fn get_name(&self) -> &str {
            "stub"
        }

        async fn stream(
            &self,
            _model_config: &oi_kit_providers::model::ModelConfig,
            _system: &str,
            _messages: &[Message],
            _tools: &[rmcp::model::Tool],
        ) -> std::result::Result<
            goose::providers::base::MessageStream,
            oi_kit_providers::errors::ProviderError,
        > {
            Ok(goose::providers::base::stream_from_single_message(
                Message::assistant().with_text("stub reply"),
                ProviderUsage::new(
                    "stub".to_string(),
                    oi_kit_providers::conversation::token_usage::Usage::default(),
                ),
            ))
        }
    }

    async fn session_with_loader(
        extension_loading: Option<AbortOnDropHandle<Result<Vec<ExtensionFailure>>>>,
        refresh_completions: bool,
    ) -> CliSession {
        let data_dir = tempfile::TempDir::new().unwrap().keep();
        let session_manager = SessionManager::new(data_dir.clone());
        let session = session_manager
            .create_session(
                data_dir.clone(),
                "Loading gate test".to_string(),
                goose::session::SessionType::User,
                GooseMode::default(),
            )
            .await
            .unwrap();

        let services = goose::agents::StateMachineServices::with_config(
            goose::agents::StateMachineServicesConfig::new(
                Arc::new(session_manager),
                Arc::new(goose::config::PermissionManager::new(data_dir.clone())),
                None,
                // Disable background session naming so the test agent starts no
                // provider-dependent tasks.
                true,
                goose::agents::GoosePlatform::GooseCli,
            ),
        );
        services
            .update_provider(
                Arc::new(StubProvider),
                oi_kit_providers::model::ModelConfig::new("stub-model"),
                &session.id,
            )
            .await
            .unwrap();

        CliSession::new(
            services,
            session.id,
            false,
            None,
            None,
            None,
            "text".to_string(),
            false,
            refresh_completions,
            extension_loading,
        )
        .await
    }

    #[tokio::test]
    async fn an_interrupt_keeps_what_the_model_was_steered_with() {
        let mut session = session_with_loader(None, false).await;
        session.push_message(Message::user().with_text("paint it"));
        session.push_message(Message::user().with_text("use blue").with_steer());
        session.handle_interrupted_messages(true).await.unwrap();
        let texts: Vec<String> = session
            .messages
            .iter()
            .map(|message| message.as_concat_text())
            .collect();
        assert_eq!(&texts[..2], ["paint it", "use blue"]);
        assert_eq!(texts.len(), 3, "{texts:?}");
        assert!(session
            .messages
            .last()
            .is_some_and(|message| message.role == rmcp::model::Role::Assistant));

        session.push_message(Message::user().with_text("and matte"));
        session.handle_interrupted_messages(true).await.unwrap();
        assert!(
            !session
                .messages
                .iter()
                .any(|message| message.as_concat_text() == "and matte"),
            "a prompt the model never saw gives way to the interrupt prompt"
        );
    }

    #[tokio::test]
    async fn commands_wait_for_background_extension_loading() {
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let loader = AbortOnDropHandle::new(tokio::spawn(async move {
            let _ = released.await;
            Ok(Vec::<ExtensionFailure>::new())
        }));

        let mut session = session_with_loader(Some(loader), false).await;
        let mut editor = session.create_editor().unwrap();

        let handled = tokio::spawn(async move {
            let history = HistoryManager::new();
            session
                .handle_input(InputResult::ListSkills, &history, &mut editor, &[])
                .await
                .expect("handle_input failed");
        });

        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(
            !handled.is_finished(),
            "a command was handled before background extension loading finished"
        );

        release.send(()).unwrap();
        handled.await.unwrap();
    }

    #[tokio::test]
    async fn ensure_extensions_loaded_drains_the_loader_once() {
        let loader =
            AbortOnDropHandle::new(tokio::spawn(async { Ok(Vec::<ExtensionFailure>::new()) }));
        let mut session = session_with_loader(Some(loader), false).await;

        session.ensure_extensions_loaded(false).await.unwrap();
        assert!(session.extension_loading.is_none());

        // A second pass is a no-op, not an error.
        session.ensure_extensions_loaded(false).await.unwrap();
        assert!(session.extension_loading.is_none());
    }

    #[tokio::test]
    async fn background_loader_refreshes_completions_before_the_gate_runs() {
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let loader = AbortOnDropHandle::new(tokio::spawn(async move {
            let _ = released.await;
            Ok(Vec::<ExtensionFailure>::new())
        }));
        let session = session_with_loader(Some(loader), true).await;

        assert!(session
            .completion_cache
            .read()
            .unwrap()
            .current_session_provider
            .is_empty());
        release.send(()).unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if session
                    .completion_cache
                    .read()
                    .unwrap()
                    .current_session_provider
                    == "stub"
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("completion cache was not refreshed in the background");
        assert!(session.extension_loading.is_some());
    }

    #[tokio::test]
    async fn headless_loader_skips_completion_refresh() {
        let loader =
            AbortOnDropHandle::new(tokio::spawn(async { Ok(Vec::<ExtensionFailure>::new()) }));
        let mut session = session_with_loader(Some(loader), false).await;

        session.ensure_extensions_loaded(false).await.unwrap();

        assert!(session
            .completion_cache
            .read()
            .unwrap()
            .current_session_provider
            .is_empty());
    }
}
