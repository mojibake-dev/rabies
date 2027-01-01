use goose::config::{Config, GooseMode};
use rustyline::completion::{Completer, FilenameCompleter, Pair};
use rustyline::highlight::{CmdKind, Highlighter};
use rustyline::hint::Hinter;
use rustyline::validate::Validator;
use rustyline::{Context, Helper, Result};
use std::borrow::Cow;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use strum::VariantNames;

use super::{CompletionCache, HintStatus};

/// Completer for goose CLI commands
pub struct GooseCompleter {
    pub completion_cache: Arc<std::sync::RwLock<CompletionCache>>,
    filename_completer: FilenameCompleter,
}

impl GooseCompleter {
    /// Create a new GooseCompleter with a reference to the Session's completion cache
    pub fn new(completion_cache: Arc<std::sync::RwLock<CompletionCache>>) -> Self {
        Self {
            completion_cache,
            filename_completer: FilenameCompleter::new(),
        }
    }

    /// Complete prompt names for the /prompt command
    fn complete_prompt_names(&self, line: &str) -> Result<(usize, Vec<Pair>)> {
        // Get the prefix of the prompt name being typed
        let prefix = line.get(8..).unwrap_or("");

        // Get available prompts from cache
        let cache = self.completion_cache.read().unwrap();

        // Create completion candidates that match the prefix
        let candidates: Vec<Pair> = cache
            .prompts
            .values()
            .flatten()
            .filter(|name| name.starts_with(prefix.trim()))
            .map(|name| Pair {
                display: name.clone(),
                replacement: name.clone(),
            })
            .collect();

        Ok((8, candidates))
    }

    /// Complete flags for the /prompt command
    fn complete_prompt_flags(&self, line: &str) -> Result<(usize, Vec<Pair>)> {
        // Get the last part of the line
        let parts: Vec<&str> = line.split_whitespace().collect();
        if let Some(last_part) = parts.last() {
            // If the last part starts with '-', it might be a partial flag
            if last_part.starts_with('-') {
                // Define available flags
                let flags = ["--info"];

                // Find flags that match the prefix
                let matching_flags: Vec<Pair> = flags
                    .iter()
                    .filter(|flag| flag.starts_with(last_part))
                    .map(|flag| Pair {
                        display: flag.to_string(),
                        replacement: flag.to_string(),
                    })
                    .collect();

                if !matching_flags.is_empty() {
                    // Return matches for the partial flag
                    // The position is the start of the last word
                    let pos = line.len() - last_part.len();
                    return Ok((pos, matching_flags));
                }
            }
        }

        // No flag completions available
        Ok((line.len(), vec![]))
    }

    /// Complete flags for the /mode command
    fn complete_mode_flags(&self, line: &str) -> Result<(usize, Vec<Pair>)> {
        let modes = GooseMode::VARIANTS;

        let parts: Vec<&str> = line.split_whitespace().collect();

        // If we're just after "/mode" with a space, show all options
        if line == "/mode " {
            return Ok((
                line.len(),
                modes
                    .iter()
                    .map(|mode| Pair {
                        display: mode.to_string(),
                        replacement: format!("{} ", mode),
                    })
                    .collect(),
            ));
        }

        // If we're typing a mode name, show the flags for that mode
        if parts.len() == 2 {
            let partial = parts[1].to_lowercase();
            return Ok((
                line.len() - partial.len(),
                modes
                    .iter()
                    .filter(|mode| mode.to_lowercase().starts_with(&partial.to_lowercase()))
                    .map(|mode| Pair {
                        display: mode.to_string(),
                        replacement: format!("{} ", mode),
                    })
                    .collect(),
            ));
        }

        // No completions available
        Ok((line.len(), vec![]))
    }

    /// Complete skill names for the /skills command
    fn complete_skill_names(&self, line: &str) -> Result<(usize, Vec<Pair>)> {
        use goose::skills::list_installed_skills;

        let cwd = std::env::current_dir().unwrap_or_default();
        let skills = list_installed_skills(Some(&cwd));
        let skill_names: Vec<String> = skills.iter().map(|s| s.name.clone()).collect();

        let last = line.rsplit_once(' ').map_or("", |(_, w)| w);
        let pos = line.len() - last.len();

        let partial = last.to_lowercase();
        let candidates: Vec<Pair> = skill_names
            .iter()
            .filter(|name| name.to_lowercase().starts_with(&partial))
            .map(|name| Pair {
                display: name.clone(),
                replacement: format!("{} ", name),
            })
            .collect();

        Ok((pos, candidates))
    }

    fn complete_model_names(&self, line: &str) -> Result<(usize, Vec<Pair>)> {
        let after_cmd = line.strip_prefix("/model").unwrap_or("").trim_start();

        if after_cmd == "--provider" || after_cmd.starts_with("--provider ") {
            let flag_rest = after_cmd.strip_prefix("--provider").unwrap_or("").trim();
            if after_cmd == "--provider" {
                return Ok((line.len(), vec![]));
            }

            let parts: Vec<&str> = flag_rest.split_whitespace().collect();
            let trailing_space = after_cmd.ends_with(' ');

            if parts.is_empty() || (parts.len() == 1 && !trailing_space) {
                let partial = if parts.is_empty() { "" } else { parts[0] };
                let cache = self.completion_cache.read().unwrap();
                let candidates: Vec<Pair> = cache
                    .provider_names
                    .iter()
                    .filter(|name| name.starts_with(partial))
                    .map(|name| Pair {
                        display: name.clone(),
                        replacement: format!("{} ", name),
                    })
                    .collect();
                let pos = line.len() - partial.len();
                return Ok((pos, candidates));
            }

            let provider_name = parts[0];
            let partial = if parts.len() > 1 && !trailing_space {
                parts[1]
            } else {
                ""
            };
            return self.models_completion_from_cache(provider_name, partial, line);
        }

        if after_cmd.starts_with("--") {
            let flag_partial = &after_cmd;
            if "--provider".starts_with(flag_partial) {
                return Ok((
                    line.len() - flag_partial.len(),
                    vec![Pair {
                        display: "--provider".to_string(),
                        replacement: "--provider ".to_string(),
                    }],
                ));
            }
            return Ok((line.len(), vec![]));
        }

        let current_provider = {
            let cache = self.completion_cache.read().unwrap();
            if cache.current_session_provider.is_empty() {
                Config::global().get_goose_provider().unwrap_or_default()
            } else {
                cache.current_session_provider.clone()
            }
        };
        self.models_completion_from_cache(&current_provider, after_cmd, line)
    }

    fn models_completion_from_cache(
        &self,
        provider_name: &str,
        partial: &str,
        full_line: &str,
    ) -> Result<(usize, Vec<Pair>)> {
        let cache = self.completion_cache.read().unwrap();
        let models = cache.provider_models.get(provider_name);
        let candidates: Vec<Pair> = match models {
            Some(names) if !names.is_empty() => names
                .iter()
                .filter(|name| name.starts_with(partial))
                .map(|name| Pair {
                    display: name.clone(),
                    replacement: format!("{} ", name),
                })
                .collect(),
            _ => vec![],
        };
        let pos = full_line.len() - partial.len();
        Ok((pos, candidates))
    }

    /// Complete slash commands
    fn complete_slash_commands(&self, line: &str) -> Result<(usize, Vec<Pair>)> {
        // Find commands that match the prefix
        let matching_commands: Vec<Pair> = matching_slash_commands(line)
            .into_iter()
            .map(|(cmd, _)| Pair {
                display: cmd.to_string(),
                replacement: format!("{} ", cmd), // Add a space after the command
            })
            .collect();

        if !matching_commands.is_empty() {
            return Ok((0, matching_commands));
        }

        // No command completions available
        Ok((line.len(), vec![]))
    }

    /// Complete argument keys for a specific prompt
    fn complete_argument_keys(&self, line: &str) -> Result<(usize, Vec<Pair>)> {
        let parts: Vec<&str> = line.get(8..).unwrap_or("").split_whitespace().collect();

        // We need at least the prompt name
        if parts.is_empty() {
            return Ok((line.len(), vec![]));
        }

        let prompt_name = parts[0];

        // Get prompt info from cache
        let cache = self.completion_cache.read().unwrap();
        let prompt_info = cache.prompt_info.get(prompt_name).cloned();

        if let Some(info) = prompt_info {
            if let Some(args) = info.arguments {
                // Find required arguments that haven't been provided yet
                let existing_args: Vec<&str> = parts
                    .iter()
                    .skip(1)
                    .filter_map(|part| {
                        if part.contains('=') {
                            Some(part.split('=').next().unwrap())
                        } else {
                            None
                        }
                    })
                    .collect();

                // Check if we're trying to complete a partial argument name
                if let Some(last_part) = parts.last() {
                    // ignore if last_part starts with = / \ for suggestions
                    if let Some(c) = last_part.chars().next() {
                        if matches!(c, '=' | '/' | '\\') {
                            return Ok((line.len(), vec![]));
                        }
                    }

                    // If the last part doesn't contain '=', it might be a partial argument name
                    if !last_part.contains('=') {
                        // Find arguments that match the prefix
                        let matching_args: Vec<Pair> = args
                            .iter()
                            .filter(|arg| {
                                arg.name.starts_with(last_part)
                                    && !existing_args.contains(&arg.name.as_str())
                            })
                            .map(|arg| Pair {
                                display: format!("{}=", arg.name),
                                replacement: format!("{}=", arg.name),
                            })
                            .collect();

                        if !matching_args.is_empty() {
                            // Return matches for the partial argument name
                            // The position is the start of the last word
                            let pos = line.len() - last_part.len();
                            return Ok((pos, matching_args));
                        }

                        // If we have a partial argument that doesn't match anything,
                        // return an empty list rather than suggesting unrelated arguments
                        if !last_part.is_empty() && *last_part != prompt_name {
                            return Ok((line.len(), vec![]));
                        }
                    }
                }

                // If no partial match or no last part, suggest all required arguments
                // Use a reference to avoid moving args
                let mut candidates: Vec<_> = Vec::new();
                for arg in &args {
                    if arg.required.unwrap_or(false) && !existing_args.contains(&arg.name.as_str())
                    {
                        candidates.push(Pair {
                            display: format!("{}=", arg.name),
                            replacement: format!("{}=", arg.name),
                        });
                    }
                }

                if !candidates.is_empty() {
                    return Ok((line.len(), candidates));
                }

                // If no required arguments left, suggest all optional ones
                // Use a reference to avoid moving args
                for arg in &args {
                    if !arg.required.unwrap_or(true) && !existing_args.contains(&arg.name.as_str())
                    {
                        candidates.push(Pair {
                            display: format!("{}=", arg.name),
                            replacement: format!("{}=", arg.name),
                        });
                    }
                }
                return Ok((line.len(), candidates));
            }
        }

        // No completions available
        Ok((line.len(), vec![]))
    }

    /// Complete file paths
    fn complete_file_path(&self, line: &str, ctx: &Context) -> Result<(usize, Vec<Pair>)> {
        let parts: Vec<&str> = line.split_whitespace().collect();

        if let Some(last_part) = parts.last() {
            // Skip filename completion for words starting with special characters
            if last_part.starts_with('/') && last_part.len() == 1 {
                // Just a slash - no completion
                return Ok((line.len(), vec![]));
            }

            // @path mentions complete the path after the @
            if let Some(path) = last_part.strip_prefix('@') {
                let pos = line.len() - path.len();
                let (start, candidates) =
                    self.filename_completer.complete(path, path.len(), ctx)?;
                return Ok((pos + start, candidates));
            }

            if last_part.starts_with('-') || last_part.contains('=') {
                // Skip flag or key-value pairs
                return Ok((line.len(), vec![]));
            }

            // Complete the partial path
            let pos = line.len() - last_part.len();
            let (start, candidates) =
                self.filename_completer
                    .complete(last_part, last_part.len(), ctx)?;

            // Return the completion results, with adjusted position
            return Ok((pos + start, candidates));
        }

        Ok((line.len(), vec![]))
    }
}

impl Completer for GooseCompleter {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        ctx: &Context<'_>,
    ) -> Result<(usize, Vec<Self::Candidate>)> {
        // If the cursor is not at the end of the line, don't try to complete
        if pos < line.len() {
            return Ok((pos, vec![]));
        }

        // If the line starts with '/', it might be a slash command
        if line.starts_with('/') {
            // If it's just a partial slash command (no space yet)
            if !line.contains(' ') {
                return self.complete_slash_commands(line);
            }

            // Handle /prompt command
            if line.starts_with("/prompt") {
                // If we're just after "/prompt" with or without a space
                if line == "/prompt" || line == "/prompt " {
                    return self.complete_prompt_names(line);
                }

                // Get the parts of the command
                let parts: Vec<&str> = line.split_whitespace().collect();

                // If we're typing a prompt name (only one part after /prompt)
                if parts.len() == 2 && !line.ends_with(' ') {
                    return self.complete_prompt_names(line);
                }

                // Check if we might be typing a flag
                if let Some(last_part) = parts.last() {
                    if last_part.starts_with('-') {
                        return self.complete_prompt_flags(line);
                    }
                }

                // If we have a prompt name and need argument completion
                if parts.len() >= 2 {
                    return self.complete_argument_keys(line);
                }
            }

            // Handle /prompts command
            if line.starts_with("/prompts") {
                // If we're just after "/prompts" with a space
                if line == "/prompts " {
                    // Suggest the --extension flag
                    return Ok((
                        line.len(),
                        vec![Pair {
                            display: "--extension".to_string(),
                            replacement: "--extension ".to_string(),
                        }],
                    ));
                }

                // Check if we might be typing the --extension flag
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() == 2
                    && parts[1].starts_with('-')
                    && "--extension".starts_with(parts[1])
                {
                    return Ok((
                        line.len() - parts[1].len(),
                        vec![Pair {
                            display: "--extension".to_string(),
                            replacement: "--extension ".to_string(),
                        }],
                    ));
                }
            }

            if line.starts_with("/model") {
                return self.complete_model_names(line);
            }

            if line.starts_with("/mode") {
                return self.complete_mode_flags(line);
            }

            if line.starts_with("/skills ") {
                return self.complete_skill_names(line);
            }

            return Ok((pos, vec![]));
        }

        // For normal text (not slash commands), try file path completion
        self.complete_file_path(line, ctx)
    }
}

// Implement the Helper trait which is required by rustyline
impl Helper for GooseCompleter {}

// Implement required traits with default implementations
/// rabies: the prompt's own commands and what they do. goose adds its agent commands,
/// recipes and skills ([`slash_commands`]).
const PROMPT_COMMANDS: &[(&str, &str)] = &[
    (
        "/autocompact",
        "The window compaction works in: a size, or auto",
    ),
    ("/builtin", "Add builtin extensions by name"),
    ("/edit", "Write the message in your editor"),
    (
        "/effort",
        "How hard the model thinks, and ultra mode on or off",
    ),
    ("/exit", "Leave the session"),
    (
        "/export",
        "Save this conversation as Markdown, or copy it to the clipboard",
    ),
    (
        "/extension",
        "Add a stdio extension: ENV=value command args",
    ),
    (
        "/fork",
        "Continue in a copy of this session and leave this one as it is",
    ),
    ("/help", "Show the commands and keys"),
    (
        "/mode",
        "Pick the mode: auto, approve, smart_approve or plan",
    ),
    (
        "/model",
        "Pick a model from a list, from this provider or another",
    ),
    (
        "/new",
        "Start a fresh session with this provider, model and extensions",
    ),
    (
        "/plan",
        "Plan mode for this session, optionally starting on a task",
    ),
    (
        "/r",
        "Show tool calls and output in full, or collapsed again",
    ),
    ("/rename", "Rename this session"),
    ("/resume", "Pick an earlier session and continue it"),
    ("/t", "Switch between the light, dark and ANSI themes"),
    (
        "/tmux-logging-enforced",
        "Submit every tool call to the capture first: on, off or status",
    ),
];

/// Commands by name, with what each does.
type Commands = Vec<(String, String)>;

/// Every command the prompt takes, with what it does, sorted: its own, then goose's
/// agent commands, recipes and skills, as goose lists them for its ACP clients.
fn slash_commands() -> Commands {
    let mut commands: Commands = PROMPT_COMMANDS
        .iter()
        .map(|(name, does)| (name.to_string(), does.to_string()))
        .collect();
    let cwd = std::env::current_dir().ok();
    for entry in goose::slash_commands::slash_command::list_acp_commands(cwd.as_deref()) {
        let name = format!("/{}", entry.name);
        if !commands.iter().any(|(known, _)| *known == name) {
            commands.push((name, entry.description));
        }
    }
    commands.sort();
    commands
}

/// The commands starting with `typed`. Finding skills reads the disk, so the list is
/// kept for a few seconds rather than found again on every key.
fn matching_slash_commands(typed: &str) -> Commands {
    static FOUND: Mutex<Option<(Instant, Commands)>> = Mutex::new(None);
    let mut found = FOUND
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !found
        .as_ref()
        .is_some_and(|(at, _)| at.elapsed() < Duration::from_secs(10))
    {
        *found = Some((Instant::now(), slash_commands()));
    }
    found
        .as_ref()
        .map(|(_, commands)| {
            commands
                .iter()
                .filter(|(name, _)| name.starts_with(typed))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// Whether `line` is a command's name being typed, which the menu lists matches for.
fn naming_a_command(line: &str) -> bool {
    line.starts_with('/') && !line.contains(char::is_whitespace)
}

/// rabies: where `line` names a command, as bytes: its first word, `/` included, when a
/// command has that name, for the command's color in the input. Empty otherwise.
pub fn command_span(line: &str) -> std::ops::Range<usize> {
    let trimmed = line.trim_start();
    let start = line.len() - trimmed.len();
    let word = trimmed
        .split(char::is_whitespace)
        .next()
        .unwrap_or_default();
    if word.len() > 1
        && word.starts_with('/')
        && matching_slash_commands(word)
            .iter()
            .any(|(name, _)| name == word)
    {
        start..start + word.len()
    } else {
        0..0
    }
}

/// How many rows the command menu has for `line`.
pub fn menu_rows(line: &str) -> usize {
    if naming_a_command(line) {
        matching_slash_commands(line).len()
    } else {
        0
    }
}

/// The row of the command menu that Up and Down have moved to, for the text it was moved
/// under. New text starts again at the top row.
#[derive(Default)]
pub struct MenuPick {
    typed: String,
    row: usize,
}

impl MenuPick {
    fn row(&mut self, typed: &str, rows: usize) -> usize {
        if self.typed != typed {
            self.typed = typed.to_string();
            self.row = 0;
        }
        self.row = self.row.min(rows.saturating_sub(1));
        self.row
    }

    /// Moves one row down or up, round from the last row to the first and back.
    pub fn step(&mut self, typed: &str, rows: usize, down: bool) {
        if rows == 0 {
            return;
        }
        let row = self.row(typed, rows);
        self.row = if down {
            (row + 1) % rows
        } else {
            (row + rows - 1) % rows
        };
    }

    /// The command on the picked row for `typed`.
    pub fn command(&mut self, typed: &str) -> Option<String> {
        if !naming_a_command(typed) {
            return None;
        }
        let matching = matching_slash_commands(typed);
        let row = self.row(typed, matching.len());
        matching.into_iter().nth(row).map(|(name, _)| name)
    }

    /// The command Enter runs for `typed`, when that is not `typed` itself: the picked
    /// row, which is the first until Up or Down moves it. The pick is used up.
    pub fn take(&mut self, typed: &str) -> Option<String> {
        let picked = self.command(typed).filter(|name| name != typed);
        *self = Self::default();
        picked
    }
}

impl Hinter for GooseCompleter {
    type Hint = super::rabies_ui::Footer;

    /// rabies: the hint is the lower half of the input box (see [`super::rabies_ui::footer`]),
    /// shown while typing too, with a notice after an interrupt.
    fn hint(&self, line: &str, _pos: usize, _ctx: &Context<'_>) -> Option<Self::Hint> {
        if !line.is_empty()
            && self.completion_cache.read().unwrap().hint_status != HintStatus::Default
        {
            self.completion_cache.write().unwrap().hint_status = HintStatus::Default;
        }
        // rabies: typing a command lists the ones that match, as Claude Code does.
        if naming_a_command(line) {
            let commands = matching_slash_commands(line);
            if !commands.is_empty() {
                let mut cache = self.completion_cache.write().unwrap();
                let row = cache.menu.row(line, commands.len());
                return Some(
                    super::rabies_ui::command_menu(&commands, row, cache.mode).under(line),
                );
            }
        }
        let cache = self.completion_cache.read().unwrap();
        let notice = match cache.hint_status {
            HintStatus::Interrupted => Some("Interrupted. What should Lyssa work on instead?"),
            HintStatus::PlanDeclined => Some("What should change in the plan?"),
            HintStatus::MaybeExit => Some("Ctrl+C again to exit, or type to continue"),
            HintStatus::Default => None,
        };
        Some(
            super::rabies_ui::footer(
                &cache.status,
                cache.mode,
                notice,
                super::input::get_newline_key(),
            )
            .under(line),
        )
    }
}

impl Highlighter for GooseCompleter {
    /// The prompt's `> ` takes the mode's color, so the mode shows even while typing.
    /// Color codes take no width, so rustyline's cursor math is unchanged.
    fn highlight_prompt<'b, 's: 'b, 'p: 'b>(
        &'s self,
        prompt: &'p str,
        _default: bool,
    ) -> Cow<'b, str> {
        let mode = self.completion_cache.read().unwrap().mode;
        Cow::Owned(super::rabies_ui::prompt_as_drawn(prompt, mode))
    }

    fn highlight_hint<'h>(&self, hint: &'h str) -> Cow<'h, str> {
        // The footer comes styled.
        Cow::Borrowed(hint)
    }

    fn highlight<'l>(&self, line: &'l str, _pos: usize) -> Cow<'l, str> {
        // A peer's message woke the input: what was typed leaves the screen as the
        // prompt does (see `rabies_ui::WAKING`).
        if super::rabies_ui::WAKING.load(std::sync::atomic::Ordering::SeqCst) {
            return Cow::Borrowed("");
        }
        // rabies: a command's name in its own color, as Claude Code shows one.
        match super::paste::hide_line_ends(line) {
            Cow::Borrowed(line) => super::rabies_ui::paint_command(line),
            Cow::Owned(line) => Cow::Owned(super::rabies_ui::paint_command(&line).into_owned()),
        }
    }

    /// A command's color depends on the whole of its name, so a line that may name one
    /// is drawn again on every key.
    fn highlight_char(&self, line: &str, _pos: usize, _cmd_kind: CmdKind) -> bool {
        super::typing::is_command(line)
    }
}

impl Validator for GooseCompleter {
    fn validate(
        &self,
        _ctx: &mut rustyline::validate::ValidationContext,
    ) -> Result<rustyline::validate::ValidationResult> {
        Ok(rustyline::validate::ValidationResult::Valid(None))
    }
}

#[cfg(test)]
mod tests {
    use rmcp::model::PromptArgument;

    use super::*;
    use crate::session::output;
    use std::sync::{Arc, RwLock};

    // Helper function to create a test completion cache
    fn create_test_cache() -> Arc<RwLock<CompletionCache>> {
        let mut cache = CompletionCache::new();

        // Add some test prompts
        cache.prompts.insert(
            "extension1".to_string(),
            vec!["test_prompt1".to_string(), "test_prompt2".to_string()],
        );

        cache
            .prompts
            .insert("extension2".to_string(), vec!["other_prompt".to_string()]);

        // Add prompt info with arguments
        let test_prompt1_args = vec![
            PromptArgument::new("required_arg")
                .with_description("A required argument")
                .with_required(true),
            PromptArgument::new("optional_arg")
                .with_description("An optional argument")
                .with_required(false),
        ];

        let test_prompt1_info = output::PromptInfo {
            name: "test_prompt1".to_string(),
            description: Some("Test prompt 1 description".to_string()),
            arguments: Some(test_prompt1_args),
            extension: Some("extension1".to_string()),
        };
        cache
            .prompt_info
            .insert("test_prompt1".to_string(), test_prompt1_info);

        let test_prompt2_info = output::PromptInfo {
            name: "test_prompt2".to_string(),
            description: Some("Test prompt 2 description".to_string()),
            arguments: None,
            extension: Some("extension1".to_string()),
        };
        cache
            .prompt_info
            .insert("test_prompt2".to_string(), test_prompt2_info);

        let other_prompt_info = output::PromptInfo {
            name: "other_prompt".to_string(),
            description: Some("Other prompt description".to_string()),
            arguments: None,
            extension: Some("extension2".to_string()),
        };
        cache
            .prompt_info
            .insert("other_prompt".to_string(), other_prompt_info);

        cache.provider_names = vec![
            "anthropic".to_string(),
            "openai".to_string(),
            "zai".to_string(),
        ];
        cache.current_session_provider = "anthropic".to_string();
        cache.provider_models.insert(
            "anthropic".to_string(),
            vec!["claude-sonnet-4".to_string(), "claude-haiku-4".to_string()],
        );
        cache.provider_models.insert(
            "openai".to_string(),
            vec!["gpt-4.1".to_string(), "gpt-4.1-mini".to_string()],
        );
        cache
            .provider_models
            .insert("zai".to_string(), vec!["glm-4.5".to_string()]);

        Arc::new(RwLock::new(cache))
    }

    #[test]
    fn test_complete_slash_commands() {
        let cache = create_test_cache();
        let completer = GooseCompleter::new(cache);

        // Test complete match
        let (pos, candidates) = completer.complete_slash_commands("/exit").unwrap();
        assert_eq!(pos, 0);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "/exit");
        assert_eq!(candidates[0].replacement, "/exit ");

        // Test partial match
        let (pos, candidates) = completer.complete_slash_commands("/e").unwrap();
        assert_eq!(pos, 0);
        // There might be multiple commands starting with "e" like "/exit" and "/extension"
        assert!(!candidates.is_empty());

        // Test multiple matches
        let (pos, candidates) = completer.complete_slash_commands("/").unwrap();
        assert_eq!(pos, 0);
        assert!(candidates.len() > 1);
        for command in goose::agents::execute_commands::list_commands() {
            assert!(
                candidates
                    .iter()
                    .any(|candidate| candidate.display == format!("/{}", command.name)),
                "slash completion should list /{}",
                command.name
            );
        }

        // Test no match
        let (_pos, candidates) = completer.complete_slash_commands("/nonexistent").unwrap();
        assert_eq!(candidates.len(), 0);

        // rabies: Claude Code's /plan and /rename, with what they do for the menu.
        let plan = matching_slash_commands("/pl");
        assert_eq!(plan.first().map(|(name, _)| name.as_str()), Some("/plan"));
        assert!(!plan[0].1.is_empty());
        assert!(matching_slash_commands("/ren")
            .iter()
            .any(|(name, _)| name == "/rename"));
        let take = |typed: &str| MenuPick::default().take(typed);
        assert_eq!(take("/pla").as_deref(), Some("/plan"));
        assert_eq!(take("/plan"), None);
        assert_eq!(take("/pl a task"), None);
        assert_eq!(take("/nonexistent"), None);
        for command in ["/resume", "/fork", "/export"] {
            assert_eq!(menu_rows(command), 1, "{command}");
        }
    }

    #[test]
    fn up_and_down_move_the_menu_pick_and_new_text_starts_at_the_top() {
        let mut pick = MenuPick::default();
        pick.step("/r", 4, true);
        pick.step("/r", 4, true);
        assert_eq!(pick.row("/r", 4), 2);
        pick.step("/r", 4, false);
        pick.step("/r", 4, false);
        pick.step("/r", 4, false);
        assert_eq!(pick.row("/r", 4), 3, "up from the top goes to the bottom");
        assert_eq!(pick.row("/re", 3), 0);
        pick.step("/re", 3, true);
        assert_eq!(pick.row("/re", 2), 1);
        assert_eq!(
            pick.row("/re", 1),
            0,
            "the pick stays on a row that is there"
        );

        // Enter runs the picked row; the menu lists the whole name first.
        let mut pick = MenuPick::default();
        let rows = menu_rows("/re");
        assert!(rows >= 2, "/rename and /resume");
        let first = pick.command("/re").unwrap();
        pick.step("/re", rows, true);
        let second = pick.command("/re").unwrap();
        assert_ne!(first, second);
        assert_eq!(pick.take("/re"), Some(second));
        assert_eq!(pick.take("/re"), Some(first), "a pick is used once");
    }

    #[test]
    fn test_complete_slash_commands_new() {
        let cache = create_test_cache();
        let completer = GooseCompleter::new(cache);

        let (pos, candidates) = completer.complete_slash_commands("/new").unwrap();
        assert_eq!(pos, 0);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "/new");
        assert_eq!(candidates[0].replacement, "/new ");
    }

    #[test]
    fn test_complete_slash_commands_rename() {
        let cache = create_test_cache();
        let completer = GooseCompleter::new(cache);

        let (pos, candidates) = completer.complete_slash_commands("/ren").unwrap();
        assert_eq!(pos, 0);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "/rename");
        assert_eq!(candidates[0].replacement, "/rename ");
    }

    #[test]
    fn test_complete_model_names() {
        let cache = create_test_cache();
        let completer = GooseCompleter::new(cache);

        let (pos, candidates) = completer
            .complete_model_names("/model --provider ")
            .unwrap();
        assert_eq!(pos, "/model --provider ".len());
        assert!(candidates.len() >= 3);
        assert!(candidates.iter().any(|c| c.display == "anthropic"));
        assert!(candidates.iter().any(|c| c.display == "openai"));
        assert!(candidates.iter().any(|c| c.display == "zai"));

        let (pos, candidates) = completer
            .complete_model_names("/model --provider a")
            .unwrap();
        assert_eq!(pos, "/model --provider ".len());
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "anthropic");

        let (pos, candidates) = completer
            .complete_model_names("/model --provider anthropic ")
            .unwrap();
        assert_eq!(pos, "/model --provider anthropic ".len());
        assert_eq!(candidates.len(), 2);
        assert!(candidates.iter().any(|c| c.display == "claude-sonnet-4"));

        let (pos, candidates) = completer
            .complete_model_names("/model --provider anthropic claude-s")
            .unwrap();
        assert_eq!(pos, "/model --provider anthropic ".len());
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "claude-sonnet-4");

        let (pos, candidates) = completer.complete_model_names("/model --p").unwrap();
        assert_eq!(pos, "/model ".len());
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "--provider");
    }

    #[test]
    fn test_complete_model_names_edge_cases() {
        let cache = create_test_cache();
        let completer = GooseCompleter::new(cache);

        let (pos, candidates) = completer
            .complete_model_names("/model --provider z")
            .unwrap();
        assert_eq!(pos, "/model --provider ".len());
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "zai");

        let (pos, candidates) = completer
            .complete_model_names("/model --provider zai ")
            .unwrap();
        assert_eq!(pos, "/model --provider zai ".len());
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "glm-4.5");

        let (_pos, candidates) = completer
            .complete_model_names("/model --provider nonexistent ")
            .unwrap();
        assert!(candidates.is_empty());

        let (_pos, candidates) = completer
            .complete_model_names("/model --provider anthropic nonexistent_model")
            .unwrap();
        assert!(candidates.is_empty());

        let (_pos, candidates) = completer.complete_model_names("/model --xyz").unwrap();
        assert!(candidates.is_empty());

        let (_pos, candidates) = completer
            .complete_model_names("/model --provider nosuchprovider")
            .unwrap();
        assert!(candidates.is_empty());

        let (_pos, candidates) = completer.complete_model_names("/model ").unwrap();
        assert!(candidates.iter().any(|c| c.display == "claude-sonnet-4"));
        assert!(candidates.iter().any(|c| c.display == "claude-haiku-4"));

        let (pos, candidates) = completer.complete_model_names("/model claude-s").unwrap();
        assert_eq!(pos, "/model ".len());
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "claude-sonnet-4");
    }

    #[test]
    fn test_complete_prompt_names() {
        let cache = create_test_cache();
        let completer = GooseCompleter::new(cache);

        // Test with just "/prompt "
        let (pos, candidates) = completer.complete_prompt_names("/prompt ").unwrap();
        assert_eq!(pos, 8);
        assert_eq!(candidates.len(), 3); // All prompts

        // Test with partial prompt name
        let (pos, candidates) = completer.complete_prompt_names("/prompt test").unwrap();
        assert_eq!(pos, 8);
        assert_eq!(candidates.len(), 2); // test_prompt1 and test_prompt2

        // Test with specific prompt name
        let (pos, candidates) = completer
            .complete_prompt_names("/prompt test_prompt1")
            .unwrap();
        assert_eq!(pos, 8);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "test_prompt1");

        // Test with no match
        let (pos, candidates) = completer
            .complete_prompt_names("/prompt nonexistent")
            .unwrap();
        assert_eq!(pos, 8);
        assert_eq!(candidates.len(), 0);
    }

    #[test]
    fn test_complete_prompt_flags() {
        let cache = create_test_cache();
        let completer = GooseCompleter::new(cache);

        // Test with partial flag
        let (_pos, candidates) = completer
            .complete_prompt_flags("/prompt test_prompt1 --")
            .unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "--info");

        // Test with exact flag
        let (_pos, candidates) = completer
            .complete_prompt_flags("/prompt test_prompt1 --info")
            .unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "--info");

        // Test with no match
        let (_pos, candidates) = completer
            .complete_prompt_flags("/prompt test_prompt1 --nonexistent")
            .unwrap();
        assert_eq!(candidates.len(), 0);

        // Test with no flag
        let (_pos, candidates) = completer
            .complete_prompt_flags("/prompt test_prompt1")
            .unwrap();
        assert_eq!(candidates.len(), 0);
    }

    #[test]
    fn test_complete_argument_keys() {
        let cache = create_test_cache();
        let completer = GooseCompleter::new(cache);

        // Test with just a prompt name (no space after)
        // This case doesn't return any candidates in the current implementation
        let (_pos, candidates) = completer
            .complete_argument_keys("/prompt test_prompt1")
            .unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "required_arg=");

        // Test with partial argument
        let (_pos, candidates) = completer
            .complete_argument_keys("/prompt test_prompt1 req")
            .unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "required_arg=");

        // Test with one argument already provided
        let (_pos, candidates) = completer
            .complete_argument_keys("/prompt test_prompt1 required_arg=value")
            .unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "optional_arg=");

        // Test with all arguments provided
        let (_pos, candidates) = completer
            .complete_argument_keys("/prompt test_prompt1 required_arg=value optional_arg=value")
            .unwrap();
        assert_eq!(candidates.len(), 0);

        // Test with prompt that has no arguments
        let (_pos, candidates) = completer
            .complete_argument_keys("/prompt test_prompt2")
            .unwrap();
        assert_eq!(candidates.len(), 0);

        // Test with nonexistent prompt
        let (_pos, candidates) = completer
            .complete_argument_keys("/prompt nonexistent")
            .unwrap();
        assert_eq!(candidates.len(), 0);
    }
}
