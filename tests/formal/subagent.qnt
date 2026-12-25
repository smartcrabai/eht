// Subagents (PR8, ADR-0021) and their model fallback (ADR-0027): concurrent
// children never exceed the cap, a cancelled parent implies a cancelled child,
// and children never outlive the parent's turn — nesting does not exist because
// child sessions have no custom tools. A child that did something is never given
// its task again, and no child is sent to a model that rests.
// `src/app/tests/subagent_fallback.rs` tests the same against the code.
module subagent {
  type Child = {
    // idle -> running <-> waiting (a backoff) -> idle (done) or failed.
    status: str,
    model: int,
    acted: bool,
    retries: int,
  }

  pure val CAP = 2
  // The child's own model, then the configured one.
  pure val CHAIN = 2
  pure val MAX_RETRIES = 2
  pure val FRESH: Child = { status: "idle", model: 0, acted: false, retries: 0 }

  var children: int -> Child
  var parentCancelling: bool
  // The cooldown table of the process, shared with the parent.
  var resting: Set[int]
  // What the last step sent: nothing, the task, or a request to go on.
  var sent: { child: int, what: str, model: int, acted: bool, resting: bool }

  pure val NOTHING = { child: -1, what: "nothing", model: -1, acted: false, resting: false }

  val active = children.keys().filter(i => children.get(i).status.in(Set("running", "waiting")))

  // The candidate after `model`; one that was passed is never taken again.
  pure def nextUsable(model: int, rest: Set[int]): Set[int] =
    val usable = (model + 1).to(CHAIN - 1).filter(m => not(m.in(rest)))
    usable.filter(m => usable.forall(other => m <= other))

  action init = all {
    children' = 0.to(2).mapBy(_ => FRESH),
    parentCancelling' = false,
    resting' = Set(),
    sent' = NOTHING,
  }

  action keep(i: int, child: Child, rest: Set[int]): bool = all {
    children' = children.set(i, child),
    parentCancelling' = parentCancelling,
    resting' = rest,
    sent' = NOTHING,
  }

  // Put the child on `model`: the task goes out until it did something.
  action send(i: int, child: Child, model: int, rest: Set[int]): bool = all {
    children' = children.set(i, child.with("status", "running").with("model", model)),
    parentCancelling' = parentCancelling,
    resting' = rest,
    sent' = {
      child: i, what: if (child.acted) "continue" else "task",
      model: model, acted: child.acted, resting: model.in(rest),
    },
  }

  // Spawn is allowed only under the cap; a resting first model is passed over.
  action spawn(i: int): bool =
    val usable = if (0.in(resting)) nextUsable(0, resting) else Set(0)
    all {
      active.size() < CAP,
      not(parentCancelling),
      children.get(i).status == "idle",
      if (usable == Set()) keep(i, FRESH.with("status", "failed"), resting)
      else nondet m = usable.oneOf() send(i, FRESH, m, resting),
    }

  // Text or a tool call.
  action act(i: int): bool = all {
    children.get(i).status == "running",
    keep(i, children.get(i).with("acted", true), resting),
  }

  action finish(i: int): bool = all {
    children.get(i).status == "running",
    keep(i, FRESH, resting),
  }

  // A failure another model can fix: switch, else wait, else give up.
  action failRetryable(i: int): bool =
    val child = children.get(i)
    val rest = resting.union(Set(child.model))
    val usable = nextUsable(child.model, rest)
    all {
      child.status == "running",
      if (usable != Set())
        nondet m = usable.oneOf() send(i, child.with("retries", 0), m, rest)
      else if (not(child.acted) and child.retries < MAX_RETRIES)
        keep(i, child.with("status", "waiting").with("retries", child.retries + 1), resting)
      else keep(i, child.with("status", "failed"), rest),
    }

  // The backoff is over. Another request may have left the model meanwhile.
  action wake(i: int): bool =
    val child = children.get(i)
    val usable =
      if (child.model.in(resting)) nextUsable(child.model, resting) else Set(child.model)
    all {
      child.status == "waiting",
      if (usable == Set()) keep(i, child.with("status", "failed"), resting)
      else nondet m = usable.oneOf() send(i, child, m, resting),
    }

  // A login failure, a denial or anything no other model fixes: no switch.
  action failForGood(i: int): bool = all {
    children.get(i).status == "running",
    keep(i, children.get(i).with("status", "failed"), resting),
  }

  // The parent gives up on a model too.
  action parentRests = all {
    nondet m = 0.to(CHAIN - 1).oneOf() resting' = resting.union(Set(m)),
    children' = children, parentCancelling' = parentCancelling, sent' = NOTHING,
  }

  // Parent cancellation cancels every child, waiting ones too.
  action parentCancel = all {
    not(parentCancelling),
    parentCancelling' = true,
    children' = children.keys().mapBy(i =>
      if (i.in(active)) FRESH else children.get(i)),
    resting' = resting, sent' = NOTHING,
  }

  // After cancellation completes the parent may run again.
  action parentRestart = all {
    parentCancelling,
    parentCancelling' = false,
    children' = 0.to(2).mapBy(_ => FRESH),
    resting' = resting, sent' = NOTHING,
  }

  action step = any {
    {
      nondet i = 0.to(2).oneOf()
      any { spawn(i), act(i), finish(i), failRetryable(i), wake(i), failForGood(i) }
    },
    parentRests, parentCancel, parentRestart,
  }

  val capRespected = active.size() <= CAP
  val noChildrenWhileCancelling = parentCancelling implies (active == Set())
  val taskNeverSentAfterActing = sent.what == "task" implies not(sent.acted)
  val neverSentToResting = not(sent.resting)
  val safety = and {
    capRespected, noChildrenWhileCancelling, taskNeverSentAfterActing, neverSentToResting,
  }

  run actedChildContinuesTest = init.then(spawn(0)).then(act(0)).then(failRetryable(0))
    .expect(safety and sent.what == "continue" and sent.model == 1 and resting == Set(0))
  run nextChildSkipsRestingModelTest = init.then(spawn(0)).then(failRetryable(0)).then(spawn(1))
    .expect(safety and children.get(1).model == 1)
  run waitingChildLeavesModelAnotherRestedTest = init.then(spawn(0)).then(failRetryable(0)).then(failRetryable(0))
    .expect(safety and children.get(0).status == "waiting")
    // A second child uses up its retries on that model and gives up.
    .then(spawn(1)).then(failRetryable(1)).then(wake(1)).then(failRetryable(1)).then(wake(1))
    .then(failRetryable(1)).expect(safety and resting == Set(0, 1))
    .then(wake(0)).expect(safety and children.get(0).status == "failed" and sent.what == "nothing")
  run cancelEndsWaitingChildTest = init.then(spawn(0)).then(failRetryable(0)).then(failRetryable(0))
    .then(parentCancel).expect(safety and active == Set())
}
