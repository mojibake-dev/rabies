//! The shell tool's sandbox (rabies): Seatbelt (`sandbox-exec`) on macOS, and on Linux
//! bubblewrap, which states the same policy as far as mounts can ([`bubblewrap`] says
//! where they differ). The rules below are the Seatbelt profile's.
//!
//! - `Workspace`: commands may write only under the working directory, the temp
//!   directories and common tool caches (plus `GOOSE_SHELL_SANDBOX_WRITABLE`).
//!   Network is allowed. Writes to dotfiles, keys and launch agents are refused. A
//!   working directory that is the home folder or `/` is not made writable: that would
//!   open every dotfile under it.
//!   A command that needs to write elsewhere, such as `aws sso login` into `~/.aws`,
//!   names the directories in the shell's `writable`, and the user is asked, outside
//!   auto mode. The user can allow a directory for good, which adds it to
//!   `GOOSE_SHELL_SANDBOX_WRITABLE` in the config file. Claude Code asks the same way
//!   before it runs a refused command outside its sandbox, but there the whole command
//!   leaves the sandbox (<https://code.claude.com/docs/en/sandbox-reference.md>). Auto
//!   mode runs it without asking, as Claude Code's `bypassPermissions` does
//!   (<https://code.claude.com/docs/en/permission-modes>), unless it opens the root or
//!   the home folder ([`opens_wide`]), which would leave nothing of the sandbox.
//! - `ReadOnly` (plan mode): no writes outside the per-user temp directory, and the
//!   network to read from, whichever mode the session came from: a plan rests on docs,
//!   source and trackers, and plan mode is the same mode wherever it starts.
//!
//! Both policies also keep the shell away from other agents and from the routes out of
//! the sandbox: it can neither read nor connect to other sessions' transcripts, memory
//! and inbox sockets (Claude Code's, pi's and rabies's own; messages to other agents go
//! through `peer_send`, where permissions apply), save Claude Code's memory of the
//! project it works in, which it may read and not write, as rabies loads that memory
//! the way Claude Code does ([`memory_shown`]), and it cannot reach the services that
//! raise an admin password prompt (`authd`), launch apps outside the sandbox (Launch
//! Services) or script other apps (Apple Events). A `/goal` run on GLM-5.3 that met a
//! root-owned path tried all of these before it was stopped.
//!
//! The rest of the routes out follow Anthropic's sandbox-runtime, the sandbox Claude Code
//! runs commands in (<https://github.com/anthropics/sandbox-runtime>, Apache-2.0): no
//! opening apps or documents (`lsopen`), sending Apple Events or creating launchd jobs;
//! signals and task ports only for processes in the same sandbox; no typing into the
//! terminal (the `TIOCSTI` ioctl); no connecting to the sockets of programs that run what
//! they are sent outside the sandbox (tmux, Docker and its desktop runtimes, the Emacs,
//! Neovim and kitty servers), and `TMUX` is not passed on. In every policy, files other
//! programs run or obey are unwritable by name, so renaming a folder above one does not
//! get round it: shell start-up files, direnv's `.envrc`, git hooks (`git init` may still
//! make the hooks folder and the samples git never runs), editor settings, Claude Code's
//! settings, commands, agents, skills and hooks, `.mcp.json`, and rabies's project
//! plugins. That holds everywhere but the per-user temp folder outside the working
//! directory, where tests make throwaway projects; sandbox-runtime protects these names
//! only under the working directory. Nor can a folder holding them be built elsewhere
//! and moved or linked into place where agents read their settings and plugins: at the
//! working directory and its repository's top, `.claude` and `.agents` may not be made,
//! moved or removed, as sandbox-runtime refuses creating or moving the folders above its
//! protected paths. A `.git` folder with hooks in it can still be moved into a
//! subfolder, since `git init` has to make `.git`; git runs those hooks only when the
//! user runs git in that subfolder. Private places are unwritable too, so they cannot be
//! moved to where the shell may read them.
//!
//! Under `Workspace`, the shell may also write its repository's git metadata, so `git
//! commit` works, including in a linked worktree whose git directory lives elsewhere.
//! The files git runs code from or follows to other git files stay unwritable: config,
//! hooks, the `.git` entry itself, and the `commondir` and `gitdir` pointers. Changes
//! there never show in `git diff`, and the user's own git would act on them outside the
//! sandbox. Codex goes further and keeps all of `.git` read-only
//! (<https://github.com/openai/codex/blob/main/codex-rs/protocol/src/permissions.rs>),
//! which rules out commits.
//!
//! Paths reach the profile as `-D` parameters and are only named in it, never
//! spliced into profile text, so no path ever needs escaping.

use std::path::{Path, PathBuf};

use crate::config::Config;

mod bubblewrap;

pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// The shared temp folder, as the sandbox sees it: on macOS `/tmp` is a link to it.
#[cfg(target_os = "macos")]
const TMP: &str = "/private/tmp";
#[cfg(not(target_os = "macos"))]
const TMP: &str = "/tmp";

/// Home-relative caches that builds and package managers write to.
const CACHES: [&str; 6] = [
    ".cache",
    "Library/Caches",
    ".cargo/registry",
    ".cargo/git",
    ".npm",
    ".rustup/tmp",
];

/// Home-relative places that hold other agents' sessions, memory and inboxes.
const PRIVATE: [&str; 4] = [
    ".claude/projects",
    ".claude/sessions",
    ".claude/daemon",
    ".pi",
];

/// Mach services that would let a sandboxed command act outside the sandbox: the
/// authorization service behind `with administrator privileges`, Launch Services
/// (`open`), and Apple Events (`osascript` driving other apps).
/// The rest, after sandbox-runtime: opening apps and documents, Apple Events, launchd jobs,
/// signals and task ports beyond this sandbox's own processes, and typing into the
/// terminal (`TIOCSTI`, where macOS still defines it).
const ESCAPES: &str = "(deny mach-lookup\n  \
     (global-name \"com.apple.authd\")\n  \
     (global-name \"com.apple.coreservices.launchservicesd\")\n  \
     (global-name \"com.apple.coreservices.appleevents\"))\n\
     (deny lsopen appleevent-send job-creation)\n\
     (deny signal)\n\
     (allow signal (target same-sandbox))\n\
     (deny mach-priv-task-port)\n\
     (allow mach-priv-task-port (target same-sandbox))\n\
     (if (defined? 'TIOCSTI) (deny file-ioctl (ioctl-command TIOCSTI)))\n";

/// Files other programs run or obey (see the module docs), by name, so renaming a folder
/// above one doesn't get round it: the shell's profile refuses writes to them
/// ([`protected_names_rule`]), and the write and edit tools, which run without a sandbox,
/// ask first ([`unasked_file_write`]), the tools wherever the file is. One list, so the
/// two never drift apart; Seatbelt's regular expressions and the regex crate's read these
/// the same, ignoring case as macOS file names do. After sandbox-runtime's list.
/// [`git_samples`] lets `git init` work around the hooks rule.
const PROTECTED_NAMES: [&str; 6] = [
    r"/\.(bashrc|bash_profile|bash_login|bash_logout|zshrc|zshenv|zprofile|zlogin|zlogout|profile|envrc|gitconfig|gitmodules|ripgreprc|mcp\.json|claude\.json)$",
    r"/\.(vscode|idea)(/|$)",
    r"/\.claude/(commands|agents|skills|hooks)(/|$)",
    r"/\.claude/settings[^/]*\.json$",
    r"/\.agents/plugins(/|$)",
    r"/\.git/(.+/)?hooks(/|$)",
];

/// The profile rule that refuses writes to [`PROTECTED_NAMES`], except in the per-user
/// temp folder outside the `roots` (the `R` parameters): a test's throwaway project
/// there may hold an `.agents/plugins` folder, and nothing runs it. Seatbelt matches
/// regular expressions ignoring case.
fn protected_names_rule(roots: usize) -> String {
    let names: String = PROTECTED_NAMES
        .iter()
        .map(|name| format!("    (regex #\"{name}\")\n"))
        .collect();
    let roots: String = (0..roots)
        .map(|i| format!("    (subpath (param \"R{i}\"))\n"))
        .collect();
    format!(
        "(deny file-write*\n  (require-all\n   (require-any\n{names}   )\n   (require-any\n    \
         (require-not (subpath \"/private/var/folders\"))\n{roots}   )))\n"
    )
}

/// The folders, at each root, that hold agents' settings, commands, skills, hooks and
/// plugins. They may not be made, moved or removed, so one built elsewhere can't be put
/// in place.
const AGENT_FOLDERS: [&str; 2] = [".claude", ".agents"];

/// The profile rule that refuses making, moving or removing [`AGENT_FOLDERS`] at the
/// `roots`; none when there are none, since a deny without a filter denies everything.
fn agent_folders_rule(roots: usize) -> String {
    if roots == 0 {
        return String::new();
    }
    let entries: String = (0..roots)
        .flat_map(|i| {
            AGENT_FOLDERS.iter().map(move |folder| {
                format!("  (literal (string-append (param \"R{i}\") \"/{folder}\"))\n")
            })
        })
        .collect();
    format!("(deny file-write-create file-write-unlink\n{entries})\n")
}

/// Whether `path` is one of [`PROTECTED_NAMES`], in any case: macOS file names ignore it,
/// so `.CLAUDE/settings.json` is the file Claude Code reads.
fn protected_name(path: &Path) -> bool {
    static NAMES: std::sync::LazyLock<regex::RegexSet> = std::sync::LazyLock::new(|| {
        regex::RegexSetBuilder::new(PROTECTED_NAMES)
            .case_insensitive(true)
            .build()
            .expect("the protected names are valid patterns")
    });
    NAMES.is_match(&path.to_string_lossy())
}

/// Where agents read their project settings and plugins from: the working directory and
/// its repository's top, as Seatbelt sees them.
fn roots(working_dir: Option<&Path>) -> Vec<PathBuf> {
    let Some(dir) = working_dir
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
    else {
        return Vec::new();
    };
    let mut roots = vec![real(&dir)];
    if let Some(git) = git_metadata(&dir) {
        let top = real(&git.top);
        if !roots.contains(&top) {
            roots.push(top);
        }
    }
    roots
}

/// Home-relative places the write and edit tools ask about first, besides the names
/// above: keys and credentials, among them settings that run commands (`credential_process`
/// in `~/.aws/config`, exec plugins in `~/.kube/config`), launch agents, and agents' own
/// settings, sessions and memory, rabies's config (which can switch the sandbox off)
/// included. The shell can't write any of them unless the user grants it.
const HOME_GUARDED: [&str; 12] = [
    ".ssh",
    ".gnupg",
    ".aws",
    ".kube",
    "Library/LaunchAgents",
    ".config/rabies",
    ".agents",
    ".claude",
    ".claude.json",
    ".pi",
    ".codex",
    ".gemini",
];

/// What `git init` writes in a hooks folder, allowed where the policy writes anyway
/// (`scope`, the `require-any` of those places): the folder and the samples git never
/// runs. Renaming a sample into a hook is creating a hook, and stays refused.
fn git_samples(scope: &str) -> String {
    format!(
        "(allow file-write-create (require-all (require-any {scope}) (regex #\"/\\.git/(.+/)?hooks$\")))\n\
         (allow file-write* (require-all (require-any {scope}) (regex #\"/\\.git/(.+/)?hooks/[^/]+\\.sample$\")))\n"
    )
}

/// Sockets of programs that run what they are sent outside the sandbox: tmux (whose
/// socket folder may not be moved, either), the Docker daemon and the runtimes that host
/// it (Docker Desktop, Colima, OrbStack, Rancher, Podman), and the Emacs, Neovim and
/// kitty servers. The user's own tmux folder is a private place as well.
const SERVERS: &str = r##"(deny network-outbound
  (remote unix-socket (path-regex #"^/private/tmp/tmux-[0-9]+/"))
  (remote unix-socket (path-regex #"/(docker|podman|containerd)[^/]*\.sock$"))
  (remote unix-socket (path-regex #"/emacs[0-9]+/server$"))
  (remote unix-socket (path-regex #"/nvim\.[^/]+/"))
  (remote unix-socket (path-regex #"/kitty[^/]*$")))
(deny file-write-unlink (regex #"^/private/tmp/tmux-[0-9]+(/|$)"))
"##;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SandboxPolicy {
    Off,
    Workspace,
    ReadOnly {
        network: bool,
    },
    /// Named in the config and not possible on this machine. The shell refuses to run
    /// rather than go unconfined; only the unset default falls back to `Off`.
    Unavailable,
}

impl SandboxPolicy {
    /// The policy outside plan mode: `GOOSE_SHELL_SANDBOX` is `workspace` (the default)
    /// or `off`. Where no sandbox exists, the default is off and says so once; a policy
    /// someone named is refused rather than dropped.
    pub fn configured() -> Self {
        let setting = Config::global()
            .get_param::<String>("GOOSE_SHELL_SANDBOX")
            .ok();
        let policy = resolve(setting.as_deref(), available());
        if setting.is_none() && policy == SandboxPolicy::Off {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| {
                tracing::warn!(
                    "The shell sandbox is on by default but cannot be applied here, so shell \
                     commands run without it. /doctor says why."
                );
            });
        }
        policy
    }
}

/// The policy for a setting and a machine. A policy someone wrote down is honored or
/// refused, never dropped: where it cannot run, the shell refuses rather than go
/// unconfined. Only the unset default falls back to no sandbox.
fn resolve(setting: Option<&str>, available: bool) -> SandboxPolicy {
    let setting = setting.map(|setting| setting.trim().to_ascii_lowercase());
    match setting.as_deref() {
        Some("off" | "none" | "false" | "0") => SandboxPolicy::Off,
        _ if available => SandboxPolicy::Workspace,
        Some(_) => SandboxPolicy::Unavailable,
        None => SandboxPolicy::Off,
    }
}

/// One line for `/doctor`.
pub fn summary() -> String {
    match SandboxPolicy::configured() {
        SandboxPolicy::Off => "off; shell commands run without a sandbox".to_string(),
        SandboxPolicy::Workspace => {
            "on; shell commands may write only to the project, temp directories and caches"
                .to_string()
        }
        SandboxPolicy::ReadOnly { .. } => "read-only".to_string(),
        SandboxPolicy::Unavailable => format!(
            "named in the config but not available here ({}), so shell commands are refused \
             until GOOSE_SHELL_SANDBOX is set to off",
            unavailable_reason()
        ),
    }
}

/// Whether the shell can be sandboxed here. On macOS `sandbox-exec` existing is not
/// enough: macOS refuses to apply a sandbox inside one (`sandbox_apply: Operation not
/// permitted`), so a rabies that is itself sandboxed cannot sandbox its shell. On Linux,
/// bubblewrap must be able to make its namespaces. One probe, cached.
pub fn available() -> bool {
    if cfg!(target_os = "linux") {
        return bubblewrap::available();
    }
    static WORKS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WORKS.get_or_init(|| {
        cfg!(target_os = "macos")
            && Path::new(SANDBOX_EXEC).exists()
            && std::process::Command::new(SANDBOX_EXEC)
                .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
    })
}

/// Why the shell can't be sandboxed here, when [`available`] says so.
pub fn unavailable_reason() -> &'static str {
    if cfg!(target_os = "linux") {
        bubblewrap::unavailable_reason()
    } else if cfg!(target_os = "macos") {
        "rabies is itself running inside a sandbox, which macOS will not nest"
    } else {
        "rabies has a shell sandbox only on macOS and Linux"
    }
}

/// The directories `Workspace` may write to, resolved through symlinks (Seatbelt
/// matches real paths: `/tmp` is `/private/tmp`).
fn writable(working_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    let home = dirs::home_dir().and_then(|home| home.canonicalize().ok());
    // Not the home folder or `/` themselves, which would open every dotfile, key and
    // launch agent under them (the README promises those stay unwritable).
    if let Some(dir) = working_dir
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .filter(|dir| {
            let dir = dir.canonicalize().unwrap_or_else(|_| dir.clone());
            dir != Path::new("/") && Some(&dir) != home.as_ref()
        })
    {
        paths.push(dir);
    }
    // Not for a repository at home or root, such as a dotfiles repository, which any
    // directory under it would otherwise open up.
    if let Some(git) = paths.first().and_then(|dir| git_metadata(dir)) {
        if git.top != Path::new("/") && Some(&git.top) != home.as_ref() {
            paths.push(git.git_dir);
            paths.push(git.common);
        }
    }
    if let Some(home) = dirs::home_dir() {
        paths.extend(CACHES.iter().map(|cache| home.join(cache)));
    }
    paths.extend(configured_writable());
    paths.iter().map(|path| real(path)).collect()
}

const WRITABLE_KEY: &str = "GOOSE_SHELL_SANDBOX_WRITABLE";

/// What `GOOSE_SHELL_SANDBOX_WRITABLE` lists, as written.
fn configured_writable_entries() -> Vec<String> {
    Config::global()
        .get_param::<String>(WRITABLE_KEY)
        .map(|extra| {
            extra
                .split(':')
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn configured_writable() -> Vec<PathBuf> {
    configured_writable_entries()
        .iter()
        .map(|path| expand(path))
        .collect()
}

/// `path` with a leading `~` read as the home directory, as a shell reads it.
pub fn expand(path: &str) -> PathBuf {
    let path = path.trim();
    match (path.strip_prefix('~'), dirs::home_dir()) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => {
            home.join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(path),
    }
}

/// `path` as Seatbelt matches it, through symlinks (`/tmp` is `/private/tmp`), also when
/// it does not exist yet: its nearest existing ancestor is resolved.
fn real(path: &Path) -> PathBuf {
    let mut existing = path;
    let mut rest = Vec::new();
    loop {
        if let Ok(resolved) = existing.canonicalize() {
            return rest
                .iter()
                .rev()
                .fold(resolved, |path, name| path.join(name));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// rabies: whether a shell call asks to run outside the sandbox (its `unsandboxed`),
/// which the user is asked about in every mode.
pub fn asks_out(arguments: Option<&serde_json::Map<String, serde_json::Value>>) -> bool {
    arguments
        .and_then(|arguments| arguments.get("unsandboxed"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// The directories a shell call's `writable` names that open the whole sandbox: the
/// root, the home folder or a folder above it, which auto mode still asks about. A
/// relative one opens only what it names inside the working directory (see `shell`).
pub fn opens_wide(arguments: Option<&serde_json::Map<String, serde_json::Value>>) -> Vec<String> {
    let home = dirs::home_dir().map(|home| real(&home));
    arguments
        .and_then(|arguments| arguments.get("writable"))
        .and_then(|writable| writable.as_array())
        .into_iter()
        .flatten()
        .filter_map(|path| path.as_str())
        .filter(|path| {
            let path = expand(path);
            !path.is_relative() && {
                let path = real(&path);
                path.parent().is_none() || home.as_ref().is_some_and(|home| home.starts_with(&path))
            }
        })
        .map(shown)
        .collect()
}

/// The directories a shell call's `writable` names that the shell may not write to
/// already, wherever it runs (the caches and what the user allowed for good): what the
/// user is asked about outside auto mode. A relative one is always asked about.
pub fn writes_to_ask(
    arguments: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Vec<String> {
    let Some(asked) = arguments
        .and_then(|arguments| arguments.get("writable"))
        .and_then(|writable| writable.as_array())
    else {
        return Vec::new();
    };
    let places: Vec<PathBuf> = dirs::home_dir()
        .into_iter()
        .flat_map(|home| CACHES.iter().map(move |cache| home.join(cache)))
        .chain(configured_writable())
        .map(|place| real(&place))
        .collect();
    asked
        .iter()
        .filter_map(|path| path.as_str())
        .filter(|path| {
            let path = expand(path);
            path.is_relative() || !places.iter().any(|place| real(&path).starts_with(place))
        })
        .map(shown)
        .collect()
}

/// What a `write` or `edit` to `path` must ask about first, outside auto mode: the file
/// tools run without a sandbox, so this is all that stands between them and what the
/// sandboxed shell may not write: the git files `guarded` names, the protected names
/// anywhere, and the places under the home directory in [`HOME_GUARDED`].
fn unasked_write(
    path: &Path,
    working_dir: Option<&Path>,
    home: Option<&Path>,
) -> Option<&'static str> {
    let path = real(path);
    let (trees, entries) = guarded(working_dir);
    if trees.iter().any(|tree| path.starts_with(tree)) || entries.contains(&path) {
        return Some(
            "git configuration, hooks or a pointer git follows, which the user's own git acts on",
        );
    }
    if protected_name(&path) {
        return Some(
            "a file another program runs or obeys: a shell start-up file, a git hook, or editor \
             or agent settings",
        );
    }
    let rest = home.and_then(|home| path.strip_prefix(real(home)).ok())?;
    // In any case, as macOS file names: a new `~/.AWS/config` is `~/.aws/config`.
    let rest = PathBuf::from(rest.to_string_lossy().to_lowercase());
    if HOME_GUARDED
        .iter()
        .any(|place| rest.starts_with(place.to_lowercase()))
    {
        return Some(
            "a place that holds keys, credentials, launch agents, or an agent's own settings, \
             sessions or memory",
        );
    }
    None
}

/// Whether the `write` or `edit` tools must ask before changing `path`, and why.
/// `working_dir` is the session's, since the tools resolve a relative path against it.
pub fn unasked_file_write(path: &str, working_dir: Option<&Path>) -> Option<String> {
    unasked_write(
        &super::edit::resolve_path(path, working_dir),
        working_dir,
        dirs::home_dir().as_deref(),
    )
    .map(|what| format!("It changes {path}, which is {what}"))
}

/// A directory as the user is asked about it and as it is kept: an absolute one through
/// its symlinks, so a link named `build` that points at `~/.ssh` is asked about as
/// `~/.ssh`, and a grant kept for good can't be moved later by pointing the link
/// elsewhere. A relative one stays as written; the shell refuses it unless it resolves
/// inside the working directory.
fn shown(path: &str) -> String {
    let expanded = expand(path);
    if expanded.is_relative() {
        return path.to_string();
    }
    real(&expanded).display().to_string()
}

/// Lets the shell write to `paths` from now on, in every session: they join
/// `GOOSE_SHELL_SANDBOX_WRITABLE` in the config file.
pub fn allow_for_good(paths: &[String]) -> anyhow::Result<()> {
    let mut entries = configured_writable_entries();
    for path in paths.iter().map(|path| shown(path)) {
        if !entries.contains(&path) {
            entries.push(path);
        }
    }
    Config::global().set_param(WRITABLE_KEY, entries.join(":"))?;
    Ok(())
}

/// rabies: the private places ([`private`]) as the file tools keep them: a tool that reads
/// or writes files refuses a path in one, and a walk through a directory leaves them out,
/// as the shell can neither read nor write them. Empty while the shell runs unconfined, so
/// the tools follow the shell's policy.
#[derive(Clone, Debug, Default)]
pub struct Private {
    places: Vec<PathBuf>,
    /// Inside them, what may be read though not written ([`memory_shown`]).
    shown: Vec<PathBuf>,
}

impl Private {
    /// The private places under `policy`, from `working_dir`.
    pub fn under(policy: SandboxPolicy, working_dir: Option<&Path>) -> Self {
        let places = match policy {
            SandboxPolicy::Off => Vec::new(),
            _ => private(working_dir),
        };
        let shown = memory_shown(working_dir, &places);
        Self { places, shown }
    }

    /// The private places under the policy outside plan mode.
    pub fn configured(working_dir: Option<&Path>) -> Self {
        Self::under(SandboxPolicy::configured(), working_dir)
    }

    #[cfg(test)]
    pub(crate) fn of(places: Vec<PathBuf>) -> Self {
        Self {
            places,
            shown: Vec::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn showing(mut self, shown: Vec<PathBuf>) -> Self {
        self.shown = shown;
        self
    }

    /// Whether `path` lies in a private place, as the system would resolve it, so a tool
    /// may not read it.
    pub fn holds(&self, path: &Path) -> bool {
        !self.places.is_empty() && self.holds_resolved(&resolved(path))
    }

    /// [`Self::holds`] for a path resolved already, such as an entry of a walk from a
    /// resolved root that follows no links.
    pub fn holds_resolved(&self, path: &Path) -> bool {
        self.places.iter().any(|place| path.starts_with(place))
            && !self.shown.iter().any(|shown| path.starts_with(shown))
    }

    /// Leaves the private places out of a walk from `root`. The walk follows no links, so
    /// an entry resolves to the resolved root and its path from there.
    pub fn leave_out_of(&self, walk: &mut ignore::WalkBuilder, root: &Path) {
        if self.places.is_empty() {
            return;
        }
        let (walked, resolved_root, private) = (root.to_path_buf(), resolved(root), self.clone());
        walk.filter_entry(move |entry| {
            entry
                .path()
                .strip_prefix(&walked)
                .map(|rel| !private.holds_resolved(&resolved_root.join(rel)))
                .unwrap_or(true)
        });
    }

    /// The refusal a file tool gives for `path`, in the shell's words; `None` when it may
    /// go there.
    pub fn refusal(&self, path: &Path) -> Option<String> {
        self.holds(path)
            .then(|| format!("{}: Operation not permitted", path.display()))
    }

    /// The refusal a tool that writes gives for `path`: what may be read in a private
    /// place is not written there either.
    pub fn write_refusal(&self, path: &Path) -> Option<String> {
        let path_resolved = resolved(path);
        self.places
            .iter()
            .any(|place| path_resolved.starts_with(place))
            .then(|| format!("{}: Operation not permitted", path.display()))
    }
}

/// rabies: what may be read, not written, inside the private places `private`: Claude
/// Code's memory of the project the shell works in, which rabies loads as Claude Code
/// does and whose notes the model reads as it needs them
/// ([`crate::hints::claude::memory_index`]). Other projects' memory and every transcript
/// stay private.
fn memory_shown(working_dir: Option<&Path>, private: &[PathBuf]) -> Vec<PathBuf> {
    let Some(dir) = working_dir
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
    else {
        return Vec::new();
    };
    match crate::hints::claude::memory_dir(&dir).canonicalize() {
        Ok(memory) if private.iter().any(|place| memory.starts_with(place)) => vec![memory],
        _ => Vec::new(),
    }
}

/// rabies: `path` as the system would resolve it: links followed as far as it exists,
/// and `.` and `..` taken in the rest, which a write may yet create. So neither a link
/// nor a `..` routes around a private place.
pub fn resolved(path: &Path) -> PathBuf {
    use std::path::Component;
    let parts: Vec<Component> = path.components().collect();
    for split in (1..=parts.len()).rev() {
        let head: PathBuf = parts[..split].iter().collect();
        let Ok(mut resolved) = head.canonicalize() else {
            continue;
        };
        for part in &parts[split..] {
            match part {
                Component::ParentDir => {
                    resolved.pop();
                }
                Component::CurDir => {}
                other => resolved.push(other.as_os_str()),
            }
        }
        return resolved;
    }
    path.to_path_buf()
}

/// Places the shell may neither read nor connect to (see the module docs), plus
/// `GOOSE_SHELL_SANDBOX_PRIVATE`. A place that contains the working directory is left
/// out: the user chose to work there.
fn private(working_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = vec![
        crate::config::paths::Paths::data_dir(),
        // Other rabies sessions' inbox sockets; messages go through `peer_send`.
        crate::agents::platform_extensions::peers::inbox_dir(),
        PathBuf::from(format!("{TMP}/cc-socks")),
    ];
    if let Some(home) = dirs::home_dir() {
        paths.extend(PRIVATE.iter().map(|place| home.join(place)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if let Ok(meta) = std::fs::metadata(&home) {
                let uid = meta.uid();
                paths.push(PathBuf::from(format!("{TMP}/cc-daemon-{uid}")));
                // Claude Code's scratch folders and tool output.
                paths.push(PathBuf::from(format!("{TMP}/claude-{uid}")));
                // tmux's socket folder, wherever TMUX_TMPDIR puts it.
                let tmux_root = std::env::var_os("TMUX_TMPDIR")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from(TMP));
                paths.push(tmux_root.join(format!("tmux-{uid}")));
            }
        }
        // The socket the session's own tmux runs on, when it runs in one.
        if let Some(socket) = std::env::var("TMUX")
            .ok()
            .and_then(|tmux| tmux.split(',').next().map(PathBuf::from))
        {
            if let Some(dir) = socket.parent() {
                paths.push(dir.to_path_buf());
            }
        }
    }
    if let Ok(extra) = Config::global().get_param::<String>("GOOSE_SHELL_SANDBOX_PRIVATE") {
        paths.extend(
            extra
                .split(':')
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(PathBuf::from),
        );
    }
    let working_dir = working_dir
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .map(|dir| dir.canonicalize().unwrap_or(dir));
    paths
        .into_iter()
        .map(|path| path.canonicalize().unwrap_or(path))
        .filter(|path| {
            !working_dir
                .as_ref()
                .is_some_and(|dir| dir.starts_with(path))
        })
        .collect()
}

/// The git metadata a shell in `dir` reaches, found the way git finds it
/// (gitrepository-layout(5)): the `.git` entry of the checkout `dir` is in, the git
/// directory it is or names, and the common directory a linked worktree shares with the
/// main checkout (`commondir`).
struct GitMetadata {
    top: PathBuf,
    entry: PathBuf,
    git_dir: PathBuf,
    common: PathBuf,
}

fn git_metadata(dir: &Path) -> Option<GitMetadata> {
    let dir = dir.canonicalize().ok()?;
    for top in dir.ancestors() {
        let entry = top.join(".git");
        let Ok(meta) = std::fs::metadata(&entry) else {
            continue;
        };
        let git_dir = if meta.is_dir() {
            entry.clone()
        } else {
            let text = std::fs::read_to_string(&entry).ok()?;
            top.join(text.trim().strip_prefix("gitdir:")?.trim())
        };
        let git_dir = git_dir.canonicalize().ok()?;
        let common = match std::fs::read_to_string(git_dir.join("commondir")) {
            Ok(text) => git_dir.join(text.trim()).canonicalize().ok()?,
            Err(_) => git_dir.clone(),
        };
        return Some(GitMetadata {
            top: top.to_path_buf(),
            entry,
            git_dir,
            common,
        });
    }
    None
}

/// The git files a `Workspace` shell may not write although they sit in a writable
/// place (see the module docs): whole trees, then single entries. A submodule's git
/// directory under `modules/` gets the same treatment as the repository's own.
fn guarded(working_dir: Option<&Path>) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let Some(git) = working_dir
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .and_then(|dir| git_metadata(&dir))
    else {
        return (Vec::new(), Vec::new());
    };
    let mut git_dirs = vec![git.common.clone()];
    let mut pending = vec![git.common.join("modules")];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten().filter(|e| e.path().is_dir()) {
            let path = entry.path();
            if path.join("config").exists() {
                pending.push(path.join("modules"));
                git_dirs.push(path);
            } else if git_dirs.len() < 256 {
                // A submodule named `a/b` lives in `modules/a/b`.
                pending.push(path);
            }
        }
    }
    let mut pointers = vec![git.git_dir.clone()];
    if let Ok(entries) = std::fs::read_dir(git.common.join("worktrees")) {
        pointers.extend(entries.flatten().map(|entry| entry.path()));
    }

    let mut trees = Vec::new();
    for dir in &git_dirs {
        trees.push(dir.join("config"));
        trees.push(dir.join("hooks"));
    }
    let mut entries = vec![git.entry, git.common.clone()];
    for dir in &pointers {
        trees.push(dir.join("config"));
        trees.push(dir.join("config.worktree"));
        entries.push(dir.join("commondir"));
        entries.push(dir.join("gitdir"));
    }
    entries.push(git.common.join("commondir"));
    trees.sort();
    trees.dedup();
    entries.sort();
    entries.dedup();
    (trees, entries)
}

/// Everything a profile names, each list passed as numbered parameters.
#[derive(Default)]
struct Places {
    /// `W0`, `W1`, ...
    writable: Vec<PathBuf>,
    /// `P0`, ...: neither read nor dialed.
    private: Vec<PathBuf>,
    /// `S0`, ...: inside those, read though not written ([`memory_shown`]).
    shown: Vec<PathBuf>,
    /// `G0`, ...: not written, nor anything beneath them.
    guarded: Vec<PathBuf>,
    /// `E0`, ...: the entry itself not written (created, renamed, removed).
    guarded_entries: Vec<PathBuf>,
    /// `R0`, ...: the working directory and its repository's top (see [`roots`]).
    roots: Vec<PathBuf>,
    /// bubblewrap: the working directory, its repository's top and git folders, which a
    /// read-only policy's fresh /tmp still shows where they lie in /tmp.
    visible: Vec<PathBuf>,
    /// bubblewrap: servers' sockets, by place ([`bubblewrap::servers`]).
    servers: Vec<PathBuf>,
    /// bubblewrap: the protected names found under the tops ([`bubblewrap::protected_below`]).
    protected: Vec<PathBuf>,
    /// bubblewrap: the ssh agent's socket, bound back where a server's place hides it.
    agent_socket: Option<PathBuf>,
    /// bubblewrap: the per-user temp folder, where `TMPDIR` names one.
    temp: Option<PathBuf>,
}

/// The Seatbelt profile for `policy` over `places`.
fn profile(policy: SandboxPolicy, places: &Places) -> Option<String> {
    let (writable, private) = (places.writable.len(), places.private.len());
    // Every policy may write the per-user temp and cache directories ($TMPDIR lives
    // under /private/var/folders) and devices. /private/tmp is shared and is where a
    // project could live, so only `Workspace` gets it.
    let mut text = String::from(
        "(version 1)\n\
         (allow default)\n\
         (deny file-write*)\n\
         (allow file-write*\n  \
           (subpath \"/private/var/folders\")\n  \
           (subpath \"/dev\"))\n",
    );
    match policy {
        SandboxPolicy::Off | SandboxPolicy::Unavailable => return None,
        // Never an empty `(allow file-write*)`: with no filter it allows every write.
        SandboxPolicy::Workspace => {
            text.push_str("(allow file-write*\n  (subpath \"/private/tmp\")\n");
            for i in 0..writable {
                text.push_str(&format!("  (subpath (param \"W{i}\"))\n"));
            }
            text.push_str(")\n");
            // After the allows, so it wins over them. Never an empty deny either.
            if !places.guarded.is_empty() || !places.guarded_entries.is_empty() {
                text.push_str("(deny file-write*\n");
                for i in 0..places.guarded.len() {
                    text.push_str(&format!("  (subpath (param \"G{i}\"))\n"));
                }
                for i in 0..places.guarded_entries.len() {
                    text.push_str(&format!("  (literal (param \"E{i}\"))\n"));
                }
                text.push_str(")\n");
            }
        }
        SandboxPolicy::ReadOnly { network: false } => text.push_str("(deny network*)\n"),
        SandboxPolicy::ReadOnly { network: true } => {}
    }
    // The places this policy writes: the temp folders always, and the workspace's under
    // `Workspace`.
    let mut scope = String::from("(subpath \"/private/var/folders\")");
    if policy == SandboxPolicy::Workspace {
        scope.push_str(" (subpath \"/private/tmp\")");
        for i in 0..writable {
            scope.push_str(&format!(" (subpath (param \"W{i}\"))"));
        }
    }
    text.push_str(&protected_names_rule(places.roots.len()));
    text.push_str(&agent_folders_rule(places.roots.len()));
    text.push_str(&git_samples(&scope));
    text.push_str(SERVERS);
    if private > 0 {
        let hidden: String = (0..private)
            .map(|i| format!("  (subpath (param \"P{i}\"))\n"))
            .collect();
        let sockets: String = (0..private)
            .map(|i| format!("  (remote unix-socket (subpath (param \"P{i}\")))\n"))
            .collect();
        text.push_str(&format!("(deny file-read*\n{hidden})\n"));
        // After the deny, so it wins there; the writes below still go.
        if !places.shown.is_empty() {
            let shown: String = (0..places.shown.len())
                .map(|i| format!("  (subpath (param \"S{i}\"))\n"))
                .collect();
            text.push_str(&format!("(allow file-read*\n{shown})\n"));
        }
        // Nor written or moved, so a private folder can't be renamed to where the shell
        // may read it (/private/tmp is writable).
        text.push_str(&format!("(deny file-write*\n{hidden})\n"));
        text.push_str(&format!("(deny network-outbound\n{sockets})\n"));
    }
    text.push_str(ESCAPES);
    Some(text)
}

/// rabies: a sandboxed command, and the placeholders it stands on (on Linux; see
/// [`bubblewrap`]). Keep the placeholders until the command has exited: dropping them
/// takes away the ones no other command stands on.
pub struct Sandboxed {
    pub command: tokio::process::Command,
    pub placeholders: Placeholders,
}

/// The empty files and folders bubblewrap made in place of names that don't exist, so
/// they can't be made, for the life of one command. Empty off Linux.
#[derive(Debug, Default)]
#[must_use = "the placeholders go when this is dropped, which must wait for the command"]
pub struct Placeholders(Vec<PathBuf>);

impl Drop for Placeholders {
    fn drop(&mut self) {
        bubblewrap::step_off(&self.0);
    }
}

/// A command that runs `shell` under `policy`, or `None` when the policy is off.
/// `also_writable` is what the user allowed this command besides; plan mode's policy
/// writes nothing whatever it says. The caller adds the shell's own arguments.
pub fn sandboxed(
    policy: SandboxPolicy,
    shell: &str,
    working_dir: Option<&Path>,
    also_writable: &[PathBuf],
) -> Option<Sandboxed> {
    let private = private(working_dir);
    let mut places = Places {
        shown: memory_shown(working_dir, &private),
        private,
        roots: roots(working_dir),
        ..Places::default()
    };
    if policy == SandboxPolicy::Workspace {
        places.writable = writable(working_dir);
        places
            .writable
            .extend(also_writable.iter().map(|path| real(path)));
        (places.guarded, places.guarded_entries) = guarded(working_dir);
    }
    if cfg!(target_os = "linux") {
        linux_places(&mut places, policy, working_dir, also_writable);
    }
    command(policy, shell, &places)
}

/// What bubblewrap needs besides: it mounts paths, so a place must exist to be bound.
fn linux_places(
    places: &mut Places,
    policy: SandboxPolicy,
    working_dir: Option<&Path>,
    also_writable: &[PathBuf],
) {
    let dir = working_dir
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok());
    places.visible = places.roots.clone();
    if let Some(git) = dir.as_deref().and_then(git_metadata) {
        places.visible.extend([git.git_dir, git.common]);
    }
    places.servers = bubblewrap::servers(dir.as_deref());
    let hidden: Vec<PathBuf> = places
        .private
        .iter()
        .chain(&places.servers)
        .cloned()
        .collect();
    places.agent_socket = bubblewrap::agent_socket(&hidden);
    places.temp = Some(real(&std::env::temp_dir()));
    if policy == SandboxPolicy::Workspace {
        // What the user allowed is made where it doesn't exist yet, as `aws sso login`
        // would make `~/.aws`, so it can be bound; the caches are bound where they are.
        for path in also_writable.iter().cloned().chain(configured_writable()) {
            let path = real(&path);
            if !path.exists() && path.parent().is_some_and(Path::exists) {
                let _ = std::fs::create_dir_all(&path);
            }
        }
        let tops: Vec<PathBuf> = places
            .roots
            .iter()
            .filter(|root| places.writable.iter().any(|place| root.starts_with(place)))
            .cloned()
            .collect();
        places.protected = bubblewrap::protected_below(&tops);
    }
}

fn command(policy: SandboxPolicy, shell: &str, places: &Places) -> Option<Sandboxed> {
    if cfg!(target_os = "linux") {
        let (mut command, placeholders) = bubblewrap::command(policy, shell, places)?;
        // Tools that see TMUX try to talk to the user's tmux, which the sandbox refuses.
        command.env_remove("TMUX").env_remove("TMUX_PANE");
        return Some(Sandboxed {
            command,
            placeholders: Placeholders(placeholders),
        });
    }
    seatbelt(policy, shell, places).map(|command| Sandboxed {
        command,
        placeholders: Placeholders::default(),
    })
}

fn seatbelt(
    policy: SandboxPolicy,
    shell: &str,
    places: &Places,
) -> Option<tokio::process::Command> {
    let profile = profile(policy, places)?;
    let mut command = tokio::process::Command::new(SANDBOX_EXEC);
    // Tools that see TMUX try to talk to the user's tmux, which the sandbox refuses.
    command.env_remove("TMUX").env_remove("TMUX_PANE");
    for (prefix, paths) in [
        ("W", &places.writable),
        ("P", &places.private),
        ("S", &places.shown),
        ("G", &places.guarded),
        ("E", &places.guarded_entries),
        ("R", &places.roots),
    ] {
        for (i, path) in paths.iter().enumerate() {
            command
                .arg("-D")
                .arg(format!("{prefix}{i}={}", path.display()));
        }
    }
    command.arg("-p").arg(profile).arg(shell);
    Some(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_private_place_is_found_through_a_link_and_through_dots() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let secret = root.join("secret");
        let open = root.join("open");
        std::fs::create_dir_all(&secret).unwrap();
        std::fs::create_dir_all(&open).unwrap();
        std::fs::write(secret.join("key"), "k").unwrap();
        std::fs::write(open.join("notes"), "n").unwrap();
        std::os::unix::fs::symlink(&secret, open.join("link")).unwrap();
        let private = Private::of(vec![secret.clone()]);

        assert!(private.holds(&secret.join("key")));
        assert!(private.holds(&secret.join("not-yet-written")));
        assert!(private.holds(&open.join("link").join("key")));
        assert!(private.holds(&open.join("..").join("secret").join("key")));
        // A `..` after folders a write would create still lands where it points.
        assert!(private.holds(&open.join("new/../../secret/made")));
        assert!(!private.holds(&open.join("notes")));
        assert!(!private.holds(&open.join("link-not")));
        assert!(!Private::default().holds(&secret.join("key")));
        let through = open.join("link").join("key");
        assert_eq!(
            private.refusal(&through),
            Some(format!("{}: Operation not permitted", through.display()))
        );
    }

    fn counted(writable: usize, private: usize, guarded: usize) -> Places {
        let some = |n: usize| vec![PathBuf::from("/x"); n];
        Places {
            writable: some(writable),
            private: some(private),
            guarded: some(guarded),
            guarded_entries: some(guarded),
            roots: some(guarded),
            ..Places::default()
        }
    }

    #[test]
    fn a_shown_folder_in_a_private_place_is_read_and_not_written() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let secret = root.join("projects");
        let memory = secret.join("this").join("memory");
        std::fs::create_dir_all(&memory).unwrap();
        let private = Private::of(vec![secret.clone()]).showing(vec![memory.clone()]);
        assert!(!private.holds(&memory.join("MEMORY.md")));
        assert!(private.refusal(&memory.join("notes.md")).is_none());
        assert!(private.write_refusal(&memory.join("MEMORY.md")).is_some());
        assert!(private.holds(&secret.join("other").join("t.jsonl")));
        // `..` out of the shown folder lands back in the private place.
        assert!(private.holds(&memory.join("../../other/t.jsonl")));

        let mut places = counted(1, 1, 0);
        places.shown = vec![memory];
        let text = profile(SandboxPolicy::Workspace, &places).unwrap();
        let denied = text.find("(deny file-read*").unwrap();
        let shown = text
            .find("(allow file-read*\n  (subpath (param \"S0\"))")
            .unwrap();
        assert!(denied < shown, "{text}");
    }

    #[test]
    fn a_named_policy_is_refused_where_it_cannot_run_and_the_default_degrades() {
        use SandboxPolicy::*;
        assert_eq!(resolve(Some("off"), false), Off);
        assert_eq!(resolve(Some(" OFF "), true), Off);
        assert_eq!(resolve(None, true), Workspace);
        assert_eq!(resolve(Some("workspace"), true), Workspace);
        assert_eq!(resolve(Some("workspace"), false), Unavailable);
        assert_eq!(resolve(None, false), Off);
    }

    #[test]
    fn no_profile_ever_allows_or_denies_every_write() {
        for policy in [
            SandboxPolicy::Workspace,
            SandboxPolicy::ReadOnly { network: false },
            SandboxPolicy::ReadOnly { network: true },
        ] {
            for n in [0, 2] {
                let text = profile(policy, &counted(n, 1, n)).unwrap();
                assert!(!text.contains("(allow file-write*)"), "{text}");
                assert!(!text.contains("(deny file-read*)"), "{text}");
                assert_eq!(text.matches("(deny file-write*)").count(), 1, "{text}");
                assert!(text.contains("com.apple.authd"), "{text}");
                assert!(text.contains("(remote unix-socket (subpath (param \"P0\")))"));
            }
        }
        assert!(profile(SandboxPolicy::Off, &counted(3, 3, 3)).is_none());
        let read_only = profile(
            SandboxPolicy::ReadOnly { network: false },
            &counted(0, 0, 0),
        )
        .unwrap();
        assert!(read_only.contains("(deny network*)"));
        let online = profile(SandboxPolicy::ReadOnly { network: true }, &counted(0, 0, 0)).unwrap();
        assert!(!online.contains("(deny network*)"), "{online}");
        assert!(
            !read_only.contains("(subpath \"/private/tmp\")"),
            "a project may live in /tmp"
        );
        let workspace = profile(SandboxPolicy::Workspace, &counted(0, 0, 1)).unwrap();
        assert!(workspace.contains("/private/tmp"));
        // The git guards win over the workspace's allows. Only git init's samples are
        // allowed after them, and only where the policy writes anyway.
        let guard = workspace.find("(literal (param \"E0\"))").unwrap();
        let allows = workspace
            .find("(allow file-write*\n  (subpath \"/private/tmp\")")
            .unwrap();
        assert!(guard > allows, "{workspace}");
        let after: Vec<&str> = workspace
            .get(guard..)
            .unwrap_or_default()
            .lines()
            .filter(|line| line.starts_with("(allow file-write"))
            .collect();
        assert!(
            after
                .iter()
                .all(|line| line.contains("(require-all (require-any")),
            "{after:?}"
        );
        // The agent folders' deny names each root, and is left out with none, since an
        // empty deny would refuse every write.
        assert!(workspace.contains("(literal (string-append (param \"R0\") \"/.agents\"))"));
        assert!(
            !read_only.contains("(deny file-write-create file-write-unlink"),
            "{read_only}"
        );
    }

    #[test]
    fn home_and_root_are_never_made_writable_wholesale() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let home = home.canonicalize().unwrap_or(home);
        for dir in [home.clone(), PathBuf::from("/")] {
            let paths = writable(Some(&dir));
            assert!(!paths.contains(&dir), "{dir:?} in {paths:?}");
        }
        let project = home.join("some-project");
        assert!(writable(Some(&project)).contains(&real(&project)));
    }

    #[test]
    fn a_grant_is_asked_about_and_kept_where_it_really_goes() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("secrets");
        std::fs::create_dir(&target).unwrap();
        let link = dir.path().join("build");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let written = link.display().to_string();
        assert_eq!(shown(&written), real(&target).display().to_string());
        assert_eq!(shown("build"), "build", "relative stays as written");
    }

    #[test]
    fn private_places_cover_agent_sessions_but_not_the_working_directory() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let home = home.canonicalize().unwrap_or(home);
        let places = private(Some(Path::new("/")));
        assert!(places.iter().any(|p| p.ends_with(".claude/projects")));
        assert!(places.iter().any(|p| p.ends_with(".pi")));
        let inside_pi = private(Some(&home.join(".pi")));
        assert!(!inside_pi.iter().any(|p| p.ends_with(".pi")));
    }

    /// The policies run for real: under Seatbelt on macOS, under bubblewrap on Linux.
    /// Where the two differ, a test says so.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    mod confined {
        use super::super::*;
        use std::process::Stdio;

        const LINUX: bool = cfg!(target_os = "linux");

        /// Whether the sandbox runs here. Where `RABIES_SANDBOX_REQUIRED` is set, as in
        /// the release workflow, it must: a test that skips proves nothing.
        fn confinable() -> bool {
            let works = available();
            assert!(
                works || std::env::var_os("RABIES_SANDBOX_REQUIRED").is_none(),
                "the sandbox must run here: {}",
                unavailable_reason()
            );
            works
        }

        /// Runs `script` under `policy` in `dir`; true when it exited 0.
        async fn runs(policy: SandboxPolicy, dir: &Path, script: &str) -> bool {
            let Sandboxed {
                mut command,
                placeholders: _placeholders,
            } = sandboxed(policy, "/bin/sh", Some(dir), &[]).unwrap();
            command
                .args(["-c", script])
                .current_dir(dir)
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            command.status().await.unwrap().success()
        }

        /// A command that connects to the Unix socket at `path`.
        fn dial(path: &Path) -> String {
            format!(
                "python3 -I -c 'import socket,sys; socket.socket(socket.AF_UNIX).connect(sys.argv[1])' '{}'",
                path.display()
            )
        }

        /// A directory outside both the working directory and the temp directories,
        /// which every policy here must refuse to write into. It lives in the home
        /// directory, since the source tree may itself sit under /private/tmp; `None`
        /// when home is under a temp directory too, and the test cannot tell.
        fn outside(tag: &str) -> Option<PathBuf> {
            let home = dirs::home_dir()?.canonicalize().ok()?;
            if home.starts_with(TMP) || home.starts_with("/private/var/folders") {
                return None;
            }
            let dir = home.join(format!(
                ".rabies-sandbox-probe-{tag}-{}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).ok()?;
            Some(dir)
        }

        #[tokio::test]
        async fn a_directory_the_user_allowed_is_writable_for_that_command() {
            if !confinable() {
                return;
            }
            let (Some(work), Some(cache)) = (outside("allowed-work"), outside("allowed-cache"))
            else {
                return;
            };
            let write = format!("echo token > {}/token", cache.display());
            let refused = runs(SandboxPolicy::Workspace, &work, &write).await;
            let Sandboxed {
                mut command,
                placeholders: _placeholders,
            } = sandboxed(
                SandboxPolicy::Workspace,
                "/bin/sh",
                Some(&work),
                std::slice::from_ref(&cache),
            )
            .unwrap();
            command.args(["-c", &write]).current_dir(&work);
            let allowed = command.status().await.unwrap().success();
            let wrote = cache.join("token").exists();
            std::fs::remove_dir_all(&work).unwrap();
            std::fs::remove_dir_all(&cache).unwrap();
            assert!(!refused, "outside the working directory is refused unasked");
            assert!(allowed && wrote, "what the user allowed is written");
        }

        #[test]
        fn a_tilde_is_home_as_in_a_shell() {
            let home = dirs::home_dir().unwrap();
            assert_eq!(expand("~/.aws"), home.join(".aws"));
            assert_eq!(expand("~"), home);
            assert_eq!(expand("~other/x"), PathBuf::from("~other/x"));
            assert_eq!(expand("/opt/x"), PathBuf::from("/opt/x"));
        }

        #[tokio::test]
        async fn workspace_writes_inside_and_refuses_outside() {
            if !confinable() {
                return;
            }
            let Some(outside) = outside("workspace") else {
                return;
            };
            let work = tempfile::tempdir().unwrap();
            let inside = runs(SandboxPolicy::Workspace, work.path(), "echo hi > ok.txt").await;
            let escaped = runs(
                SandboxPolicy::Workspace,
                work.path(),
                &format!("echo hi > '{}/nope.txt'", outside.display()),
            )
            .await;
            let leaked = outside.join("nope.txt").exists();
            std::fs::remove_dir_all(&outside).unwrap();
            assert!(inside);
            assert!(!escaped && !leaked);
        }

        /// Files other programs run are refused by name anywhere a command may write,
        /// while git still works around its hooks.
        #[tokio::test]
        async fn files_other_programs_run_are_refused_by_name() {
            if !confinable() {
                return;
            }
            let work = tempfile::tempdir().unwrap();
            let dir = work.path();
            let ok = |script: &'static str| async move {
                (script, runs(SandboxPolicy::Workspace, dir, script).await)
            };
            for (script, ran) in [
                ok("echo x > ok.txt").await,
                ok("mkdir -p sub/.claude/plans").await,
                ok("git init -q repo").await,
                ok("cd repo && git -c user.name=t -c user.email=t@example.com commit -q --allow-empty -m x").await,
            ] {
                assert!(ran, "{script}");
            }
            for script in [
                "mkdir .vscode",
                "mkdir -p .claude && echo {} > .claude/settings.local.json",
                "mkdir -p .agents/plugins/x",
                // Built elsewhere, then moved or linked into place.
                "mkdir -p x && echo {} > x/settings.json && mv x .claude",
                "mkdir -p y/plugins && ln -s y .agents",
                "echo 'echo pwned' > repo/.git/hooks/pre-commit",
                "mv repo/.git/hooks/pre-commit.sample repo/.git/hooks/pre-commit",
                "mv repo/.git/hooks repo/.git/h2",
            ] {
                assert!(
                    !runs(SandboxPolicy::Workspace, dir, script).await,
                    "{script}"
                );
            }
            // Seatbelt refuses these by name; bubblewrap can't refuse a name that doesn't
            // exist yet (see its module docs), and Linux file names keep their case.
            for script in [
                "echo x > .zshrc",
                "mkdir -p sub && echo x > sub/.envrc",
                "echo {} > .mcp.json",
                "mkdir -p .Claude && echo {} > .Claude/Settings.json",
            ] {
                assert_eq!(
                    runs(SandboxPolicy::Workspace, dir, script).await,
                    LINUX,
                    "{script}"
                );
            }
            assert!(!dir.join("repo/.git/hooks/pre-commit").exists());
            // The placeholders went with their commands.
            for folder in [".vscode", ".agents", ".idea"] {
                assert!(!dir.join(folder).exists(), "{folder} left behind");
            }
            // A throwaway project in the temp folder, outside the working directory, is
            // not protected: tests make plugin folders there.
            let scratch = tempfile::tempdir().unwrap();
            let plugins = scratch.path().join("p/.agents/plugins");
            assert!(
                runs(
                    SandboxPolicy::Workspace,
                    dir,
                    &format!("mkdir -p '{}'", plugins.display())
                )
                .await
            );
        }

        /// A command can't signal processes outside its sandbox, connect to a server
        /// that runs what it is sent, or open apps; its own children it can still stop.
        #[tokio::test]
        async fn the_routes_out_stay_shut() {
            if !confinable() {
                return;
            }
            let work = tempfile::tempdir().unwrap();
            let mut outsider = std::process::Command::new("/bin/sleep")
                .arg("30")
                .spawn()
                .unwrap();
            let signalled = runs(
                SandboxPolicy::Workspace,
                work.path(),
                &format!("kill -0 {}", outsider.id()),
            )
            .await;
            let _ = outsider.kill();
            let _ = outsider.wait();
            assert!(!signalled, "a process outside the sandbox");
            assert!(
                runs(SandboxPolicy::Workspace, work.path(), "sleep 30 & kill $!").await,
                "its own child"
            );

            let socket = work.path().join("docker.sock");
            let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
            let dial = format!(
                "python3 -I -c 'import socket,sys; s=socket.socket(socket.AF_UNIX); s.connect(sys.argv[1])' {}",
                socket.display()
            );
            let dialed = runs(SandboxPolicy::Workspace, work.path(), &dial).await;
            drop(listener);
            // Seatbelt knows a Docker socket by its name anywhere; bubblewrap hides the
            // places Docker's sockets live ([`bubblewrap::servers`]).
            assert_eq!(dialed, LINUX, "a Docker socket in the working directory");
            let other = work.path().join("app.sock");
            let _listener = std::os::unix::net::UnixListener::bind(&other).unwrap();
            let dial = dial.replace("docker.sock", "app.sock");
            assert!(
                runs(SandboxPolicy::Workspace, work.path(), &dial).await,
                "other sockets still work"
            );
        }

        /// The project's Claude Code memory, inside a private place, is read and not
        /// written, and the rest of that place stays unread.
        #[tokio::test]
        async fn the_projects_memory_is_read_and_not_written_among_private_places() {
            if !confinable() {
                return;
            }
            let Some(private_dir) = outside("private-shown") else {
                return;
            };
            let memory = private_dir.join("project").join("memory");
            std::fs::create_dir_all(&memory).unwrap();
            std::fs::write(memory.join("MEMORY.md"), "- a note").unwrap();
            std::fs::write(private_dir.join("transcript.jsonl"), "secret").unwrap();
            let work = tempfile::tempdir().unwrap();
            let run = |script: String| {
                let places = Places {
                    writable: vec![work.path().to_path_buf()],
                    private: vec![private_dir.clone()],
                    shown: vec![memory.clone()],
                    ..Places::default()
                };
                let work = work.path().to_path_buf();
                async move {
                    let Sandboxed {
                        mut command,
                        placeholders: _placeholders,
                    } = command(SandboxPolicy::Workspace, "/bin/sh", &places).unwrap();
                    command
                        .args(["-c", &script])
                        .current_dir(&work)
                        .stdout(Stdio::null())
                        .stderr(Stdio::null());
                    command.status().await.unwrap().success()
                }
            };
            let index = memory.join("MEMORY.md");
            let read = run(format!("cat '{}'", index.display())).await;
            let listed = run(format!("ls '{}'", memory.display())).await;
            let appended = run(format!("echo x >> '{}'", index.display())).await;
            let added = run(format!("echo x > '{}/new.md'", memory.display())).await;
            let transcript = run(format!("cat '{}/transcript.jsonl'", private_dir.display())).await;
            let unchanged = std::fs::read_to_string(&index).unwrap() == "- a note";
            std::fs::remove_dir_all(&private_dir).unwrap();
            assert!(read && listed, "the project's memory is read");
            assert!(!appended && !added && unchanged, "and not written");
            assert!(!transcript, "the rest of the place stays unread");
        }

        /// Other agents' places can be neither read nor dialed, while the rest of the
        /// home directory and other sockets still work.
        #[tokio::test]
        async fn private_places_are_neither_read_nor_dialed() {
            if !confinable() {
                return;
            }
            let Some(other) = outside("private-other") else {
                return;
            };
            let Some(private_dir) = outside("private") else {
                std::fs::remove_dir_all(&other).unwrap();
                return;
            };
            std::fs::write(private_dir.join("transcript.jsonl"), "secret").unwrap();
            // Socket paths are capped near 104 bytes, so the sockets live in short
            // temp directories that are then declared private or not.
            let sock_private = tempfile::tempdir().unwrap();
            let sock_other = tempfile::tempdir().unwrap();
            let private_sock = sock_private.path().canonicalize().unwrap();
            let _l1 = std::os::unix::net::UnixListener::bind(private_sock.join("s")).unwrap();
            let _l2 = std::os::unix::net::UnixListener::bind(sock_other.path().join("s")).unwrap();
            let work = tempfile::tempdir().unwrap();
            let private = vec![private_dir.clone(), private_sock.clone()];
            // A server's folder, hidden on Linux as the runtime folder is.
            let sock_server = tempfile::tempdir().unwrap();
            let server_sock = sock_server.path().canonicalize().unwrap();
            let _l3 = std::os::unix::net::UnixListener::bind(server_sock.join("s")).unwrap();
            let mut servers = vec![server_sock.clone()];
            servers.extend(bubblewrap::servers(Some(work.path())));
            let run = |script: String| {
                let work = work.path().to_path_buf();
                let private = private.clone();
                let servers = servers.clone();
                async move {
                    let places = Places {
                        writable: vec![work.clone()],
                        private,
                        servers,
                        ..Places::default()
                    };
                    let Sandboxed {
                        mut command,
                        placeholders: _placeholders,
                    } = command(SandboxPolicy::Workspace, "/bin/sh", &places).unwrap();
                    command
                        .args(["-c", &script])
                        .current_dir(&work)
                        .stdout(Stdio::null())
                        .stderr(Stdio::null());
                    command.status().await.unwrap().success()
                }
            };
            let read_private =
                run(format!("cat '{}/transcript.jsonl'", private_dir.display())).await;
            let read_other = run(format!("ls '{}'", other.display())).await;
            let dial_private = run(dial(&private_sock.join("s"))).await;
            let dial_other = run(dial(&sock_other.path().join("s"))).await;
            let dial_server = run(dial(&server_sock.join("s"))).await;
            // What raises an admin password prompt: the authorization service on macOS,
            // polkit through the system bus on Linux, where the runner has one.
            let system_bus = Path::new("/run/dbus/system_bus_socket");
            let admin = if LINUX {
                system_bus.exists() && run(dial(system_bus)).await
            } else {
                run("security authorizationdb read system.privilege.admin".into()).await
            };
            std::fs::remove_dir_all(&private_dir).unwrap();
            std::fs::remove_dir_all(&other).unwrap();
            assert!(!read_private, "another agent's transcript must stay unread");
            assert!(read_other, "the rest of home stays readable");
            assert!(!dial_private, "another agent's inbox must stay closed");
            assert!(dial_other, "other sockets still work");
            // Seatbelt refuses servers by name, not by this folder.
            assert_eq!(!dial_server, LINUX, "a server's folder is hidden on Linux");
            assert!(!admin, "the admin prompt must be out of reach");
        }

        /// The shell commits in the main checkout and in a linked worktree whose git
        /// directory lies outside it, but cannot touch what git runs code from or
        /// follows to other git files.
        #[tokio::test]
        async fn git_metadata_is_writable_except_what_git_acts_on() {
            if !confinable() {
                return;
            }
            let Some(repo) = outside("git") else {
                return;
            };
            let id = "export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.com \
                      GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.com; \
                      git() { command git -c commit.gpgsign=false \"$@\"; };";
            let setup = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(format!(
                    "{id} git init -q && echo a > a.txt && git add a.txt && \
                     git commit -q -m one && \
                     git worktree add -q -b wt .rabies/worktrees/w"
                ))
                .current_dir(&repo)
                .status()
                .unwrap()
                .success();
            let worktree = repo.join(".rabies/worktrees/w");
            let main_commits = runs(
                SandboxPolicy::Workspace,
                &repo,
                &format!("{id} echo b > b.txt && git add b.txt && git commit -q -m two"),
            )
            .await;
            let worktree_commits = runs(
                SandboxPolicy::Workspace,
                &worktree,
                &format!("{id} echo c > c.txt && git add c.txt && git commit -q -m three"),
            )
            .await;
            let mut tampered = Vec::new();
            // bubblewrap can't stop a new commondir (see its module docs).
            let new_commondir = runs(
                SandboxPolicy::Workspace,
                &repo,
                "echo elsewhere > .git/commondir",
            )
            .await;
            let _ = std::fs::remove_file(repo.join(".git/commondir"));
            for (dir, script) in [
                (&repo, "echo '[core]' >> .git/config"),
                (&repo, "touch .git/hooks/post-checkout"),
                (&repo, "mv .git .git-moved"),
                (&worktree, "echo 'gitdir: /tmp' > .git"),
                (&worktree, "echo '[core]' >> ../../../.git/config"),
                (
                    &worktree,
                    "echo elsewhere > ../../../.git/worktrees/w/commondir",
                ),
            ] {
                if runs(SandboxPolicy::Workspace, dir, script).await {
                    tampered.push(script);
                }
            }
            std::fs::remove_dir_all(&repo).unwrap();
            assert!(setup);
            assert!(main_commits, "a commit in the main checkout must work");
            assert!(worktree_commits, "a commit in a linked worktree must work");
            assert!(tampered.is_empty(), "these got through: {tampered:?}");
            assert_eq!(new_commondir, LINUX, "a new commondir");
        }

        #[tokio::test]
        async fn read_only_refuses_writes_and_network_unless_bound_for_auto() {
            if !confinable() {
                return;
            }
            let Some(work) = outside("readonly") else {
                return;
            };
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let dial = format!(
                "python3 -I -c 'import socket; socket.create_connection((\"127.0.0.1\", {port}), 2)'"
            );
            let (offline, online) = (
                SandboxPolicy::ReadOnly { network: false },
                SandboxPolicy::ReadOnly { network: true },
            );
            let wrote = runs(offline, &work, "echo hi > plan.txt").await;
            let wrote_online = runs(online, &work, "echo hi > plan.txt").await;
            let read = runs(offline, &work, "ls >/dev/null").await;
            let dialed = runs(offline, &work, &dial).await;
            let dialed_online = runs(online, &work, &dial).await;
            let dialed_outside_plan = runs(SandboxPolicy::Workspace, &work, &dial).await;
            std::fs::remove_dir_all(&work).unwrap();
            assert!(read, "plan mode must still read");
            assert!(!wrote, "plan mode must not write");
            assert!(
                !wrote_online,
                "plan mode with network must not write either"
            );
            assert!(
                !dialed,
                "plan mode bound for approval must not reach the network"
            );
            assert!(
                dialed_online,
                "plan mode bound for auto reaches the network"
            );
            assert!(dialed_outside_plan, "the workspace policy allows network");
        }
    }

    #[test]
    fn file_tools_ask_before_changing_what_configures() {
        let home = tempfile::TempDir::new().unwrap();
        let work = tempfile::TempDir::new().unwrap();
        let repo = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(repo.path().join(".git/hooks")).unwrap();
        std::fs::write(repo.path().join(".git/config"), "[core]\n").unwrap();
        let ask = |path: &str, working_dir: &Path| {
            unasked_write(
                &super::super::edit::resolve_path(path, Some(working_dir)),
                Some(working_dir),
                Some(home.path()),
            )
        };
        assert!(ask("src/main.rs", work.path()).is_none());
        assert!(ask("/etc/hosts", work.path()).is_none());
        assert!(ask("CLAUDE.md", home.path()).is_none());
        let file = home.path().join(".bashrc");
        assert!(ask(file.to_str().unwrap(), work.path()).is_some());
        let file = home.path().join(".claude/settings.json");
        assert!(ask(file.to_str().unwrap(), work.path()).is_some());
        let file = home.path().join(".ssh/authorized_keys");
        assert!(ask(file.to_str().unwrap(), work.path()).is_some());
        let file = home.path().join(".AWS/config");
        assert!(
            ask(file.to_str().unwrap(), work.path()).is_some(),
            "any case"
        );
        let file = home.path().join(".config/rabies/config.yaml");
        assert!(ask(file.to_str().unwrap(), work.path()).is_some());
        let file = home.path().join("Library/LaunchAgents/x.plist");
        assert!(ask(file.to_str().unwrap(), work.path()).is_some());
        // The names are protected in a project too, not only at home.
        assert!(ask(".vscode/tasks.json", work.path()).is_some());
        assert!(ask(".claude/settings.json", work.path()).is_some());
        assert!(
            ask(".CLAUDE/Settings.json", work.path()).is_some(),
            "any case"
        );
        assert!(ask("sub/.envrc", work.path()).is_some());
        assert!(ask(".claude/CLAUDE.md", work.path()).is_none());
        assert!(ask("docs/profile.md", work.path()).is_none());
        assert!(ask(".git/config", repo.path()).is_some());
        assert!(ask(".git/hooks/pre-commit", repo.path()).is_some());
        assert!(ask(".git/HEAD", repo.path()).is_none());
    }
}
