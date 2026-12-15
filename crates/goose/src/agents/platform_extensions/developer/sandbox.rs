//! Seatbelt sandbox for the shell tool (rabies; macOS `sandbox-exec`).
//!
//! - `Workspace`: commands may write only under the working directory, the temp
//!   directories and common tool caches (plus `GOOSE_SHELL_SANDBOX_WRITABLE`).
//!   Network is allowed. Writes to dotfiles, keys and launch agents are refused.
//!   A command that needs to write elsewhere, such as `aws sso login` into `~/.aws`,
//!   names the directories in the shell's `writable`, and the user is asked in every
//!   mode: auto mode asks nothing else, so the sandbox is all that stands there. The
//!   user can allow a directory for good, which adds it to
//!   `GOOSE_SHELL_SANDBOX_WRITABLE` in the config file. Claude Code asks the same way
//!   before it runs a refused command outside its sandbox, but there the whole command
//!   leaves the sandbox (<https://code.claude.com/docs/en/sandbox-reference.md>).
//! - `ReadOnly` (plan mode): no writes outside the per-user temp directory. Network
//!   only where the plan, once approved, returns to auto mode, where the shell has it
//!   anyway: plan mode takes writing away from the mode it came from and adds nothing.
//!
//! Both policies also keep the shell away from other agents and from the routes out of
//! the sandbox: it can neither read nor connect to other sessions' transcripts, memory
//! and inbox sockets (Claude Code's, pi's and rabies's own; messages to other agents go
//! through `peer_send`, where permissions apply), and it cannot reach the services that
//! raise an admin password prompt (`authd`), launch apps outside the sandbox (Launch
//! Services) or script other apps (Apple Events). A `/goal` run on GLM-5.3 that met a
//! root-owned path tried all of these before it was stopped.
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

pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// Home-relative caches that builds and package managers write to.
const CACHES: [&str; 6] = [
    ".cache",
    "Library/Caches",
    ".cargo/registry",
    ".cargo/git",
    ".npm",
    ".rustup/tmp",
];

/// Home-relative files that configure the shell, git or an agent.
const CONFIGURATION: [&str; 8] = [
    ".bashrc",
    ".zshenv",
    ".zshrc",
    ".bash_profile",
    ".profile",
    ".gitconfig",
    ".mcp.json",
    ".claude.json",
];

/// Home-relative directories that hold keys or an agent's own settings, sessions and
/// memory.
const AGENT_DIRS: [&str; 5] = [".ssh", ".claude", ".pi", ".codex", ".gemini"];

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
const ESCAPES: &str = "(deny mach-lookup\n  \
     (global-name \"com.apple.authd\")\n  \
     (global-name \"com.apple.coreservices.launchservicesd\")\n  \
     (global-name \"com.apple.coreservices.appleevents\"))\n";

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
        SandboxPolicy::Unavailable => {
            "named in the config but not available here, so shell commands are refused until \
             GOOSE_SHELL_SANDBOX is set to off"
                .to_string()
        }
    }
}

/// Whether the shell can be sandboxed here. `sandbox-exec` existing is not enough: macOS
/// refuses to apply a sandbox inside one (`sandbox_apply: Operation not permitted`), so
/// a rabies that is itself sandboxed cannot sandbox its shell. One probe, cached.
pub fn available() -> bool {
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

/// The directories `Workspace` may write to, resolved through symlinks (Seatbelt
/// matches real paths: `/tmp` is `/private/tmp`).
fn writable(working_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Some(dir) = working_dir
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
    {
        paths.push(dir);
    }
    // Not for a repository at home or root, such as a dotfiles repository, which any
    // directory under it would otherwise open up.
    let home = dirs::home_dir().and_then(|home| home.canonicalize().ok());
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

/// The directories a shell call's `writable` names that the shell may not write to
/// already, wherever it runs (the caches and what the user allowed for good): what the
/// user is asked about. A relative one is always asked about.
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
        .map(str::to_string)
        .collect()
}

/// What a `write` or `edit` to `path` must ask about first, in every mode: the file
/// tools run without a sandbox, so this is all that stands between them and the git
/// files even a sandboxed shell may not write (see `guarded`), or, under the user's
/// home directory, the files that configure the shell, git, ssh or an agent.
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
    let name = home.and_then(|home| path.strip_prefix(real(home)).ok())?;
    let name = name.to_string_lossy();
    if CONFIGURATION.contains(&name.as_ref()) {
        return Some("a file that configures the shell, git or an agent");
    }
    if name
        .split('/')
        .next()
        .is_some_and(|first| AGENT_DIRS.contains(&first))
    {
        return Some("a directory that holds keys or an agent's own settings, sessions or memory");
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

/// Lets the shell write to `paths` from now on, in every session: they join
/// `GOOSE_SHELL_SANDBOX_WRITABLE` in the config file.
pub fn allow_for_good(paths: &[String]) -> anyhow::Result<()> {
    let mut entries = configured_writable_entries();
    for path in paths {
        if !entries.contains(path) {
            entries.push(path.clone());
        }
    }
    Config::global().set_param(WRITABLE_KEY, entries.join(":"))?;
    Ok(())
}

/// Places the shell may neither read nor connect to (see the module docs), plus
/// `GOOSE_SHELL_SANDBOX_PRIVATE`. A place that contains the working directory is left
/// out: the user chose to work there.
fn private(working_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = vec![
        crate::config::paths::Paths::data_dir(),
        PathBuf::from("/private/tmp/cc-socks"),
    ];
    if let Some(home) = dirs::home_dir() {
        paths.extend(PRIVATE.iter().map(|place| home.join(place)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if let Ok(meta) = std::fs::metadata(&home) {
                paths.push(PathBuf::from(format!(
                    "/private/tmp/cc-daemon-{}",
                    meta.uid()
                )));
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
    /// `G0`, ...: not written, nor anything beneath them.
    guarded: Vec<PathBuf>,
    /// `E0`, ...: the entry itself not written (created, renamed, removed).
    guarded_entries: Vec<PathBuf>,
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
    if private > 0 {
        let hidden: String = (0..private)
            .map(|i| format!("  (subpath (param \"P{i}\"))\n"))
            .collect();
        let sockets: String = (0..private)
            .map(|i| format!("  (remote unix-socket (subpath (param \"P{i}\")))\n"))
            .collect();
        text.push_str(&format!("(deny file-read*\n{hidden})\n"));
        text.push_str(&format!("(deny network-outbound\n{sockets})\n"));
    }
    text.push_str(ESCAPES);
    Some(text)
}

/// A command that runs `shell` under `policy`, or `None` when the policy is off.
/// `also_writable` is what the user allowed this command besides; plan mode's policy
/// writes nothing whatever it says. The caller adds the shell's own arguments.
pub fn sandboxed(
    policy: SandboxPolicy,
    shell: &str,
    working_dir: Option<&Path>,
    also_writable: &[PathBuf],
) -> Option<tokio::process::Command> {
    let mut places = Places {
        private: private(working_dir),
        ..Places::default()
    };
    if policy == SandboxPolicy::Workspace {
        places.writable = writable(working_dir);
        places
            .writable
            .extend(also_writable.iter().map(|path| real(path)));
        (places.guarded, places.guarded_entries) = guarded(working_dir);
    }
    command(policy, shell, &places)
}

fn command(policy: SandboxPolicy, shell: &str, places: &Places) -> Option<tokio::process::Command> {
    let profile = profile(policy, places)?;
    let mut command = tokio::process::Command::new(SANDBOX_EXEC);
    for (prefix, paths) in [
        ("W", &places.writable),
        ("P", &places.private),
        ("G", &places.guarded),
        ("E", &places.guarded_entries),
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

    fn counted(writable: usize, private: usize, guarded: usize) -> Places {
        let some = |n: usize| vec![PathBuf::from("/x"); n];
        Places {
            writable: some(writable),
            private: some(private),
            guarded: some(guarded),
            guarded_entries: some(guarded),
        }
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
        assert!(!online.contains("network"), "{online}");
        assert!(
            !read_only.contains("/private/tmp"),
            "a project may live in /tmp"
        );
        let workspace = profile(SandboxPolicy::Workspace, &counted(0, 0, 1)).unwrap();
        assert!(workspace.contains("/private/tmp"));
        let guard = workspace.find("(literal (param \"E0\"))").unwrap();
        assert!(
            guard > workspace.rfind("(allow file-write*").unwrap(),
            "{workspace}"
        );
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

    #[cfg(target_os = "macos")]
    mod seatbelt {
        use super::super::*;
        use std::process::Stdio;

        /// Runs `script` under `policy` in `dir`; true when it exited 0.
        async fn runs(policy: SandboxPolicy, dir: &Path, script: &str) -> bool {
            let mut command = sandboxed(policy, "/bin/sh", Some(dir), &[]).unwrap();
            command
                .args(["-c", script])
                .current_dir(dir)
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            command.status().await.unwrap().success()
        }

        /// A directory outside both the working directory and the temp directories,
        /// which every policy here must refuse to write into. It lives in the home
        /// directory, since the source tree may itself sit under /private/tmp; `None`
        /// when home is under a temp directory too, and the test cannot tell.
        fn outside(tag: &str) -> Option<PathBuf> {
            let home = dirs::home_dir()?.canonicalize().ok()?;
            if home.starts_with("/private/tmp") || home.starts_with("/private/var/folders") {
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
            if !available() {
                return;
            }
            let (Some(work), Some(cache)) = (outside("allowed-work"), outside("allowed-cache"))
            else {
                return;
            };
            let write = format!("echo token > {}/token", cache.display());
            let refused = runs(SandboxPolicy::Workspace, &work, &write).await;
            let mut command = sandboxed(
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
            if !available() {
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

        /// Other agents' places can be neither read nor dialed, while the rest of the
        /// home directory and other sockets still work.
        #[tokio::test]
        async fn private_places_are_neither_read_nor_dialed() {
            if !available() {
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
            let run = |script: String| {
                let work = work.path().to_path_buf();
                let private = private.clone();
                async move {
                    let places = Places {
                        writable: vec![work.clone()],
                        private,
                        ..Places::default()
                    };
                    let mut command =
                        command(SandboxPolicy::Workspace, "/bin/sh", &places).unwrap();
                    command
                        .args(["-c", &script])
                        .current_dir(&work)
                        .stdout(Stdio::null())
                        .stderr(Stdio::null());
                    command.status().await.unwrap().success()
                }
            };
            let dial = |path: &Path| {
                format!(
                    "/usr/bin/python3 -I -c 'import socket; socket.socket(socket.AF_UNIX).connect(\"{}\")'",
                    path.display()
                )
            };
            let read_private =
                run(format!("cat '{}/transcript.jsonl'", private_dir.display())).await;
            let read_other = run(format!("ls '{}'", other.display())).await;
            let dial_private = run(dial(&private_sock.join("s"))).await;
            let dial_other = run(dial(&sock_other.path().join("s"))).await;
            let admin = run("security authorizationdb read system.privilege.admin".into()).await;
            std::fs::remove_dir_all(&private_dir).unwrap();
            std::fs::remove_dir_all(&other).unwrap();
            assert!(!read_private, "another agent's transcript must stay unread");
            assert!(read_other, "the rest of home stays readable");
            assert!(!dial_private, "another agent's inbox must stay closed");
            assert!(dial_other, "other sockets still work");
            assert!(!admin, "the authorization service must be out of reach");
        }

        /// The shell commits in the main checkout and in a linked worktree whose git
        /// directory lies outside it, but cannot touch what git runs code from or
        /// follows to other git files.
        #[tokio::test]
        async fn git_metadata_is_writable_except_what_git_acts_on() {
            if !available() {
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
            for (dir, script) in [
                (&repo, "echo '[core]' >> .git/config"),
                (&repo, "touch .git/hooks/post-checkout"),
                (&repo, "mv .git .git-moved"),
                (&repo, "echo elsewhere > .git/commondir"),
                (&worktree, "echo 'gitdir: /private/tmp' > .git"),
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
        }

        #[tokio::test]
        async fn read_only_refuses_writes_and_network_unless_bound_for_auto() {
            if !available() {
                return;
            }
            let Some(work) = outside("readonly") else {
                return;
            };
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let dial = format!("/usr/bin/nc -z -w 2 127.0.0.1 {port}");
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
        assert!(ask(".git/config", repo.path()).is_some());
        assert!(ask(".git/hooks/pre-commit", repo.path()).is_some());
        assert!(ask(".git/HEAD", repo.path()).is_none());
    }
}
