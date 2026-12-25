//! Model-based test: replays traces of `tests/formal/skills.qnt` with real key
//! presses against the UI model, the app and the fake daemon.
//!
//! The replay decides when a typed call is delivered, as a worker thread
//! might; `skill_calls` covers the queue during a turn. The specification
//! drops a vanished call at once, EHT when it next tries to send it: the
//! replay has it try as soon as no turn runs.

use std::collections::{BTreeMap, BTreeSet};

use quint_connect::{Driver, State, Step, quint_run, switch};
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use serde::Deserialize;

use super::skill_calls::Skills;
use super::steering::Screen;
use super::*;
use crate::tui::model::Action;

#[derive(Debug, Deserialize, PartialEq)]
struct SpecState {
    #[serde(rename = "turnRunning")]
    turn_running: bool,
    listed: BTreeSet<String>,
    pending: BTreeSet<String>,
    sent: BTreeSet<String>,
}

struct World {
    skills: Skills,
    /// Typed calls that no worker has delivered yet, by name.
    typed: BTreeMap<String, Action>,
}

impl World {
    fn new() -> Self {
        let skills = Skills::new();
        lock(&skills.screen.fake.state).hold_every_turn = true;
        for name in ["a", "b"] {
            skills.list(name, "d", "body");
        }
        skills.broken("broken");
        Self {
            skills,
            typed: BTreeMap::new(),
        }
    }

    fn listed(&self) -> quint_connect::Result<BTreeSet<String>> {
        let app = &self.skills.screen.app;
        let session = app.list_sessions()[0].id.clone();
        let list = app.list_skills(&session)?;
        Ok(list.skills.into_iter().map(|skill| skill.name).collect())
    }

    fn sent(&self) -> BTreeSet<String> {
        let reminders = self.skills.reminders();
        reminders
            .iter()
            .flatten()
            .filter_map(|reminder| Some(reminder.split('`').nth(1)?.to_string()))
            .collect()
    }

    fn invoke(&mut self, name: &str) {
        if self.typed.contains_key(name) {
            return;
        }
        let screen = &mut self.skills.screen;
        for c in format!("/{name}").chars() {
            screen.press(&[KeyCode::Char(c)]);
        }
        let action = screen.model.on_key(KeyEvent::from(KeyCode::Enter));
        self.typed.insert(name.to_string(), action.unwrap());
    }

    fn deliver(&mut self, name: &str) {
        let action = self.typed.remove(name).unwrap();
        let before = self.skills.reminders().len();
        self.skills.screen.act(action);
        let line = format!("/{name}");
        self.skills.screen.until(|screen| {
            lock(&screen.fake.state).reminders.len() > before
                && screen.status(SessionStatus::Running)
                && screen.model.pending().all(|input| input.text != line)
        });
    }

    fn vanish(&mut self, name: &str) -> quint_connect::Result {
        self.skills.unlist(name);
        self.refuse_vanished()
    }

    fn turn_done(&mut self) -> quint_connect::Result {
        self.skills.screen.fake.finish();
        self.skills.screen.until(Screen::idle);
        self.refuse_vanished()
    }

    /// Without a turn, deliver the calls of skills that are gone: each must
    /// come back to the composer unsent.
    fn refuse_vanished(&mut self) -> quint_connect::Result {
        if !self.skills.screen.idle() {
            return Ok(());
        }
        let listed = self.listed()?;
        let gone: Vec<_> = self
            .typed
            .keys()
            .filter(|name| !listed.contains(*name))
            .cloned()
            .collect();
        for name in gone {
            let action = self.typed.remove(&name).unwrap();
            let sent = self.skills.reminders().len();
            self.skills.screen.act(action);
            let line = format!("/{name}");
            self.skills
                .screen
                .until(|screen| screen.idle() && screen.model.input == line.as_str());
            anyhow::ensure!(self.skills.reminders().len() == sent, "{name} was sent");
            self.skills.screen.model.input.clear();
        }
        Ok(())
    }
}

#[derive(Default)]
struct SkillDriver(Option<World>);

impl Driver for SkillDriver {
    type State = SpecState;

    fn step(&mut self, step: &Step) -> quint_connect::Result {
        if step.action_taken == "init" {
            self.0 = Some(World::new());
        }
        let world = self.0.as_mut().unwrap();
        switch!(step {
            init => {},
            invoke(n: String) => world.invoke(&n),
            deliver(n: String) => world.deliver(&n),
            vanish(n: String) => world.vanish(&n)?,
            turnDone => world.turn_done()?,
        })
    }
}

impl State<SkillDriver> for SpecState {
    fn from_driver(driver: &SkillDriver) -> quint_connect::Result<Self> {
        let world = driver.0.as_ref().unwrap();
        let listed = world.listed()?;
        let pending = world
            .skills
            .screen
            .model
            .pending()
            .filter_map(|input| input.text.strip_prefix('/'))
            .filter(|name| listed.contains(*name))
            .map(str::to_string)
            .collect();
        Ok(Self {
            turn_running: !world.skills.screen.idle(),
            listed,
            pending,
            sent: world.sent(),
        })
    }
}

// The seed is fixed so that CI is reproducible. Change it locally to explore
// other traces.
#[quint_run(
    spec = "tests/formal/skills.qnt",
    max_samples = 100,
    max_steps = 20,
    seed = "211"
)]
#[ignore = "requires Quint; run `npm run mbt` in tests/formal"]
fn skill_calls_follow_the_specification() -> impl Driver {
    SkillDriver::default()
}
