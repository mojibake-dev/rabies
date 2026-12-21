//! The shell's sandbox on Linux (rabies): bubblewrap, the sandbox Flatpak runs apps in
//! and sandbox-runtime runs Claude Code's commands in on Linux
//! (<https://github.com/containers/bubblewrap>). The policy is the one the Seatbelt
//! profile states (see the parent module), as bubblewrap can state it, in mount order:
//! the whole system read-only; the places the policy writes bound writable over it;
//! what stays unwritable inside those bound read-only over them; and the private places
//! hidden under empty read-only folders. Each command runs in a new session, so it can't
//! type into the terminal (`TIOCSTI`), and in its own process namespace, so it can signal
//! nothing outside, nor reach another process's files through `/proc/<pid>/root`, and
//! dies with rabies. The namespace ends with the command, so what it starts in the
//! background ends too, as under sandbox-runtime; on macOS it outlives the command.
//! bubblewrap sets `no_new_privs`, so `sudo` and other set-user-ID programs gain nothing.
//!
//! Seatbelt matches names; bubblewrap can only mount over paths. So:
//! - The names other programs run or obey are bound read-only where they exist, at the
//!   working directory and its repository's top and three folders down from there, as
//!   far as sandbox-runtime searches. At those tops `.claude`, `.agents`, `.vscode` and
//!   `.idea` are read-only whole, and where one is missing an empty read-only folder
//!   stands in its place while the command runs, so it can't be made; so do a missing git
//!   hooks folder and `config.worktree`. sandbox-runtime puts down the same placeholders.
//!   A name made deeper down or new at the top, such as an `.envrc` or a `.mcp.json`, is
//!   not refused: direnv and Claude Code ask before they act on those. Nor is a new
//!   `commondir` in the main repository's git folder, which git would follow elsewhere:
//!   git refuses to run with an empty one, so no placeholder can stand there. Existing git
//!   pointers are read-only, as on macOS.
//! - Servers' sockets are refused by place, not by name: the per-user runtime folder
//!   (`XDG_RUNTIME_DIR`: the session bus, through which `systemd-run --user` starts
//!   anything, and the Docker, Podman, Emacs and Neovim sockets kept there), the system
//!   bus (polkit's password prompts), Docker's, containerd's and Podman's system sockets,
//!   Emacs's socket folder in /tmp, and the X server's cookie, without which X lets no
//!   client in. The ssh agent's socket stays reachable, as it is on macOS.
//! - Abstract sockets have no path; they belong to the network namespace, so a policy
//!   without network reaches none, and one with network reaches them as the user does.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, OnceLock};

use super::{Places, SandboxPolicy, TMP};

/// What a path is on the host while the arguments are built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Found {
    Dir,
    File,
    Missing,
}

pub(super) fn found(path: &Path) -> Found {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => Found::Dir,
        Ok(_) => Found::File,
        // A link to nothing gets no placeholder: bubblewrap would make its target.
        Err(_) if path.symlink_metadata().is_ok() => Found::File,
        Err(_) => Found::Missing,
    }
}

/// The folders at the working directory and its repository's top that are read-only
/// whole: agents' settings and plugins, and editors' (whose tasks can run on opening).
const TOP_FOLDERS: [&str; 4] = [".claude", ".agents", ".vscode", ".idea"];

/// How far down from each top the protected names are looked for: sandbox-runtime's
/// depth, three folders, and the files in the third.
const PROTECTED_DEPTH: usize = 4;

/// At most this many found names are bound, so a tree full of them can't make the
/// argument list too long to run.
const PROTECTED_LIMIT: usize = 512;

/// The protected names ([`super::protected_name`]) that exist under `tops`, down to
/// [`PROTECTED_DEPTH`], the topmost of each: a `.vscode` folder, not what it holds. No
/// file decides what is looked at: ignore files are not read, as in sandbox-runtime's
/// search. Dependency and build folders, and git's object store, are passed over.
pub(super) fn protected_below(tops: &[PathBuf]) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    for top in tops {
        let walk = ignore::WalkBuilder::new(top)
            .standard_filters(false)
            .follow_links(false)
            .max_depth(Some(PROTECTED_DEPTH))
            .filter_entry(|entry| {
                let path = entry.path();
                entry.file_name() != "node_modules"
                    && !path.ends_with(".git/objects")
                    && !path.ends_with(".git/lfs")
                    && !path.ends_with(".git/modules")
            })
            .build();
        for entry in walk.flatten() {
            let path = entry.path();
            if path != top.as_path()
                && super::protected_name(path)
                && !found.iter().any(|above| path.starts_with(above))
            {
                found.push(path.to_path_buf());
                if found.len() >= PROTECTED_LIMIT {
                    return found;
                }
            }
        }
    }
    found
}

/// The sockets of servers that run what they are sent outside the sandbox, by place
/// (see the module docs), that exist and don't hold the working directory.
pub(super) fn servers(working_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = [
        "/run/dbus/system_bus_socket",
        "/run/docker.sock",
        "/var/run/docker.sock",
        "/run/containerd",
        "/run/podman",
    ]
    .iter()
    .map(PathBuf::from)
    .collect();
    let home = dirs::home_dir();
    #[cfg(unix)]
    if let Some(uid) = home.as_ref().and_then(|home| {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(home).ok().map(|meta| meta.uid())
    }) {
        paths.push(
            std::env::var_os("XDG_RUNTIME_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(format!("/run/user/{uid}"))),
        );
        paths.push(PathBuf::from(format!("{TMP}/emacs{uid}")));
    }
    if let Some(home) = &home {
        paths.push(home.join(".Xauthority"));
    }
    paths.extend(std::env::var_os("XAUTHORITY").map(PathBuf::from));
    let working_dir = working_dir.map(super::real);
    let mut servers: Vec<PathBuf> = paths
        .into_iter()
        .filter(|path| found(path) != Found::Missing)
        .map(|path| path.canonicalize().unwrap_or(path))
        .filter(|path| {
            !working_dir
                .as_ref()
                .is_some_and(|dir| dir.starts_with(path))
        })
        .collect();
    servers.sort();
    servers.dedup();
    servers
}

/// The ssh agent's socket, when it lies in a place [`servers`] hides: it stays
/// reachable, as on macOS, so `git push` over ssh still works.
pub(super) fn agent_socket(hidden: &[PathBuf]) -> Option<PathBuf> {
    let socket = PathBuf::from(std::env::var_os("SSH_AUTH_SOCK")?);
    let socket = socket.canonicalize().ok()?;
    hidden
        .iter()
        .any(|place| socket.starts_with(place))
        .then_some(socket)
}

/// An empty file only rabies writes, which a placeholder or a private file is bound
/// from: read-only, so writing to what stands on it fails, as on macOS, where a bind of
/// `/dev/null` would take the write and drop it. It lives in rabies's data folder, which
/// is private, so no sandboxed command can fill it.
fn empty_file() -> Option<PathBuf> {
    let path = crate::config::paths::Paths::data_dir().join("sandbox-empty");
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() && meta.len() == 0 => Some(path),
        _ => {
            std::fs::create_dir_all(path.parent()?).ok()?;
            let _ = std::fs::remove_file(&path);
            std::fs::write(&path, b"").ok()?;
            Some(path)
        }
    }
}

/// What a placeholder is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Dir,
    File,
}

/// The arguments and the placeholders they put down.
#[derive(Debug, Default)]
pub(super) struct Mounts {
    pub args: Vec<OsString>,
    pub placeholders: Vec<PathBuf>,
}

impl Mounts {
    fn push(&mut self, flag: &str, paths: &[&Path]) {
        self.args.push(flag.into());
        self.args
            .extend(paths.iter().map(|path| path.as_os_str().to_owned()));
    }

    fn read_only(&mut self, path: &Path) {
        self.push("--ro-bind", &[path, path]);
    }

    fn writable(&mut self, path: &Path) {
        self.push("--bind", &[path, path]);
    }

    /// An empty, read-only folder or file over `path`.
    fn emptied(&mut self, path: &Path, kind: Kind, empty: &Path) {
        match kind {
            Kind::Dir => {
                self.push("--tmpfs", &[path]);
                self.push("--remount-ro", &[path]);
            }
            Kind::File => self.push("--ro-bind", &[empty, path]),
        }
    }

    /// An empty folder over `path` that takes writes and keeps none, for a server's
    /// folder: the runtime folder is where programs make their own sockets, and the ssh
    /// agent's is bound back into it.
    fn scratch(&mut self, path: &Path) {
        self.push("--tmpfs", &[path]);
    }

    /// An empty, read-only stand-in for `path` that bubblewrap makes and rabies takes
    /// away after the command.
    fn placeholder(&mut self, path: &Path, kind: Kind, empty: &Path) {
        self.emptied(path, kind, empty);
        self.placeholders.push(path.to_path_buf());
    }
}

/// What stands in for a missing git file or folder, if anything: only where an empty one
/// changes nothing. An empty `commondir` would stop git (`failed to read`).
fn git_placeholder(path: &Path) -> Option<Kind> {
    match path.file_name()?.to_str()? {
        "hooks" => Some(Kind::Dir),
        "config.worktree" => Some(Kind::File),
        _ => None,
    }
}

/// The bubblewrap arguments for `policy` over `places`, up to the program, or `None`
/// when the policy is off. `found` says what each path is; `standing` says whether a
/// placeholder another command stands on is there, which is kept as a placeholder.
pub(super) fn mounts(
    policy: SandboxPolicy,
    places: &Places,
    empty: &Path,
    found: impl Fn(&Path) -> Found,
    standing: impl Fn(&Path) -> bool,
) -> Option<Mounts> {
    let mut mounts = Mounts::default();
    let flags: &[&str] = &["--die-with-parent", "--new-session", "--unshare-pid"];
    mounts.args.extend(flags.iter().map(OsString::from));
    match policy {
        SandboxPolicy::Off | SandboxPolicy::Unavailable => return None,
        SandboxPolicy::ReadOnly { network: false } => mounts.args.push("--unshare-net".into()),
        _ => {}
    }
    mounts.read_only(Path::new("/"));
    mounts.push("--dev", &[Path::new("/dev")]);
    mounts.push("--proc", &[Path::new("/proc")]);
    let tmp = Path::new(TMP);
    if policy == SandboxPolicy::Workspace {
        mounts.writable(tmp);
    } else {
        // A fresh /tmp to write in, showing the project where it lies in /tmp.
        mounts.push("--tmpfs", &[tmp]);
        for path in places.visible.iter().filter(|path| path.starts_with(tmp)) {
            if found(path) != Found::Missing {
                mounts.read_only(path);
            }
        }
    }
    // The per-user temp folder, where TMPDIR names one outside /tmp.
    if let Some(temp) = places.temp.as_deref().filter(|temp| !temp.starts_with(tmp)) {
        if found(temp) == Found::Dir {
            mounts.writable(temp);
        }
    }
    if policy == SandboxPolicy::Workspace {
        for path in &places.writable {
            if found(path) != Found::Missing {
                mounts.writable(path);
            }
        }
        // A placeholder can only be put down where the policy writes: bubblewrap makes
        // its mount point, and where it can't, the command doesn't start. Elsewhere the
        // name couldn't be made anyway.
        let writes = |path: &Path| places.writable.iter().any(|place| path.starts_with(place));
        let stands_in = |path: &Path| git_placeholder(path).filter(|_| writes(path));
        // A folder entry the policy writes is bound onto itself, so it can't be moved or
        // removed while what is in it stays writable; anything else is read-only.
        for entry in &places.guarded_entries {
            match (standing(entry), found(entry)) {
                (true, _) | (false, Found::Missing) => {
                    if let Some(kind) = stands_in(entry) {
                        mounts.placeholder(entry, kind, empty);
                    }
                }
                (false, Found::Dir) if writes(entry) => mounts.writable(entry),
                (false, _) => mounts.read_only(entry),
            }
        }
        for tree in &places.guarded {
            match (standing(tree), found(tree)) {
                (true, _) | (false, Found::Missing) => {
                    if let Some(kind) = stands_in(tree) {
                        mounts.placeholder(tree, kind, empty);
                    }
                }
                (false, _) => mounts.read_only(tree),
            }
        }
        let tops = places
            .roots
            .iter()
            .filter(|root| places.writable.iter().any(|place| root.starts_with(place)));
        for top in tops {
            for folder in TOP_FOLDERS {
                let path = top.join(folder);
                match (standing(&path), found(&path)) {
                    (true, _) | (false, Found::Missing) => {
                        mounts.placeholder(&path, Kind::Dir, empty)
                    }
                    (false, _) => mounts.read_only(&path),
                }
            }
        }
        for path in &places.protected {
            mounts.read_only(path);
        }
    }
    for path in &places.private {
        match found(path) {
            // What may be read inside it is bound back, read-only, before the empty folder
            // over it is made read-only too.
            Found::Dir => {
                mounts.push("--tmpfs", &[path.as_path()]);
                for shown in places.shown.iter().filter(|shown| shown.starts_with(path)) {
                    mounts.read_only(shown);
                }
                mounts.push("--remount-ro", &[path.as_path()]);
            }
            Found::File => mounts.emptied(path, Kind::File, empty),
            Found::Missing => {}
        }
    }
    for path in &places.servers {
        match found(path) {
            Found::Dir => mounts.scratch(path),
            Found::File => mounts.emptied(path, Kind::File, empty),
            Found::Missing => {}
        }
    }
    if let Some(socket) = &places.agent_socket {
        mounts.writable(socket);
    }
    mounts.args.push("--".into());
    Some(mounts)
}

/// Where `bwrap` is, found on `PATH` once.
fn bwrap() -> Option<&'static Path> {
    static FOUND: OnceLock<Option<PathBuf>> = OnceLock::new();
    FOUND.get_or_init(|| which::which("bwrap").ok()).as_deref()
}

/// Whether bubblewrap runs here with every namespace and mount a policy uses. It needs
/// unprivileged user namespaces, which Ubuntu 23.10 and later restrict through AppArmor
/// unless bubblewrap has a profile, and which a container may forbid. One probe, cached.
pub(super) fn available() -> bool {
    static WORKS: OnceLock<bool> = OnceLock::new();
    *WORKS.get_or_init(|| {
        let Some(bwrap) = bwrap() else {
            return false;
        };
        std::process::Command::new(bwrap)
            .args([
                "--die-with-parent",
                "--new-session",
                "--unshare-pid",
                "--unshare-net",
                "--ro-bind",
                "/",
                "/",
                "--dev",
                "/dev",
                "--proc",
                "/proc",
                "--tmpfs",
                TMP,
                "--remount-ro",
                TMP,
                "--",
                "true",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    })
}

/// Where Ubuntu keeps the AppArmor profile that lets bubblewrap make user namespaces
/// while the restriction stays on, from its `apparmor-profiles` package.
const UBUNTU_PROFILE: &str = "/usr/share/apparmor/extra-profiles/bwrap-userns-restrict";

/// Why the sandbox can't run here, for the shell's refusal and `/doctor`.
pub(super) fn unavailable_reason() -> &'static str {
    let restricted =
        std::fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
            .is_ok_and(|value| value.trim() == "1");
    if bwrap().is_none() {
        "bubblewrap (`bwrap`) is not installed; your package manager has it as `bubblewrap`"
    } else if restricted && Path::new(UBUNTU_PROFILE).exists() {
        "AppArmor keeps bubblewrap from making user namespaces; load Ubuntu's profile for \
         it with `sudo install -m 644 /usr/share/apparmor/extra-profiles/bwrap-userns-restrict \
         /etc/apparmor.d/ && sudo apparmor_parser -r /etc/apparmor.d/bwrap-userns-restrict`"
    } else if restricted {
        "AppArmor keeps bubblewrap from making user namespaces; install the \
         `apparmor-profiles` package and load its profile for it with `sudo install -m 644 \
         /usr/share/apparmor/extra-profiles/bwrap-userns-restrict /etc/apparmor.d/ && sudo \
         apparmor_parser -r /etc/apparmor.d/bwrap-userns-restrict`"
    } else {
        "bubblewrap cannot make the namespaces it needs here, which a container may forbid"
    }
}

/// The placeholders sandboxed commands stand on, and how many stand on each. One is
/// taken away when the last command on it is done, never before: removing a mount point
/// on the host takes the mount away inside a sandbox that still runs.
static STANDING: LazyLock<Mutex<HashMap<PathBuf, usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(super) fn is_standing(path: &Path) -> bool {
    STANDING
        .lock()
        .map(|standing| standing.contains_key(path))
        .unwrap_or(false)
}

pub(super) fn stand_on(paths: &[PathBuf]) {
    if let Ok(mut standing) = STANDING.lock() {
        for path in paths {
            *standing.entry(path.clone()).or_default() += 1;
        }
    }
}

/// The command on `paths` is done: each that no other command stands on is taken away
/// if it is still the empty placeholder bubblewrap made. Something put in a placeholder
/// folder from outside the sandbox keeps it.
pub(super) fn step_off(paths: &[PathBuf]) {
    let Ok(mut standing) = STANDING.lock() else {
        return;
    };
    for path in paths {
        let Some(count) = standing.get_mut(path) else {
            continue;
        };
        *count -= 1;
        if *count > 0 {
            continue;
        }
        standing.remove(path);
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.is_dir() => {
                let _ = std::fs::remove_dir(path);
            }
            Ok(meta) if meta.is_file() && meta.len() == 0 => {
                let _ = std::fs::remove_file(path);
            }
            _ => {}
        }
    }
}

/// A command under bubblewrap, and the placeholders it stands on.
pub(super) fn command(
    policy: SandboxPolicy,
    shell: &str,
    places: &Places,
) -> Option<(tokio::process::Command, Vec<PathBuf>)> {
    let bwrap = bwrap()?;
    let empty = empty_file()?;
    let mounts = mounts(policy, places, &empty, found, is_standing)?;
    stand_on(&mounts.placeholders);
    let mut command = tokio::process::Command::new(bwrap);
    command.args(&mounts.args).arg(shell);
    Some((command, mounts.placeholders))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(mounts: &Mounts) -> Vec<String> {
        mounts
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    /// Where `flag` binds or mounts `path`, by position.
    fn at(args: &[String], flag: &str, path: &str) -> Option<usize> {
        args.windows(2)
            .position(|pair| pair[0] == flag && pair[1] == path)
            .or_else(|| {
                args.windows(3)
                    .position(|three| three[0] == flag && three[2] == path)
            })
    }

    fn places() -> Places {
        Places {
            writable: vec![PathBuf::from("/w")],
            private: vec![PathBuf::from("/w/secret"), PathBuf::from("/p/key")],
            shown: Vec::new(),
            guarded: vec![
                PathBuf::from("/w/.git/config"),
                PathBuf::from("/w/.git/hooks"),
                PathBuf::from("/w/.git/config.worktree"),
            ],
            guarded_entries: vec![PathBuf::from("/w/.git"), PathBuf::from("/w/.git/commondir")],
            roots: vec![PathBuf::from("/w"), PathBuf::from("/top")],
            visible: vec![PathBuf::from("/w"), PathBuf::from(format!("{TMP}/proj"))],
            servers: vec![PathBuf::from("/run/user/1000")],
            protected: vec![PathBuf::from("/w/sub/.vscode")],
            agent_socket: Some(PathBuf::from("/run/user/1000/ssh")),
            temp: None,
        }
    }

    fn what(path: &Path) -> Found {
        match path.to_str().unwrap_or_default() {
            "/w/.git" | "/w/secret" | "/run/user/1000" => Found::Dir,
            "/w/.git/config" | "/p/key" | "/w/sub/.vscode" | "/w/.claude" => Found::Dir,
            p if p.starts_with("/w/.git/hooks") => Found::Dir,
            p if p == format!("{TMP}/proj") => Found::Dir,
            "/w" | "/top" | "/" => Found::Dir,
            _ => Found::Missing,
        }
    }

    #[test]
    fn what_is_shown_in_a_private_folder_is_bound_back_read_only_before_it_shuts() {
        let empty = Path::new("/e");
        let mut places = places();
        places.shown = vec![PathBuf::from("/w/secret/project/memory")];
        let mounts = mounts(SandboxPolicy::Workspace, &places, empty, what, |_| false).unwrap();
        let args = args(&mounts);
        let emptied = at(&args, "--tmpfs", "/w/secret").unwrap();
        let shown = at(&args, "--ro-bind", "/w/secret/project/memory").unwrap();
        let shut = at(&args, "--remount-ro", "/w/secret").unwrap();
        assert!(emptied < shown && shown < shut, "{args:?}");
        assert!(at(&args, "--bind", "/w/secret/project/memory").is_none());
    }

    #[test]
    fn the_workspace_writes_its_places_and_nothing_under_what_stays_shut() {
        let empty = Path::new("/e");
        let mounts = mounts(SandboxPolicy::Workspace, &places(), empty, what, |_| false).unwrap();
        let args = args(&mounts);
        let root = at(&args, "--ro-bind", "/").unwrap();
        let work = at(&args, "--bind", "/w").unwrap();
        assert!(root < work, "{args:?}");
        assert!(
            at(&args, "--bind", TMP).is_some(),
            "the workspace writes /tmp"
        );
        assert!(
            !args.contains(&"--unshare-net".to_string()),
            "it has network"
        );
        // Git's own files: config and hooks read-only, the .git folder pinned in place.
        let config = at(&args, "--ro-bind", "/w/.git/config").unwrap();
        assert!(config > work);
        assert!(at(&args, "--bind", "/w/.git").is_some());
        assert!(at(&args, "--ro-bind", "/w/.git/hooks").is_some());
        // A missing config.worktree gets a placeholder; commondir can't, as git would
        // refuse an empty one.
        assert!(at(&args, "--ro-bind", "/w/.git/config.worktree").is_some());
        assert!(
            !args.iter().any(|arg| arg.ends_with("commondir")),
            "{args:?}"
        );
        // The top folders: .claude read-only where it is, the rest held empty.
        assert!(at(&args, "--ro-bind", "/w/.claude").is_some());
        assert!(at(&args, "--tmpfs", "/w/.agents").is_some());
        assert!(at(&args, "--remount-ro", "/w/.agents").is_some());
        // The repository's top isn't writable here, so it needs none.
        assert!(at(&args, "--tmpfs", "/top/.claude").is_none());
        assert!(at(&args, "--ro-bind", "/w/sub/.vscode").is_some());
        let mut placeholders = mounts.placeholders.clone();
        placeholders.sort();
        assert_eq!(
            placeholders,
            [
                "/w/.agents",
                "/w/.git/config.worktree",
                "/w/.idea",
                "/w/.vscode"
            ]
            .map(PathBuf::from)
        );
        // Private places and servers are emptied last, so nothing reopens them; a
        // missing one is left alone. The ssh agent comes back through.
        let secret = at(&args, "--tmpfs", "/w/secret").unwrap();
        assert!(secret > config);
        assert!(at(&args, "--ro-bind", "/p/key").is_none(), "a folder here");
        assert!(at(&args, "--remount-ro", "/w/secret").is_some());
        assert!(at(&args, "--tmpfs", "/run/user/1000").is_some());
        assert!(
            at(&args, "--remount-ro", "/run/user/1000").is_none(),
            "the agent's socket is bound back into it"
        );
        let agent = at(&args, "--bind", "/run/user/1000/ssh").unwrap();
        assert!(agent > at(&args, "--tmpfs", "/run/user/1000").unwrap());
        assert_eq!(args.last().map(String::as_str), Some("--"));
    }

    #[test]
    fn git_folders_the_policy_doesnt_write_are_never_opened() {
        // A repository at home: its git folder isn't writable, so pinning the folder
        // in place must not bind it writable, and no placeholder can go in it.
        let empty = Path::new("/e");
        let places = Places {
            writable: vec![PathBuf::from("/home/u/project")],
            guarded: vec![PathBuf::from("/home/u/.git/hooks")],
            guarded_entries: vec![PathBuf::from("/home/u/.git")],
            ..Places::default()
        };
        let found = |path: &Path| match path.to_str() {
            Some("/home/u/.git") => Found::Dir,
            Some("/home/u/project") => Found::Dir,
            _ => Found::Missing,
        };
        let mounts = mounts(SandboxPolicy::Workspace, &places, empty, found, |_| false).unwrap();
        let args = args(&mounts);
        assert!(at(&args, "--bind", "/home/u/.git").is_none(), "{args:?}");
        assert!(at(&args, "--ro-bind", "/home/u/.git").is_some(), "{args:?}");
        assert!(mounts.placeholders.is_empty(), "{:?}", mounts.placeholders);
    }

    #[test]
    fn read_only_writes_a_fresh_tmp_and_reaches_the_network_only_when_bound_for_auto() {
        let empty = Path::new("/e");
        for network in [false, true] {
            let mounts = mounts(
                SandboxPolicy::ReadOnly { network },
                &places(),
                empty,
                what,
                |_| false,
            )
            .unwrap();
            let args = args(&mounts);
            assert_eq!(args.contains(&"--unshare-net".to_string()), !network);
            assert!(at(&args, "--bind", "/w").is_none(), "{args:?}");
            assert!(at(&args, "--bind", TMP).is_none());
            let tmp = at(&args, "--tmpfs", TMP).unwrap();
            let project = at(&args, "--ro-bind", &format!("{TMP}/proj")).unwrap();
            assert!(project > tmp, "the project in /tmp still shows");
            assert!(mounts.placeholders.is_empty());
            assert!(at(&args, "--tmpfs", "/w/secret").is_some());
        }
        assert!(mounts(SandboxPolicy::Off, &places(), empty, what, |_| false).is_none());
    }

    #[test]
    fn a_placeholder_another_command_stands_on_stays_one() {
        let empty = Path::new("/e");
        let mut places = places();
        places.guarded.clear();
        places.guarded_entries.clear();
        // `.vscode` exists, as another command's placeholder: this one stands on it too,
        // so the first can't take it away from under it.
        let standing = |path: &Path| path == Path::new("/w/.vscode");
        let found = |path: &Path| match path.to_str() {
            Some("/w/.vscode") => Found::Dir,
            _ => what(path),
        };
        let mounts = mounts(SandboxPolicy::Workspace, &places, empty, found, standing).unwrap();
        assert!(mounts.placeholders.contains(&PathBuf::from("/w/.vscode")));
    }

    #[test]
    fn a_placeholder_goes_when_the_last_command_on_it_is_done() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join(".claude");
        let file = dir.path().join("commondir");
        let kept = dir.path().join(".vscode");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(&file, b"").unwrap();
        std::fs::create_dir(&kept).unwrap();
        std::fs::write(kept.join("settings.json"), "{}").unwrap();
        let all = vec![folder.clone(), file.clone(), kept.clone()];
        stand_on(&all);
        stand_on(&all[..1]);
        step_off(&all);
        assert!(folder.exists(), "another command still stands on it");
        assert!(!file.exists());
        assert!(kept.exists(), "what someone put in from outside keeps it");
        step_off(&all[..1]);
        assert!(!folder.exists());
        assert!(!is_standing(&folder));
    }

    #[test]
    fn protected_names_are_found_three_folders_down_and_not_inside_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().canonicalize().unwrap();
        for folder in [
            "a/.vscode/x",
            "a/b/.git/hooks",
            "a/b/c/d/.vscode",
            "node_modules/m/.vscode",
        ] {
            std::fs::create_dir_all(top.join(folder)).unwrap();
        }
        std::fs::write(top.join("a/.envrc"), "").unwrap();
        std::fs::write(top.join("a/.vscode/settings.json"), "{}").unwrap();
        let mut found = protected_below(std::slice::from_ref(&top));
        found.sort();
        assert_eq!(
            found,
            vec![
                top.join("a/.envrc"),
                top.join("a/.vscode"),
                top.join("a/b/.git/hooks")
            ]
        );
    }
}
