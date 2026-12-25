//! Model-based test: replays traces of `tests/formal/woken.qnt` against the app,
//! the UI model and the fake daemon.

use quint_connect::{Driver, State, Step, quint_run, switch};
use serde::Deserialize;

use super::steering::Screen;
use super::woken::{REF, opened, task, until_status};
use super::*;

#[derive(Debug, Deserialize, PartialEq)]
#[expect(clippy::struct_excessive_bools, reason = "the model's variables")]
struct SpecState {
    turn: String,
    listening: bool,
    looped: bool,
    planning: bool,
    pending: bool,
}

struct World {
    screen: Screen,
    id: String,
    turn: &'static str,
    planning: bool,
    pending: bool,
    /// Numbers the inputs of the loop's turns.
    loops: u32,
}

impl World {
    fn new() -> Self {
        let (screen, id) = opened(None);
        lock(&screen.fake.state).hold_every_turn = true;
        Self {
            screen,
            id,
            turn: "none",
            planning: false,
            pending: false,
            loops: 0,
        }
    }

    fn sent(&self) -> usize {
        lock(&self.screen.fake.state).sent_sessions.len()
    }

    fn started(&mut self, kind: &'static str, before: usize) {
        wait_until(|| self.sent() > before && self.screen.fake.holds_turn());
        self.turn = kind;
    }

    fn user_turn(&mut self) {
        let before = self.sent();
        self.screen.enter("go");
        self.started("user", before);
    }

    fn loop_turn(&mut self) {
        let before = self.sent();
        self.loops += 1;
        let input = format!("loop-{}", self.loops);
        self.screen.app.expect_repetition(&input);
        self.screen
            .app
            .accept_input(&self.id, input, "again".into());
        self.screen.app.deliver_inputs(&self.id).unwrap();
        self.started("loop", before);
    }

    fn ended(&mut self) {
        until_status(&mut self.screen, SessionStatus::Idle);
        self.turn = "none";
    }

    fn finish(&mut self) {
        self.screen.fake.finish();
        self.ended();
    }

    fn cancel(&mut self) {
        self.screen.app.interrupt(&self.id).unwrap();
        self.ended();
    }

    fn start_task(&mut self) {
        task(&self.screen, "t", &json!({}));
        self.pending = true;
    }

    /// The task ends and wakes nobody, as a cancelled one does.
    fn drop_task(&mut self) {
        task(
            &self.screen,
            "t",
            &json!({"status": "failed", "wake": false}),
        );
        self.pending = false;
        wait_until(|| !lock(&self.screen.app.inner.attached).contains_key(&self.id));
    }

    fn wake(&mut self) {
        task(&self.screen, "t", &json!({"status": "completed"}));
        self.pending = false;
        assert!(self.screen.fake.wake(REF), "EHT is not attached");
        until_status(&mut self.screen, SessionStatus::Running);
        self.turn = "woken";
    }

    fn toggle_plan(&mut self) {
        self.planning = !self.planning;
        self.screen
            .app
            .set_plan_mode(&self.id, self.planning)
            .unwrap();
        self.screen.sync();
    }
}

#[derive(Default)]
struct WokenDriver(Option<World>);

impl Driver for WokenDriver {
    type State = SpecState;

    fn step(&mut self, step: &Step) -> quint_connect::Result {
        if step.action_taken == "init" {
            self.0 = Some(World::new());
        }
        let world = self.0.as_mut().unwrap();
        switch!(step {
            init => {},
            userTurn => world.user_turn(),
            loopTurn => world.loop_turn(),
            finish => world.finish(),
            cancel => world.cancel(),
            startTask => world.start_task(),
            dropTask => world.drop_task(),
            wake => world.wake(),
            togglePlan => world.toggle_plan(),
        })
    }
}

impl State<WokenDriver> for SpecState {
    fn from_driver(driver: &WokenDriver) -> quint_connect::Result<Self> {
        let world = driver.0.as_ref().unwrap();
        let inner = &world.screen.app.inner;
        Ok(Self {
            turn: world.turn.to_string(),
            // During a turn the entry belongs to nobody: the pump reads.
            listening: lock(&inner.attached).contains_key(&world.id),
            looped: lock(&inner.looped).contains(&world.id),
            planning: world.planning,
            pending: world.pending,
        })
    }
}

// The seed is fixed so that CI is reproducible. Change it locally to explore
// other traces.
#[quint_run(
    spec = "tests/formal/woken.qnt",
    max_samples = 200,
    max_steps = 20,
    seed = "211"
)]
#[ignore = "requires Quint; run `npm run mbt` in tests/formal"]
fn listening_follows_the_specification() -> impl Driver {
    WokenDriver::default()
}
