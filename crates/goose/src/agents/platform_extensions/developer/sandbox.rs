//! Seatbelt sandbox for the shell tool (lysogen; macOS `sandbox-exec`).
//!
//! - `Workspace`: commands may write only under the working directory, the temp
//!   directories and common tool caches (plus `GOOSE_SHELL_SANDBOX_WRITABLE`).
//!   Network is allowed. Writes to dotfiles, keys and launch agents are refused.
//! - `ReadOnly` (plan mode): no writes outside the per-user temp directory, no
//!   network.
//!
//! Both policies also keep the shell away from other agents and from the routes out of
//! the sandbox: it can neither read nor connect to other sessions' transcripts, memory
//! and inbox sockets (Claude Code's, pi's and lysogen's own; messages to other agents go
//! through `peer_send`, where permissions apply), and it cannot reach the services that
//! raise an admin password prompt (`authd`), launch apps outside the sandbox (Launch
//! Services) or script other apps (Apple Events). A `/goal` run on GLM-5.3 that met a
//! root-owned path tried all of these before it was stopped.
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
    ReadOnly,
}

impl SandboxPolicy {
    /// The policy outside plan mode: `GOOSE_SHELL_SANDBOX` is `workspace` (the default)
    /// or `off`. Where no sandbox exists, it is off.
    pub fn configured() -> Self {
        let setting = Config::global()
            .get_param::<String>("GOOSE_SHELL_SANDBOX")
            .unwrap_or_else(|_| "workspace".to_string());
        match setting.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "false" | "0" => SandboxPolicy::Off,
            _ if available() => SandboxPolicy::Workspace,
            _ => SandboxPolicy::Off,
        }
    }
}

/// Whether the shell can be sandboxed here. `sandbox-exec` existing is not enough: macOS
/// refuses to apply a sandbox inside one (`sandbox_apply: Operation not permitted`), so
/// a lysogen that is itself sandboxed cannot sandbox its shell. One probe, cached.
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
    if let Some(home) = dirs::home_dir() {
        paths.extend(CACHES.iter().map(|cache| home.join(cache)));
    }
    if let Ok(extra) = Config::global().get_param::<String>("GOOSE_SHELL_SANDBOX_WRITABLE") {
        paths.extend(
            extra
                .split(':')
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(PathBuf::from),
        );
    }
    paths
        .into_iter()
        .map(|path| path.canonicalize().unwrap_or(path))
        .collect()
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

/// The Seatbelt profile for `policy`, naming `writable` paths `W0`, `W1`, ... and
/// `private` paths `P0`, `P1`, ...
fn profile(policy: SandboxPolicy, writable: usize, private: usize) -> Option<String> {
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
        SandboxPolicy::Off => return None,
        // Never an empty `(allow file-write*)`: with no filter it allows every write.
        SandboxPolicy::Workspace => {
            text.push_str("(allow file-write*\n  (subpath \"/private/tmp\")\n");
            for i in 0..writable {
                text.push_str(&format!("  (subpath (param \"W{i}\"))\n"));
            }
            text.push_str(")\n");
        }
        SandboxPolicy::ReadOnly => text.push_str("(deny network*)\n"),
    }
    if private > 0 {
        let places: String = (0..private)
            .map(|i| format!("  (subpath (param \"P{i}\"))\n"))
            .collect();
        let sockets: String = (0..private)
            .map(|i| format!("  (remote unix-socket (subpath (param \"P{i}\")))\n"))
            .collect();
        text.push_str(&format!("(deny file-read*\n{places})\n"));
        text.push_str(&format!("(deny network-outbound\n{sockets})\n"));
    }
    text.push_str(ESCAPES);
    Some(text)
}

/// A command that runs `shell` under `policy`, or `None` when the policy is off.
/// The caller adds the shell's own arguments.
pub fn sandboxed(
    policy: SandboxPolicy,
    shell: &str,
    working_dir: Option<&Path>,
) -> Option<tokio::process::Command> {
    let paths = match policy {
        SandboxPolicy::Workspace => writable(working_dir),
        _ => Vec::new(),
    };
    command(policy, shell, &paths, &private(working_dir))
}

fn command(
    policy: SandboxPolicy,
    shell: &str,
    writable: &[PathBuf],
    private: &[PathBuf],
) -> Option<tokio::process::Command> {
    let profile = profile(policy, writable.len(), private.len())?;
    let mut command = tokio::process::Command::new(SANDBOX_EXEC);
    for (i, path) in writable.iter().enumerate() {
        command.arg("-D").arg(format!("W{i}={}", path.display()));
    }
    for (i, path) in private.iter().enumerate() {
        command.arg("-D").arg(format!("P{i}={}", path.display()));
    }
    command.arg("-p").arg(profile).arg(shell);
    Some(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_profile_ever_allows_every_write() {
        for policy in [SandboxPolicy::Workspace, SandboxPolicy::ReadOnly] {
            for writable in [0, 2] {
                let text = profile(policy, writable, 1).unwrap();
                assert!(!text.contains("(allow file-write*)"), "{text}");
                assert!(!text.contains("(deny file-read*)"), "{text}");
                assert!(text.contains("com.apple.authd"), "{text}");
                assert!(text.contains("(remote unix-socket (subpath (param \"P0\")))"));
            }
        }
        assert!(profile(SandboxPolicy::Off, 3, 3).is_none());
        let read_only = profile(SandboxPolicy::ReadOnly, 0, 0).unwrap();
        assert!(read_only.contains("(deny network*)"));
        assert!(
            !read_only.contains("/private/tmp"),
            "a project may live in /tmp"
        );
        assert!(profile(SandboxPolicy::Workspace, 0, 0)
            .unwrap()
            .contains("/private/tmp"));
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
            let mut command = sandboxed(policy, "/bin/sh", Some(dir)).unwrap();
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
                ".lysogen-sandbox-probe-{tag}-{}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).ok()?;
            Some(dir)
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
                    let mut command = command(
                        SandboxPolicy::Workspace,
                        "/bin/sh",
                        std::slice::from_ref(&work),
                        &private,
                    )
                    .unwrap();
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

        #[tokio::test]
        async fn read_only_refuses_writes_and_network() {
            if !available() {
                return;
            }
            let Some(work) = outside("readonly") else {
                return;
            };
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let wrote = runs(SandboxPolicy::ReadOnly, &work, "echo hi > plan.txt").await;
            let read = runs(SandboxPolicy::ReadOnly, &work, "ls >/dev/null").await;
            let dialed = runs(
                SandboxPolicy::ReadOnly,
                &work,
                &format!("/usr/bin/nc -z -w 2 127.0.0.1 {port}"),
            )
            .await;
            let dialed_outside_plan = runs(
                SandboxPolicy::Workspace,
                &work,
                &format!("/usr/bin/nc -z -w 2 127.0.0.1 {port}"),
            )
            .await;
            std::fs::remove_dir_all(&work).unwrap();
            assert!(read, "plan mode must still read");
            assert!(!wrote, "plan mode must not write");
            assert!(!dialed, "plan mode must not reach the network");
            assert!(dialed_outside_plan, "the workspace policy allows network");
        }
    }
}
