//! Model-based test: replays traces of `tests/formal/tui_session.qnt` with
//! real key presses against the UI model, the app and the fake daemon.
//!
//! After every step the screen, the app, the daemon and the specification must
//! agree on the status, the popup, the answers and the place of every input.

use std::collections::{BTreeMap, BTreeSet};

use quint_connect::{Driver, State, Step, quint_run, switch};
use ratatui::crossterm::event::KeyCode;
use serde::Deserialize;

use super::steering::Screen;
use super::*;
use crate::testharness::Race;
use crate::tui::model::Focus;

const MAX_INPUTS: usize = 8;
const QUESTION: &str = "Proceed?";

#[derive(Debug, Deserialize, PartialEq)]
#[serde(from = "SpecVariables")]
struct SpecState {
    status: Status,
    /// Questions on the screen.
    popup: usize,
    /// Whether EHT remembers a question or its answer.
    remembered: bool,
    /// Answers the model got to the latest question.
    answers: usize,
    pending: BTreeSet<usize>,
    held: BTreeSet<usize>,
    delivered: BTreeSet<usize>,
    returned: BTreeSet<usize>,
    /// How often the model got each input.
    received: BTreeMap<usize, usize>,
}

#[derive(Debug, Deserialize)]
struct SpecVariables {
    status: Status,
    question: Tag,
    call: Tag,
    popup: usize,
    answers: usize,
    pending: BTreeSet<usize>,
    held: BTreeSet<usize>,
    delivered: BTreeSet<usize>,
    returned: BTreeSet<usize>,
    received: BTreeMap<usize, usize>,
}

#[derive(Debug, Deserialize)]
struct Tag {
    tag: String,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(tag = "tag")]
enum Status {
    Idle,
    Running,
    WaitingForInput,
    Error,
}

impl From<SpecVariables> for SpecState {
    fn from(spec: SpecVariables) -> Self {
        Self {
            status: spec.status,
            popup: spec.popup,
            remembered: spec.question.tag == "Open" || spec.call.tag == "Returned",
            answers: spec.answers,
            pending: spec.pending,
            held: spec.held,
            delivered: spec.delivered,
            returned: spec.returned,
            received: spec.received,
        }
    }
}

struct World {
    screen: Screen,
    steering: bool,
    /// Inputs entered so far; their number is their name.
    entered: usize,
    /// What came back to the composer.
    returned: Vec<String>,
    /// Answers the model had before the latest question.
    old_answers: usize,
}

/// The numbers of the inputs in `texts`; each may be there once.
fn numbers(texts: &[String]) -> quint_connect::Result<BTreeSet<usize>> {
    let mut found = BTreeSet::new();
    for text in texts.iter().flat_map(|text| text.split('\n')) {
        if let Some(number) = text.strip_prefix("input-") {
            anyhow::ensure!(found.insert(number.parse()?), "{text} twice in {texts:?}");
        }
    }
    Ok(found)
}

impl World {
    fn new(steering: bool) -> Self {
        let fake = if steering {
            FakeHarness::start()
        } else {
            FakeHarness::start_without_steering()
        };
        lock(&fake.state).hold_every_turn = true;
        let sink = Arc::new(Recorder::default());
        let app = app_with_sink(&fake, Arc::clone(&sink));
        Self {
            screen: Screen::on(app, sink, fake),
            steering,
            entered: 0,
            returned: Vec::new(),
            old_answers: 0,
        }
    }

    /// Whether the turn is under way and takes inputs.
    fn turn_is_open(screen: &Screen) -> bool {
        let runs = lock(&screen.app.inner.runs);
        let open = runs.values().any(|run| *lock(&run.control.steering));
        open && screen.status(SessionStatus::Running)
    }

    fn enter(&mut self) {
        self.screen.model.focus = Focus::Input;
        let text = format!("input-{}", self.entered);
        self.entered += 1;
        self.screen.enter(&text);
    }

    fn send(&mut self) {
        let turns = self.turns();
        self.enter();
        self.wait_for_turn(turns);
    }

    /// Prompts that the daemon got.
    fn turns(&self) -> usize {
        lock(&self.screen.fake.state).sent_sessions.len()
    }

    /// Wait until one more turn than `turns` is under way.
    fn wait_for_turn(&mut self, turns: usize) {
        self.old_answers = self.answers();
        self.screen.until(|screen| {
            lock(&screen.fake.state).sent_sessions.len() > turns && Self::turn_is_open(screen)
        });
    }

    fn race(&mut self, race: Race, step: impl FnOnce(&mut Self)) {
        lock(&self.screen.fake.state).race = Some(race);
        step(self);
        lock(&self.screen.fake.state).race = None;
    }

    fn tool_results(&self) -> Vec<(String, String, Option<String>)> {
        lock(&self.screen.fake.state).tool_results.clone()
    }

    /// Every answer that reached the model.
    fn answers(&self) -> usize {
        let to_questions = self.tool_results();
        let to_questions = to_questions
            .iter()
            .filter(|(_, output, _)| output == "\"yes\"");
        to_questions.count() + lock(&self.screen.fake.state).permissions.len()
    }

    /// Carry out `step` and wait for the tool result it leads to.
    fn result_of(&mut self, step: impl FnOnce(&mut Self)) -> (String, Option<String>) {
        let before = self.tool_results().len();
        step(self);
        self.screen
            .until(|screen| lock(&screen.fake.state).tool_results.len() > before);
        let (_, output, error) = self.tool_results().remove(before);
        (output, error)
    }

    fn call_question(&mut self, slow: bool) -> quint_connect::Result {
        let wait = Duration::from_millis(if slow { 5 } else { 60_000 });
        *lock(&self.screen.app.inner.question_wait) = wait;
        if slow {
            let (output, error) = self.result_of(|world| world.screen.fake.ask_question(QUESTION));
            anyhow::ensure!(error.is_none(), "{error:?}");
            anyhow::ensure!(output.contains("has not answered yet"), "{output}");
        } else {
            self.screen.fake.ask_question(QUESTION);
        }
        self.screen
            .until(|screen| !screen.model.questions.is_empty());
        Ok(())
    }

    fn collect(&mut self) -> quint_connect::Result {
        let (output, _) = self.result_of(|world| world.screen.fake.ask_question(QUESTION));
        anyhow::ensure!(output == "\"yes\"", "{output}");
        Ok(())
    }

    /// Press the key of the first choice in the popup.
    fn answer(&mut self, returned: bool) {
        self.screen.model.focus = Focus::Question;
        let before = self.answers();
        self.screen.press(&[KeyCode::Char('1')]);
        if !returned {
            let reached = before + 1;
            self.wait_for(|world| world.answers() == reached);
        }
    }

    fn wait_for(&mut self, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done(self) {
            assert!(Instant::now() < deadline, "still:\n{}", self.screen.rows());
            std::thread::sleep(Duration::from_millis(1));
        }
        self.screen.sync();
    }

    fn interrupt(&mut self) {
        self.screen.model.focus = Focus::Input;
        self.screen.model.notice = None;
        self.screen.press(&[KeyCode::Esc]);
        assert_eq!(self.screen.model.notice, None);
        self.screen.until(Screen::idle);
    }

    /// The turn ends; what still waits is the prompt of the next one.
    fn finish(&mut self) {
        let next = self.screen.model.pending().count() > 0;
        let turns = self.turns();
        self.screen.fake.finish();
        if next {
            self.wait_for_turn(turns);
        } else {
            self.screen.until(Screen::idle);
        }
    }

    fn wait_for_error(&mut self) {
        self.screen.until(|screen| {
            screen.status(SessionStatus::Error) && lock(&screen.app.inner.runs).is_empty()
        });
    }

    /// Take back what came back, as a user does before typing something new.
    fn clear_composer(&mut self) {
        let input = &mut self.screen.model.input;
        if !input.is_empty() {
            self.returned.push(input.text().to_string());
            input.clear();
        }
    }
}

#[derive(Default)]
struct SessionDriver {
    world: Option<World>,
    /// The call returned without an answer.
    returned: bool,
}

impl SessionDriver {
    fn start(&mut self, step: &Step) -> quint_connect::Result {
        self.returned = false;
        switch!(step {
            init(reports: bool) => self.world = Some(World::new(reports)),
        })
    }

    fn apply(&mut self, step: &Step) -> quint_connect::Result {
        let world = self.world.as_mut().unwrap();
        let returned = &mut self.returned;
        switch!(step {
            send => {
                world.send();
                *returned = false;
            },
            steer => {
                world.enter();
                if world.steering {
                    let texts = numbers(&world.screen.app_inputs())?;
                    world.screen.until(|screen| {
                        numbers(&screen.held()).is_ok_and(|held| held == texts)
                    });
                }
            },
            steerRefused => world.race(Race::RefuseInterrupt, World::enter),
            steerLate => {
                world.race(Race::FinishBeforeInterrupt, |world| {
                    world.enter();
                    world.screen.until(Screen::idle);
                });
                *returned = false;
            },
            takeIn => {
                let held = numbers(&world.screen.held())?;
                world.screen.fake.inject();
                world.screen.until(|screen| {
                    numbers(&screen.prompts()).is_ok_and(|shown| held.is_subset(&shown))
                });
            },
            askQuestion(slow: bool) => {
                world.old_answers = world.answers();
                *returned = slow;
                world.call_question(slow)?;
            },
            askPermission => {
                world.old_answers = world.answers();
                world.screen.fake.ask_permission(&uuid::Uuid::new_v4().to_string());
                world.screen.until(|screen| !screen.model.questions.is_empty());
            },
            waitAgain(slow: bool) => {
                *returned = slow;
                world.call_question(slow)?;
            },
            collectAnswer => {
                *returned = false;
                world.collect()?;
            },
            askAnother => {
                let (_, error) =
                    world.result_of(|world| world.screen.fake.ask_question("Something else?"));
                anyhow::ensure!(error.is_some(), "a second question was accepted");
            },
            answer => world.answer(*returned),
            interrupt => {
                world.interrupt();
                *returned = false;
            },
            interruptLate => {
                world.race(Race::InjectBeforeTakeBack, World::interrupt);
                *returned = false;
            },
            interruptAsking => world.race(Race::AskBeforeCancel, World::interrupt),
            finish => {
                world.finish();
                *returned = false;
            },
            finishLate => {
                world.screen.fake.inject();
                world.screen.fake.finish();
                world.screen.until(Screen::idle);
                *returned = false;
            },
            failTurn => {
                world.screen.fake.fail();
                world.wait_for_error();
                *returned = false;
            },
            loseConnection => {
                world.screen.fake.hang_up();
                world.wait_for_error();
                // The daemon went away with it.
                lock(&world.screen.fake.state).held.clear();
                *returned = false;
            },
        })
    }
}

impl Driver for SessionDriver {
    type State = SpecState;

    fn step(&mut self, step: &Step) -> quint_connect::Result {
        if step.action_taken == "init" {
            return self.start(step);
        }
        self.apply(step)?;
        self.world.as_mut().unwrap().clear_composer();
        Ok(())
    }
}

impl State<SessionDriver> for SpecState {
    fn from_driver(driver: &SessionDriver) -> quint_connect::Result<Self> {
        let world = driver.world.as_ref().unwrap();
        let screen = &world.screen;
        let model = &screen.model;
        let shown: Vec<_> = model.pending().map(|input| input.text.clone()).collect();
        let pending = numbers(&screen.app_inputs())?;
        anyhow::ensure!(numbers(&shown)? == pending, "{shown:?} shown as pending");
        let received = numbers(&screen.delivered())?;
        let status = model.current().unwrap().status;
        let backend = screen.app.list_sessions()[0].status;
        anyhow::ensure!(status == backend, "shown as {status:?}, is {backend:?}");
        Ok(Self {
            status: match status {
                SessionStatus::Idle => Status::Idle,
                SessionStatus::Running => Status::Running,
                SessionStatus::WaitingForInput => Status::WaitingForInput,
                SessionStatus::Error => Status::Error,
            },
            popup: model.questions.len(),
            remembered: !lock(&screen.app.inner.pending).is_empty(),
            answers: world.answers() - world.old_answers,
            pending,
            held: numbers(&screen.held())?,
            delivered: numbers(&screen.prompts())?,
            returned: numbers(&world.returned)?,
            received: (0..MAX_INPUTS)
                .map(|input| (input, usize::from(received.contains(&input))))
                .collect(),
        })
    }
}

// The seed is fixed so that CI is reproducible. Change it locally to explore
// other traces.
#[quint_run(
    spec = "tests/formal/tui_session.qnt",
    step = "replayStep",
    max_samples = 200,
    max_steps = 30,
    seed = "211"
)]
#[ignore = "requires Quint; run `npm run mbt` in tests/formal"]
fn a_session_follows_the_specification() -> impl Driver {
    SessionDriver::default()
}
