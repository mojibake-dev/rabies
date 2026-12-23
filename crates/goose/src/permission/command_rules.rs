//! rabies: shell commands that ask first. Two lists name them: the user's
//! (`RABIES_ASK_COMMANDS`, such as `ssh` or `ssh:db1` for one host) and a built-in one of
//! steps that can't be undone, such as formatting a filesystem or writing over a raw
//! device. The sandbox keeps a local command to the working tree, but it can't see into
//! another machine: `ssh host '…'` runs there with nothing between it and the disk, so a
//! listed step asks wherever it runs.
//!
//! The user's list and the steps that wreck a machine ask in every mode. The steps that
//! only throw work away (git's, and a forced delete over ssh) run in auto mode without
//! asking, as Claude Code's `bypassPermissions` runs everything but explicit ask rules
//! and removals of critical paths
//! (<https://code.claude.com/docs/en/permission-modes>); a forced delete of one of those
//! over ssh still asks.
//!
//! A command is parsed, not searched: the bash grammar Codex CLI uses for the same check
//! (tree-sitter-bash, <https://github.com/tree-sitter/tree-sitter-bash>; Codex's
//! `is_dangerous_command`, <https://github.com/openai/codex/blob/main/codex-rs/shell-command/src/command_safety/is_dangerous_command.rs>)
//! finds every simple command in a line, including those joined by `&&`, `|` or `;`
//! and those inside `$(…)`, since a rule holds for any subcommand that matches it, as
//! Claude Code's ask rules do, auto mode included
//! (<https://code.claude.com/docs/en/permissions#compound-commands>). A rule matches a
//! command's own name, so `grep dd notes` stays
//! quiet. Wrappers are looked through to the command they run (`sudo`, `env`, `nice`,
//! `xargs`, `sh -c '…'`, and `ssh host '…'`, whose words ssh joins and hands the remote
//! shell, per ssh(1)), and a command nested past [`MAX_DEPTH`] asks, as Codex fails
//! closed there.

use regex::Regex;
use std::sync::LazyLock;
use tree_sitter::{Node, Parser};

/// The user's list, written `RABIES_ASK_COMMANDS` in the config file and environment:
/// command names, each optionally `name:text` to ask only when an argument holds `text`.
pub const ASK_COMMANDS_KEY: &str = "GOOSE_ASK_COMMANDS";

/// Wrappers looked through before a command is too deep to check.
const MAX_DEPTH: usize = 8;

/// How much of a command a question shows; the confirmation shows the whole call too.
const SHOWN_CHARS: usize = 120;

/// The user's list.
pub fn ask_commands() -> Vec<String> {
    crate::config::Config::global()
        .get_param::<Vec<String>>(ASK_COMMANDS_KEY)
        .unwrap_or_default()
}

/// What a shell call must ask first: the built-in list's reasons, those that wreck a
/// machine (`irreversible`) and those that only throw work away (`work`), and the
/// user's (`listed`), each empty when nothing matched.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Asks {
    pub irreversible: Vec<String>,
    pub work: Vec<String>,
    pub listed: Vec<String>,
}

impl Asks {
    pub fn is_empty(&self) -> bool {
        self.irreversible.is_empty() && self.work.is_empty() && self.listed.is_empty()
    }

    /// The question's text: every reason, the built-in ones first.
    pub fn reason(&self) -> String {
        self.irreversible
            .iter()
            .chain(&self.work)
            .chain(&self.listed)
            .cloned()
            .collect::<Vec<_>>()
            .join(". ")
    }
}

/// What the shell call with `arguments` must ask first, given the user's `rules`.
pub fn asks(
    arguments: Option<&serde_json::Map<String, serde_json::Value>>,
    rules: &[String],
) -> Asks {
    arguments
        .and_then(|arguments| arguments.get("command"))
        .and_then(serde_json::Value::as_str)
        .map(|command| asks_for(command, rules))
        .unwrap_or_default()
}

/// What `script` must ask first, given the user's `rules`.
pub fn asks_for(script: &str, rules: &[String]) -> Asks {
    let mut found = Found::default();
    commands(script, false, 0, &mut found);
    let mut asks = Asks::default();
    for reason in found.reasons {
        push_once(&mut asks.irreversible, reason);
    }
    for command in &found.commands {
        if let Some(loss) = irreversible(command) {
            let shown = crate::utils::safe_truncate(
                &std::iter::once(command.name.as_str())
                    .chain(command.args.iter().map(String::as_str))
                    .collect::<Vec<_>>()
                    .join(" "),
                SHOWN_CHARS,
            );
            let reason = if command.remote {
                format!("Over ssh, this runs `{shown}`, which can't be undone")
            } else {
                format!("This runs `{shown}`, which can't be undone")
            };
            let reasons = match loss {
                Loss::Machine => &mut asks.irreversible,
                Loss::Work => &mut asks.work,
            };
            push_once(reasons, reason);
        }
        if let Some((name, text)) = listed(command, rules) {
            let with = text
                .map(|text| format!(" with `{text}`"))
                .unwrap_or_default();
            push_once(
                &mut asks.listed,
                format!("This command runs `{name}`{with}, which you asked to confirm first"),
            );
        }
    }
    asks
}

fn push_once(reasons: &mut Vec<String>, reason: String) {
    if !reasons.contains(&reason) {
        reasons.push(reason);
    }
}

/// One simple command: its name (without a path) and arguments, and whether it runs on
/// another machine.
#[derive(Debug)]
struct Command {
    name: String,
    args: Vec<String>,
    remote: bool,
}

#[derive(Default)]
struct Found {
    commands: Vec<Command>,
    /// Reasons that don't belong to one command: a write to a device by redirection, a
    /// command nested too deep.
    reasons: Vec<String>,
}

fn commands(script: &str, remote: bool, depth: usize, found: &mut Found) {
    if depth > MAX_DEPTH {
        found
            .reasons
            .push("This command nests commands too deeply to check".to_string());
        return;
    }
    let mut parser = Parser::new();
    if parser
        .set_language(&tree_sitter_bash::LANGUAGE.into())
        .is_err()
    {
        return;
    }
    let Some(tree) = parser.parse(script, None) else {
        return;
    };
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        match node.kind() {
            "command" => {
                let words = command_words(node, script);
                if !words.is_empty() {
                    run(words, remote, depth, found);
                }
            }
            "file_redirect" => {
                if let Some(device) = device_written(node, script) {
                    let reason = if remote {
                        format!("Over ssh, this writes to `{device}`, which can't be undone")
                    } else {
                        format!("This writes to `{device}`, which can't be undone")
                    };
                    push_once(&mut found.reasons, reason);
                }
            }
            _ => {}
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
}

/// The name and arguments of a `command` node, each as the shell would pass it where it
/// can be read from the source, else as written.
fn command_words(node: Node, src: &str) -> Vec<String> {
    let Some(name) = node.child_by_field_name("name") else {
        return Vec::new();
    };
    let mut words = vec![word(name, src)];
    let mut cursor = node.walk();
    words.extend(
        node.children_by_field_name("argument", &mut cursor)
            .map(|argument| word(argument, src)),
    );
    words
}

fn word(node: Node, src: &str) -> String {
    let text = node.utf8_text(src.as_bytes()).unwrap_or_default();
    match node.kind() {
        "command_name" => node
            .named_child(0)
            .map(|inner| word(inner, src))
            .unwrap_or_else(|| text.to_string()),
        "raw_string" => text
            .strip_prefix('\'')
            .and_then(|text| text.strip_suffix('\''))
            .unwrap_or(text)
            .to_string(),
        "string" => unescape(
            text.strip_prefix('"')
                .and_then(|text| text.strip_suffix('"'))
                .unwrap_or(text),
            |next| matches!(next, '$' | '`' | '"' | '\\' | '\n'),
        ),
        "concatenation" => {
            let mut cursor = node.walk();
            node.named_children(&mut cursor)
                .map(|part| word(part, src))
                .collect()
        }
        "word" => unescape(text, |_| true),
        _ => text.to_string(),
    }
}

/// Quote removal for a backslash, as bash does it: outside quotes it escapes any
/// character, inside double quotes only `$`, `` ` ``, `"`, `\` and a newline, and an
/// escaped newline joins the lines (bash(1), QUOTING).
fn unescape(text: &str, escapes: impl Fn(char) -> bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(char) = chars.next() {
        match (char, chars.peek().copied()) {
            ('\\', Some(next)) if escapes(next) => {
                chars.next();
                if next != '\n' {
                    out.push(next);
                }
            }
            _ => out.push(char),
        }
    }
    out
}

/// The device a redirection writes to: `> /dev/disk2`, not `> /dev/null`.
fn device_written(node: Node, src: &str) -> Option<String> {
    let mut cursor = node.walk();
    let writes = node
        .children(&mut cursor)
        .any(|child| matches!(child.kind(), ">" | ">>" | ">|" | "&>" | "&>>"));
    let destination = word(node.child_by_field_name("destination")?, src);
    (writes && is_device(&destination)).then_some(destination)
}

/// A device file other than the ones that hold no data (`/dev/null`, a terminal, a
/// standard stream).
fn is_device(path: &str) -> bool {
    static HARMLESS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^/dev/(null|zero|u?random|std(in|out|err)|tty\w*|pts/\d+|fd/\d+)$").unwrap()
    });
    path.starts_with("/dev/") && !HARMLESS.is_match(path)
}

/// Records a command, then whatever it runs in turn.
fn run(words: Vec<String>, remote: bool, depth: usize, found: &mut Found) {
    let name = words[0].rsplit('/').next().unwrap_or_default().to_string();
    let args = words[1..].to_vec();
    match name.as_str() {
        "sh" | "bash" | "zsh" | "dash" | "ksh" | "mksh" | "ash" => {
            let script = args
                .iter()
                .position(|arg| arg.starts_with('-') && !arg.starts_with("--") && arg.contains('c'))
                .and_then(|at| args.get(at + 1));
            if let Some(script) = script {
                commands(script, remote, depth + 1, found);
            }
        }
        "eval" => commands(&args.join(" "), remote, depth + 1, found),
        "ssh" => {
            if let Some(remote_command) = ssh_command(&args) {
                commands(&remote_command, true, depth + 1, found);
            }
        }
        _ => {
            if let Some(inner) = wrapped(&name, &args) {
                if !inner.is_empty() {
                    run(inner, remote, depth + 1, found);
                }
            }
        }
    }
    found.commands.push(Command { name, args, remote });
}

/// The command a wrapper runs: its words after the wrapper's own options and operands.
fn wrapped(name: &str, args: &[String]) -> Option<Vec<String>> {
    // (options that take a value, operands before the command)
    let (valued, operands): (&[&str], usize) = match name {
        "sudo" => (
            &[
                "-u", "-g", "-h", "-p", "-C", "-D", "-R", "-r", "-T", "-t", "-U",
            ],
            0,
        ),
        "doas" => (&["-u", "-C"], 0),
        "nice" => (&["-n"], 0),
        "ionice" => (&["-c", "-n", "-p"], 0),
        "nohup" | "time" | "exec" => (&["-a"], 0),
        "timeout" => (&["-s", "-k"], 1),
        "xargs" => (
            &["-I", "-n", "-P", "-L", "-s", "-d", "-E", "-a", "-R", "-S"],
            0,
        ),
        "stdbuf" => (&["-i", "-o", "-e"], 0),
        "chroot" => (&[], 1),
        "command" if !args.iter().any(|arg| arg == "-v" || arg == "-V") => (&[], 0),
        "env" => return Some(env_command(args)),
        _ => return None,
    };
    let mut rest = args.iter();
    let mut words: Vec<String> = Vec::new();
    let mut operands_left = operands;
    while let Some(arg) = rest.next() {
        if arg == "--" {
            continue;
        }
        if words.is_empty() && arg.starts_with('-') && arg.len() > 1 {
            if valued.contains(&arg.as_str()) {
                rest.next();
            }
            continue;
        }
        if words.is_empty() && operands_left > 0 {
            operands_left -= 1;
            continue;
        }
        words.push(arg.clone());
        words.extend(rest.by_ref().cloned());
    }
    Some(words)
}

/// The command `env` runs, after its options and `NAME=value` settings.
fn env_command(args: &[String]) -> Vec<String> {
    let mut rest = args.iter().peekable();
    while let Some(arg) = rest.peek() {
        if matches!(arg.as_str(), "-u" | "-C" | "--unset" | "--chdir") {
            rest.next();
            rest.next();
        } else if arg.starts_with('-')
            || arg
                .split_once('=')
                .is_some_and(|(name, _)| !name.is_empty())
        {
            rest.next();
        } else {
            break;
        }
    }
    rest.cloned().collect()
}

/// The command `ssh` sends: its words after the options and the destination, joined with
/// spaces as ssh joins them for the remote shell (ssh(1)). `None` for a login shell.
fn ssh_command(args: &[String]) -> Option<String> {
    // ssh(1): the options that take an argument.
    const VALUED: &str = "BbcDEeFIiJLlmOoPpQRSWw";
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        if arg == "--" {
            rest.next()?;
            break;
        }
        match arg.strip_prefix('-') {
            Some(flags) if !flags.is_empty() => {
                // `-p 22` takes the next word; `-p22` and `-vp22` hold it already.
                let takes_next = flags
                    .char_indices()
                    .find(|(_, flag)| VALUED.contains(*flag))
                    .is_some_and(|(at, _)| at + 1 == flags.len());
                if takes_next {
                    rest.next();
                }
            }
            _ => break,
        }
    }
    let command: Vec<&str> = rest.map(String::as_str).collect();
    (!command.is_empty()).then(|| command.join(" "))
}

/// A user rule `command` matches: `name`, or `name:text` with `text` in an argument.
fn listed<'a>(command: &Command, rules: &'a [String]) -> Option<(&'a str, Option<&'a str>)> {
    rules
        .iter()
        .map(|rule| match rule.trim().split_once(':') {
            Some((name, text)) => (name, Some(text)),
            None => (rule.trim(), None),
        })
        .find(|(name, text)| {
            command.name == *name
                && text.is_none_or(|text| command.args.iter().any(|arg| arg.contains(text)))
        })
}

/// A step that can't be undone: the command's name, a pattern its arguments must hold
/// (none: any), a pattern that exempts it (its listing or dry-run form), whether it asks
/// only on another machine (where the sandbox doesn't reach), and what it loses. Each is
/// a class that reads the same on more than one system, and none of it is ever shown to
/// the model: a question names only the command.
struct Rule {
    name: &'static str,
    when: Option<&'static str>,
    unless: Option<&'static str>,
    remote_only: bool,
    loses: Loss,
}

/// What a step that can't be undone loses: the machine (a disk, a pool, the boot chain,
/// a critical path), which asks in every mode, or work (uncommitted changes, a remote's
/// history, files deleted over ssh), which auto mode runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Loss {
    Machine,
    Work,
}

const fn rule(
    name: &'static str,
    when: Option<&'static str>,
    unless: Option<&'static str>,
) -> Rule {
    Rule {
        name,
        when,
        unless,
        remote_only: false,
        loses: Loss::Machine,
    }
}

/// A [`Rule`] with its patterns compiled.
struct Compiled {
    name: Regex,
    when: Option<Regex>,
    unless: Option<Regex>,
    remote_only: bool,
    loses: Loss,
}

static IRREVERSIBLE: LazyLock<Vec<Compiled>> = LazyLock::new(|| {
    static RULES: &[Rule] = &[
        // An erase aimed at a device (a copy onto one is checked in `irreversible`).
        rule("shred|blkdiscard", None, None),
        rule(
            "wipefs",
            Some(r"(^|\s)(-\w*a\w*|--all|-o|--offset)(\s|=|$)"),
            None,
        ),
        rule(
            "flashrom",
            Some(r"(^|\s)(-\w*[wE]\w*|--write|--erase)(\s|$)"),
            None,
        ),
        // A new filesystem on a device.
        rule(
            r"mkfs(\..+)?|mke2fs|mkswap|mkdosfs|mkntfs|mkexfatfs|newfs(_\w+)?",
            None,
            None,
        ),
        // Partition tables: the listing forms stay quiet.
        rule(
            "fdisk",
            None,
            Some(r"(^|\s)(-l|--list|-x|--list-details|-s|--getsz)(\s|$)"),
        ),
        rule(
            "sfdisk",
            None,
            Some(
                r"(^|\s)(-l|--list|-d|--dump|-J|--json|-s|--show-size|-V|--verify|-n|--no-act|-g|--show-geometry)(\s|$)",
            ),
        ),
        rule(
            "sgdisk|gdisk",
            None,
            Some(
                r"(^|\s)(-p|--print|-v|--verify|-P|--pretend|-L|--list-types|-O|--print-mbr|-i\S*|--info\S*)(\s|$)",
            ),
        ),
        rule(
            "parted",
            Some(
                r"(^|\s)(mklabel|mktable|mkpart|mkpartfs|rm|resizepart|resize|rescue|move|mkfs)(\s|$)",
            ),
            None,
        ),
        rule(
            "gpart",
            Some(
                r"^(create|destroy|delete|add|modify|resize|set|unset|bootcode|restore|recover)(\s|$)",
            ),
            None,
        ),
        rule(
            "diskutil",
            Some(
                r"^((apfs|cs|ar)\s+)?(erase\w*|reformat|zeroDisk|randomDisk|secureErase|partitionDisk|splitPartition|mergePartitions|resizeVolume|delete\w*)(\s|$)",
            ),
            None,
        ),
        // Pools, volumes and datasets.
        rule(
            "zpool",
            // `import -f` takes a pool another system may be using; `-F`, `-X` and
            // `clear -F` recover by discarding the last transactions (zpool-import(8)).
            Some(
                r"^(destroy|labelclear|create|upgrade|import(\s.*)?\s-\w*[fFX]\w*|clear(\s.*)?\s-\w*F\w*)(\s|$)",
            ),
            None,
        ),
        rule(
            "zfs",
            Some(r"^(destroy|rollback|change-key|(recv|receive)\s.*-\w*F)(\s|$)"),
            None,
        ),
        rule("bectl|beadm", Some(r"^destroy(\s|$)"), None),
        rule("lvremove|vgremove|pvremove|lvreduce|pvcreate", None, None),
        rule(
            "mdadm",
            Some(r"(^|\s)(-C|--create|--zero-superblock)(\s|$)"),
            None,
        ),
        rule(
            "btrfs",
            Some(r"^(subvolume|sub)\s+(delete|del)(\s|$)"),
            None,
        ),
        // Encrypted volumes.
        rule(
            "cryptsetup",
            Some(
                r"(^|\s)(luksFormat|erase|luksErase|luksKillSlot|luksRemoveKey|luksChangeKey)(\s|$)",
            ),
            None,
        ),
        rule("geli", Some(r"^(init|kill|delkey|setkey)(\s|$)"), None),
        // Boot entries, Secure Boot keys and the TPM.
        rule(
            "efibootmgr",
            Some(
                r"(^|\s)(-\w*[cBoaAnNOTt]\w*|--(create|create-only|delete-bootnum|bootorder|active|inactive|bootnext|delete-bootnext|delete-bootorder|timeout|delete-timeout))(\s|=|$)",
            ),
            None,
        ),
        rule("efivar", Some(r"(^|\s)(-\w*w\w*|--write)(\s|$)"), None),
        rule("efi-updatevar", None, None),
        rule(
            "sbctl",
            Some(r"^(enroll-keys|reset|remove-keys)(\s|$)"),
            None,
        ),
        rule(
            "mokutil",
            Some(
                r"(^|\s)(--import|--delete|--reset|--disable-validation|--enable-validation|--revoke-import|--revoke-delete)(\s|$)",
            ),
            None,
        ),
        rule("tpm2_clear|tpm2_evictcontrol|tpm2_changeauth", None, None),
        rule(
            "tpm2",
            Some(r"^(clear|evictcontrol|changeauth)(\s|$)"),
            None,
        ),
        // Work git can't bring back: uncommitted changes, untracked files, a remote's
        // history.
        Rule {
            loses: Loss::Work,
            ..rule(
                "git",
                Some(
                    r"(^|\s)(reset(\s.*)?\s--hard|clean(\s.*)?\s(-\w*f\w*|--force)|push(\s.*)?\s(-\w*f\w*|--force|--mirror))(\s|$)",
                ),
                Some(r"(^|\s)clean(\s.*)?\s(-\w*n\w*|--dry-run)(\s|$)"),
            )
        },
        // Deleting by force, where the sandbox doesn't reach; a critical path loses the
        // machine (see `critical_path`).
        Rule {
            name: "rm",
            when: Some(r"(^|\s)(-\w*[rRf]\w*|--recursive|--force)(\s|$)"),
            unless: None,
            remote_only: true,
            loses: Loss::Work,
        },
    ];
    RULES
        .iter()
        .map(|rule| Compiled {
            name: Regex::new(&format!("^({})$", rule.name)).unwrap(),
            when: rule.when.map(|when| Regex::new(when).unwrap()),
            unless: rule.unless.map(|unless| Regex::new(unless).unwrap()),
            remote_only: rule.remote_only,
            loses: rule.loses,
        })
        .collect()
});

/// Whether `command` is on the built-in list, and what it loses.
fn irreversible(command: &Command) -> Option<Loss> {
    // A copy onto a device: `dd of=`, or `tee` with a device among its files.
    let onto_device = match command.name.as_str() {
        "dd" => command
            .args
            .iter()
            .any(|arg| arg.strip_prefix("of=").is_some_and(is_device)),
        "tee" => command.args.iter().any(|arg| is_device(arg)),
        _ => false,
    };
    if onto_device {
        return Some(Loss::Machine);
    }
    let args = command.args.join(" ");
    let loses = IRREVERSIBLE
        .iter()
        .find(|rule| {
            rule.name.is_match(&command.name)
                && (command.remote || !rule.remote_only)
                && rule.when.as_ref().is_none_or(|when| when.is_match(&args))
                && !rule
                    .unless
                    .as_ref()
                    .is_some_and(|unless| unless.is_match(&args))
        })?
        .loses;
    if command.name == "rm" && command.args.iter().any(|arg| critical_path(arg)) {
        return Some(Loss::Machine);
    }
    Some(loses)
}

/// Whether a forced delete of `arg` takes a machine with it: the root, a folder just
/// under it (`/etc`, `/home`), or the home folder, which is where a command over ssh
/// starts, so `.` and `*` are it too. Claude Code's `bypassPermissions` still asks before
/// removing such paths (<https://code.claude.com/docs/en/permission-modes>).
fn critical_path(arg: &str) -> bool {
    if arg.starts_with('-') {
        return false;
    }
    let mut path = arg;
    while let Some(shorter) = path
        .strip_suffix("/*")
        .or_else(|| path.strip_suffix('*'))
        .or_else(|| path.strip_suffix('/'))
    {
        path = shorter;
    }
    matches!(path, "" | "." | ".." | "~" | "$HOME" | "${HOME}")
        || path
            .strip_prefix('/')
            .is_some_and(|rest| !rest.is_empty() && !rest.contains('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asks(script: &str) -> Asks {
        asks_for(script, &[])
    }

    fn asks_with(script: &str, rules: &[&str]) -> Asks {
        let rules: Vec<String> = rules.iter().map(|rule| rule.to_string()).collect();
        asks_for(script, &rules)
    }

    #[test]
    fn a_users_rule_asks_and_names_the_command() {
        let found = asks_with("ssh build-host uptime", &["ssh"]);
        assert_eq!(
            found.listed,
            ["This command runs `ssh`, which you asked to confirm first"]
        );
        assert!(found.irreversible.is_empty());
        assert!(asks("ssh build-host uptime").is_empty());
    }

    #[test]
    fn a_users_rule_for_one_host_asks_only_for_that_host() {
        assert_eq!(
            asks_with("ssh db1 uptime", &["ssh:db1"]).reason(),
            "This command runs `ssh` with `db1`, which you asked to confirm first"
        );
        assert!(asks_with("ssh web2 uptime", &["ssh:db1"]).is_empty());
    }

    #[test]
    fn a_listed_step_asks_however_it_is_wrapped() {
        for script in [
            "mkfs.ext4 /dev/sdb1",
            "echo ok && mkfs.ext4 /dev/sdb1",
            "ls; mkfs.ext4 /dev/sdb1 | tee log",
            "sh -c 'mkfs.ext4 /dev/sdb1'",
            "bash -lc \"mkfs.ext4 /dev/sdb1\"",
            "sudo mkfs.ext4 /dev/sdb1",
            "sudo -u root mkfs.ext4 /dev/sdb1",
            "nice -n 10 mkfs.ext4 /dev/sdb1",
            "env LANG=C mkfs.ext4 /dev/sdb1",
            "timeout 60 mkfs.ext4 /dev/sdb1",
            "/sbin/mkfs.ext4 /dev/sdb1",
            "echo $(mkfs.ext4 /dev/sdb1)",
            "ssh host mkfs.ext4 /dev/sdb1",
            "ssh -p 2222 -i key admin@host 'sudo mkfs.ext4 /dev/sdb1'",
            "ssh host \"sh -c 'mkfs.ext4 /dev/sdb1'\"",
        ] {
            let found = asks(script);
            assert_eq!(found.irreversible.len(), 1, "{script}: {found:?}");
            assert!(
                found.irreversible[0].contains("mkfs.ext4 /dev/sdb1`"),
                "{script}"
            );
            assert!(
                found.irreversible[0].ends_with("which can't be undone"),
                "{script}"
            );
        }
    }

    #[test]
    fn over_ssh_the_question_says_so() {
        let found = asks("ssh host 'zpool destroy tank'");
        assert_eq!(
            found.irreversible,
            ["Over ssh, this runs `zpool destroy tank`, which can't be undone".to_string()]
        );
    }

    #[test]
    fn forced_imports_recovery_and_key_changes_ask() {
        for script in [
            "zpool import -f tank",
            "zpool import -d /dev/disk -F tank",
            "zpool import -FX tank",
            "zpool clear -F tank",
            "zfs change-key -o keyformat=passphrase tank/home",
            "geli setkey -n 0 /dev/ada0p3",
            "cryptsetup luksChangeKey /dev/sda2",
        ] {
            assert!(!asks(script).is_empty(), "{script}");
        }
        for script in [
            "zpool import",
            "zpool import -d /dev/disk",
            "zpool clear tank",
        ] {
            assert!(asks(script).is_empty(), "{script}: {:?}", asks(script));
        }
    }

    #[test]
    fn writing_to_a_device_asks_and_to_null_does_not() {
        assert!(asks("dd if=image.iso of=/dev/disk4 bs=4m")
            .reason()
            .contains("can't be undone"));
        assert_eq!(
            asks("cat image.iso > /dev/sdc").reason(),
            "This writes to `/dev/sdc`, which can't be undone"
        );
        assert!(asks("xz -dc image.xz | sudo tee /dev/mmcblk0 >/dev/null")
            .reason()
            .contains("can't be undone"));
        assert!(asks("git log 2>/dev/null | tee log.txt").is_empty());
        assert!(asks("dd if=/dev/zero of=/dev/null count=1").is_empty());
        assert!(asks("make 2>/dev/null > /dev/stdout").is_empty());
        assert!(asks("dd if=/dev/disk4 of=backup.img").is_empty());
    }

    #[test]
    fn the_listing_and_dry_run_forms_stay_quiet() {
        for script in [
            "fdisk -l",
            "sfdisk --dump /dev/sda",
            "sgdisk -p /dev/sda",
            "parted /dev/sda print",
            "gpart show",
            "diskutil list",
            "zpool status",
            "zpool list -v",
            "zfs list -t snapshot",
            "efibootmgr -v",
            "efibootmgr",
            "git clean -n -d",
            "git clean --dry-run -f",
            "git reset --soft HEAD~1",
            "git push origin main",
            "cryptsetup luksDump /dev/sda2",
            "geli list",
            "tpm2 getcap properties-fixed",
            "rm -rf target",
        ] {
            assert!(asks(script).is_empty(), "{script}: {:?}", asks(script));
        }
    }

    #[test]
    fn a_listed_name_as_an_argument_stays_quiet() {
        for script in [
            "grep -r mkfs notes/",
            "echo 'zpool destroy tank' >> runbook.md",
            "man dd",
            "which mkfs.ext4",
            "command -v sgdisk",
        ] {
            assert!(asks(script).is_empty(), "{script}: {:?}", asks(script));
        }
    }

    #[test]
    fn deleting_by_force_asks_only_on_another_machine() {
        assert!(asks("rm -rf build").is_empty());
        let found = asks("ssh host rm -rf /var/db/app");
        assert!(found
            .reason()
            .starts_with("Over ssh, this runs `rm -rf /var/db/app`"));
        assert_eq!((found.irreversible.len(), found.work.len()), (0, 1));
    }

    #[test]
    fn a_forced_delete_of_a_critical_path_over_ssh_loses_the_machine() {
        for script in [
            "ssh host rm -rf /",
            "ssh host 'rm -rf /*'",
            "ssh host rm -rf /etc/",
            "ssh host 'rm -rf ~'",
            "ssh host 'rm -rf $HOME/'",
            "ssh host 'rm -rf .'",
            "ssh host 'rm -rf *'",
            "ssh host 'cd /srv && rm -rf build /home'",
        ] {
            let found = asks(script);
            assert_eq!(
                (found.irreversible.len(), found.work.len()),
                (1, 0),
                "{script}: {found:?}"
            );
        }
        for script in [
            "ssh host rm -rf /var/db/app",
            "ssh host 'rm -rf ~/build'",
            "ssh host 'rm -rf ./build/*'",
        ] {
            let found = asks(script);
            assert_eq!(
                (found.irreversible.len(), found.work.len()),
                (0, 1),
                "{script}: {found:?}"
            );
        }
    }

    #[test]
    fn git_steps_that_lose_work_ask_as_work() {
        for script in [
            "git reset --hard origin/main",
            "git clean -fdx",
            "git push --force origin main",
            "git push -f origin main",
            "git -C repo reset --hard",
        ] {
            let found = asks(script);
            assert!(found.reason().contains("`git "), "{script}");
            assert!(found.irreversible.is_empty(), "{script}: {found:?}");
            assert_eq!(found.work.len(), 1, "{script}: {found:?}");
        }
    }

    #[test]
    fn two_commands_in_one_line_ask_once_naming_the_listed_one() {
        let found = asks_with("ls /tmp && ssh host uptime", &["ssh"]);
        assert_eq!(found.listed.len(), 1);
        assert!(found.irreversible.is_empty());
        // One question for the call, naming each listed command once.
        let found = asks("zpool destroy a; zpool destroy b; zpool destroy a");
        assert_eq!(found.irreversible.len(), 2);
    }

    #[test]
    fn quoting_is_removed_as_the_shell_removes_it() {
        assert!(!asks("sh -c 'sh -c '\\''zpool destroy tank'\\'''").is_empty());
        assert!(!asks("bash -c \"ssh host \\\"zpool destroy tank\\\"\"").is_empty());
        assert!(!asks(r"z\pool destroy tank").is_empty());
    }

    #[test]
    fn nesting_past_the_limit_asks() {
        let mut script = "true".to_string();
        for _ in 0..=MAX_DEPTH {
            script = format!("sh -c {}", shell_words::quote(&script));
        }
        assert!(asks(&script).reason().contains("too deeply"));
    }

    #[test]
    fn ssh_options_and_destination_are_not_the_command() {
        assert_eq!(ssh_command(&["host".into()]), None);
        assert_eq!(
            ssh_command(&[
                "-p".into(),
                "22".into(),
                "host".into(),
                "ls".into(),
                "-l".into()
            ]),
            Some("ls -l".to_string())
        );
        assert_eq!(
            ssh_command(&["-vp22".into(), "host".into(), "uptime".into()]),
            Some("uptime".to_string())
        );
        assert_eq!(
            ssh_command(&[
                "-o".into(),
                "BatchMode=yes".into(),
                "-t".into(),
                "host".into(),
                "top".into()
            ]),
            Some("top".to_string())
        );
    }
}
