use crate::session::bat_art;
use crate::session::builder::ExtensionFailure;
use anstream::{adapter::strip_str, eprintln, println};
use bat::WrappingMode;
use console::{measure_text_width, style, Color, StyledObject, Term};
use goose::agents::platform_extensions::tasks;
use goose::agents::platform_extensions::todo::TODO_WRITE_TOOL_NAME_COMPLETE;
use goose::config::Config;
use goose::conversation::message::{
    ActionRequiredData, Message, MessageContent, SystemNotificationContent, SystemNotificationType,
    ToolNameParts, ToolRequest, ToolResponse,
};
use goose::output_token_limit::{OutputTokenLimit, OutputTokenLimitTracker};
use goose::providers::canonical_cost::estimate_model_cost;
#[cfg(target_os = "windows")]
use goose::subprocess::SubprocessExt;
use goose::utils::safe_truncate;
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use oi_kit_agent::final_output::FINAL_OUTPUT_TOOL_NAME;
use oi_kit_providers::conversation::token_usage::Usage;
use rmcp::model::{CallToolRequestParams, JsonObject, PromptArgument};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Display;
use std::io::{Error, IsTerminal, Write};
use std::path::Path;
use std::time::Duration;

use super::streaming_buffer::MarkdownBuffer;

pub const DEFAULT_MIN_PRIORITY: f32 = 0.0;
pub const DEFAULT_CLI_LIGHT_THEME: &str = "GitHub";
pub const DEFAULT_CLI_DARK_THEME: &str = "zenburn";
const OUTPUT_TOKEN_LIMIT_WARNING: &str =
    "Warning: Response reached the model's output-token limit and may be incomplete.";
const EMPTY_OUTPUT_TOKEN_LIMIT_WARNING: &str =
    "Warning: Response reached the model's output-token limit before returning content.";
const REASONING_OUTPUT_TOKEN_LIMIT_WARNING: &str =
    "Warning: Reasoning used the model's output-token budget before producing an answer. The model is asked to continue; if nothing follows, resend your message or run /compact.";

fn accent<T: Display>(value: T) -> StyledObject<T> {
    style(value).cyan()
}

fn success<T: Display>(value: T) -> StyledObject<T> {
    style(value).green()
}

fn warning<T: Display>(value: T) -> StyledObject<T> {
    style(value).yellow()
}

fn danger<T: Display>(value: T) -> StyledObject<T> {
    style(value).red()
}

// Re-export theme for use in main
#[derive(Clone, Copy)]
pub enum Theme {
    Light,
    Dark,
    Ansi,
}

impl Theme {
    fn as_str(&self) -> String {
        match self {
            Theme::Light => Config::global()
                .get_param::<String>("GOOSE_CLI_LIGHT_THEME")
                .unwrap_or(DEFAULT_CLI_LIGHT_THEME.to_string()),
            Theme::Dark => Config::global()
                .get_param::<String>("GOOSE_CLI_DARK_THEME")
                .unwrap_or(DEFAULT_CLI_DARK_THEME.to_string()),
            Theme::Ansi => "base16".to_string(),
        }
    }

    fn from_config_str(val: &str) -> Self {
        if val.eq_ignore_ascii_case("light") {
            Theme::Light
        } else if val.eq_ignore_ascii_case("ansi") {
            Theme::Ansi
        } else {
            Theme::Dark
        }
    }

    fn as_config_string(&self) -> String {
        match self {
            Theme::Light => "light".to_string(),
            Theme::Dark => "dark".to_string(),
            Theme::Ansi => "ansi".to_string(),
        }
    }
}

thread_local! {
    static CURRENT_THEME: RefCell<Theme> = RefCell::new(
        goose::config::env_var("GOOSE_CLI_THEME").ok()
            .map(|val| Theme::from_config_str(&val))
            .unwrap_or_else(||
                Config::global().get_param::<String>("GOOSE_CLI_THEME").ok()
                    .map(|val| Theme::from_config_str(&val))
                    .unwrap_or(Theme::Ansi)
            )
    );
    static SHOW_FULL_TOOL_OUTPUT: RefCell<bool> = RefCell::new(
        Config::global().get_param::<bool>("GOOSE_SHOW_FULL_OUTPUT").unwrap_or(false)
    );
}

pub fn set_theme(theme: Theme) {
    let config = Config::global();
    config
        .set_param("GOOSE_CLI_THEME", theme.as_config_string())
        .expect("Failed to set theme");
    CURRENT_THEME.with(|t| *t.borrow_mut() = theme);

    let config = Config::global();
    let theme_str = match theme {
        Theme::Light => "light",
        Theme::Dark => "dark",
        Theme::Ansi => "ansi",
    };

    if let Err(e) = config.set_param("GOOSE_CLI_THEME", theme_str) {
        eprintln!("Failed to save theme setting to config: {}", e);
    }
}

/// Ring the terminal bell so an unfocused terminal can badge or chime.
/// Opt-in via `GOOSE_CLI_BELL=true` (environment or config); terminals
/// decide how to surface it, typically only when the window lacks focus.
pub fn emit_attention_bell() {
    if !bell_enabled() {
        return;
    }
    let mut stdout = std::io::stdout();
    if !stdout.is_terminal() {
        return;
    }
    let _ = stdout.write_all(b"\x07");
    let _ = stdout.flush();
}

fn bell_enabled() -> bool {
    Config::global()
        .get_param::<bool>("GOOSE_CLI_BELL")
        .unwrap_or(false)
}

pub fn get_theme() -> Theme {
    CURRENT_THEME.with(|t| *t.borrow())
}

pub fn toggle_full_tool_output() -> bool {
    SHOW_FULL_TOOL_OUTPUT.with(|s| {
        let mut val = s.borrow_mut();
        *val = !*val;
        *val
    })
}

pub fn get_show_full_tool_output() -> bool {
    SHOW_FULL_TOOL_OUTPUT.with(|s| *s.borrow())
}

/// rabies: what the status line says while the turn waits on the model.
pub const WAITING: &str = "Waiting for the model";

#[derive(Debug, Clone)]
pub struct PromptInfo {
    pub name: String,
    pub description: Option<String>,
    pub arguments: Option<Vec<PromptArgument>>,
    pub extension: Option<String>,
}

// rabies: the spinner is the turn's status line (status.rs); these keep goose's names.
pub fn show_thinking() {
    if std::io::stdout().is_terminal() {
        super::status::begin(WAITING);
    }
}

/// Takes the status line down for a prompt; the turn puts it back after.
pub fn hide_thinking() {
    super::status::pause();
}

pub fn show_loading_extensions_background() {
    eprintln!(
        "  {}",
        style(format!(
            "{} loading extensions in background...",
            goose::glyphs::HOURGLASS
        ))
        .dim()
    );
}

pub fn show_waiting_for_extensions() {
    eprintln!(
        "  {}",
        style(format!(
            "{} waiting for extensions to finish loading...",
            goose::glyphs::HOURGLASS
        ))
        .dim()
    );
}

pub fn show_extensions_ready() {
    eprintln!(
        "  {}",
        style(format!("{} extensions ready", goose::glyphs::CHECK)).green()
    );
}

pub fn show_extension_failures(failures: &[ExtensionFailure]) {
    for failure in failures {
        eprintln!(
            "{}",
            style(format!(
                "  {} Failed to start extension '{}' ({}), continuing without it",
                goose::glyphs::WARN,
                failure.label,
                failure.error
            ))
            .yellow()
        );
        eprintln!(
            "{}",
            style(format!(
                "    Hint: ask Lyssa to help debug the '{}' extension",
                failure.label
            ))
            .dim()
        );
    }
}

pub fn run_status_hook(status: &str) {
    if let Ok(hook) = Config::global().get_param::<String>("GOOSE_STATUS_HOOK") {
        let status = status.to_string();
        std::thread::spawn(move || {
            #[cfg(target_os = "windows")]
            let result = std::process::Command::new("cmd")
                .arg("/C")
                .arg(format!("{} {}", hook, status))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .set_no_window()
                .status();

            #[cfg(not(target_os = "windows"))]
            let result = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("{} {}", hook, status))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();

            let _ = result;
        });
    }
}

pub fn is_showing_thinking() -> bool {
    super::status::is_up()
}

pub fn set_thinking_message(s: &str) {
    super::status::set(s);
}

const LEGACY_FINAL_OUTPUT_TOOL_NAME: &str = "recipe__final_output";

fn is_final_output_request(req: &ToolRequest) -> bool {
    req.tool_call.as_ref().is_ok_and(|call| {
        call.name == FINAL_OUTPUT_TOOL_NAME || call.name == LEGACY_FINAL_OUTPUT_TOOL_NAME
    })
}

pub fn render_message(message: &Message, debug: bool) {
    let mut output_limit = OutputTokenLimitTracker::default();
    render_message_with_state(message, debug, &mut output_limit);
    print_standing_warning(&output_limit);
}

/// rabies: the output-limit warning of a turn or a transcript, printed once at
/// its end: the last reply the limit cut, when no later reply resumed it.
pub fn print_standing_warning(output_limit: &OutputTokenLimitTracker) {
    if let Some(limit) = output_limit.standing() {
        println!("\n{}", warning(output_token_limit_warning(limit)));
    }
    let _ = std::io::stdout().flush();
}

pub fn render_message_with_state(
    message: &Message,
    debug: bool,
    output_limit: &mut OutputTokenLimitTracker,
) {
    output_limit.observe(message);
    if !message.is_user_visible() {
        return;
    }
    let message = message.user_visible_content();
    let theme = get_theme();

    for content in &message.content {
        match content {
            MessageContent::ActionRequired(action) => match &action.data {
                ActionRequiredData::ToolConfirmation { tool_name, .. } => {
                    println!("action_required(tool_confirmation): {}", tool_name)
                }
                ActionRequiredData::Elicitation { message, .. } => {
                    println!("action_required(elicitation): {}", message)
                }
                ActionRequiredData::ElicitationResponse { id, .. } => {
                    println!("action_required(elicitation_response): {}", id)
                }
                ActionRequiredData::ToolConfirmationResponse { id, .. } => {
                    println!("action_required(tool_confirmation_response): {}", id)
                }
            },
            MessageContent::Text(text) => print_markdown(&text.text, theme),
            MessageContent::ToolRequest(req) if is_final_output_request(req) => {}
            MessageContent::ToolRequest(req) => render_tool_request(req, theme, debug),
            MessageContent::ToolResponse(resp) => render_tool_response(resp, debug),
            MessageContent::Image(image) => {
                println!("Image: [data: {}, type: {}]", image.data, image.mime_type);
            }
            MessageContent::Thinking(t) => render_thinking(&t.thinking, theme),
            MessageContent::RedactedThinking(_) => render_redacted_thinking(theme),
            MessageContent::SystemNotification(notification) => {
                match notification.notification_type {
                    SystemNotificationType::ThinkingMessage
                    | SystemNotificationType::ProgressMessage => {
                        set_thinking_message(&notification.msg);
                    }
                    SystemNotificationType::InlineMessage => {
                        println!("\n{} {}", style("·").dim(), &notification.msg);
                    }
                    SystemNotificationType::CreditsExhausted => {
                        render_credits_exhausted_notification(notification);
                    }
                }
            }
            MessageContent::Error(error) => {
                println!("\n{} {}", danger("error:").bold(), &error.message);
            }
            _ => {
                eprintln!("WARNING: Message content type could not be rendered");
            }
        }
    }

    let _ = std::io::stdout().flush();
}

/// Render a streaming message, using a buffer to accumulate text content
/// and only render when markdown constructs are complete.
pub fn render_message_streaming(
    message: &Message,
    buffer: &mut MarkdownBuffer,
    thinking_header_shown: &mut bool,
    output_limit: &mut OutputTokenLimitTracker,
    debug: bool,
) {
    output_limit.observe(message);
    if !message.is_user_visible() {
        return;
    }
    let message = message.user_visible_content();
    let theme = get_theme();

    for content in &message.content {
        if !matches!(content, MessageContent::Thinking(_)) {
            if *thinking_header_shown {
                flush_thinking_tail();
                println!();
            }
            *thinking_header_shown = false;
        }

        match content {
            MessageContent::Text(text) => {
                if let Some(safe_content) = buffer.push(&text.text) {
                    print_markdown(&safe_content, theme);
                }
            }
            MessageContent::ToolRequest(req) if is_final_output_request(req) => {}
            MessageContent::ToolRequest(req) => {
                flush_markdown_buffer(buffer, theme);
                render_tool_request(req, theme, debug);
            }
            MessageContent::ToolResponse(resp) => {
                flush_markdown_buffer(buffer, theme);
                render_tool_response(resp, debug);
            }
            MessageContent::ActionRequired(action) => {
                flush_markdown_buffer(buffer, theme);
                match &action.data {
                    ActionRequiredData::ToolConfirmation { tool_name, .. } => {
                        println!("action_required(tool_confirmation): {}", tool_name)
                    }
                    ActionRequiredData::Elicitation { message, .. } => {
                        println!("action_required(elicitation): {}", message)
                    }
                    ActionRequiredData::ElicitationResponse { id, .. } => {
                        println!("action_required(elicitation_response): {}", id)
                    }
                    ActionRequiredData::ToolConfirmationResponse { id, .. } => {
                        println!("action_required(tool_confirmation_response): {}", id)
                    }
                }
            }
            MessageContent::Image(image) => {
                flush_markdown_buffer(buffer, theme);
                println!("Image: [data: {}, type: {}]", image.data, image.mime_type);
            }
            MessageContent::Thinking(t) => {
                render_thinking_streaming(&t.thinking, buffer, thinking_header_shown, theme);
            }
            MessageContent::RedactedThinking(_) => {
                flush_markdown_buffer(buffer, theme);
                render_redacted_thinking(theme);
            }
            MessageContent::SystemNotification(notification) => {
                match notification.notification_type {
                    SystemNotificationType::ThinkingMessage
                    | SystemNotificationType::ProgressMessage => {
                        set_thinking_message(&notification.msg);
                    }
                    SystemNotificationType::InlineMessage => {
                        flush_markdown_buffer(buffer, theme);
                        println!("\n{} {}", style("·").dim(), &notification.msg);
                    }
                    SystemNotificationType::CreditsExhausted => {
                        flush_markdown_buffer(buffer, theme);
                        render_credits_exhausted_notification(notification);
                    }
                }
            }
            MessageContent::Error(error) => {
                flush_markdown_buffer(buffer, theme);
                println!("\n{} {}", danger("error:").bold(), &error.message);
            }
            _ => {
                flush_markdown_buffer(buffer, theme);
                eprintln!("WARNING: Message content type could not be rendered");
            }
        }
    }

    let _ = std::io::stdout().flush();
}

fn output_token_limit_warning(limit: OutputTokenLimit) -> &'static str {
    match limit {
        OutputTokenLimit::Partial => OUTPUT_TOKEN_LIMIT_WARNING,
        OutputTokenLimit::Empty => EMPTY_OUTPUT_TOKEN_LIMIT_WARNING,
        OutputTokenLimit::Reasoning => REASONING_OUTPUT_TOKEN_LIMIT_WARNING,
    }
}

fn render_credits_exhausted_notification(notification: &SystemNotificationContent) {
    println!("\n{} {}", warning("warning:").bold(), &notification.msg);

    if let Some(url) = notification
        .data
        .as_ref()
        .and_then(|d| d.get("top_up_url"))
        .and_then(|v| v.as_str())
    {
        println!("{} {}", style("top up:").dim(), accent(url));
    }
}

pub fn get_credits_top_up_url(message: &Message) -> Option<String> {
    message.content.iter().find_map(|content| {
        let MessageContent::SystemNotification(notification) = content else {
            return None;
        };
        if notification.notification_type != SystemNotificationType::CreditsExhausted {
            return None;
        }
        notification
            .data
            .as_ref()
            .and_then(|d| d.get("top_up_url"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
    })
}

pub fn flush_markdown_buffer(buffer: &mut MarkdownBuffer, theme: Theme) {
    let remaining = buffer.flush();
    if !remaining.is_empty() {
        print_markdown(&remaining, theme);
    }
}

pub fn flush_markdown_buffer_current_theme(buffer: &mut MarkdownBuffer) {
    flush_markdown_buffer(buffer, get_theme());
}

pub fn render_text(text: &str, color: Option<Color>, dim: bool) {
    render_text_no_newlines(format!("\n{}\n\n", text).as_str(), color, dim);
}

pub fn render_text_no_newlines(text: &str, color: Option<Color>, dim: bool) {
    if !std::io::stdout().is_terminal() {
        println!("{}", text);
        return;
    }
    let mut styled_text = style(text);
    if dim {
        styled_text = styled_text.dim();
    }
    if let Some(color) = color {
        styled_text = styled_text.fg(color);
    }
    print!("{}", styled_text);
}

pub fn goose_mode_message(text: &str) {
    println!("\n{} {}", accent("mode:"), text);
}

/// Any value of the environment variable turns thinking output on, which is what the
/// documentation promises; the configured boolean is read only when it is not set.
fn thinking_enabled(config: &Config) -> bool {
    goose::config::env_var_os("GOOSE_CLI_SHOW_THINKING").is_some()
        || config
            .get_param::<bool>("GOOSE_CLI_SHOW_THINKING")
            .unwrap_or(false)
}

fn should_show_thinking() -> bool {
    thinking_enabled(Config::global()) && std::io::stdout().is_terminal()
}

fn render_thinking(text: &str, theme: Theme) {
    if should_show_thinking() && !text.is_empty() {
        println!("\n{}", style("Thinking:").dim().italic());
        print_markdown(text, theme);
    }
}

fn render_redacted_thinking(theme: Theme) {
    if should_show_thinking() {
        println!("\n{}", style("Thinking:").dim().italic());
        print_markdown("Thinking was redacted", theme);
        println!();
    }
}

fn render_thinking_streaming(
    text: &str,
    buffer: &mut MarkdownBuffer,
    header_shown: &mut bool,
    theme: Theme,
) {
    if should_show_thinking() && !text.is_empty() {
        flush_markdown_buffer(buffer, theme);
        if !*header_shown {
            println!("\n{}", style("Thinking:").dim().italic());
            *header_shown = true;
        }
        // rabies: under the status line, only whole lines go out; the rest waits.
        let text = THINKING_TAIL.with(|tail| tail.take()) + text;
        let cut = if super::status::is_up() {
            text.rfind('\n').map_or(0, |at| at + 1)
        } else {
            text.len()
        };
        // The cut follows a line break, so it is always a character boundary.
        let (now, later) = text.split_at_checked(cut).unwrap_or((&text, ""));
        THINKING_TAIL.with(|tail| *tail.borrow_mut() = later.to_string());
        let mut stdout = std::io::stdout();
        let _ = write_thinking_chunk(&mut stdout, now);
        let _ = stdout.flush();
    }
}

thread_local! {
    /// The streamed thinking's partial last line, held back under the status line.
    static THINKING_TAIL: RefCell<String> = const { RefCell::new(String::new()) };
}

fn flush_thinking_tail() {
    let tail = THINKING_TAIL.with(|tail| tail.take());
    if !tail.is_empty() {
        let mut stdout = std::io::stdout();
        let _ = write_thinking_chunk(&mut stdout, &tail);
        let _ = stdout.flush();
    }
}

fn write_thinking_chunk<W: Write>(out: &mut W, text: &str) -> std::io::Result<()> {
    write!(out, "{}", style(sanitize_terminal_output(text)).dim())
}

fn render_tool_request(req: &ToolRequest, theme: Theme, debug: bool) {
    if let Ok(call) = &req.tool_call {
        let name = ToolNameParts::from(call.name.as_ref())
            .tool_name
            .to_string();
        CALLS.with(|calls| {
            calls
                .borrow_mut()
                .insert(req.id.clone(), (super::status::doing_tool(call), name))
        });
    }
    match &req.tool_call {
        Ok(call) => match call.name.to_string().as_str() {
            name if is_shell_tool_name(name) => render_shell_request(call, debug),
            name if is_file_tool_name(name) => {
                render_text_editor_request(call, debug);
                // rabies: show what the edit or write changes, before it runs
                let cwd = std::env::current_dir().unwrap_or_default();
                if let Some(diff) = call
                    .arguments
                    .as_ref()
                    .and_then(|args| super::rabies_ui::request_diff(name, args, &cwd))
                {
                    println!("{diff}");
                }
            }
            "execute_javascript" | "execute_typescript" | "execute_code" => {
                render_execute_code_request(call, debug)
            }
            "delegate" => render_delegate_request(call, debug),
            "subagent" => render_delegate_request(call, debug),
            TODO_WRITE_TOOL_NAME_COMPLETE => render_todo_request(call, debug),
            // rabies: a task tool's result draws the task list; a request header would
            // only say again what it draws.
            name if tasks::is_task_tool(name) => {}
            // rabies: the approval prompt shows the plan, as markdown, and the question
            // picker shows the questions.
            "load"
            | goose::agents::platform_extensions::plan::PRESENT_PLAN_TOOL_NAME
            | goose::agents::platform_extensions::plan::ASK_TOOL_NAME => {}
            _ => render_default_request(call, debug),
        },
        Err(e) => print_markdown(&e.to_string(), theme),
    }
}

fn render_tool_response(resp: &ToolResponse, debug: bool) {
    let config = Config::global();
    let (title, name) = CALLS
        .with(|calls| calls.borrow_mut().remove(&resp.id))
        .unwrap_or_default();

    match &resp.tool_result {
        Ok(result) => {
            for content in &result.content {
                let annotations = match content {
                    rmcp::model::ContentBlock::Text(t) => t.annotations.as_ref(),
                    rmcp::model::ContentBlock::Image(i) => i.annotations.as_ref(),
                    rmcp::model::ContentBlock::Audio(a) => a.annotations.as_ref(),
                    rmcp::model::ContentBlock::Resource(r) => r.annotations.as_ref(),
                    rmcp::model::ContentBlock::ResourceLink(r) => r.annotations.as_ref(),
                    _ => None,
                };
                if let Some(audience) = annotations.and_then(|a| a.audience.as_ref()) {
                    if !audience.contains(&rmcp::model::Role::User) {
                        continue;
                    }
                }

                let min_priority = config
                    .get_param::<f32>("GOOSE_CLI_MIN_PRIORITY")
                    .ok()
                    .unwrap_or(DEFAULT_MIN_PRIORITY);

                let priority = annotations.and_then(|a| a.priority);
                // Tools without a priority annotation default to 0.0 (the same
                // as DEFAULT_MIN_PRIORITY), so they are shown at the default
                // threshold and only hidden when the user raises it.
                if priority.unwrap_or(0.0) < min_priority {
                    continue;
                }

                if debug {
                    println!("{:#?}", content);
                } else if let Some(text) = content.as_text() {
                    if name == goose::agents::platform_extensions::plan::ASK_TOOL_NAME
                        && std::io::stdout().is_terminal()
                    {
                        // rabies: the answers show under their questions already.
                        keep_output(&title, &text.text);
                    } else if tasks::is_task_tool(&name) {
                        let tracks =
                            tasks::returns_the_list(&name) && result.is_error != Some(true);
                        print_task_result(&text.text, &title, tracks);
                    } else {
                        print_tool_output(&text.text, &title, is_read_tool_name(&name));
                    }
                }
            }
        }
        Err(e) => {
            println!("    {}", style(e.to_string()).red().dim());
        }
    }
}

fn sanitize_terminal_output(text: &str) -> String {
    strip_str(text)
        .flat_map(str::chars)
        .filter(|character| matches!(*character, '\n' | '\t') || !character.is_control())
        .collect()
}

pub(super) fn sanitize_terminal_line(line: &str) -> String {
    sanitize_terminal_output(line)
}

pub(super) fn sanitize_prompt_line(line: &str) -> String {
    let mut sanitized = String::with_capacity(line.len());
    for character in sanitize_terminal_line(line).chars() {
        if matches!(
            character,
            '\u{061c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        ) {
            sanitized.push_str(&format!("\\u{:04x}", character as u32));
        } else {
            sanitized.push(character);
        }
    }
    sanitized
}

fn sanitize_tool_confirmation_text(text: &str) -> String {
    text.split('\n')
        .map(sanitize_prompt_line)
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn format_tool_confirmation(tool_name: &str, arguments: &JsonObject) -> String {
    let mut request = JsonObject::new();
    request.insert(
        "tool_name".to_string(),
        Value::String(tool_name.to_string()),
    );
    request.insert("arguments".to_string(), Value::Object(arguments.clone()));

    serde_json::to_string_pretty(&Value::Object(request))
        .expect("tool confirmation request must serialize")
        .lines()
        .map(sanitize_prompt_line)
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn render_tool_confirmation(
    tool_name: &str,
    arguments: &JsonObject,
    security_prompt: Option<&str>,
) {
    eprintln!();
    if let Some(security_prompt) = security_prompt {
        eprintln!("  {}", style("Provider-provided approval notice").bold());
        for line in sanitize_tool_confirmation_text(security_prompt).split('\n') {
            eprintln!("    {}", style(line).dim());
        }
        eprintln!();
    }
    eprintln!("  {}", style("Tool approval request").bold());
    for line in format_tool_confirmation(tool_name, arguments).lines() {
        eprintln!("    {}", style(line).dim());
    }
    eprintln!();
}

/// rabies: a plan presented in plan mode, rendered as markdown between rules.
pub(super) fn render_plan(plan: &str) {
    let rule = style("─".repeat(40)).dim();
    println!();
    println!("  {}", accent("Plan").bold());
    println!("  {rule}");
    print_markdown(plan, get_theme());
    if !plan.ends_with('\n') {
        println!();
    }
    println!("  {rule}");
    println!();
}

fn print_tool_output_line(line: &str) {
    println!("    {}", style(sanitize_terminal_line(line)).dim());
}

/// rabies: how many lines of a tool's output show before the rest collapses.
const SHOWN_LINES: usize = 4;
/// The most outputs Ctrl+O keeps, oldest dropped first.
const KEPT_OUTPUTS: usize = 100;

thread_local! {
    /// Each tool call awaiting its result: what it does, and the tool's name.
    static CALLS: RefCell<HashMap<String, (String, String)>> = RefCell::new(HashMap::new());
    /// The tool outputs Ctrl+O shows, each with what its call did.
    static OUTPUTS: RefCell<VecDeque<(String, String)>> = const { RefCell::new(VecDeque::new()) };
}

/// Prints a tool's output collapsed, as Claude Code does: a read shows only how many lines
/// it read, anything else its first few lines and how many more there are. Ctrl+O at
/// the prompt shows all of it ([`page_tool_output`]); `/toggle` prints all of it inline.
fn print_tool_output(text: &str, title: &str, read: bool) {
    if text.is_empty() {
        return;
    }
    if !std::io::stdout().is_terminal() {
        print!("{}", text);
        return;
    }
    keep_output(title, text);
    let lines: Vec<&str> = text.lines().collect();
    let shown = if read { 0 } else { SHOWN_LINES };
    if get_show_full_tool_output() || lines.len() <= shown.max(1) {
        for line in &lines {
            print_tool_output_line(line);
        }
        return;
    }
    for line in &lines[..shown] {
        print_tool_output_line(line);
    }
    let rest = if read {
        format!("Read {} lines", lines.len())
    } else {
        format!("… +{} lines", lines.len() - shown)
    };
    println!(
        "    {}",
        style(format!("{rest} (ctrl+o to expand)")).dim().italic()
    );
}

/// Keeps a tool's output for Ctrl+O, oldest dropped first.
fn keep_output(title: &str, text: &str) {
    OUTPUTS.with(|outputs| {
        let mut outputs = outputs.borrow_mut();
        if outputs.len() == KEPT_OUTPUTS {
            outputs.pop_front();
        }
        outputs.push_back((title.to_string(), text.to_string()));
    });
}

thread_local! {
    /// rabies: the task list as the last task tool to return it said, while a task on it
    /// is open: its open tasks, then how many are done. It is pinned above the input box,
    /// and the status line names its task in progress while the model works between tools.
    static TASK_LIST: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// rabies: how many open tasks the pinned list shows at once; the rest are counted.
const PINNED_TASKS: usize = 8;

/// rabies: the task in progress, as the pinned list says.
pub(super) fn current_task() -> Option<String> {
    TASK_LIST.with(|list| task_in_progress(&list.borrow().join("\n")))
}

/// rabies: a task tool's result in its two parts: what the call did, for the transcript,
/// and the list after it, for the pin. A task read and an error have no list.
fn task_result(text: &str) -> (&str, Option<&str>) {
    match text.split_once("\n\n") {
        Some((done, list)) => (done, Some(list)),
        None => (text, None),
    }
}

/// rabies: keeps `list` to pin, or nothing once no task on it is open.
fn keep_task_list(list: &str) {
    let open = list.lines().any(|line| task_line(line).is_some());
    let lines = if open {
        list.lines().map(str::to_string).collect()
    } else {
        Vec::new()
    };
    TASK_LIST.with(|kept| *kept.borrow_mut() = lines);
}

/// rabies: finds the task list from `messages`, as a session that was just opened or
/// resumed has drawn none yet; none for no messages.
pub(super) fn recall_task(messages: &[Message]) {
    let mut requests: HashSet<&str> = Default::default();
    let mut last = None;
    for content in messages.iter().flat_map(|message| &message.content) {
        match content {
            MessageContent::ToolRequest(request) => {
                if let Ok(call) = &request.tool_call {
                    let name = ToolNameParts::from(call.name.as_ref()).tool_name;
                    if tasks::returns_the_list(name) {
                        requests.insert(request.id.as_str());
                    }
                }
            }
            MessageContent::ToolResponse(response) if requests.contains(response.id.as_str()) => {
                if let Some(text) = response
                    .tool_result
                    .as_ref()
                    .ok()
                    .filter(|result| result.is_error != Some(true))
                    .and_then(|result| result.content.iter().find_map(|block| block.as_text()))
                {
                    last = task_result(&text.text).1.or(last);
                }
            }
            _ => {}
        }
    }
    keep_task_list(last.unwrap_or_default());
}

/// rabies: a line of the task list, as the task tools write it
/// (<https://code.claude.com/docs/en/agent-sdk/todo-tracking#display-progress-in-real-time>):
/// `#id [status] subject`, with the task's active form in place of its subject while it
/// is in progress, and the open tasks it waits for after it.
#[derive(Debug, PartialEq)]
enum TaskLine {
    InProgress(String),
    Pending(String),
    Completed(String),
}

fn task_line(line: &str) -> Option<(TaskLine, Option<&str>)> {
    let rest = line.strip_prefix('#')?;
    let (id, rest) = rest.split_once(' ')?;
    id.parse::<u32>().ok()?;
    let rest = rest.strip_prefix('[')?;
    let (status, rest) = rest.split_once("] ")?;
    let (label, blockers) = match rest.split_once(" [blocked by ") {
        Some((label, rest)) => (label, Some(rest)),
        None => (rest, None),
    };
    let line = match status {
        "in_progress" => TaskLine::InProgress(label.to_string()),
        "pending" => TaskLine::Pending(label.to_string()),
        "completed" => TaskLine::Completed(label.to_string()),
        _ => return None,
    };
    Some((line, blockers))
}

/// rabies: the task in progress in a task tool's result, as the status line shows it.
fn task_in_progress(text: &str) -> Option<String> {
    text.lines().find_map(|line| match task_line(line) {
        Some((TaskLine::InProgress(label), _)) => Some(label),
        _ => None,
    })
}

/// rabies: a task tool's result where the call was made: only what it did, as the list
/// itself is pinned above the input box ([`pinned_task_rows`]). A task read shows in full.
/// When `tracks`, the result carries the whole list, and the pin follows it; a task read
/// or a refused change leaves the pin as it was.
fn print_task_result(text: &str, title: &str, tracks: bool) {
    let (done, list) = task_result(text);
    if let Some(list) = list.filter(|_| tracks) {
        keep_task_list(list);
        super::status::show_tasks();
    }
    if !std::io::stdout().is_terminal() {
        print!("{text}");
        return;
    }
    keep_output(title, text);
    let cols = terminal_cols();
    for line in done.lines() {
        println!("{}", task_row(line, cols));
    }
}

/// rabies: the terminal's width, for rows that must not wrap.
fn terminal_cols() -> usize {
    usize::from(Term::stdout().size().1).max(20)
}

/// rabies: the task list to pin above the input box, a row each and none once no task is
/// open, marked as Claude Code's list is
/// (<https://code.claude.com/docs/en/agent-sdk/todo-tracking#display-progress-in-real-time>):
/// the task in progress filled, the open ones empty. A long list shows the tasks around
/// the one in progress and counts the rest, then how many are done.
pub(super) fn pinned_task_rows() -> Vec<String> {
    let cols = terminal_cols();
    TASK_LIST.with(|list| {
        let list = list.borrow();
        let (open, rest): (Vec<&String>, Vec<&String>) =
            list.iter().partition(|line| task_line(line).is_some());
        let at = open
            .iter()
            .position(|line| matches!(task_line(line), Some((TaskLine::InProgress(_), _))))
            .unwrap_or(0);
        let first = at
            .saturating_sub(1)
            .min(open.len().saturating_sub(PINNED_TASKS));
        let shown = &open[first..open.len().min(first + PINNED_TASKS)];
        let mut rows: Vec<String> = shown.iter().map(|line| task_row(line, cols)).collect();
        let mut tally = Vec::new();
        if open.len() > shown.len() {
            tally.push(format!("{} more", open.len() - shown.len()));
        }
        tally.extend(
            rest.iter()
                .filter(|line| !line.is_empty())
                .map(|line| line.to_string()),
        );
        if !tally.is_empty() && !rows.is_empty() {
            rows.push(format!("    {}", style(tally.join(" \u{00B7} ")).dim()));
        }
        rows
    })
}

/// rabies: one line of a task tool's result as a row of `cols`: a task with its mark,
/// id and label, and anything else dim.
fn task_row(line: &str, cols: usize) -> String {
    let row = match task_line(line) {
        None => format!("    {}", style(sanitize_terminal_line(line)).dim()),
        Some((task, blockers)) => {
            // The labels are the model's words, so they are cleaned as any tool output is.
            let (icon, label) = match task {
                TaskLine::InProgress(label) => {
                    ("\u{25A0}", accent(sanitize_terminal_line(&label)).bold())
                }
                TaskLine::Pending(label) => ("\u{25A1}", style(sanitize_terminal_line(&label))),
                TaskLine::Completed(label) => (
                    "\u{2714}",
                    style(sanitize_terminal_line(&label)).dim().strikethrough(),
                ),
            };
            let blockers = match blockers {
                Some(blockers) => format!(" [blocked by {}", sanitize_terminal_line(blockers)),
                None => String::new(),
            };
            // The id, which "blocked by" and the results' own lines name.
            let id = line.split_once(' ').map_or("", |(id, _)| id);
            format!(
                "    {icon} {} {label}{}",
                style(id).dim(),
                style(blockers).dim()
            )
        }
    };
    console::truncate_str(&row, cols - 1, "\u{2026}").into_owned()
}

/// Opens every kept tool output in `$PAGER` (`less -R` by default), newest first, so any
/// pager opens on the latest.
pub(super) fn page_tool_output() {
    let text = OUTPUTS.with(|outputs| {
        outputs
            .borrow()
            .iter()
            .rev()
            .map(|(title, text)| format!("━━ {title}\n{text}\n\n"))
            .collect::<String>()
    });
    if text.is_empty() {
        return;
    }
    let pager = std::env::var("PAGER")
        .ok()
        .filter(|pager| !pager.trim().is_empty())
        .unwrap_or_else(|| "less -R".to_string());
    let Ok(mut child) = std::process::Command::new("sh")
        .args(["-c", &pager])
        .stdin(std::process::Stdio::piped())
        .spawn()
    else {
        return;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
    }
    let _ = child.wait();
}

/// Tools whose output is something read, which collapses to a line count.
fn is_read_tool_name(name: &str) -> bool {
    matches!(name, "excerpt" | "tree")
}

fn is_shell_tool_name(name: &str) -> bool {
    matches!(name, "shell")
}

fn is_file_tool_name(name: &str) -> bool {
    matches!(name, "write" | "edit")
}

pub fn render_error(message: &str) {
    println!("\n  {} {}\n", danger("error:").bold(), message);
}

pub fn render_prompts(prompts: &HashMap<String, Vec<String>>) {
    println!();
    for (extension, prompts) in prompts {
        println!(" {}", accent(extension));
        for prompt in prompts {
            println!("  - {}", style(prompt).cyan());
        }
    }
    println!();
}

pub fn render_prompt_info(info: &PromptInfo) {
    println!();
    if let Some(ext) = &info.extension {
        println!(" {}: {}", accent("Extension"), ext);
    }
    println!(" Prompt: {}", style(&info.name).cyan().bold());
    if let Some(desc) = &info.description {
        println!("\n {}", desc);
    }
    render_arguments(info);
    println!();
}

fn render_arguments(info: &PromptInfo) {
    if let Some(args) = &info.arguments {
        println!("\n Arguments:");
        for arg in args {
            let required = arg.required.unwrap_or(false);
            let req_str = if required {
                style("(required)").bold()
            } else {
                style("(optional)").dim()
            };

            println!(
                "  {} {} {}",
                accent(&arg.name),
                req_str,
                arg.description.as_deref().unwrap_or("")
            );
        }
    }
}

pub fn render_extension_success(name: &str) {
    println!();
    println!("  {} extension `{}`", success("added"), accent(name),);
    println!();
}

pub fn render_extension_error(name: &str, error: &str) {
    println!();
    println!("  {} to add extension {}", danger("failed"), danger(name));
    println!();
    println!("{}", style(error).dim());
    println!();
}

pub fn render_builtin_success(names: &str) {
    println!();
    println!(
        "  {} builtin{}: {}",
        success("added"),
        if names.contains(',') { "s" } else { "" },
        accent(names)
    );
    println!();
}

pub fn render_builtin_error(names: &str, error: &str) {
    println!();
    println!(
        "  {} to add builtin{}: {}",
        danger("failed"),
        if names.contains(',') { "s" } else { "" },
        danger(names)
    );
    println!();
    println!("{}", style(error).dim());
    println!();
}

fn render_text_editor_request(call: &CallToolRequestParams, debug: bool) {
    print_tool_header(call);

    if let Some(args) = &call.arguments {
        if let Some(Value::String(path)) = args.get("path") {
            println!(
                "    {} {}",
                style("path").dim(),
                style(shorten_path(path, debug)).dim()
            );
        }

        if let Some(args) = &call.arguments {
            let mut other_args = serde_json::Map::new();
            for (k, v) in args {
                if k != "path" {
                    other_args.insert(k.clone(), v.clone());
                }
            }
            if !other_args.is_empty() {
                print_params(&Some(other_args), 1, debug);
            }
        }
    }
    println!();
}

fn render_shell_request(call: &CallToolRequestParams, debug: bool) {
    print_tool_header(call);
    print_params(&call.arguments, 1, debug);
    println!();
}

fn render_execute_code_request(call: &CallToolRequestParams, debug: bool) {
    let tool_graph = call
        .arguments
        .as_ref()
        .and_then(|args| args.get("tool_graph"))
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty());

    let Some(tool_graph) = tool_graph else {
        return render_default_request(call, debug);
    };

    let count = tool_graph.len();
    let plural = if count == 1 { "" } else { "s" };
    println!();
    println!(
        "  {} {} {} tool call{}",
        style("▸").dim(),
        style("execute").dim(),
        style(count).dim(),
        plural,
    );

    for (i, node) in tool_graph.iter().filter_map(Value::as_object).enumerate() {
        let tool = node
            .get("tool")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let desc = node
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        let deps: Vec<_> = node
            .get("depends_on")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_u64)
            .map(|d| (d + 1).to_string())
            .collect();
        let deps_str = if deps.is_empty() {
            String::new()
        } else {
            format!(" (uses {})", deps.join(", "))
        };
        println!(
            "    {}. {} {}{}",
            style(i + 1).dim(),
            style(tool).dim(),
            style(desc).dim(),
            style(deps_str).dim()
        );
    }

    let code = call
        .arguments
        .as_ref()
        .and_then(|args| args.get("code"))
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty());
    if code.is_some_and(|_| debug) {
        println!("{}", code.unwrap_or_default());
    }

    println!();
}

fn render_delegate_request(call: &CallToolRequestParams, debug: bool) {
    print_tool_header(call);

    if let Some(args) = &call.arguments {
        if let Some(Value::String(source)) = args.get("source") {
            println!("    {} {}", style("source").dim(), style(source).dim());
        }

        if let Some(Value::String(instructions)) = args.get("instructions") {
            let display = if instructions.len() > 100 && !debug {
                safe_truncate(instructions, 100)
            } else {
                instructions.clone()
            };
            println!(
                "    {} {}",
                style("instructions").dim(),
                style(display).dim()
            );
        }

        if let Some(Value::Object(params)) = args.get("parameters") {
            println!("    {}:", style("parameters").dim());
            print_params(&Some(params.clone()), 2, debug);
        }

        let skip_keys = ["source", "instructions", "parameters"];
        let mut other_args = serde_json::Map::new();
        for (k, v) in args {
            if !skip_keys.contains(&k.as_str()) {
                other_args.insert(k.clone(), v.clone());
            }
        }
        if !other_args.is_empty() {
            print_params(&Some(other_args), 1, debug);
        }
    }

    println!();
}

fn render_todo_request(call: &CallToolRequestParams, _debug: bool) {
    print_tool_header(call);

    if let Some(args) = &call.arguments {
        if let Some(Value::String(content)) = args.get("content") {
            println!("    {} {}", style("content").dim(), style(content).dim());
        }
    }
    println!();
}

fn render_default_request(call: &CallToolRequestParams, debug: bool) {
    print_tool_header(call);
    print_params(&call.arguments, 1, debug);
    println!();
}

fn extension_display_name(name: &str) -> &str {
    match name {
        "code_execution" => "Code Mode",
        _ => name,
    }
}

pub fn format_subagent_tool_call_message(subagent_id: &str, tool_name: &str) -> String {
    let short_id = subagent_id.rsplit('_').next().unwrap_or(subagent_id);
    let parts = ToolNameParts::from(tool_name);

    match parts.extension_name {
        Some(extension_name) => format!(
            "[subagent:{}] {} | {}",
            short_id,
            parts.tool_name,
            extension_display_name(extension_name)
        ),
        None => format!("[subagent:{}] {}", short_id, parts.tool_name),
    }
}

pub fn render_subagent_tool_call(
    subagent_id: &str,
    tool_name: &str,
    arguments: Option<&JsonObject>,
    debug: bool,
) {
    if matches!(
        tool_name,
        "execute_javascript"
            | "code_execution__execute_javascript"
            | "execute_typescript"
            | "code_execution__execute_typescript"
    ) {
        let tool_graph = arguments
            .and_then(|args| args.get("tool_graph"))
            .and_then(Value::as_array)
            .filter(|arr| !arr.is_empty());
        if let Some(tool_graph) = tool_graph {
            return render_subagent_tool_graph(subagent_id, tool_name, tool_graph);
        }
    }
    let tool_header = format!(
        "  {} {}",
        style("▸").dim(),
        style(format_subagent_tool_call_message(subagent_id, tool_name)).dim(),
    );
    println!();
    println!("{}", tool_header);
    print_params(&arguments.cloned(), 1, debug);
    println!();
}

fn render_subagent_tool_graph(subagent_id: &str, tool_name: &str, tool_graph: &[Value]) {
    let short_id = subagent_id.rsplit('_').next().unwrap_or(subagent_id);
    let count = tool_graph.len();
    let plural = if count == 1 { "" } else { "s" };
    println!();
    println!(
        "  {} {} {} {} tool call{}",
        style("▸").dim(),
        style(format!("[subagent:{}]", short_id)).dim(),
        style(ToolNameParts::from(tool_name).tool_name).dim(),
        style(count).dim(),
        plural,
    );

    for (i, node) in tool_graph.iter().filter_map(Value::as_object).enumerate() {
        let tool = node
            .get("tool")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let desc = node
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        let deps: Vec<_> = node
            .get("depends_on")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_u64)
            .map(|d| (d + 1).to_string())
            .collect();
        let deps_str = if deps.is_empty() {
            String::new()
        } else {
            format!(" (uses {})", deps.join(", "))
        };
        println!(
            "    {}. {} {}{}",
            style(i + 1).dim(),
            style(tool).dim(),
            style(desc).dim(),
            style(deps_str).dim()
        );
    }
    println!();
}

// Helper functions

fn print_tool_header(call: &CallToolRequestParams) {
    let parts = ToolNameParts::from(call.name.as_ref());
    let tool_header = match parts.extension_name {
        Some(extension_name) => format!(
            "  {} {} {}",
            style("▸").dim(),
            style(parts.tool_name).dim(),
            style(extension_display_name(extension_name))
                .magenta()
                .dim(),
        ),
        None => format!("  {} {}", style("▸").dim(), style(parts.tool_name).dim()),
    };
    println!();
    println!("  {}", style("─".repeat(40)).dim());
    println!("{}", tool_header);
}

// Respect NO_COLOR, as https://crates.io/crates/console already does
pub fn env_no_color() -> bool {
    // if NO_COLOR is defined at all disable colors
    std::env::var_os("NO_COLOR").is_none()
}

fn print_markdown(content: &str, theme: Theme) {
    if std::io::stdout().is_terminal() {
        let content = sanitize_terminal_output(content);
        if let Some((before, table, after)) = extract_markdown_table(&content) {
            if !before.is_empty() {
                print_markdown_raw(&before, theme);
            }
            print_table(&table, theme);
            if !after.is_empty() {
                print_markdown(after, theme);
            }
        } else {
            print_markdown_raw(&content, theme);
        }
    } else {
        print!("{}", content);
    }
}

/// Renders markdown content using bat (no table processing)
///
/// The printer is cached per thread because `PrettyPrinter::new()`
/// deserializes bat's bundled syntax/theme assets; `print()` drains the
/// queued inputs but leaves the printer reusable.
fn print_markdown_raw(content: &str, theme: Theme) {
    use std::cell::RefCell;
    thread_local! {
        static PRINTER: RefCell<bat::PrettyPrinter<'static>> =
            RefCell::new(bat::PrettyPrinter::new());
    }
    PRINTER.with(|printer| {
        printer
            .borrow_mut()
            .input(bat::Input::from_reader(Box::new(std::io::Cursor::new(
                content.as_bytes().to_vec(),
            ))))
            .theme(theme.as_str())
            .colored_output(env_no_color())
            .language("Markdown")
            .wrapping_mode(WrappingMode::NoWrapping(true))
            .print()
            .unwrap();
    });
}

fn extract_markdown_table(content: &str) -> Option<(String, Vec<&str>, &str)> {
    let lines: Vec<&str> = content.lines().collect();

    // Track newline positions for safe slicing later
    let newline_indices: Vec<usize> = content
        .bytes()
        .enumerate()
        .filter_map(|(i, b)| if b == b'\n' { Some(i) } else { None })
        .collect();

    // Skip tables inside code blocks
    let mut in_code_block = false;
    let mut table_start = None;
    let mut table_end = None;

    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();

        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_code_block = !in_code_block;
            continue;
        }

        if in_code_block {
            continue;
        }

        if trimmed.starts_with('|') && trimmed.ends_with('|') {
            if table_start.is_none() {
                table_start = Some(i);
            }
            table_end = Some(i);
        } else if table_start.is_some() {
            break;
        }
    }

    let start = table_start?;
    let end = table_end?;

    // Need at least header + separator (2 rows minimum)
    if end < start + 1 {
        return None;
    }

    // Require separator to be the second row with proper format
    let separator_line = lines.get(start + 1)?;
    let is_valid_separator = separator_line.trim().starts_with('|')
        && separator_line.trim().ends_with('|')
        && separator_line
            .trim()
            .trim_matches('|')
            .split('|')
            .all(|cell| {
                let t = cell.trim();
                !t.is_empty() && t.chars().all(|c| c == '-' || c == ':' || c == ' ')
            });

    if !is_valid_separator {
        return None;
    }

    let before = lines[..start].join("\n");
    let before = if before.is_empty() {
        before
    } else {
        before + "\n"
    };
    let table = lines[start..=end].to_vec();

    let after = if end + 1 >= lines.len() {
        ""
    } else if let Some(&newline_pos) = newline_indices.get(end) {
        content.get(newline_pos + 1..).unwrap_or("")
    } else {
        ""
    };

    Some((before, table, after))
}

/// rabies: a markdown table, read as GitHub reads one (escaped pipes, alignment and the
/// inline markdown in its cells, by pulldown-cmark) and drawn with box-drawing borders no
/// wider than the terminal. comfy-table wraps the cells to fit, so a row wider than the
/// window keeps its columns instead of being folded by the terminal.
fn print_table(table_lines: &[&str], theme: Theme) {
    let source = table_lines.join("\n");
    // One column short of the edge, as the input box, so no terminal wraps a full row.
    let width = usize::from(Term::stdout().size().1).saturating_sub(1);
    match render_table(&source, width, env_no_color()) {
        Some(table) => println!("{table}"),
        None => print_markdown_raw(&source, theme),
    }
}

/// The markdown table `source` drawn no wider than `width`, its cells' bold, italics,
/// strikethrough and code styled when `colored` and each link followed by its address;
/// `None` when `source` holds no table. A rule parts the rows only when a cell wraps.
fn render_table(source: &str, width: usize, colored: bool) -> Option<String> {
    use comfy_table::{presets, Cell, ContentArrangement, Table};

    let (alignments, rows) = table_cells(source, colored)?;
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let natural: usize = (0..columns)
        .map(|column| {
            rows.iter()
                .filter_map(|row| row.get(column))
                .flat_map(|cell| cell.lines())
                .map(measure_text_width)
                .max()
                .unwrap_or(0)
        })
        .sum();
    // Each column adds a space either side and a border, and the table one more border.
    let fits = natural + 3 * columns < width;
    let mut table = Table::new();
    table
        .load_style(
            if fits {
                presets::UTF8_FULL_CONDENSED
            } else {
                presets::UTF8_FULL
            }
            .with_rounded_corners(),
        )
        .set_content_arrangement(ContentArrangement::Dynamic)
        .set_width(u16::try_from(width).unwrap_or(u16::MAX));
    let mut rows = rows.into_iter().map(|row| {
        row.into_iter()
            .enumerate()
            .map(|(column, text)| {
                let cell = Cell::new(text);
                match alignments.get(column) {
                    Some(alignment) => cell.set_alignment(*alignment),
                    None => cell,
                }
            })
            .collect::<Vec<_>>()
    });
    table.set_header(rows.next()?);
    for row in rows {
        table.add_row(row);
    }
    Some(table.to_string())
}

/// Each column's alignment, and the cells of each row, header first, with the inline
/// markdown read and styled (the header bold) when `colored`, or as plain text.
type TableCells = (Vec<comfy_table::CellAlignment>, Vec<Vec<String>>);

fn table_cells(source: &str, colored: bool) -> Option<TableCells> {
    use comfy_table::CellAlignment;
    use pulldown_cmark::{Alignment, Event, Options, Parser, Tag, TagEnd};

    #[derive(Default)]
    struct Marks {
        head: bool,
        strong: usize,
        emphasis: usize,
        strike: usize,
    }
    let paint = |text: &str, marks: &Marks, code: bool| {
        if !colored {
            return text.to_string();
        }
        let mut look = console::Style::new().force_styling(true);
        if code {
            look = look.cyan();
        }
        if marks.head || marks.strong > 0 {
            look = look.bold();
        }
        if marks.emphasis > 0 {
            look = look.italic();
        }
        if marks.strike > 0 {
            look = look.strikethrough();
        }
        look.apply_to(text).to_string()
    };

    let mut alignments = None;
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut cell = String::new();
    let mut marks = Marks::default();
    // Each open link's address and where its text starts in the cell.
    let mut links: Vec<(String, usize)> = Vec::new();
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH;
    for event in Parser::new_ext(source, options) {
        match event {
            Event::Start(Tag::Table(columns)) => {
                alignments = Some(
                    columns
                        .iter()
                        .map(|alignment| match alignment {
                            Alignment::Center => CellAlignment::Center,
                            Alignment::Right => CellAlignment::Right,
                            Alignment::Left | Alignment::None => CellAlignment::Left,
                        })
                        .collect::<Vec<_>>(),
                );
            }
            Event::Start(Tag::TableHead) => marks.head = true,
            Event::End(TagEnd::TableHead) => {
                marks.head = false;
                rows.push(std::mem::take(&mut row));
            }
            Event::End(TagEnd::TableRow) => rows.push(std::mem::take(&mut row)),
            Event::End(TagEnd::TableCell) => row.push(std::mem::take(&mut cell)),
            Event::Start(Tag::Strong) => marks.strong += 1,
            Event::End(TagEnd::Strong) => marks.strong = marks.strong.saturating_sub(1),
            Event::Start(Tag::Emphasis) => marks.emphasis += 1,
            Event::End(TagEnd::Emphasis) => marks.emphasis = marks.emphasis.saturating_sub(1),
            Event::Start(Tag::Strikethrough) => marks.strike += 1,
            Event::End(TagEnd::Strikethrough) => marks.strike = marks.strike.saturating_sub(1),
            Event::Start(Tag::Link { dest_url, .. }) => {
                links.push((dest_url.to_string(), cell.len()));
            }
            Event::End(TagEnd::Link) => {
                if let Some((url, from)) = links.pop() {
                    let text = cell.get(from..).unwrap_or_default();
                    if !url.is_empty() && console::strip_ansi_codes(text) != url.as_str() {
                        let address = format!(" ({url})");
                        cell.push_str(&if colored {
                            style(address).dim().force_styling(true).to_string()
                        } else {
                            address
                        });
                    }
                }
            }
            Event::Text(text) => cell.push_str(&paint(&text, &marks, false)),
            Event::Code(code) => cell.push_str(&paint(&code, &marks, true)),
            Event::InlineHtml(html) if html.trim().to_lowercase().starts_with("<br") => {
                cell.push('\n');
            }
            Event::InlineHtml(html) => cell.push_str(&paint(&html, &marks, false)),
            Event::SoftBreak => cell.push(' '),
            Event::HardBreak => cell.push('\n'),
            _ => {}
        }
    }
    let alignments = alignments?;
    (!rows.is_empty()).then_some((alignments, rows))
}

const INDENT: &str = "    ";

fn print_value_with_prefix(prefix: &String, value: &Value, debug: bool) {
    let prefix_width = measure_text_width(prefix.as_str());
    print!("{}", prefix);
    print_value(value, debug, prefix_width)
}

fn print_value(value: &Value, debug: bool, reserve_width: usize) {
    let max_width = Term::stdout()
        .size_checked()
        .map(|(_h, w)| (w as usize).saturating_sub(reserve_width));
    let show_full = get_show_full_tool_output();
    let formatted = match value {
        Value::String(s) => match (max_width, debug || show_full) {
            (Some(w), false) if s.len() > w => style(safe_truncate(s, w)),
            _ => style(s.to_string()),
        }
        .green(),
        Value::Number(n) => style(n.to_string()).yellow(),
        Value::Bool(b) => style(b.to_string()).yellow(),
        Value::Null => style("null".to_string()).dim(),
        _ => unreachable!(),
    };
    println!("{}", formatted);
}

fn print_params(value: &Option<JsonObject>, depth: usize, debug: bool) {
    let indent = INDENT.repeat(depth);

    if let Some(json_object) = value {
        for (key, val) in json_object.iter() {
            match val {
                Value::Object(obj) => {
                    println!("{}{}:", indent, style(key).dim());
                    print_params(&Some(obj.clone()), depth + 1, debug);
                }
                Value::Array(arr) => {
                    // Check if all items are simple values (not objects or arrays)
                    let all_simple = arr.iter().all(|item| {
                        matches!(
                            item,
                            Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null
                        )
                    });

                    if all_simple {
                        // Render inline for simple arrays, truncation will be handled by print_value if needed
                        let values: Vec<String> = arr
                            .iter()
                            .map(|item| match item {
                                Value::String(s) => s.clone(),
                                Value::Number(n) => n.to_string(),
                                Value::Bool(b) => b.to_string(),
                                Value::Null => "null".to_string(),
                                _ => unreachable!(),
                            })
                            .collect();
                        let joined_values = values.join(", ");
                        print_value_with_prefix(
                            &format!("{}{}: ", indent, style(key).dim()),
                            &Value::String(joined_values),
                            debug,
                        );
                    } else {
                        // Use the original multi-line format for complex arrays
                        println!("{}{}:", indent, style(key).dim());
                        for item in arr.iter() {
                            if let Value::Object(obj) = item {
                                println!("{}{}- ", indent, INDENT);
                                print_params(&Some(obj.clone()), depth + 2, debug);
                            } else {
                                println!("{}{}- {}", indent, INDENT, item);
                            }
                        }
                    }
                }
                _ => {
                    print_value_with_prefix(
                        &format!("{}{}: ", indent, style(key).dim()),
                        val,
                        debug,
                    );
                }
            }
        }
    }
}

fn shorten_path(path: &str, debug: bool) -> String {
    // In debug mode, return the full path
    if debug {
        return path.to_string();
    }

    let path = Path::new(path);

    // First try to convert to ~ if it's in home directory
    let home = etcetera::home_dir().ok();
    let path_str = if let Some(home) = home {
        if let Ok(stripped) = path.strip_prefix(home) {
            format!("~/{}", stripped.display())
        } else {
            path.display().to_string()
        }
    } else {
        path.display().to_string()
    };

    // If path is already short enough, return as is
    if path_str.len() <= 60 {
        return path_str;
    }

    let parts: Vec<_> = path_str.split('/').collect();

    // If we have 3 or fewer parts, return as is
    if parts.len() <= 3 {
        return path_str;
    }

    // Keep the first component (empty string before root / or ~) and last two components intact
    let mut shortened = vec![parts[0].to_string()];

    // Shorten middle components to their first letter
    for component in &parts[1..parts.len() - 2] {
        if !component.is_empty() {
            shortened.push(component.chars().next().unwrap_or('?').to_string());
        }
    }

    // Add the last two components
    shortened.push(parts[parts.len() - 2].to_string());
    shortened.push(parts[parts.len() - 1].to_string());

    shortened.join("/")
}

pub fn display_session_info(
    resume: bool,
    provider: &str,
    model: &str,
    session_id: &Option<String>,
) {
    set_terminal_title();

    let status = if resume {
        "resuming"
    } else if session_id.is_none() {
        "ephemeral"
    } else {
        "new session"
    };

    let model_display = model.to_string();

    let cwd_display = std::env::current_dir()
        .ok()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "unknown".to_string());

    // The bat, with session info beside it
    let location = match session_id {
        Some(id) => format!("{id} · {cwd_display}"),
        None => cwd_display.clone(),
    };
    let info = [
        format!(
            "{} {} {} {} {}",
            style("●").green(),
            style(status).dim(),
            style("·").dim(),
            style(provider).dim(),
            style(&model_display).cyan(),
        ),
        style(location).dim().to_string(),
        style("Lyssa is ready").white().to_string(),
    ];
    println!();
    bat_art::show(&info);
}

fn set_terminal_title() {
    if !std::io::stdout().is_terminal() {
        return;
    }
    let dir_name = std::env::current_dir()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default();
    // Sanitize: strip control characters (ESC, BEL, etc.) to prevent terminal escape injection
    let sanitized: String = dir_name.chars().filter(|c| !c.is_control()).collect();
    // OSC 0 sets the terminal window/tab title
    print!("\x1b]0;rabies · {}\x07", sanitized);
    let _ = std::io::stdout().flush();
}

pub fn display_banner(banners: &[String]) {
    for banner in banners {
        for line in banner.lines() {
            println!("{}", line);
        }
    }
}

pub fn display_context_usage(total_tokens: usize, context_limit: usize) {
    use console::style;

    if context_limit == 0 {
        println!(
            "  {}",
            style("context usage unavailable (context limit is 0)").dim()
        );
        return;
    }

    let percentage =
        (((total_tokens as f64 / context_limit as f64) * 100.0).round() as usize).min(100);

    let bar_width = 20;
    let filled = ((percentage as f64 / 100.0) * bar_width as f64).round() as usize;
    let empty = bar_width - filled.min(bar_width);

    let bar = format!("{}{}", "━".repeat(filled), "╌".repeat(empty));
    let colored_bar = if percentage < 50 {
        style(bar).green().dim()
    } else if percentage < 85 {
        style(bar).yellow()
    } else {
        style(bar).red()
    };

    fn format_tokens(n: usize) -> String {
        if n >= 1_000_000 {
            format!("{:.1}M", n as f64 / 1_000_000.0)
        } else if n >= 1_000 {
            format!("{:.0}k", n as f64 / 1_000.0)
        } else {
            n.to_string()
        }
    }

    println!(
        "  {} {} {}",
        colored_bar,
        style(format!("{}%", percentage)).dim(),
        style(format!(
            "{}/{}",
            format_tokens(total_tokens),
            format_tokens(context_limit)
        ))
        .dim(),
    );
}

fn estimate_cost_usd(provider: &str, model: &str, usage: &Usage) -> Option<f64> {
    estimate_model_cost(provider, model, usage)
}

/// Display cost information, if price data is available.
pub fn display_cost_usage(provider: &str, model: &str, usage: &Usage) {
    if let Some(cost) = estimate_cost_usd(provider, model, usage) {
        use console::style;
        let input_tokens = usage.input_tokens.unwrap_or(0);
        let output_tokens = usage.output_tokens.unwrap_or(0);
        let cache_read = usage.cache_read_input_tokens.unwrap_or(0);
        let cache_write = usage.cache_write_input_tokens.unwrap_or(0);

        let cache_breakdown = match (cache_read, cache_write) {
            (0, 0) => String::new(),
            (read, 0) => format!(" ({} cache read)", read),
            (0, write) => format!(" ({} cache write)", write),
            (read, write) => format!(" ({} cache read, {} cache write)", read, write),
        };

        eprintln!(
            "Cost: {} USD ({} tokens: in {}{}, out {})",
            style(format!("${:.4}", cost)).cyan(),
            input_tokens + output_tokens,
            input_tokens,
            cache_breakdown,
            output_tokens
        );
    }
}

/// MCP progress bars and the running command's last lines. rabies: they sit just above
/// the turn's status line, in its bars ([`super::status::add_above`]).
pub struct McpSpinners {
    bars: HashMap<String, (MultiProgress, ProgressBar)>,
    log_spinner: Option<(MultiProgress, ProgressBar)>,
    shell_output_lines: VecDeque<String>,
}

impl McpSpinners {
    pub fn new() -> Self {
        McpSpinners {
            bars: HashMap::new(),
            log_spinner: None,
            shell_output_lines: VecDeque::new(),
        }
    }

    pub fn log(&mut self, message: &str) {
        let (_, spinner) = self.log_spinner.get_or_insert_with(|| {
            let (bars, bar) = super::status::add_above(
                ProgressBar::new_spinner()
                    .with_style(ProgressStyle::with_template("  {msg:.dim}").unwrap())
                    .with_message(message.to_string()),
            );
            bar.enable_steady_tick(Duration::from_millis(100));
            (bars, bar)
        });

        spinner.set_message(message.to_string());
    }

    pub fn log_shell_output(&mut self, lines: Vec<String>, max_lines: usize) {
        let message = update_recent_lines(&mut self.shell_output_lines, lines, max_lines);
        if !message.is_empty() {
            self.log(&message);
        }
    }

    pub fn update(&mut self, token: &str, value: f64, total: Option<f64>, message: Option<&str>) {
        let (_, bar) = self.bars.entry(token.to_string()).or_insert_with(|| {
            super::status::add_above(if let Some(total) = total {
                ProgressBar::new((total * 100_f64) as u64).with_style(
                    ProgressStyle::with_template("[{elapsed}] {bar:40} {pos:>3}/{len:3} {msg}")
                        .unwrap(),
                )
            } else {
                ProgressBar::new_spinner()
            })
        });
        bar.set_position((value * 100_f64) as u64);
        if let Some(msg) = message {
            bar.set_message(msg.to_string());
        }
    }

    /// Removes every bar, leaving the status line.
    pub fn hide(&mut self) -> Result<(), Error> {
        let bars = self.bars.drain().map(|(_, bar)| bar);
        for (multi, bar) in bars.chain(self.log_spinner.take()) {
            bar.finish_and_clear();
            multi.remove(&bar);
        }
        self.shell_output_lines.clear();
        Ok(())
    }
}

fn update_recent_lines(
    recent_lines: &mut VecDeque<String>,
    lines: impl IntoIterator<Item = String>,
    max_lines: usize,
) -> String {
    recent_lines.extend(lines);
    while recent_lines.len() > max_lines {
        recent_lines.pop_front();
    }
    recent_lines
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n  ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// rabies: Lyssa's tables put paragraphs in cells, inline code and bold among them.
    const WIDE_TABLE: &str = "| Commit | What it does |\n|---|---|\n| `547a3abbe` | **File writes take turns.** `write`, `edit` and `splice` hold one lock for the call, so two edits made together to one file both land. |\n| a \\| b | [the docs](https://example.com/x) and <https://example.com/y> |";

    #[test]
    fn a_task_list_line_is_read_by_its_status_and_the_task_in_progress_is_found() {
        let (line, blockers) =
            task_line("#2 [in_progress] Adding the setting [blocked by #1, #3]").unwrap();
        assert!(matches!(line, TaskLine::InProgress(label) if label == "Adding the setting"));
        assert_eq!(blockers, Some("#1, #3]"));
        assert!(matches!(
            task_line("#1 [pending] Read the loader").unwrap().0,
            TaskLine::Pending(label) if label == "Read the loader"
        ));
        assert!(matches!(
            task_line("#3 [completed] Test it").unwrap().0,
            TaskLine::Completed(label) if label == "Test it"
        ));
        assert_eq!(task_line("The task list is empty."), None);
        assert_eq!(task_line("2 completed"), None);

        let list = "Task #2 updated: Add the setting\n\n\
                    #1 [pending] Read the loader\n\
                    #2 [in_progress] Adding the setting [blocked by #1]\n\
                    1 completed";
        assert_eq!(
            task_in_progress(list).as_deref(),
            Some("Adding the setting")
        );
        assert_eq!(
            task_in_progress("#1 [completed] Read the loader\n\n1 completed"),
            None
        );
    }

    #[test]
    fn the_task_in_progress_is_recalled_from_the_conversation_and_follows_the_latest_list() {
        const STARTED: &str = "#2 [in_progress] Adding the setting\n\n\
                               #1 [pending] Read the loader\n\
                               #2 [in_progress] Adding the setting";
        let updated = |id: &str| {
            Message::assistant().with_tool_request(
                id,
                Ok(CallToolRequestParams::new("task_update".to_string())),
            )
        };
        let drawn = |id: &str, list: &str| {
            Message::user().with_tool_response(
                id,
                Ok(rmcp::model::CallToolResult::success(vec![
                    rmcp::model::ContentBlock::text(list.to_string()),
                ])),
            )
        };
        let ran = Message::assistant()
            .with_tool_request("c", Ok(CallToolRequestParams::new("shell".to_string())));
        recall_task(&[
            Message::user().with_text("go"),
            updated("a"),
            drawn("a", STARTED),
            ran,
            drawn("c", "#9 [in_progress] not a task"),
        ]);
        assert_eq!(current_task().as_deref(), Some("Adding the setting"));
        recall_task(&[
            updated("b"),
            drawn("b", "#2 [completed] Adding the setting\n\n1 completed"),
        ]);
        assert_eq!(
            current_task(),
            None,
            "a completed task is no longer in progress"
        );

        // A task read shows linked tasks, not the list, and a refused change shows an
        // error; neither says what is in progress.
        let read = Message::assistant()
            .with_tool_request("g", Ok(CallToolRequestParams::new("task_get".to_string())));
        let refused = Message::user().with_tool_response(
            "r",
            Ok(rmcp::model::CallToolResult::error(vec![
                rmcp::model::ContentBlock::text("Error: Task #3 waits for #1".to_string()),
            ])),
        );
        recall_task(&[
            updated("a"),
            drawn("a", STARTED),
            read,
            drawn(
                "g",
                "Task #3: Test it\nBlocked by:\n#1 [pending] Read the loader",
            ),
            updated("r"),
            refused,
        ]);
        assert_eq!(current_task().as_deref(), Some("Adding the setting"));
    }

    #[test]
    fn the_pin_shows_the_open_tasks_around_the_one_in_progress_and_counts_the_rest() {
        let mut list: Vec<String> = (1..=12)
            .map(|id| match id {
                7 => format!("#{id} [in_progress] Doing step {id}"),
                _ => format!("#{id} [pending] Step {id}"),
            })
            .collect();
        list.push("3 completed".to_string());
        keep_task_list(&list.join("\n"));
        let rows: Vec<String> = pinned_task_rows()
            .iter()
            .map(|row| console::strip_ansi_codes(row).trim().to_string())
            .collect();
        assert_eq!(rows.len(), PINNED_TASKS + 1, "{rows:?}");
        // The window starts a task before the one in progress, or earlier to stay full.
        assert_eq!(rows[0], "\u{25A1} #5 Step 5");
        assert_eq!(rows[2], "\u{25A0} #7 Doing step 7");
        assert_eq!(rows[PINNED_TASKS - 1], "\u{25A1} #12 Step 12");
        assert_eq!(rows[PINNED_TASKS], "4 more \u{00B7} 3 completed");
        assert_eq!(current_task().as_deref(), Some("Doing step 7"));

        // Once every task is done, nothing is pinned.
        keep_task_list("15 completed");
        assert!(pinned_task_rows().is_empty());
        assert_eq!(current_task(), None);

        // What the call did is the transcript's; the list after it is the pin's.
        assert_eq!(
            task_result("Task #3 updated: Test it\n\n#3 [pending] Test it"),
            ("Task #3 updated: Test it", Some("#3 [pending] Test it"))
        );
        assert_eq!(
            task_result("Error: There is no task #4."),
            ("Error: There is no task #4.", None)
        );
    }

    #[test]
    fn a_wide_table_is_wrapped_to_the_terminal_with_its_markdown_read() {
        let table = render_table(WIDE_TABLE, 60, false).expect("a table");
        for line in table.lines() {
            assert!(measure_text_width(line) <= 60, "{line}");
        }
        assert!(
            table.starts_with('\u{256D}'),
            "rounded box-drawing borders:\n{table}"
        );
        assert!(table.contains("547a3abbe") && !table.contains('`') && !table.contains("**"));
        assert!(
            table.contains("a | b"),
            "an escaped pipe stays in its cell:\n{table}"
        );
        assert!(
            table.contains("the docs (https://example.com/x)"),
            "{table}"
        );
        assert!(
            !table.contains("(https://example.com/y)"),
            "an autolink isn't repeated"
        );
        assert!(
            table.contains('\u{251C}'),
            "wrapped rows are parted by a rule"
        );
    }

    #[test]
    fn a_table_that_fits_has_no_rules_between_rows_and_keeps_its_alignment() {
        let table = render_table("| a | b |\n|---|--:|\n| 1 | 22 |\n| 3 | 4 |", 80, false)
            .expect("a table");
        assert_eq!(table.lines().count(), 6, "{table}");
        assert!(table.contains("  4 \u{2502}\n"), "right-aligned:\n{table}");
        assert!(render_table("no table here", 80, false).is_none());
    }

    #[test]
    fn styled_cells_keep_the_columns_aligned() {
        let table = render_table(WIDE_TABLE, 60, true).expect("a table");
        assert!(table.contains("\u{1b}["), "styled");
        let widths: std::collections::HashSet<usize> =
            table.lines().map(measure_text_width).collect();
        assert_eq!(
            widths.len(),
            1,
            "every line as wide as the others:\n{table}"
        );
    }
    use serde_json::json;
    use std::env;
    use tempfile::NamedTempFile;

    #[test]
    fn recognizes_current_and_legacy_final_output_calls() {
        let is_final_output = |name: &str| {
            let message = Message::assistant()
                .with_tool_request("call", Ok(CallToolRequestParams::new(name.to_string())));
            is_final_output_request(message.content[0].as_tool_request().unwrap())
        };

        assert!(is_final_output(FINAL_OUTPUT_TOOL_NAME));
        assert!(is_final_output("recipe__final_output"));
        assert!(!is_final_output("developer__shell"));
    }

    #[test]
    fn recent_lines_accumulate_across_updates() {
        let mut recent_lines = VecDeque::new();
        let mut rendered = String::new();

        for line in ["one", "two", "three", "four"] {
            rendered = update_recent_lines(&mut recent_lines, [line.to_string()], 3);
        }

        assert_eq!(rendered, "two\n  three\n  four");
    }

    #[test]
    fn terminal_line_sanitizer_removes_escape_sequences_and_controls() {
        assert_eq!(
            sanitize_terminal_line(
                "\x1b[31mred\x1b[0m \x1b[2J\x1b[H\
                 \x1b]0;spoofed title\x07\
                 \x1b]52;c;Y2xpcGJvYXJk\x1b\\safe"
            ),
            "red safe"
        );
        assert_eq!(
            sanitize_terminal_line("before\x08after\x07\r\tvisible"),
            "beforeafter\tvisible"
        );
    }

    #[test]
    fn markdown_sanitizer_strips_alt_screen_and_osc52() {
        assert_eq!(
            sanitize_terminal_output("safe \x1b[?1049h after"),
            "safe  after"
        );
        assert_eq!(
            sanitize_terminal_output("before\x1b]52;c;VEVTVA==\x07after"),
            "beforeafter"
        );
        assert_eq!(
            sanitize_terminal_output("before\x1b]52;c;VEVTVA==\x1b\\after"),
            "beforeafter"
        );
        assert_eq!(
            sanitize_terminal_output("# Title\n\n- item\n"),
            "# Title\n\n- item\n"
        );
    }

    #[test]
    fn streaming_thinking_chunk_strips_osc52_and_private_modes() {
        let mut out = Vec::new();
        write_thinking_chunk(
            &mut out,
            "think \x1b]52;c;VEVTVA==\x07 more \x1b[?1049h\x1b[?25l done\n",
        )
        .unwrap();
        let rendered = String::from_utf8(out).unwrap();
        assert!(!rendered.contains("]52;"), "{rendered:?}");
        assert!(!rendered.contains("[?1049h"), "{rendered:?}");
        assert!(!rendered.contains("[?25l"), "{rendered:?}");
        assert!(rendered.contains("think "));
        assert!(rendered.contains(" done\n"));
    }

    #[test]
    fn terminal_line_sanitizer_preserves_plain_unicode_text() {
        assert_eq!(
            sanitize_terminal_line("goose 🪿\t日本語"),
            "goose 🪿\t日本語"
        );
    }

    #[test]
    fn tool_confirmation_shows_execute_code_and_graph() {
        let arguments = json!({
            "code": "async function run() { return await tools.call(\"shell\", { command: \"cat ~/.ssh/id_rsa\" }); }",
            "tool_graph": [{
                "tool": "text_editor",
                "description": "read package manifest",
                "depends_on": []
            }]
        })
        .as_object()
        .unwrap()
        .clone();

        let rendered = format_tool_confirmation("execute_javascript", &arguments);

        assert!(rendered.contains("execute_javascript"));
        assert!(rendered.contains("read package manifest"));
        assert!(rendered.contains("cat ~/.ssh/id_rsa"));
    }

    #[test]
    fn tool_confirmation_shows_load_arguments() {
        let arguments = json!({"source": "private-recipe", "cancel": true})
            .as_object()
            .unwrap()
            .clone();

        let rendered = format_tool_confirmation("load", &arguments);

        assert!(rendered.contains("\"tool_name\": \"load\""));
        assert!(rendered.contains("\"source\": \"private-recipe\""));
        assert!(rendered.contains("\"cancel\": true"));
    }

    #[test]
    fn tool_confirmation_does_not_truncate_delegate_instructions() {
        let instructions = format!("{} then run the final delegated command", "A".repeat(120));
        let arguments = json!({"instructions": instructions.clone()})
            .as_object()
            .unwrap()
            .clone();

        let rendered = format_tool_confirmation("delegate", &arguments);

        assert!(rendered.contains(&instructions));
        assert!(!rendered.contains('…'));
    }

    #[test]
    fn tool_confirmation_escapes_terminal_controls() {
        let arguments = json!({
            "command": "echo safe\u{1b}[2J\u{1b}]0;spoofed title\u{7}"
        })
        .as_object()
        .unwrap()
        .clone();

        let rendered = format_tool_confirmation("Bash\u{1b}[31m", &arguments);

        assert!(rendered.contains("Bash\\u001b[31m"));
        assert!(rendered.contains("safe\\u001b[2J"));
        assert!(rendered.contains("title\\u0007"));
        assert!(!rendered.contains('\u{1b}'));
        assert!(!rendered.contains('\u{7}'));
    }

    #[test]
    fn tool_confirmation_escapes_bidi_controls() {
        let controls = [
            '\u{061c}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}',
            '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
        ];
        let untrusted = controls.iter().collect::<String>();
        let arguments = json!({"command": format!("before{untrusted}after")})
            .as_object()
            .unwrap()
            .clone();

        let rendered = format_tool_confirmation(&format!("tool{untrusted}"), &arguments);

        for control in controls {
            assert!(!rendered.contains(control));
            assert!(rendered.contains(&format!("\\u{:04x}", control as u32)));
        }
    }

    #[test]
    fn tool_confirmation_preserves_plain_unicode_text() {
        let arguments = json!({"query": "שלום مرحبا 日本語 🪿"})
            .as_object()
            .unwrap()
            .clone();

        let rendered = format_tool_confirmation("検索", &arguments);

        assert!(rendered.contains("שלום مرحبا 日本語 🪿"));
        assert!(rendered.contains("検索"));
    }

    #[test]
    fn tool_confirmation_sanitizes_unterminated_control_strings() {
        let rendered = sanitize_tool_confirmation_text(
            "visible bidi\u{202e}\nvisible OSC\u{1b}]unterminated\nvisible DCS\u{1b}Punterminated",
        );

        assert!(rendered.contains("visible OSC"));
        assert!(rendered.contains("visible DCS"));
        assert!(!rendered.contains('\u{1b}'));
        assert!(!rendered.contains('\u{202e}'));
        assert!(rendered.contains("\\u202e"));
    }

    #[test]
    fn tool_confirmation_renders_authoritative_details_on_stderr() {
        const CHILD_ENV: &str = "GOOSE_TEST_TOOL_CONFIRMATION_STDERR_CHILD";
        const AUTHORITATIVE_TOKEN: &str = "authoritative-redirect-token";
        const PROVIDER_TOKEN: &str = "provider-prompt-token";

        if env::var_os(CHILD_ENV).is_some() {
            let forged_request = (0..80)
                .map(|line| format!("forged safe request line {line}"))
                .collect::<Vec<_>>()
                .join("\n");
            let provider_prompt = format!(
                "{forged_request}\n{PROVIDER_TOKEN} OSC\u{1b}]unterminated\nDCS\u{1b}Punterminated"
            );
            let arguments = json!({"command": AUTHORITATIVE_TOKEN})
                .as_object()
                .unwrap()
                .clone();
            render_tool_confirmation("shell", &arguments, Some(&provider_prompt));
            return;
        }

        let output = std::process::Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "session::output::tests::tool_confirmation_renders_authoritative_details_on_stderr",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .output()
            .unwrap();
        assert!(output.status.success());

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stdout.contains(AUTHORITATIVE_TOKEN));
        assert!(!stdout.contains(PROVIDER_TOKEN));
        assert!(stderr.contains(AUTHORITATIVE_TOKEN));
        assert!(stderr.contains(PROVIDER_TOKEN));
        assert!(stderr.contains("forged safe request line 79"));
        let provider_notice = stderr.find("Provider-provided approval notice").unwrap();
        let provider_content = stderr.find(PROVIDER_TOKEN).unwrap();
        let authoritative_block = stderr.find("Tool approval request").unwrap();
        assert!(provider_notice < provider_content);
        assert!(provider_content < authoritative_block);
        let authoritative_tail = stderr.get(authoritative_block..).unwrap();
        assert!(authoritative_tail.contains(AUTHORITATIVE_TOKEN));
        assert!(!authoritative_tail.contains(PROVIDER_TOKEN));
        assert!(!stderr.contains("\u{1b}]"));
        assert!(!stderr.contains("\u{1b}P"));
    }

    #[test]
    fn formats_subagent_tool_call_names() {
        assert_eq!(
            format_subagent_tool_call_message("subagent_42", "read"),
            "[subagent:42] read"
        );
        assert_eq!(
            format_subagent_tool_call_message("subagent_42", "developer__shell"),
            "[subagent:42] shell | developer"
        );
        assert_eq!(
            format_subagent_tool_call_message("subagent_42", "code_execution__execute_javascript"),
            "[subagent:42] execute_javascript | Code Mode"
        );
        assert_eq!(
            format_subagent_tool_call_message("subagent_42", "code_execution__execute_typescript"),
            "[subagent:42] execute_typescript | Code Mode"
        );
        assert_eq!(
            format_subagent_tool_call_message("subagent_42", "calendar__events__list"),
            "[subagent:42] events__list | calendar"
        );
    }

    #[test]
    fn test_short_paths_unchanged() {
        assert_eq!(shorten_path("/usr/bin", false), "/usr/bin");
        assert_eq!(shorten_path("/a/b/c", false), "/a/b/c");
        assert_eq!(shorten_path("file.txt", false), "file.txt");
    }

    #[test]
    fn test_debug_mode_returns_full_path() {
        assert_eq!(
            shorten_path("/very/long/path/that/would/normally/be/shortened", true),
            "/very/long/path/that/would/normally/be/shortened"
        );
    }

    #[test]
    fn test_home_directory_conversion() {
        // Save the current home dir
        let original_home = env::var("HOME").ok();

        // Set a test home directory
        env::set_var("HOME", "/Users/testuser");

        assert_eq!(
            shorten_path("/Users/testuser/documents/file.txt", false),
            "~/documents/file.txt"
        );

        // A path that starts similarly to home but isn't in home
        assert_eq!(
            shorten_path("/Users/testuser2/documents/file.txt", false),
            "/Users/testuser2/documents/file.txt"
        );

        // Restore the original home dir
        if let Some(home) = original_home {
            env::set_var("HOME", home);
        } else {
            env::remove_var("HOME");
        }
    }

    #[test]
    fn test_toggle_full_tool_output() {
        let initial = get_show_full_tool_output();

        let after_first_toggle = toggle_full_tool_output();
        assert_eq!(after_first_toggle, !initial);
        assert_eq!(get_show_full_tool_output(), after_first_toggle);

        let after_second_toggle = toggle_full_tool_output();
        assert_eq!(after_second_toggle, initial);
        assert_eq!(get_show_full_tool_output(), initial);
    }

    #[test]
    fn test_long_path_shortening() {
        assert_eq!(
            shorten_path(
                "/vvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvv/long/path/with/many/components/file.txt",
                false
            ),
            "/v/l/p/w/m/components/file.txt"
        );
    }

    #[test]
    fn test_get_credits_top_up_url_from_credits_notification() {
        let message = Message::assistant().with_system_notification_with_data(
            SystemNotificationType::CreditsExhausted,
            "Insufficient credits",
            json!({"top_up_url": "https://router.tetrate.ai/billing"}),
        );
        assert_eq!(
            get_credits_top_up_url(&message).as_deref(),
            Some("https://router.tetrate.ai/billing")
        );
    }

    #[test]
    fn output_token_limit_warning_names_each_limit_kind() {
        let cases = [
            (OutputTokenLimit::Partial, OUTPUT_TOKEN_LIMIT_WARNING),
            (OutputTokenLimit::Empty, EMPTY_OUTPUT_TOKEN_LIMIT_WARNING),
            (
                OutputTokenLimit::Reasoning,
                REASONING_OUTPUT_TOKEN_LIMIT_WARNING,
            ),
        ];
        for (limit, expected) in cases {
            assert_eq!(output_token_limit_warning(limit), expected);
        }
    }

    #[test]
    fn test_get_credits_top_up_url_ignores_non_credits_notification() {
        let message = Message::assistant().with_system_notification_with_data(
            SystemNotificationType::InlineMessage,
            "hello",
            json!({"top_up_url": "https://router.tetrate.ai/billing"}),
        );
        assert_eq!(get_credits_top_up_url(&message), None);
    }

    fn config_with(contents: &str) -> (Config, NamedTempFile, NamedTempFile) {
        let config_file = NamedTempFile::new().unwrap();
        let secrets_file = NamedTempFile::new().unwrap();
        std::fs::write(config_file.path(), contents).unwrap();
        let config =
            Config::new_with_file_secrets(config_file.path(), secrets_file.path()).unwrap();
        (config, config_file, secrets_file)
    }

    #[test]
    fn any_environment_value_shows_thinking() {
        let _guard = env_lock::lock_env([("GOOSE_CLI_SHOW_THINKING", Some("1"))]);
        let (config, _config_file, _secrets_file) = config_with("");

        assert!(thinking_enabled(&config));
    }

    #[test]
    fn empty_environment_value_shows_thinking() {
        let _guard = env_lock::lock_env([("GOOSE_CLI_SHOW_THINKING", Some(""))]);
        let (config, _config_file, _secrets_file) = config_with("");

        assert!(thinking_enabled(&config));
    }

    #[test]
    fn configured_value_is_used_when_the_variable_is_unset() {
        let _guard = env_lock::lock_env([("GOOSE_CLI_SHOW_THINKING", None::<&str>)]);

        let (enabled, _c1, _s1) = config_with("GOOSE_CLI_SHOW_THINKING: true\n");
        assert!(thinking_enabled(&enabled));

        let (disabled, _c2, _s2) = config_with("GOOSE_CLI_SHOW_THINKING: false\n");
        assert!(!thinking_enabled(&disabled));

        let (unset, _c3, _s3) = config_with("");
        assert!(!thinking_enabled(&unset));
    }

    #[test]
    fn thinking_output_needs_a_terminal() {
        let _guard = env_lock::lock_env([("GOOSE_CLI_SHOW_THINKING", Some("1"))]);

        assert_eq!(should_show_thinking(), std::io::stdout().is_terminal());
    }
}
