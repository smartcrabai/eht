//! Model-based test: replays traces of `tests/formal/monitor.qnt` with real key
//! presses against the UI model, the app, the fake daemon and real processes.
//!
//! The command is `cat` on a named pipe: a `line` is written into it, and
//! closing it ends the command. The replay has its own clock.

use std::fs::File;
use std::io::Write as _;

use quint_connect::{Driver, State, Step, quint_run, switch};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde::Deserialize;

use super::monitor::MonitorScreen;
use super::*;
use crate::monitor::Caps;

#[derive(Debug, Deserialize, PartialEq)]
#[expect(clippy::struct_excessive_bools, reason = "the model's variables")]
struct SpecState {
    st: String,
    approved: bool,
    events: u32,
    recent: usize,
    buffered: bool,
    asking: bool,
    quit: bool,
}

struct World {
    screen: MonitorScreen,
    /// The write end of the running command's input.
    feed: Option<File>,
    pipes: u32,
    requested: bool,
    approved: bool,
    /// The number of the latest monitor, if it started.
    latest: u32,
    started: u32,
    /// The monitors' generation when the latest monitor was asked for.
    asked_generation: u64,
}

/// One hour, the model's step of time.
const HOUR: Duration = Duration::from_secs(3600);

impl World {
    fn new() -> Self {
        let screen = MonitorScreen::new();
        screen.app.inner.monitors.set_caps(Caps {
            per_hour: 2,
            total: 3,
        });
        Self {
            screen,
            feed: None,
            pipes: 0,
            requested: false,
            approved: false,
            latest: 0,
            started: 0,
            asked_generation: 0,
        }
    }

    fn command(&self) -> String {
        format!("exec cat fifo{}", self.pipes)
    }

    fn call(&mut self) {
        let command = self.command();
        if !self.screen.fake.holds_turn() {
            self.screen.turn();
        }
        // Three hours: the model's TERM.
        self.screen.call(json!({
            "command": command, "description": "watch", "timeout_minutes": 180
        }));
        self.screen
            .until(|screen| !screen.model.questions.is_empty());
    }

    fn request(&mut self) {
        self.pipes += 1;
        let fifo = self.screen.dir().join(format!("fifo{}", self.pipes));
        let made = std::process::Command::new("mkfifo").arg(fifo).status();
        assert!(made.unwrap().success());
        self.requested = true;
        self.approved = false;
        self.latest = 0;
        self.feed = None;
        self.asked_generation = self.screen.app.inner.monitors.generation();
        self.call();
    }

    /// Answer the prompt and end the turn it was asked in.
    fn answer(&mut self, key: char) -> Result<String, String> {
        let result = self.screen.answer(key);
        self.screen.end_turn();
        result
    }

    fn allow(&mut self) {
        self.answer('1').unwrap();
        self.started += 1;
        self.latest = self.started;
        self.approved = true;
        // Opening waits for `cat` to open its end.
        let fifo = self.screen.dir().join(format!("fifo{}", self.pipes));
        self.feed = Some(std::fs::OpenOptions::new().write(true).open(fifo).unwrap());
    }

    fn line(&mut self) {
        let held = self.screen.app.monitor_views()[0].held_lines;
        writeln!(self.feed.as_mut().unwrap(), "a line").unwrap();
        self.screen.until_held(held + 1);
    }

    fn deliver(&mut self) {
        self.screen.deliver();
        self.screen.end_turn();
    }

    fn finish(&mut self) {
        self.feed = None;
        self.screen
            .until(|screen| screen.app.monitor_views().iter().all(|v| v.exited));
    }

    fn hour(&mut self) {
        self.screen.advance(HOUR);
        self.screen.until(|screen| {
            screen
                .app
                .monitor_views()
                .iter()
                .all(|v| v.minutes_left > 0)
        });
    }

    fn kill(&mut self) {
        // As typed by hand, alternating between the two ways.
        let line = match self.screen.app.monitor_views().first() {
            Some(view) if self.started.is_multiple_of(2) => format!("/monitor stop {}", view.id),
            _ => "/monitor stop all".to_string(),
        };
        self.screen.line(&line);
    }

    fn exit(&mut self) {
        if self.screen.model.quit {
            return;
        }
        let key = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
        self.screen.model.on_key(key);
        assert!(self.screen.model.quit);
        self.screen.app.shutdown();
        self.screen.sync();
    }
}

#[derive(Default)]
struct MonitorDriver(Option<World>);

impl Driver for MonitorDriver {
    type State = SpecState;

    fn step(&mut self, step: &Step) -> quint_connect::Result {
        if step.action_taken == "init" {
            self.0 = Some(World::new());
        }
        let world = self.0.as_mut().unwrap();
        switch!(step {
            init => {},
            request => world.request(),
            allow => world.allow(),
            deny => { world.answer('2').unwrap_err(); },
            line => world.line(),
            deliver => world.deliver(),
            finish => world.finish(),
            hour => world.hour(),
            extend => world.call(),
            extendAllow => { world.answer('1').unwrap(); },
            extendDeny => { world.answer('2').unwrap_err(); },
            staleAllow => { world.answer('1').unwrap_err(); },
            kill => world.kill(),
            exit => world.exit(),
        })
    }
}

impl State<MonitorDriver> for SpecState {
    fn from_driver(driver: &MonitorDriver) -> quint_connect::Result<Self> {
        let world = driver.0.as_ref().unwrap();
        let screen = &world.screen;
        let views = screen.app.monitor_views();
        let asking = !screen.model.quit && !screen.model.questions.is_empty();
        let prefix = format!("[eht monitor m{}]", world.latest);
        let events = screen
            .delivered()
            .iter()
            .filter(|m| m.starts_with(&prefix))
            .count();
        // A first prompt whose monitor was stopped is no longer "asking".
        let st = if !views.is_empty() {
            "running"
        } else if asking && world.latest == 0 && !world.stopped_while_asking() {
            "asking"
        } else if world.requested || screen.model.quit {
            "stopped"
        } else {
            "none"
        };
        Ok(Self {
            st: st.to_string(),
            approved: world.approved,
            events: u32::try_from(events)?,
            recent: views.first().map_or(0, |view| 2 - view.hour_left),
            buffered: views.iter().any(|view| view.held_lines > 0),
            asking,
            quit: screen.model.quit,
        })
    }
}

impl World {
    fn stopped_while_asking(&self) -> bool {
        self.screen.app.inner.monitors.generation() != self.asked_generation
    }
}

// The seed is fixed so that CI is reproducible. Change it locally to explore
// other traces. `exit` is always enabled and ends what a trace can do, so it
// takes many traces to get through long ones.
#[quint_run(
    spec = "tests/formal/monitor.qnt",
    max_samples = 1500,
    max_steps = 30,
    seed = "211"
)]
#[ignore = "requires Quint; run `npm run mbt` in tests/formal"]
fn the_monitor_follows_the_specification() -> impl Driver {
    MonitorDriver::default()
}
