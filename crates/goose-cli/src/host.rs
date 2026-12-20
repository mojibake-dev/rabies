//! rabies hosts an interactive session in a pseudo-terminal, the way script(1) and tmux do:
//! the session runs as a child on the pty, and the host copies keys in and output out.
//!
//! Seeing every byte lets the host keep a model of the screen (the vt100 crate), and with
//! it the one thing a program can't ask a terminal: where something it drew has scrolled
//! to. The host uses that to keep the startup bat flapping ([`bat_art`]).
//!
//! A terminal rewraps its lines when its width changes, which breaks the session's rules
//! and input box and loses the model's place. So once the width has stopped changing, the
//! host sends the session [`REDRAW_KEY`], and the session clears the screen and draws it
//! again at the new width, as Claude Code does. A cleared screen is one the model knows
//! exactly, so the host starts watching it again, and the bat drawn again flaps again.
//!
//! The session marks each redraw of its status line and input box as one synchronized
//! update ([`crate::session::status`]), and the host holds output while an update is open
//! and writes it whole, so the terminal never shows a redraw half done, even one that
//! ignores the marks, and the bat's frames land between redraws.
//!
//! A peer's message can come in while the session's input waits for the user, and the
//! input only returns for a key. So the session asks the host for one ([`wake_prompt`],
//! with SIGUSR1), and the host sends [`WAKE_KEY`], as it sends [`REDRAW_KEY`].
//!
//! Otherwise the host stays out of the way. The pty's size follows the terminal's, signals
//! pass through to the session, Ctrl+Z suspends both, and the host exits with the
//! session's status. `RABIES_HOST=off` runs a session unhosted; the host sets it for its
//! own child, with its own pid in `RABIES_HOST_PID`.

use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::mem::{ManuallyDrop, MaybeUninit};
use std::num::NonZeroU16;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitStatus};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use clap::Parser as _;
use signal_hook::consts::{SIGHUP, SIGINT, SIGQUIT, SIGTERM, SIGUSR1, SIGWINCH};
use signal_hook::iterator::Signals;

use crate::session::bat_art;

const HOST: &str = "RABIES_HOST";
/// How long the host waits for the last output once the session has exited.
const DRAIN: Duration = Duration::from_millis(100);
/// F12 as Terminal.app and xterm send it; the session's input binds it to drawing the
/// screen again ([`crate::session`]).
const REDRAW_KEY: &[u8] = b"\x1b[24~";
/// F11 as Terminal.app and xterm send it; the session's input binds it to taking the peer
/// messages that came in while it waited ([`crate::session`]).
const WAKE_KEY: &[u8] = b"\x1b[23~";
/// The host's pid, set for the session, so the parent it asks for [`WAKE_KEY`] is sure to
/// be its host.
const HOST_PID: &str = "RABIES_HOST_PID";
/// How long the width must hold before the screen is drawn again, so dragging a window's
/// edge draws it once.
const SETTLE: Duration = Duration::from_millis(150);
/// What the session writes to clear the screen before drawing it again.
const CLEARED: &[u8] = b"\x1b[H\x1b[2J";
/// Synchronized output (DEC private mode 2026): a terminal that supports it shows what
/// comes between these as one update (<https://gist.github.com/christianparpart/d8a62cc1ab659194337d73e399004036>).
const SYNC_BEGIN: &[u8] = b"\x1b[?2026h";
const SYNC_END: &[u8] = b"\x1b[?2026l";
/// The longest the host holds an update that hasn't ended before writing what it has.
const HOLD: Duration = Duration::from_millis(50);

/// Runs this invocation as a hosted session when it starts an interactive one on a
/// terminal, and returns the session's exit code. `None` means run it here, unhosted.
pub fn host_interactive_session() -> Option<i32> {
    let on_terminal = [0, 1, 2].iter().all(|&fd| unsafe { libc::isatty(fd) } == 1);
    if std::env::var(HOST).is_ok_and(|host| host == "off")
        || std::env::var("TERM").is_ok_and(|term| term == "dumb")
        || !on_terminal
        || !crate::Cli::try_parse().is_ok_and(|cli| cli.starts_interactive_session())
    {
        return None;
    }
    Host::start().ok().map(Host::run)
}

/// From the session: asks its host to send [`WAKE_KEY`]. False when the session isn't
/// hosted, or its host is gone: a session started some other way, or one whose host died,
/// must not signal whatever its parent is now, such as a shell SIGUSR1 would end.
pub fn wake_prompt() -> bool {
    let Some(host) = std::env::var(HOST_PID)
        .ok()
        .and_then(|pid| pid.parse::<libc::pid_t>().ok())
    else {
        return false;
    };
    host == unsafe { libc::getppid() } && unsafe { libc::kill(host, libc::SIGUSR1) } == 0
}

enum Event {
    Output(Vec<u8>),
    Suspend,
    Resize,
    Wake,
    Exited(ExitStatus),
}

struct Host {
    pid: libc::pid_t,
    master: File,
    cooked: libc::termios,
    raw: libc::termios,
    events: Receiver<Event>,
    watch: Option<Watch>,
    /// The terminal's width, and when to ask for the screen at a new one.
    cols: u16,
    redraw_at: Option<Instant>,
    /// Whether a full-screen program, such as the pager, has the screen.
    alternate: bool,
    frames: Frames,
}

/// Output held while a synchronized update is open, so it goes to the terminal whole.
#[derive(Default)]
struct Frames {
    held: Vec<u8>,
    since: Option<Instant>,
}

impl Frames {
    /// Takes the session's output and returns what can be written now: everything,
    /// unless an update is still open (or its opening mark is cut off at the end), for no
    /// longer than [`HOLD`].
    fn take(&mut self, bytes: &[u8]) -> Option<Vec<u8>> {
        self.held.extend_from_slice(bytes);
        if update_open(&self.held) {
            let since = *self.since.get_or_insert_with(Instant::now);
            if since.elapsed() < HOLD {
                return None;
            }
        }
        self.release()
    }

    /// When what is held must go out whether or not its update ended.
    fn due(&self) -> Option<Instant> {
        self.since.map(|since| since + HOLD)
    }

    fn release(&mut self) -> Option<Vec<u8>> {
        self.since = None;
        (!self.held.is_empty()).then(|| std::mem::take(&mut self.held))
    }
}

/// Whether `bytes` leave a synchronized update open: its last opening mark comes after
/// its last closing one, or they end in the first part of an opening mark.
fn update_open(bytes: &[u8]) -> bool {
    let last = |mark: &[u8]| bytes.windows(mark.len()).rposition(|window| window == mark);
    let cut_off = (1..SYNC_BEGIN.len()).any(|n| bytes.ends_with(&SYNC_BEGIN[..n]));
    cut_off
        || match (last(SYNC_BEGIN), last(SYNC_END)) {
            (Some(begin), Some(end)) => begin > end,
            (Some(_), None) => true,
            _ => false,
        }
}

impl Host {
    fn start() -> io::Result<Self> {
        let cooked = termios()?;
        let size = window_size(libc::STDOUT_FILENO)?;
        let (rows, cols) = (NonZeroU16::new(size.ws_row), NonZeroU16::new(size.ws_col));
        let (Some(rows), Some(cols)) = (rows, cols) else {
            return Err(io::Error::other("the terminal reports no size"));
        };
        let (cursor_col, cursor_row) = crossterm::cursor::position()?;

        // Everything that can fail comes before the session starts, so a failure leaves the
        // terminal as it was and the session runs unhosted.
        let (master, slave) = open_pty(&cooked, &size)?;
        let master = File::from(master);
        let (reader, writer) = (master.try_clone()?, master.try_clone()?);
        let mut signals = Signals::new([SIGWINCH, SIGTERM, SIGHUP, SIGINT, SIGQUIT, SIGUSR1])?;
        let mut args = std::env::args_os();
        let mut command = Command::new(std::env::current_exe()?);
        if let Some(arg0) = args.next() {
            command.arg0(arg0);
        }
        command
            .args(args)
            .env(HOST, "off")
            .env(HOST_PID, std::process::id().to_string())
            .stdin(slave.try_clone()?)
            .stdout(slave.try_clone()?)
            .stderr(slave);
        // The session leads its own session with the pty as its terminal, so Ctrl+C and the
        // window size reach it the way they would reach any program in a terminal.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn()?;
        let pid = child.id() as libc::pid_t;

        let mut raw = cooked;
        unsafe { libc::cfmakeraw(&mut raw) };
        set_termios(&raw);

        let (events, rx) = mpsc::channel();
        let output = events.clone();
        std::thread::spawn(move || copy_output(reader, output));
        let keys = events.clone();
        let suspend = Some(cooked.c_cc[libc::VSUSP]).filter(|&key| key != 0 && key != 0xff);
        std::thread::spawn(move || copy_keys(writer, suspend, keys));
        let exited = events.clone();
        std::thread::spawn(move || {
            if let Ok(status) = child.wait() {
                let _ = exited.send(Event::Exited(status));
            }
        });
        std::thread::spawn(move || {
            for signal in signals.forever() {
                let _ = match signal {
                    SIGWINCH => events.send(Event::Resize),
                    SIGUSR1 => events.send(Event::Wake),
                    _ => {
                        unsafe { libc::kill(-pid, signal) };
                        Ok(())
                    }
                };
            }
        });

        Ok(Self {
            pid,
            master,
            cooked,
            raw,
            events: rx,
            watch: Some(Watch::new(rows, cols, (cursor_row, cursor_col))),
            cols: cols.get(),
            redraw_at: None,
            alternate: false,
            frames: Frames::default(),
        })
    }

    /// Writes the session's output to the terminal, keeping the model of the screen.
    fn forward(&mut self, out: &mut File, bytes: &[u8]) {
        self.alternate = alternate_screen(bytes, self.alternate);
        if contains(bytes, CLEARED) {
            self.watch = fresh_watch();
        }
        self.write_out(out, bytes);
    }

    fn write_out(&mut self, out: &mut File, bytes: &[u8]) {
        if let Some(rest) = self.watch.as_mut().and_then(|watch| watch.output(bytes)) {
            let _ = out.write_all(rest.as_bytes());
        }
        let _ = out.write_all(bytes);
    }

    fn run(mut self) -> i32 {
        let mut out = ManuallyDrop::new(unsafe { File::from_raw_fd(libc::STDOUT_FILENO) });
        let status = loop {
            let due = [
                self.watch.as_ref().and_then(Watch::due),
                self.redraw_at,
                self.frames.due(),
            ]
            .into_iter()
            .flatten()
            .min();
            let event = match due {
                Some(due) => match self
                    .events
                    .recv_timeout(due.saturating_duration_since(Instant::now()))
                {
                    Ok(event) => Some(event),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break None,
                },
                None => match self.events.recv() {
                    Ok(event) => Some(event),
                    Err(_) => break None,
                },
            };
            match event {
                Some(Event::Output(bytes)) => {
                    if let Some(ready) = self.frames.take(&bytes) {
                        self.forward(&mut out, &ready);
                    }
                }
                Some(Event::Resize) => {
                    // A terminal may rewrap its lines on a resize, which the model can't follow.
                    self.watch = None;
                    self.follow_size();
                    let cols =
                        window_size(libc::STDOUT_FILENO).map_or(self.cols, |size| size.ws_col);
                    if cols != self.cols {
                        self.cols = cols;
                        self.redraw_at = Some(Instant::now() + SETTLE);
                    }
                }
                Some(Event::Suspend) => {
                    if let Some(ready) = self.frames.release() {
                        self.forward(&mut out, &ready);
                    }
                    if let Some(watch) = self.watch.take() {
                        watch.settle(&mut *out);
                    }
                    self.suspend();
                    // The shell drew over the screen meanwhile.
                    self.redraw_at = Some(Instant::now());
                }
                // The pager, or another full-screen program, has the keys; the message
                // waits for the input's next Enter.
                Some(Event::Wake) if !self.alternate => {
                    let _ = (&self.master).write_all(WAKE_KEY);
                }
                Some(Event::Wake) => {}
                Some(Event::Exited(status)) => break Some(status),
                None => {}
            }
            if self.frames.due().is_some_and(|due| Instant::now() >= due) {
                if let Some(ready) = self.frames.release() {
                    self.forward(&mut out, &ready);
                }
            }
            if self.redraw_at.is_some_and(|at| Instant::now() >= at) {
                self.redraw_at = None;
                // A full-screen program gets the resize as it is; the session's screen is
                // drawn again when the size next changes over it.
                if !self.alternate {
                    let _ = (&self.master).write_all(REDRAW_KEY);
                }
            }
            if self
                .watch
                .as_mut()
                .is_some_and(|watch| !watch.tick(&mut *out))
            {
                self.watch = None;
            }
        };
        while let Ok(event) = self.events.recv_timeout(DRAIN) {
            if let Event::Output(bytes) = event {
                if let Some(ready) = self.frames.take(&bytes) {
                    self.write_out(&mut out, &ready);
                }
            }
        }
        if let Some(ready) = self.frames.release() {
            self.write_out(&mut out, &ready);
        }
        if let Some(watch) = self.watch.take() {
            watch.settle(&mut *out);
        }
        set_termios(&self.cooked);
        status.map_or(1, |status| {
            status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
        })
    }

    fn follow_size(&self) {
        if let Ok(size) = window_size(libc::STDOUT_FILENO) {
            unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ as _, &size) };
        }
    }

    /// Stops the session and then the host, as Ctrl+Z stops an unhosted one, and picks up
    /// again on `fg`.
    fn suspend(&self) {
        unsafe { libc::kill(-self.pid, libc::SIGSTOP) };
        set_termios(&self.cooked);
        unsafe { libc::raise(libc::SIGTSTP) };
        set_termios(&self.raw);
        self.follow_size();
        unsafe {
            libc::kill(-self.pid, libc::SIGCONT);
            // The shell drew over the screen meanwhile; a size change makes the input redraw.
            libc::kill(self.pid, libc::SIGWINCH);
        }
    }
}

/// A model of the screen as it is just cleared, at the terminal's size now.
fn fresh_watch() -> Option<Watch> {
    let size = window_size(libc::STDOUT_FILENO).ok()?;
    let rows = NonZeroU16::new(size.ws_row)?;
    let cols = NonZeroU16::new(size.ws_col)?;
    Some(Watch::new(rows, cols, (0, 0)))
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// Whether the alternate screen is on after `bytes`, given whether it was before: the
/// later of the last switch on and the last switch off decides.
fn alternate_screen(bytes: &[u8], was: bool) -> bool {
    let last = |codes: &[&[u8]]| {
        codes
            .iter()
            .filter_map(|code| {
                bytes
                    .windows(code.len())
                    .rposition(|window| window == *code)
            })
            .max()
    };
    let on = last(&[b"\x1b[?1049h", b"\x1b[?1047h", b"\x1b[?47h"]);
    let off = last(&[b"\x1b[?1049l", b"\x1b[?1047l", b"\x1b[?47l"]);
    match (on, off) {
        (Some(on), Some(off)) => on > off,
        (Some(_), None) => true,
        (None, Some(_)) => false,
        (None, None) => was,
    }
}

/// The host's model of the screen, kept while the bat may still flap.
struct Watch {
    model: vt100::Parser<Scrolls>,
    escape: Escape,
    bat: Option<Bat>,
}

struct Bat {
    /// The screen row of its top when it was last drawn, and the scroll count then.
    top: u16,
    scrolls: usize,
    pose: usize,
    due: Instant,
}

/// Counts the rows that scroll off the top of the main screen.
#[derive(Default)]
struct Scrolls(usize);

impl vt100::Callbacks for Scrolls {
    fn on_scroll(&mut self, _: vt100::capture::RowContents<'_>, alternate_screen: bool) {
        if !alternate_screen {
            self.0 += 1;
        }
    }
}

impl Watch {
    fn new(rows: NonZeroU16, cols: NonZeroU16, (row, col): (u16, u16)) -> Self {
        let mut model = vt100::Parser::new_with_callbacks(rows, cols, 0, Scrolls::default());
        model.process(format!("\x1b[{};{}H", row + 1, col + 1).as_bytes());
        Self {
            model,
            escape: Escape::default(),
            bat: None,
        }
    }

    /// Feeds the session's output to the model. When that output carries the bat off the
    /// screen, returns a frame to write ahead of it, so the bat leaves at rest, not mid-flap.
    fn output(&mut self, bytes: &[u8]) -> Option<String> {
        let rest = match (&self.bat, self.bat_top()) {
            (Some(bat), Some(top)) if bat.pose != bat_art::REST && self.drawable() => {
                Some(self.frame(top, bat_art::REST))
            }
            _ => None,
        };
        self.model.process(bytes);
        self.escape.feed(bytes);
        rest.filter(|_| self.bat_top().is_none())
    }

    /// When the next pose is due; `None` while the bat hasn't been printed yet.
    fn due(&self) -> Option<Instant> {
        self.bat.as_ref().map(|bat| bat.due)
    }

    /// Finds the bat, or draws its next pose where it now is when one is due. False once
    /// the bat is gone: scrolled off the top, or cleared or drawn over, which the host can
    /// tell because the model no longer shows its last pose.
    fn tick(&mut self, out: &mut impl Write) -> bool {
        let now = Instant::now();
        let Some(bat) = &mut self.bat else {
            if let Some(top) = bat_art::find(self.model.screen()) {
                self.bat = Some(Bat {
                    top,
                    scrolls: self.model.callbacks().0,
                    pose: bat_art::REST,
                    due: now,
                });
            }
            return true;
        };
        if now < bat.due {
            return true;
        }
        bat.due = now + bat_art::POSE_TIME;
        let pose = (bat.pose + 1) % bat_art::POSE_COUNT;
        if !self.drawable() {
            return true;
        }
        let Some(top) = self.bat_top() else {
            return false;
        };
        let frame = self.frame(top, pose);
        let _ = out.write_all(frame.as_bytes());
        self.model.process(frame.as_bytes());
        let scrolls = self.model.callbacks().0;
        if let Some(bat) = &mut self.bat {
            bat.top = top;
            bat.scrolls = scrolls;
            bat.pose = pose;
        }
        true
    }

    /// Draws the bat at rest where it is, when the host stops watching with it on screen.
    fn settle(&self, out: &mut impl Write) {
        if let (Some(bat), Some(top)) = (&self.bat, self.bat_top()) {
            if bat.pose != bat_art::REST && self.drawable() {
                let _ = out.write_all(self.frame(top, bat_art::REST).as_bytes());
            }
        }
    }

    /// Whether a frame may go out now: between escape sequences, and not over a
    /// full-screen program.
    fn drawable(&self) -> bool {
        !self.escape.inside() && !self.model.screen().alternate_screen()
    }

    /// The screen row of the bat's top now, if the model still shows its last pose there.
    fn bat_top(&self) -> Option<u16> {
        let bat = self.bat.as_ref()?;
        let scrolled = self.model.callbacks().0 - bat.scrolls;
        let top = u16::try_from(usize::from(bat.top).checked_sub(scrolled)?).ok()?;
        bat_art::shown_at(self.model.screen(), top, bat.pose).then_some(top)
    }

    /// Draws `pose` with its top on row `top`, then puts the cursor and colors back.
    fn frame(&self, top: u16, pose: usize) -> String {
        let screen = self.model.screen();
        let cursor = screen.cursor_state_formatted();
        // Its position only: setting the cursor's visibility restarts its blink in some
        // terminals, which would hold it solid while the bat flaps.
        let position = ["\x1b[?25h", "\x1b[?25l"]
            .iter()
            .find_map(|visibility| cursor.strip_prefix(visibility))
            .unwrap_or(&cursor);
        format!(
            "{}{position}{}",
            bat_art::draw(top, pose),
            screen.attributes_formatted()
        )
    }
}

/// Tracks whether the output stream stopped inside an escape sequence or a UTF-8
/// character, where nothing may be drawn.
#[derive(Default)]
struct Escape {
    state: State,
    continuation: u8,
}

#[derive(Default, Clone, Copy, PartialEq)]
enum State {
    #[default]
    Ground,
    Escape,
    Csi,
    /// OSC, DCS, APC, PM and SOS run until BEL or ST.
    String,
    StringEscape,
}

impl Escape {
    fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.state = match (self.state, byte) {
                (State::Ground, 0x1b) => State::Escape,
                (State::Ground, _) => {
                    self.continuation = match byte {
                        0x80..=0xbf => self.continuation.saturating_sub(1),
                        0xc0..=0xdf => 1,
                        0xe0..=0xef => 2,
                        0xf0..=0xf7 => 3,
                        _ => 0,
                    };
                    State::Ground
                }
                (State::Escape, b'[') => State::Csi,
                (State::Escape, b']' | b'P' | b'_' | b'^' | b'X') => State::String,
                (State::Escape, 0x20..=0x2f) => State::Escape,
                (State::Csi, 0x20..=0x3f) => State::Csi,
                (State::String, 0x07) => State::Ground,
                (State::String | State::StringEscape, 0x1b) => State::StringEscape,
                (State::StringEscape, b'\\') => State::Ground,
                (State::String | State::StringEscape, _) => State::String,
                _ => State::Ground,
            };
        }
    }

    fn inside(&self) -> bool {
        self.state != State::Ground || self.continuation > 0
    }
}

/// Whether the keys typed so far are inside a bracketed paste, where Ctrl+Z is text.
#[derive(Default)]
struct Paste {
    recent: [u8; 6],
    inside: bool,
}

impl Paste {
    fn feed(&mut self, byte: u8) -> bool {
        self.recent.rotate_left(1);
        self.recent[5] = byte;
        match &self.recent {
            b"\x1b[200~" => self.inside = true,
            b"\x1b[201~" => self.inside = false,
            _ => {}
        }
        self.inside
    }
}

fn copy_output(mut master: File, events: Sender<Event>) {
    let mut buf = vec![0; 1 << 16];
    loop {
        match master.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                if events.send(Event::Output(buf[..n].to_vec())).is_err() {
                    return;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            // EIO once the session and everything it started have closed the pty.
            Err(_) => return,
        }
    }
}

/// Copies keys to the session. The suspend key (Ctrl+Z) suspends here instead: the
/// session leads its own session, where the kernel discards stop signals.
fn copy_keys(mut master: File, suspend: Option<u8>, events: Sender<Event>) {
    let mut stdin = ManuallyDrop::new(unsafe { File::from_raw_fd(libc::STDIN_FILENO) });
    let mut paste = Paste::default();
    let mut buf = [0; 4096];
    loop {
        let n = match stdin.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return,
        };
        let mut start = 0;
        for i in 0..n {
            if !paste.feed(buf[i]) && Some(buf[i]) == suspend {
                let _ = master.write_all(&buf[start..i]);
                start = i + 1;
                let _ = events.send(Event::Suspend);
            }
        }
        if master.write_all(&buf[start..n]).is_err() {
            return;
        }
    }
}

fn termios() -> io::Result<libc::termios> {
    let mut termios = MaybeUninit::uninit();
    if unsafe { libc::tcgetattr(libc::STDIN_FILENO, termios.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { termios.assume_init() })
}

fn set_termios(termios: &libc::termios) {
    unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, termios) };
}

fn window_size(fd: RawFd) -> io::Result<libc::winsize> {
    let mut size = MaybeUninit::<libc::winsize>::zeroed();
    if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ as _, size.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { size.assume_init() })
}

/// A pty with the terminal's settings and size, as (master, slave). Neither end leaks into
/// programs the host or the session start.
fn open_pty(termios: &libc::termios, size: &libc::winsize) -> io::Result<(OwnedFd, OwnedFd)> {
    let (mut master, mut slave) = (-1, -1);
    let (mut termios, mut size) = (*termios, *size);
    if unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            &mut termios,
            &mut size,
        )
    } == -1
    {
        return Err(io::Error::last_os_error());
    }
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    for fd in [&master, &slave] {
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok((master, slave))
}

#[cfg(test)]
mod frame_tests {
    use super::*;

    #[test]
    fn an_update_is_held_until_it_ends_then_goes_whole() {
        let mut frames = Frames::default();
        assert_eq!(frames.take(b"plain").as_deref(), Some(&b"plain"[..]));
        assert_eq!(frames.take(b"\x1b[?2026h\x1b[3A\x1b[2K"), None);
        assert!(frames.due().is_some());
        assert_eq!(frames.take(b"status line\r\n"), None);
        assert_eq!(
            frames.take(b"box\x1b[?2026l").as_deref(),
            Some(&b"\x1b[?2026h\x1b[3A\x1b[2Kstatus line\r\nbox\x1b[?2026l"[..])
        );
        assert!(frames.due().is_none());
    }

    #[test]
    fn a_mark_cut_in_two_still_holds_and_an_open_update_goes_after_the_hold() {
        let mut frames = Frames::default();
        assert_eq!(frames.take(b"text\x1b[?20"), None, "the mark's first half");
        assert_eq!(frames.take(b"26hframe"), None);
        frames.since = Some(Instant::now() - HOLD);
        assert_eq!(
            frames.take(b" more").as_deref(),
            Some(&b"text\x1b[?2026hframe more"[..]),
            "an update that never ends is not held forever"
        );
        assert!(!update_open(b"\x1b[?2026hx\x1b[?2026l"));
        assert!(update_open(b"\x1b[?2026lx\x1b[?2026h"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch_with_bat() -> Watch {
        let mut watch = Watch::new(
            NonZeroU16::new(12).unwrap(),
            NonZeroU16::new(40).unwrap(),
            (3, 0),
        );
        let info = ["a".to_string(), "b".to_string(), "c".to_string()];
        let _ = watch.output(b"\r\n");
        for line in bat_art::lines(bat_art::REST, &info) {
            let _ = watch.output(format!("{line}\r\n").as_bytes());
        }
        let _ = watch.output(b"> ");
        watch
    }

    /// Ticks until the next pose is drawn, and returns what was written.
    fn frame(watch: &mut Watch) -> (bool, Vec<u8>) {
        let mut out = Vec::new();
        if let Some(bat) = &mut watch.bat {
            bat.due = Instant::now();
        }
        let alive = watch.tick(&mut out);
        (alive, out)
    }

    #[test]
    fn the_bat_flaps_where_it_scrolled_to() {
        let mut watch = watch_with_bat();
        assert!(frame(&mut watch).0, "finds the bat");
        assert_eq!(watch.bat.as_ref().map(|bat| bat.top), Some(4));
        let (alive, out) = frame(&mut watch);
        assert!(alive);
        assert!(String::from_utf8_lossy(&out).starts_with("\x1b[5;3H"));

        // The prompt is on row 8 of 12, so five lines scroll the screen by two.
        let _ = watch.output(b"\r\n1\r\n2\r\n3\r\n4\r\n5");
        let (alive, out) = frame(&mut watch);
        assert!(alive);
        assert_eq!(watch.model.callbacks().0, 2);
        assert_eq!(watch.bat.as_ref().map(|bat| bat.top), Some(2));
        assert!(String::from_utf8_lossy(&out).starts_with("\x1b[3;3H"));
        // The cursor goes back where the output left it.
        assert_eq!(watch.model.screen().cursor_position(), (11, 1));
    }

    #[test]
    fn the_bat_leaves_the_screen_at_rest() {
        let mut watch = watch_with_bat();
        frame(&mut watch);
        frame(&mut watch);
        let rest = watch.output("\r\nline".repeat(20).as_bytes());
        let mut screen = vt100::Parser::new(
            NonZeroU16::new(12).unwrap(),
            NonZeroU16::new(40).unwrap(),
            0,
        );
        screen.process(rest.expect("a rest frame ahead of the output").as_bytes());
        assert!(bat_art::shown_at(screen.screen(), 4, bat_art::REST));
        assert!(!frame(&mut watch).0);
    }

    #[test]
    fn output_that_leaves_the_bat_on_screen_goes_out_alone() {
        let mut watch = watch_with_bat();
        frame(&mut watch);
        frame(&mut watch);
        assert!(watch.output(b"\r\nline").is_none());
        assert!(frame(&mut watch).0);
    }

    #[test]
    fn the_bat_stops_when_the_screen_is_cleared() {
        let mut watch = watch_with_bat();
        frame(&mut watch);
        frame(&mut watch);
        let _ = watch.output(b"\x1b[2J\x1b[H");
        assert!(!frame(&mut watch).0);
    }

    #[test]
    fn nothing_is_drawn_inside_an_escape_sequence() {
        let mut watch = watch_with_bat();
        frame(&mut watch);
        let _ = watch.output(b"\x1b[3");
        let (alive, out) = frame(&mut watch);
        assert!(alive && out.is_empty());
        let _ = watch.output(b"1mred\xe2\x94");
        let (alive, out) = frame(&mut watch);
        assert!(alive && out.is_empty());
        let _ = watch.output(b"\x80");
        assert!(!frame(&mut watch).1.is_empty());
    }

    #[test]
    fn the_alternate_screen_follows_the_last_switch() {
        assert!(alternate_screen(b"x\x1b[?1049hy", false));
        assert!(!alternate_screen(b"\x1b[?1049h less \x1b[?1049l", true));
        assert!(alternate_screen(b"\x1b[?1049l\x1b[?47h", false));
        assert!(alternate_screen(b"plain", true));
        assert!(!alternate_screen(b"plain", false));
        assert!(contains(b"ab\x1b[H\x1b[2Jcd", CLEARED));
        assert!(!contains(b"\x1b[2J\x1b[H", CLEARED));
    }

    #[test]
    fn ctrl_z_inside_a_paste_is_text() {
        let mut paste = Paste::default();
        let outside: Vec<bool> = b"a\x1b[200~\x1a\x1b[201~\x1a"
            .iter()
            .map(|&b| paste.feed(b))
            .collect();
        let expected = [[false; 6].as_slice(), &[true; 7], &[false; 2]].concat();
        assert_eq!(outside, expected);
    }
}
