// One Session driven from the terminal UI: turns, input entered during a turn,
// eht_question and permission prompts, answers, interrupts, and the 110 s
// continuation that keeps a question open across repeated tool calls
// (src/app.rs, src/app/steering.rs, src/input_queue.rs, src/tui/model.rs).
module tui_session {
  type Status = Idle | Running | WaitingForInput | Error
  // Question lifecycle as the UI and the backend see it.
  type Q = NoQuestion | Open | Answered | Cancelled
  // A permission request takes the same transitions as a question.
  type Kind = Question | Permission

  pure val MAX_INPUTS = 4

  var status: Status
  var question: Q
  var kind: Kind
  // Questions shown in the popup (0 or 1 for one Session).
  var popup: int
  // Answers the model received; at most one per question.
  var answers: int
  var turns: int

  // Whether the bridge reports injections. Without that, input waits in EHT.
  var steering: bool
  // Inputs by number, in the order the user entered them.
  var accepted: Set[int]
  // Accepted, and neither reported as delivered nor given back.
  var pending: Set[int]
  // The part of `pending` queued in the daemon.
  var held: Set[int]
  // What the UI shows as sent, and what is back in the composer.
  var delivered: Set[int]
  var returned: Set[int]
  // How often the model really got each input.
  var received: int -> int

  // Read by scripts/render_quint.cjs.
  var diagram: { state: str, via: str }

  pure def add(counts: int -> int, inputs: Set[int]): int -> int =
    counts.keys().mapBy(i => counts.get(i) + if (inputs.contains(i)) 1 else 0)
  pure def label(s: Status, waiting: Set[int]): str =
    val name = match s {
      | Idle => "Idle"
      | Running => "Running"
      | WaitingForInput => "Waiting for an answer"
      | Error => "Error"
    }
    if (waiting == Set()) name else if (name == "Running") "Running, input pending"
    else "Waiting for an answer, input pending"

  // The turn's end asks the daemon about each input it was given: `true` for
  // those the model has, even if the report has not arrived.
  val injectedAlready = pending.filter(i => received.get(i) > 0)
  val undelivered = pending.exclude(injectedAlready)

  action initWith(reports: bool): bool = all {
    status' = Idle, question' = NoQuestion, kind' = Question, popup' = 0, answers' = 0, turns' = 0,
    steering' = reports, accepted' = Set(), pending' = Set(), held' = Set(),
    delivered' = Set(), returned' = Set(),
    received' = 0.to(MAX_INPUTS - 1).mapBy(_ => 0),
    diagram' = { state: "Idle", via: "init" },
  }
  action init = { nondet reports = Set(true, false).oneOf() initWith(reports) }

  action keepInputs = all {
    accepted' = accepted, pending' = pending, held' = held, delivered' = delivered,
    returned' = returned, received' = received,
  }
  action keepQuestion = all {
    question' = question, kind' = kind, popup' = popup, answers' = answers,
  }
  action draw(s: Status, waiting: Set[int], via: str): bool = all {
    status' = s, steering' = steering, diagram' = { state: label(s, waiting), via: via },
  }

  // Enter on an idle Session: the input is the prompt of a new turn.
  action send = {
    val input = accepted.size()
    all {
      status == Idle or status == Error, turns < 3, input < MAX_INPUTS,
      question' = NoQuestion, kind' = kind, popup' = popup, answers' = 0, turns' = turns + 1,
      accepted' = accepted.union(Set(input)), delivered' = delivered.union(Set(input)),
      received' = received.add(Set(input)),
      pending' = pending, held' = held, returned' = returned,
      draw(Running, pending, "send"),
    }
  }
  // Enter during a turn, also while a question is open.
  action steer = {
    val input = accepted.size()
    val waiting = pending.union(Set(input))
    all {
      status == Running or status == WaitingForInput, input < MAX_INPUTS,
      accepted' = accepted.union(Set(input)), pending' = waiting,
      held' = if (steering) held.union(Set(input)) else held,
      delivered' = delivered, returned' = returned, received' = received,
      keepQuestion, turns' = turns,
      draw(status, waiting, "steer"),
    }
  }
  // The daemon gives the model what it holds. EHT does not know yet. An input
  // that arrives just after the turn takes the same way: the daemon starts a
  // turn with it, which EHT follows.
  action inject = all {
    status == Running, held != Set(),
    received' = received.add(held), held' = Set(),
    accepted' = accepted, pending' = pending, delivered' = delivered, returned' = returned,
    keepQuestion, turns' = turns,
    draw(status, pending, "inject"),
  }
  // SoftInterruptInjected arrives.
  action injected = all {
    status == Running or status == WaitingForInput, injectedAlready != Set(),
    pending' = undelivered, delivered' = delivered.union(injectedAlready),
    accepted' = accepted, held' = held, returned' = returned, received' = received,
    keepQuestion, turns' = turns,
    draw(status, undelivered, "injected"),
  }

  // The model calls eht_question or the daemon requests a permission: the
  // popup opens and the Session waits.
  action askFor(what: Kind): bool = all {
    status == Running, question == NoQuestion,
    question' = Open, kind' = what, popup' = 1, answers' = answers, turns' = turns,
    keepInputs, draw(WaitingForInput, pending, "ask"),
  }
  action ask = { nondet what = Set(Question, Permission).oneOf() askFor(what) }
  // Continuation: the callback deadline passes; the same question stays open.
  action continueWaiting = all {
    status == WaitingForInput, question == Open, kind == Question,
    keepQuestion, turns' = turns, keepInputs, draw(status, pending, "continue"),
  }
  // Enter in the popup: the popup closes at once, the answer is delivered once.
  action answer = all {
    question == Open, popup == 1,
    question' = Answered, kind' = kind, popup' = 0, answers' = answers + 1, turns' = turns,
    keepInputs, draw(Running, pending, "answer"),
  }

  // The turn ends and the popup with it. What the model has not got goes back
  // to the composer.
  action stop(end: Status, via: str): bool = all {
    question' = if (question == Open) Cancelled else question,
    kind' = kind, popup' = 0, answers' = answers, turns' = turns,
    pending' = Set(), held' = Set(),
    delivered' = delivered.union(injectedAlready), returned' = returned.union(undelivered),
    accepted' = accepted, received' = received,
    draw(end, Set(), via),
  }
  // Esc or Ctrl-C.
  action interrupt = all {
    status == Running or status == WaitingForInput,
    stop(Idle, "interrupt"),
  }
  // A question blocks its turn; a permission request ends with it.
  val canFinish = status == Running or (status == WaitingForInput and kind == Permission)
  action failTurn = all { canFinish, stop(Error, "fail") }
  // Input that is still pending is the prompt of the next turn.
  action finish = all {
    canFinish,
    if (undelivered == Set()) stop(Idle, "finish") else all {
      question' = NoQuestion, kind' = kind, popup' = 0, answers' = 0, turns' = turns,
      pending' = Set(), held' = Set(), delivered' = delivered.union(pending),
      accepted' = accepted, returned' = returned, received' = received.add(undelivered),
      draw(Running, Set(), "finish, next turn"),
    }
  }

  action step = any {
    send, steer, inject, injected, ask, continueWaiting, answer, interrupt, finish, failTurn
  }

  // The popup is open exactly while a question waits for the user.
  val popupMatchesQuestion = (popup == 1) iff (question == Open)
  // WaitingForInput means an open question, and an open question means waiting.
  val waitingMeansOpen = (status == WaitingForInput) iff (question == Open)
  // No question is answered twice, and a cancelled one is never answered.
  val answeredAtMostOnce = answers <= 1 and (question == Cancelled implies answers == 0)
  // Nothing waits on a question after the turn ended.
  val noQuestionWhenIdle = (status == Idle or status == Error) implies question != Open
  // Every accepted input is in exactly one place.
  val acceptedInOnePlace = and {
    accepted == pending.union(delivered).union(returned),
    pending.intersect(delivered) == Set(),
    pending.intersect(returned) == Set(),
    delivered.intersect(returned) == Set(),
  }
  // What the UI says is what happened: nothing is lost or sent twice.
  val placesAreTrue = and {
    delivered.forall(i => received.get(i) == 1),
    returned.forall(i => received.get(i) == 0),
    pending.forall(i => received.get(i) <= 1),
    held.subseteq(undelivered),
  }
  // No input is stuck without a turn that could take it.
  val nothingPendingWhenIdle = (status == Idle or status == Error) implies pending == Set()
  val safety = and {
    popupMatchesQuestion, waitingMeansOpen, answeredAtMostOnce, noQuestionWhenIdle,
    acceptedInOnePlace, placesAreTrue, nothingPendingWhenIdle,
  }

  // Witnesses for the state diagram and for the races.
  run nothingPendingTest = initWith(true).then(send).then(askFor(Question)).then(answer)
    .then(interrupt).then(send).then(askFor(Permission)).then(failTurn)
    .then(send).then(askFor(Question)).then(interrupt).expect(safety and delivered == Set(0, 1, 2))
  run steerAndInjectTest = initWith(true).then(send).then(steer).then(inject).then(injected)
    .then(steer).then(finish).then(finish)
    .expect(safety and delivered == Set(0, 1, 2) and status == Idle)
  run withoutReportsTest = initWith(false).then(send).then(steer).then(steer).then(finish)
    .expect(safety and delivered == Set(0, 1, 2) and status == Running)
  run interruptReturnsTest = initWith(true).then(send).then(steer).then(interrupt)
    .expect(safety and returned == Set(1) and status == Idle)
    .then(send).then(failTurn).then(send)
    .expect(safety)
  run injectedDuringInterruptTest = initWith(true).then(send).then(steer).then(inject)
    .then(interrupt).expect(safety and delivered == Set(0, 1) and returned == Set())
  run injectedDuringFinishTest = initWith(true).then(send).then(steer).then(inject)
    .then(finish).expect(safety and delivered == Set(0, 1) and status == Idle)
  run failedTurnReturnsTest = initWith(true).then(send).then(steer).then(failTurn)
    .expect(safety and returned == Set(1) and status == Error)
  run questionTest = initWith(true).then(send).then(askFor(Question)).then(continueWaiting)
    .then(steer).then(answer).then(inject).then(injected).then(failTurn)
    .expect(safety and answers == 1 and status == Error)
  run permissionTest = initWith(true).then(send).then(askFor(Permission)).then(finish)
    .expect(safety and question == Cancelled and status == Idle)
    .then(send).then(askFor(Permission)).then(steer).then(failTurn)
    .expect(safety and returned == Set(2))
  run interruptedQuestionTest = initWith(false).then(send).then(askFor(Question)).then(steer)
    .then(interrupt).expect(safety and question == Cancelled and returned == Set(1))
}
