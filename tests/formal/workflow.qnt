// Dynamic workflows (ADR-0025): the `agent()` calls of one script, their
// concurrency and call caps, the user's controls, and the resume ledger that
// survives a run. `src/app/tests/workflow_mbt.rs` replays traces of
// `replayStep` against src/workflow.rs.
module workflow {
  // queued -> running -> done | failed | stopped; a replayed call goes from
  // queued to done. A call after the run was stopped is refused.
  type Agent = { prompt: str, status: str, result: int, attempts: int, failures: int }
  type Run = {
    // By position in the script.
    agents: List[Agent],
    paused: bool,
    stopped: bool,
    // Agents started and results taken from the ledger, as the report counts.
    dispatched: int,
    replayed: int,
  }

  // Small for reachability; the shape is what matters.
  pure val CONCURRENCY_CAP = 2
  pure val AGENT_CAP = 3
  pure val MAX_CALLS = 4
  pure val MAX_FAILURES = 5
  pure val PROMPTS = Set("a", "b")
  // The script-visible `null`.
  pure val NO_RESULT = -1

  var current: Run
  // The ledger: the answer to a call, by the prompts up to and including it.
  var saved: List[str] -> int
  // Numbers the answers, so that each one is different.
  var answers: int

  pure val FRESH: Run =
    { agents: [], paused: false, stopped: false, dispatched: 0, replayed: 0 }

  pure def path(r: Run, i: int): List[str] =
    r.agents.slice(0, i + 1).foldl([], (prompts, agent) => prompts.append(agent.prompt))
  pure def having(r: Run, statuses: Set[str]): Set[int] =
    r.agents.indices().filter(i => r.agents[i].status.in(statuses))
  pure def running(r: Run): Set[int] = r.having(Set("running"))
  pure def update(r: Run, i: int, agent: Agent): Run =
    r.with("agents", r.agents.replaceAt(i, agent))
  pure def end(r: Run, i: int, status: str): Run =
    r.update(i, r.agents[i].with("status", status))

  // What a queued agent does as soon as the run is not paused.
  pure def admit(r: Run, ledger: List[str] -> int, i: int): Run =
    val agent = r.agents[i]
    if (agent.status != "queued") r
    else if (r.path(i).in(ledger.keys()))
      r.update(i, agent.with("status", "done").with("result", ledger.get(r.path(i))))
        .with("replayed", r.replayed + 1)
    else if (r.running().size() >= CONCURRENCY_CAP) r
    else if (r.dispatched >= AGENT_CAP) r.end(i, "failed")
    else r.update(i, agent.with("status", "running").with("attempts", 1))
      .with("dispatched", r.dispatched + 1)
  pure def settle(r: Run, ledger: List[str] -> int): Run =
    if (r.paused) r else range(0, r.agents.length()).foldl(r, (acc, i) => acc.admit(ledger, i))

  action init = all { current' = FRESH, saved' = Map(), answers' = 0 }

  action change(r: Run): bool =
    all { current' = r.settle(saved), saved' = saved, answers' = answers }

  // The script calls `agent(prompt)`.
  action call(prompt: str): bool = all {
    current.agents.length() < MAX_CALLS,
    change(current.with("agents", current.agents.append({
      prompt: prompt, status: if (current.stopped) "refused" else "queued",
      result: NO_RESULT, attempts: 0, failures: 0,
    }))),
  }
  // The agent answers. Only this writes to the ledger.
  action complete(agent: int): bool =
    val ledger = saved.put(current.path(agent), answers)
    all {
      agent.in(current.running()),
      current' = current.update(agent, current.agents[agent].with("status", "done").with("result", answers))
        .settle(ledger),
      saved' = ledger, answers' = answers + 1,
    }
  // One attempt fails; the last one fails the agent.
  action retry(agent: int): bool = {
    val old = current.agents[agent]
    all {
      agent.in(current.running()), old.failures + 1 < MAX_FAILURES,
      change(current.update(agent,
        old.with("failures", old.failures + 1).with("attempts", old.attempts + 1))),
    }
  }
  action giveUp(agent: int): bool = {
    val old = current.agents[agent]
    all {
      agent.in(current.running()),
      change(current.update(agent, old.with("status", "failed").with("failures", MAX_FAILURES)
        .with("attempts", old.attempts + MAX_FAILURES - old.failures - 1))),
    }
  }

  // The child showed text or ran a tool, and its model fallback cannot finish it:
  // the task is not sent again (ADR-0027, subagent.qnt). A child that did nothing
  // fails as `retry` and `giveUp` do. Fallback's own retries and switches happen
  // within one attempt and change nothing here.
  action abandon(agent: int): bool = {
    val old = current.agents[agent]
    all {
      agent.in(current.running()),
      change(current.update(agent, old.with("status", "failed"))),
    }
  }

  // The keys of the `/workflows` pane. `r` does not consume a retry.
  action restart(agent: int): bool = {
    val old = current.agents[agent]
    all {
      agent.in(current.running()),
      change(current.update(agent, old.with("attempts", old.attempts + 1))),
    }
  }
  action stopAgent(agent: int): bool = all {
    agent.in(current.having(Set("queued", "running"))),
    change(current.end(agent, "stopped")),
  }
  // Running agents finish; queued ones stay, also those that wait for a slot.
  action pause = all {
    not(current.paused), not(current.stopped), change(current.with("paused", true)),
  }
  action unpause = all { current.paused, change(current.with("paused", false)) }
  action stopRun = all {
    not(current.stopped),
    change(current.having(Set("queued", "running")).fold(current, (r, i) => r.end(i, "stopped"))
      .with("stopped", true).with("paused", false)),
  }

  val finished = current.having(Set("queued", "running")) == Set()
  // The script runs again, unchanged or edited: later calls decide which.
  action rerun = all { finished, current.agents != [], change(FRESH) }

  action step = any {
    { nondet prompt = PROMPTS.oneOf() call(prompt) },
    {
      nondet agent = current.agents.indices().oneOf()
      any {
        complete(agent), retry(agent), giveUp(agent), abandon(agent), restart(agent), stopAgent(agent),
      }
    },
    pause, unpause, stopRun, rerun,
  }

  // The implementation runs every agent on its own thread. Two agents that
  // could start at the same moment race for the slot, and either may win; a
  // trace that is compared step by step avoids that.
  val racing = current.having(Set("queued")).filter(i => not(current.path(i).in(saved.keys())))
  def startsAlone(prompt: str): bool = or {
    racing == Set(), current.stopped,
    current.path(current.agents.length() - 1).append(prompt).in(saved.keys()),
  }
  action replayStep = {
    nondet dice = 1.to(6).oneOf()
    any {
      { nondet prompt = PROMPTS.filter(p => startsAlone(p)).oneOf() call(prompt) },
      { nondet prompt = PROMPTS.filter(p => startsAlone(p)).oneOf() call(prompt) },
      { nondet agent = current.running().oneOf() complete(agent) },
      { nondet agent = current.running().oneOf() retry(agent) },
      { nondet agent = current.running().oneOf() all { dice <= 3, giveUp(agent) } },
      { nondet agent = current.running().oneOf() all { dice <= 3, abandon(agent) } },
      { nondet agent = current.running().oneOf() restart(agent) },
      { nondet agent = current.having(Set("queued", "running")).oneOf()
        all { dice <= 3, stopAgent(agent) } },
      pause, unpause,
      all { dice == 1, stopRun },
      rerun,
    }
  }

  val concurrencyCapped = current.running().size() <= CONCURRENCY_CAP
  val agentCallsCapped = current.dispatched <= AGENT_CAP
  // Once stopped, nothing is ever active again within this run.
  val stoppedMeansIdle = current.stopped implies finished
  // A replay starts no agent, and every started agent counts once.
  val everyStartCounted = current.dispatched == current.agents.select(a => a.attempts > 0).length()
  // A stopped or failed agent leaves nothing to replay.
  val onlyAnswersSaved = saved.keys().forall(p => saved.get(p) != NO_RESULT)
  val failuresNotSaved = current.having(Set("failed")).forall(i => not(current.path(i).in(saved.keys())))
  // A finished call has the answer that belongs to its script so far. So an
  // edited prompt re-executes everything after it.
  val doneMeansSaved = current.having(Set("done")).forall(i =>
    current.path(i).in(saved.keys()) and saved.get(current.path(i)) == current.agents[i].result)
  val nullUnlessDone = current.agents.indices().forall(i =>
    (current.agents[i].status == "done") iff (current.agents[i].result != NO_RESULT))

  val safety = and {
    concurrencyCapped, agentCallsCapped, stoppedMeansIdle, everyStartCounted,
    onlyAnswersSaved, failuresNotSaved, doneMeansSaved, nullUnlessDone,
  }

  def statuses(expected: List[str]): bool =
    current.agents.foldl([], (acc, agent) => acc.append(agent.status)) == expected

  run stoppedAgentRunsAgainTest = init.then(call("a")).then(complete(0)).then(call("b"))
    .then(stopRun).then(rerun).then(call("a")).then(call("b"))
    .expect(safety and statuses(["done", "running"]) and current.replayed == 1)
  run failedAgentRunsAgainTest = init.then(call("a")).then(giveUp(0)).then(rerun).then(call("a"))
    .expect(safety and statuses(["running"]))
  // Edited script, then the edited and the original script again.
  run editedScriptTest = init.then(call("a")).then(call("b")).then(complete(0)).then(complete(1))
    .then(rerun).then(call("b")).then(call("b"))
    .expect(safety and statuses(["running", "running"]))
    .then(complete(1)).then(complete(0)).then(rerun).then(call("b")).then(call("b"))
    .expect(safety and current.agents[1].result == 2)
    .then(rerun).then(call("a")).then(call("b"))
    .expect(safety and current.agents[1].result == 1 and current.dispatched == 0)
  run pauseHoldsWaitingAgentsTest = init.then(call("a")).then(call("a")).then(call("a"))
    .then(pause).then(complete(0)).expect(safety and statuses(["done", "running", "queued"]))
    .then(unpause).expect(safety and statuses(["done", "running", "running"]))
  run abandonedAgentIsNotRetriedTest = init.then(call("a")).then(abandon(0))
    .expect(safety and statuses(["failed"]) and current.agents[0].attempts == 1)
    .then(rerun).then(call("a")).expect(safety and statuses(["running"]))
  run agentThatDidNothingIsRetriedTest = init.then(call("a")).then(retry(0))
    .expect(safety and statuses(["running"]) and current.agents[0].attempts == 2)
  run agentCapTest = init.then(call("a")).then(complete(0)).then(call("a")).then(complete(1))
    .then(call("a")).then(call("a"))
    .expect(safety and statuses(["done", "done", "running", "failed"]))
}
