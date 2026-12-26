//! `eht` on a real PTY, read by a terminal emulator. Tests look at the cells a
//! user would see, and wait for them: never for a length of time.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::sandbox::Sandbox;
use crate::shot;

/// How long anything may take before a test fails. Generous: it only matters
/// when something is broken, and the machine may be loaded.
pub const DEADLINE: Duration = Duration::from_secs(90);

pub const ENTER: &str = "\r";
pub const ESC: &str = "\x1b";
pub const DOWN: &str = "\x1b[B";
pub const CTRL_D: &str = "\x04";

/// Wait for a state that sends no notice, such as a file or a socket.
pub fn poll_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + DEADLINE;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        std::thread::park_timeout(Duration::from_millis(10));
    }
}

struct Seen {
    parser: vt100::Parser,
    raw: Vec<u8>,
    closed: bool,
}

type Shared = Arc<(Mutex<Seen>, Condvar)>;

fn lock(shared: &Shared) -> MutexGuard<'_, Seen> {
    shared.0.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct Term {
    shared: Shared,
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    /// For the report of a failed wait, and to mask paths in screenshots.
    context: String,
    model: crate::model::FakeModel,
    log: std::path::PathBuf,
    root: std::path::PathBuf,
}

fn non_zero(size: u16) -> NonZeroU16 {
    NonZeroU16::new(size).expect("a terminal size")
}

/// Whether the output ends as each ratatui frame does: with the cursor hidden,
/// or shown and then moved to its place. Anything read before that is half a
/// frame.
fn ends_a_frame(raw: &[u8]) -> bool {
    const HIDE: &[u8] = b"\x1b[?25l";
    const SHOW: &[u8] = b"\x1b[?25h";
    if raw.ends_with(HIDE) {
        return true;
    }
    let Some(start) = raw.windows(SHOW.len()).rposition(|window| window == SHOW) else {
        return false;
    };
    // `ESC [ row ; column H` and nothing after it.
    raw[start + SHOW.len()..]
        .strip_prefix(b"\x1b[")
        .and_then(|rest| rest.strip_suffix(b"H"))
        .is_some_and(|at| !at.is_empty() && at.iter().all(|b| b.is_ascii_digit() || *b == b';'))
}

/// The rows of a screen as text, without trailing blanks.
pub fn lines(screen: &vt100::Screen) -> Vec<String> {
    let (rows, cols) = screen.size();
    let (rows, cols) = (rows.get(), cols.get());
    (0..rows)
        .map(|row| {
            let mut line = String::new();
            for col in 0..cols {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                let text = cell.contents();
                line.push_str(if text.is_empty() { " " } else { text });
            }
            line.trim_end().to_string()
        })
        .collect()
}

impl Term {
    pub fn start(sandbox: &Sandbox, command: &[OsString], (cols, rows): (u16, u16)) -> Self {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open a PTY");
        let mut builder = CommandBuilder::new(&command[0]);
        builder.args(&command[1..]);
        builder.env_clear();
        for (name, value) in sandbox.env() {
            builder.env(name, value);
        }
        builder.cwd(sandbox.root());
        let child = pair.slave.spawn_command(builder).expect("spawn on the PTY");
        drop(pair.slave);

        let shared: Shared = Arc::new((
            Mutex::new(Seen {
                parser: vt100::Parser::new(non_zero(rows), non_zero(cols), 0),
                raw: Vec::new(),
                closed: false,
            }),
            Condvar::new(),
        ));
        let mut reader = pair.master.try_clone_reader().expect("PTY reader");
        let feed = Arc::clone(&shared);
        std::thread::spawn(move || {
            let mut buffer = [0; 8192];
            loop {
                let read = reader.read(&mut buffer).unwrap_or(0);
                let mut seen = lock(&feed);
                if read == 0 {
                    seen.closed = true;
                } else {
                    seen.parser.process(&buffer[..read]);
                    seen.raw.extend_from_slice(&buffer[..read]);
                }
                feed.1.notify_all();
                if read == 0 {
                    break;
                }
            }
        });
        Self {
            shared,
            writer: pair.master.take_writer().expect("PTY writer"),
            master: pair.master,
            child,
            context: format!("eht {command:?} at {cols}x{rows}"),
            model: sandbox.model.clone(),
            log: sandbox.root().join("home/.state/eht/eht.log"),
            root: sandbox.root().to_path_buf(),
        }
    }

    pub fn send(&mut self, keys: &str) {
        self.writer
            .write_all(keys.as_bytes())
            .and_then(|()| self.writer.flush())
            .expect("write to the PTY");
    }

    /// Type a line into the composer and submit it once it shows there.
    pub fn submit(&mut self, text: &str) {
        self.send(text);
        self.wait_for_text(&format!("› {text}"));
        self.send(ENTER);
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        // The emulator first: eht draws for the new size as soon as it can.
        lock(&self.shared)
            .parser
            .screen_mut()
            .set_size(non_zero(rows), non_zero(cols));
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("resize the PTY");
    }

    fn report(&self, seen: &Seen) -> String {
        let log = std::fs::read_to_string(&self.log).unwrap_or_default();
        let tail: Vec<&str> = log.lines().rev().take(15).collect();
        format!(
            "{}\n--- screen ---\n{}\n--- end of screen ---\n{}\neht.log, newest first: {tail:#?}",
            self.context,
            lines(seen.parser.screen()).join("\n"),
            self.model.describe()
        )
    }

    /// Wait until the screen satisfies `ready`, between two frames: while the
    /// UI is up, only once all of a frame has arrived.
    pub fn wait_for(&mut self, what: &str, ready: impl Fn(&vt100::Screen) -> bool) {
        let deadline = Instant::now() + DEADLINE;
        let mut seen = lock(&self.shared);
        while !(ready(seen.parser.screen())
            && (!seen.parser.screen().alternate_screen() || ends_a_frame(&seen.raw)))
        {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !seen.closed && !left.is_zero(),
                "{} while waiting for {what}: {}",
                if seen.closed {
                    "eht exited"
                } else {
                    "timed out"
                },
                self.report(&seen)
            );
            seen = self
                .shared
                .1
                .wait_timeout(seen, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    pub fn wait_for_text(&mut self, text: &str) {
        self.wait_for(&format!("{text:?}"), |screen| {
            lines(screen).iter().any(|line| line.contains(text))
        });
    }

    /// Wait until the footer, the last row, holds all of these.
    pub fn wait_footer(&mut self, parts: &[&str]) {
        self.wait_for(&format!("a footer with {parts:?}"), |screen| {
            lines(screen)
                .last()
                .is_some_and(|footer| parts.iter().all(|part| footer.contains(part)))
        });
    }

    /// The footer names the mode once the Session exists (`inter` when narrow).
    pub fn wait_ready(&mut self) {
        self.wait_footer(&["inter"]);
    }

    /// Wait until no turn runs: the footer says so, and no line counts seconds.
    pub fn wait_idle(&mut self) {
        self.wait_for("the turn to end", |screen| {
            let lines = lines(screen);
            lines
                .last()
                .is_some_and(|footer| !footer.contains("running"))
                && !lines.iter().any(|line| line.contains("Esc to interrupt"))
        });
    }

    pub fn text(&self) -> String {
        lines(lock(&self.shared).parser.screen()).join("\n")
    }

    /// Everything eht has written to the terminal.
    pub fn raw(&self) -> Vec<u8> {
        lock(&self.shared).raw.clone()
    }

    pub fn with_screen<T>(&self, read: impl FnOnce(&vt100::Screen) -> T) -> T {
        read(lock(&self.shared).parser.screen())
    }

    /// Wait until eht has exited and everything it wrote is read.
    pub fn wait_exit(&mut self) -> u32 {
        let deadline = Instant::now() + DEADLINE;
        let mut seen = lock(&self.shared);
        while !seen.closed {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "eht did not exit: {}", self.report(&seen));
            seen = self
                .shared
                .1
                .wait_timeout(seen, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        drop(seen);
        self.child.wait().expect("wait for eht").exit_code()
    }

    /// Ctrl-D with an empty composer quits.
    pub fn quit(&mut self) {
        self.send(CTRL_D);
        assert_eq!(self.wait_exit(), 0, "eht exit status");
    }

    /// Save the screen as `<name>.png`, when screenshots are asked for.
    pub fn shot(&self, name: &str) {
        shot::save(name, lock(&self.shared).parser.screen(), &self.root);
    }
}

impl Drop for Term {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
