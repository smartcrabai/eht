//! Model-based test: replays traces of `tests/formal/workflow.qnt` against
//! the workflow engine, the resume ledger and the keys of `/workflows`.
//!
//! Every agent runs on its real worker thread; only the child session is
//! replaced, by one that waits for the trace to say how its attempt ends.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering::Relaxed;

use quint_connect::{Driver, State, Step, quint_run, switch};
use serde::Deserialize;

use super::*;
use crate::subagent::ChildObservation;
use crate::workflow::{
    AgentCall, AgentEngine, AgentShared, ResumeLedger, WorkflowContext, WorkflowLimits, WorkflowRun,
};

const CONCURRENCY_CAP: usize = 2;
const AGENT_CAP: usize = 3;
const MAX_CALLS: usize = 4;
const PROMPTS: [&str; 2] = ["a", "b"];
const RUN_ID: &str = "run";

#[derive(Debug, Deserialize, PartialEq)]
struct SpecState {
    current: SpecRun,
    saved: BTreeMap<Vec<String>, i64>,
}

#[derive(Debug, Deserialize, PartialEq)]
struct SpecRun {
    agents: Vec<SpecAgent>,
    paused: bool,
    stopped: bool,
    dispatched: usize,
    replayed: usize,
}

#[derive(Debug, Deserialize, PartialEq)]
struct SpecAgent {
    prompt: String,
    status: String,
    result: i64,
    attempts: u32,
}

/// How the trace lets an attempt end.
#[derive(Clone)]
enum Reply {
    Answer(i64),
    /// This attempt fails.
    Error,
    /// This attempt and all later ones fail.
    Errors,
    /// This attempt fails and the child's fallback has nothing left.
    Abandon,
}

/// The attempts that wait for the trace, by agent, and the replies to them.
#[derive(Default)]
struct Children {
    waiting: HashSet<usize>,
    replies: HashMap<usize, Reply>,
}

struct World {
    app: EhtApp,
    run: Arc<WorkflowRun>,
    engine: AgentEngine,
    calls: Vec<(AgentCall, Arc<AgentShared>)>,
    children: Arc<Mutex<Children>>,
    answers: i64,
    state_dir: tempfile::TempDir,
}

/// One attempt of the agent that `model` names.
fn child(
    children: &Mutex<Children>,
    model: Option<&str>,
    cancelled: &dyn Fn() -> bool,
    observer: &(dyn Fn(ChildObservation) + Sync),
) -> Result<String, String> {
    let agent = model.and_then(|model| model.parse().ok()).unwrap();
    if !matches!(lock(children).replies.get(&agent), Some(Reply::Errors)) {
        lock(children).waiting.insert(agent);
    }
    loop {
        if cancelled() {
            return Err("cancelled".to_string());
        }
        let mut children = lock(children);
        match children.replies.get(&agent).cloned() {
            Some(Reply::Answer(answer)) => return Ok(answer.to_string()),
            Some(Reply::Errors) => return Err("no answer".to_string()),
            Some(Reply::Abandon) => {
                children.replies.remove(&agent);
                observer(ChildObservation::GaveUp);
                return Err("no answer".to_string());
            }
            Some(Reply::Error) => {
                children.replies.remove(&agent);
                return Err("no answer".to_string());
            }
            None => {}
        }
        drop(children);
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn start_run(
    state_dir: &std::path::Path,
) -> (EhtApp, Arc<WorkflowRun>, AgentEngine, Arc<Mutex<Children>>) {
    let app = EhtApp::new_for_tests(Arc::new(Recorder::default()));
    let run = WorkflowRun::new(
        RUN_ID.to_string(),
        "t".to_string(),
        String::new(),
        json!({}),
        state_dir.to_path_buf(),
        "session".to_string(),
    );
    lock(&app.inner.workflows).insert(run.id.clone(), Arc::clone(&run));
    let children = Arc::new(Mutex::new(Children::default()));
    let replies = Arc::clone(&children);
    let context = WorkflowContext {
        workspace: state_dir.to_path_buf(),
        state_dir: state_dir.to_path_buf(),
        run_agent: Arc::new(move |_prompt, model, _stall, cancelled, observer| {
            let model = model.map(|spec| spec.model.as_str());
            child(&replies, model, cancelled, observer)
        }),
        emit: Arc::new(|_, _| {}),
        run: Arc::clone(&run),
        limits: WorkflowLimits {
            concurrency: CONCURRENCY_CAP,
            agent_cap: AGENT_CAP,
            ..WorkflowLimits::default()
        },
    };
    let engine = AgentEngine::new(context, ledger_path(state_dir), Arc::new(|| false));
    (app, run, engine, children)
}

fn ledger_path(state_dir: &std::path::Path) -> PathBuf {
    state_dir.join("workflow-t.jsonl")
}

impl World {
    fn new() -> Self {
        let state_dir = tempfile::tempdir().unwrap();
        let (app, run, engine, children) = start_run(state_dir.path());
        Self {
            app,
            run,
            engine,
            calls: Vec::new(),
            children,
            answers: 0,
            state_dir,
        }
    }

    fn rerun(&mut self) {
        (self.app, self.run, self.engine, self.children) = start_run(self.state_dir.path());
        self.calls.clear();
    }

    fn call(&mut self, prompt: &str) {
        let call = AgentCall::after(self.calls.last().map(|(call, _)| call), prompt);
        // Different models keep the prompt-cache stagger out of the way.
        let shared = self
            .engine
            .start(prompt, json!({ "model": call.seq.to_string() }));
        self.calls.push((call, shared));
    }

    /// Let the current attempt of `agent` end.
    fn reply(&self, agent: usize, reply: Reply) {
        let mut children = lock(&self.children);
        children.waiting.remove(&agent);
        children.replies.insert(agent, reply);
    }

    /// Press a key of `/workflows` that ends the attempts of `agents`.
    fn control(
        &self,
        agents: impl IntoIterator<Item = usize>,
        key: impl FnOnce(&EhtApp) -> Result<(), String>,
    ) -> quint_connect::Result {
        {
            let mut children = lock(&self.children);
            for agent in agents {
                children.waiting.remove(&agent);
            }
        }
        key(&self.app).map_err(anyhow::Error::msg)
    }

    /// Whether no thread has anything left to do before the next step.
    fn at_rest(&self) -> bool {
        let waiting = lock(&self.children).waiting.clone();
        let (paused, stopped) = (self.run.pause.load(Relaxed), self.run.stop.load(Relaxed));
        let slots = self.engine.slots.in_use();
        let agents = self.run.view().agents;
        slots == waiting.len()
            && self.calls.iter().all(|(call, shared)| {
                let halted = || {
                    let control = self.run.agent_control(call.seq);
                    control.is_none_or(|control| control.cancel.load(Relaxed)) || stopped
                };
                let queued = || {
                    let mut agents = agents.iter();
                    agents.any(|agent| agent.seq == call.seq && agent.status == "queued")
                };
                let must_wait = || {
                    paused
                        || slots == CONCURRENCY_CAP
                            && lock(&self.engine.ledger).lookup(call).is_none()
                };
                shared.settled().is_some()
                    || !halted() && (waiting.contains(&call.seq) || queued() && must_wait())
            })
    }

    fn agents(&self) -> quint_connect::Result<Vec<SpecAgent>> {
        let number =
            |result: Option<&String>| result.map_or(Ok(-1), |answer| answer.parse::<i64>());
        let views = self.run.view().agents;
        let rows = self.calls.iter().map(|(call, shared)| {
            let view = views.iter().find(|view| view.seq == call.seq);
            let settled = shared.settled();
            let result = number(settled.as_ref().and_then(Option::as_ref))?;
            if let Some(view) = view {
                let shown = number(view.result.as_ref())?;
                anyhow::ensure!(shown == result, "agent {} shows {shown}", call.seq);
                let open = matches!(view.status.as_str(), "queued" | "running");
                anyhow::ensure!(open == settled.is_none(), "agent {}: {view:?}", call.seq);
            }
            Ok(SpecAgent {
                prompt: call.prompt.clone(),
                status: view.map_or("refused", |view| &view.status).to_string(),
                result,
                attempts: view.map_or(0, |view| view.attempts),
            })
        });
        rows.collect()
    }

    /// What a new run would find in the ledger, for every possible script.
    fn saved(&self) -> quint_connect::Result<BTreeMap<Vec<String>, i64>> {
        let ledger = ResumeLedger::open(ledger_path(self.state_dir.path()));
        let mut saved = BTreeMap::new();
        let mut scripts: Vec<(Vec<String>, Option<AgentCall>)> = vec![(Vec::new(), None)];
        while let Some((prompts, last)) = scripts.pop() {
            for prompt in PROMPTS {
                let call = AgentCall::after(last.as_ref(), prompt);
                let mut prompts = prompts.clone();
                prompts.push(prompt.to_string());
                if let Some(answer) = ledger.lookup(&call) {
                    saved.insert(prompts.clone(), answer.parse()?);
                }
                if prompts.len() < MAX_CALLS {
                    scripts.push((prompts, Some(call)));
                }
            }
        }
        Ok(saved)
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = self.app.workflow_stop_run(RUN_ID);
    }
}

#[derive(Default)]
struct WorkflowDriver(Option<World>);

impl WorkflowDriver {
    fn apply(&mut self, step: &Step) -> quint_connect::Result {
        if self.0.is_none() || step.action_taken == "init" {
            self.0 = Some(World::new());
        }
        let world = self.0.as_mut().unwrap();
        switch!(step {
            init => {},
            call(prompt: String) => world.call(&prompt),
            complete(agent: usize) => {
                world.reply(agent, Reply::Answer(world.answers));
                world.answers += 1;
            },
            retry(agent: usize) => world.reply(agent, Reply::Error),
            giveUp(agent: usize) => world.reply(agent, Reply::Errors),
            abandon(agent: usize) => world.reply(agent, Reply::Abandon),
            restart(agent: usize) => {
                world.control([agent], |app| app.workflow_restart_agent(RUN_ID, agent))?;
            },
            stopAgent(agent: usize) => {
                world.control([agent], |app| app.workflow_stop_agent(RUN_ID, agent))?;
            },
            pause => world.control([], |app| {
                app.workflow_toggle_pause(RUN_ID).map(|status| assert_eq!(status, "paused"))
            })?,
            unpause => world.control([], |app| {
                app.workflow_toggle_pause(RUN_ID).map(|status| assert_eq!(status, "running"))
            })?,
            stopRun => {
                world.control(0..MAX_CALLS, |app| app.workflow_stop_run(RUN_ID))?;
            },
            rerun => world.rerun(),
        })
    }
}

impl Driver for WorkflowDriver {
    type State = SpecState;

    fn step(&mut self, step: &Step) -> quint_connect::Result {
        self.apply(step)?;
        let world = self.0.as_ref().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !world.at_rest() {
            anyhow::ensure!(Instant::now() < deadline, "stuck: {:?}", world.agents());
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }
}

impl State<WorkflowDriver> for SpecState {
    fn from_driver(driver: &WorkflowDriver) -> quint_connect::Result<Self> {
        let world = driver.0.as_ref().unwrap();
        Ok(Self {
            current: SpecRun {
                agents: world.agents()?,
                paused: world.run.pause.load(Relaxed),
                stopped: world.run.stop.load(Relaxed),
                dispatched: world.engine.dispatched.load(Relaxed),
                replayed: lock(&world.engine.ledger).replayed(),
            },
            saved: world.saved()?,
        })
    }
}

// The seed is fixed so that CI is reproducible. Change it locally to explore
// other traces.
#[quint_run(
    spec = "tests/formal/workflow.qnt",
    step = "replayStep",
    max_samples = 200,
    max_steps = 30,
    seed = "211"
)]
#[ignore = "requires Quint; run `npm run mbt` in tests/formal"]
fn workflow_runs_follow_the_specification() -> impl Driver {
    WorkflowDriver::default()
}
