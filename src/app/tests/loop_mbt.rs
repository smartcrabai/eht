//! Model-based test: replays traces of `tests/formal/loop.qnt` with real key
//! presses against the UI model, the app and the fake daemon.
//!
//! The replay has its own clock: `tick` moves it by one interval. The event
//! loop settles, ticks and fires in one go; the replay does them one by one.

use quint_connect::{Driver, State, Step, quint_run, switch};
use serde::Deserialize;

use super::loop_run::LoopScreen;

#[derive(Debug, Deserialize, PartialEq)]
struct SpecState {
    on: bool,
    due: bool,
    busy: String,
    runs: u32,
    spent: u64,
    quit: bool,
}

struct World {
    screen: LoopScreen,
    /// Alternates the ways a repetition can be cut short.
    cuts: usize,
}

impl World {
    fn new() -> Self {
        Self {
            screen: LoopScreen::new("loop:\n  max_runs: 3\n  max_tokens: 5\n"),
            cuts: 0,
        }
    }

    fn done(&mut self, cost: u64) {
        let screen = &mut self.screen;
        screen.fake.report_usage(cost, 0);
        screen.finish_turn();
        screen.model.settle_loop_turn(true);
    }

    fn fail_or_interrupt(&mut self) {
        self.cuts += 1;
        let screen = &mut self.screen;
        match self.cuts % 3 {
            0 => screen.fail_turn(),
            1 => screen.escape(),
            _ => screen.ctrl_c(),
        }
        screen.until_idle();
        screen.model.settle_loop_turn(true);
    }
}

#[derive(Default)]
struct LoopDriver(Option<World>);

impl Driver for LoopDriver {
    type State = SpecState;

    fn step(&mut self, step: &Step) -> quint_connect::Result {
        if step.action_taken == "init" {
            self.0 = Some(World::new());
        }
        let world = self.0.as_mut().unwrap();
        switch!(step {
            init => {},
            start => world.screen.line("/loop 1m work"),
            tick => world.screen.pass_interval(),
            fire => {
                anyhow::ensure!(world.screen.tick(true), "nothing was sent");
                world.screen.until_running();
            },
            userTurn => world.screen.user_turn(),
            done(cost: u64) => world.done(cost),
            failOrInterrupt => world.fail_or_interrupt(),
            stop => world.screen.line("/loop stop"),
            exit => world.screen.exit(),
        })
    }
}

impl State<LoopDriver> for SpecState {
    fn from_driver(driver: &LoopDriver) -> quint_connect::Result<Self> {
        let screen = &driver.0.as_ref().unwrap().screen;
        let looping = &screen.model.looping;
        let (runs, spent) = match (&looping.active, &looping.ended) {
            (Some(active), _) => (active.runs, active.spent),
            (None, Some(ended)) => (ended.runs, ended.spent),
            (None, None) => (0, 0),
        };
        let busy = if looping.turn_running() {
            "loopTurn"
        } else if screen.model.quit || screen.idle() {
            "idle"
        } else {
            "userTurn"
        };
        Ok(Self {
            on: looping.active.is_some(),
            due: looping
                .active
                .as_ref()
                .is_some_and(crate::loop_run::Loop::is_due),
            busy: busy.to_string(),
            runs,
            spent,
            quit: screen.model.quit,
        })
    }
}

// The seed is fixed so that CI is reproducible. Change it locally to explore
// other traces. `exit` is always enabled and ends what a trace can do, so it
// takes many traces to get through long loops.
#[quint_run(
    spec = "tests/formal/loop.qnt",
    max_samples = 1500,
    max_steps = 30,
    seed = "211"
)]
#[ignore = "requires Quint; run `npm run mbt` in tests/formal"]
fn the_loop_follows_the_specification() -> impl Driver {
    LoopDriver::default()
}
