// One Session driven from the terminal UI: turns, input entered during a turn,
// eht_question and permission prompts, answers, interrupts, and the 110 s
// continuation that keeps a question open across repeated tool calls
// (src/app.rs, src/app/steering.rs, src/input_queue.rs, src/tui/model.rs).
// `src/app/tests/session_mbt.rs` replays traces of `replayStep` against them.
module tui_session {
  type Status = Idle | Running | WaitingForInput | Error
  // Question lifecycle as the UI and the backend see it.
  type Q = NoQuestion | Open | Answered | Cancelled
  // A permission request takes the same transitions as a question.
  type Kind = Question | Permission
  // The eht_question call: none, waiting for the answer, or returned without
  // one. After that the model works on, and should repeat the call.
  type Call = NoCall | Waiting | Returned

  pure val MAX_INPUTS = 8
  pure val MAX_TURNS = 6

  var status: Status
  var question: Q
  var kind: Kind
  var call: Call
  // Questions shown in the popup (0 or 1 for one Session).
  var popup: int
  // Answers the model received to the latest question; at most one.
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
    status' = Idle, question' = NoQuestion, kind' = Question, call' = NoCall, popup' = 0,
    answers' = 0, turns' = 0,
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
    question' = question, kind' = kind, call' = call, popup' = popup, answers' = answers,
  }
  action draw(s: Status, waiting: Set[int], via: str): bool = all {
    status' = s, steering' = steering, diagram' = { state: label(s, waiting), via: via },
  }

  // Enter on an idle Session: the input is the prompt of a new turn.
  action send = {
    val input = accepted.size()
    all {
      status == Idle or status == Error, turns < MAX_TURNS, input < MAX_INPUTS,
      question' = NoQuestion, kind' = kind, call' = NoCall, popup' = popup, answers' = 0,
      turns' = turns + 1,
      accepted' = accepted.union(Set(input)), delivered' = delivered.union(Set(input)),
      received' = received.add(Set(input)),
      pending' = pending, held' = held, returned' = returned,
      draw(Running, pending, "send"),
    }
  }
  val busy = status == Running or status == WaitingForInput
  // Enter during a turn, also while a question is open. The daemon then holds
  // everything that waits, unless it refuses the input.
  action steerWith(refused: bool): bool = {
    val input = accepted.size()
    val waiting = pending.union(Set(input))
    all {
      busy, input < MAX_INPUTS,
      accepted' = accepted.union(Set(input)), pending' = waiting,
      held' = if (steering and not(refused)) waiting.exclude(injectedAlready) else held,
      delivered' = delivered, returned' = returned, received' = received,
      keepQuestion, turns' = turns,
      draw(status, waiting, "steer"),
    }
  }
  action steer = steerWith(false)
  action steerRefused = all { steering, steerWith(true) }
  // Neither a question nor a permission request holds the model up.
  val modelWorks = status == Running or call == Returned
  // The daemon gives the model what it holds. EHT does not know yet. An input
  // that arrives just after the turn takes the same way: the daemon starts a
  // turn with it, which EHT follows (`steerLate`).
  action inject = all {
    modelWorks, held != Set(),
    received' = received.add(held), held' = Set(),
    accepted' = accepted, pending' = pending, delivered' = delivered, returned' = returned,
    keepQuestion, turns' = turns,
    draw(status, pending, "inject"),
  }
  // SoftInterruptInjected arrives.
  action injected = all {
    busy, call != Waiting, injectedAlready != Set(),
    pending' = undelivered, delivered' = delivered.union(injectedAlready),
    accepted' = accepted, held' = held, returned' = returned, received' = received,
    keepQuestion, turns' = turns,
    draw(status, undelivered, "injected"),
  }

  // The model calls eht_question or the daemon requests a permission: the
  // popup opens and the Session waits.
  action askFor(what: Kind): bool = all {
    status == Running, call == NoCall,
    question' = Open, kind' = what, call' = if (what == Question) Waiting else NoCall,
    popup' = 1, answers' = 0, turns' = turns,
    keepInputs, draw(WaitingForInput, pending, "ask"),
  }
  action ask = { nondet what = Set(Question, Permission).oneOf() askFor(what) }
  action setCall(state: Call, via: str): bool = all {
    question' = question, kind' = kind, call' = state, popup' = popup, answers' = answers,
    turns' = turns, keepInputs, draw(status, pending, via),
  }
  // The callback deadline passes; the same question stays open.
  action continueWaiting = all { call == Waiting, setCall(Returned, "continue") }
  // The model repeats the call: it waits again, or gets the answer that the
  // user gave in the meantime.
  action repeatCall = all {
    call == Returned,
    if (question == Open) setCall(Waiting, "repeat") else all {
      question' = question, kind' = kind, call' = NoCall, popup' = popup, answers' = answers + 1,
      turns' = turns, keepInputs, draw(status, pending, "repeat"),
    }
  }
  // Another question meanwhile is refused and changes nothing.
  action askAnother = all { call == Returned, setCall(Returned, "ask another") }
  // Enter in the popup: the popup closes at once, the answer is delivered once.
  action answer = all {
    question == Open, popup == 1,
    question' = Answered, kind' = kind, popup' = 0, turns' = turns,
    call' = if (call == Waiting) NoCall else call,
    answers' = if (call == Returned) answers else answers + 1,
    keepInputs, draw(Running, pending, "answer"),
  }

  // The turn ends and the popup with it, also when the model stops without
  // repeating its call. What the model has not got goes back to the composer.
  // `late` is what the daemon injects just before, with the report still to
  // come.
  action stopWith(end: Status, late: Set[int], via: str): bool = all {
    question' = if (question == Open or call == Returned) Cancelled else question,
    kind' = kind, call' = NoCall, popup' = 0, answers' = answers, turns' = turns,
    pending' = Set(), held' = Set(),
    delivered' = delivered.union(injectedAlready).union(late),
    returned' = returned.union(undelivered.exclude(late)),
    accepted' = accepted, received' = received.add(late),
    draw(end, Set(), via),
  }
  action stop(end: Status, via: str): bool = stopWith(end, Set(), via)
  // Esc or Ctrl-C.
  action interrupt = all { busy, stop(Idle, "interrupt") }
  // A waiting call blocks its turn; a permission request ends with it.
  val canFinish = busy and call != Waiting
  action failTurn = all { canFinish, stop(Error, "fail") }
  // Input that is still pending is the prompt of the next turn.
  action finish = all {
    canFinish,
    if (undelivered == Set()) stop(Idle, "finish") else all {
      question' = NoQuestion, kind' = kind, call' = NoCall, popup' = 0, answers' = 0,
      turns' = turns, pending' = Set(), held' = Set(), delivered' = delivered.union(pending),
      accepted' = accepted, returned' = returned, received' = received.add(undelivered),
      draw(Running, Set(), "finish, next turn"),
    }
  }

  action step = any {
    send, steer, steerRefused, inject, injected, ask, continueWaiting, repeatCall, askAnother,
    answer, interrupt, finish, failTurn
  }

  // Steps that a test can compare one by one. An input the model has, but EHT
  // does not know about yet, is never a resting state there, so the races are
  // single steps. `slow`: the deadline of the call passes before the answer.
  action askQuestion(slow: bool): bool = all {
    status == Running, call == NoCall,
    question' = Open, kind' = Question, call' = if (slow) Returned else Waiting,
    popup' = 1, answers' = 0, turns' = turns,
    keepInputs, draw(WaitingForInput, pending, "ask"),
  }
  action askPermission = askFor(Permission)
  action waitAgain(slow: bool): bool = all {
    call == Returned, question == Open, setCall(if (slow) Returned else Waiting, "repeat"),
  }
  action collectAnswer = all { question == Answered, repeatCall }
  action takeIn = all {
    modelWorks, held != Set(),
    received' = received.add(held), delivered' = delivered.union(held),
    pending' = pending.exclude(held), held' = Set(),
    accepted' = accepted, returned' = returned, keepQuestion, turns' = turns,
    draw(status, pending.exclude(held), "injected"),
  }
  action interruptLate = all { busy, held != Set(), stopWith(Idle, held, "interrupt") }
  // The model asks just before it is stopped; EHT reads the call afterwards.
  action interruptAsking = all { status == Running, call == NoCall, interrupt }
  action finishLate = all { canFinish, held != Set(), pending == held, stopWith(Idle, held, "finish") }
  // The turn is over when the input arrives: the daemon runs one more with it.
  action steerLate = {
    val input = Set(accepted.size())
    all {
      steering, canFinish, pending == Set(), accepted.size() < MAX_INPUTS,
      question' = if (question == Open or call == Returned) Cancelled else question,
      kind' = kind, call' = NoCall, popup' = 0, answers' = answers, turns' = turns,
      accepted' = accepted.union(input), delivered' = delivered.union(input),
      received' = received.add(input),
      pending' = pending, held' = held, returned' = returned,
      draw(Idle, Set(), "steer"),
    }
  }
  action loseConnection = failTurn

  action replayStep = {
    nondet dice = 1.to(8).oneOf()
    nondet slow = Set(true, false).oneOf()
    any {
      send, steer, all { dice <= 4, steerRefused }, steerLate,
      takeIn, askQuestion(slow), askPermission, waitAgain(slow), collectAnswer, askAnother, answer,
      all { dice <= 2, interrupt }, all { dice <= 6, interruptLate },
      all { dice <= 3, interruptAsking },
      all { dice <= 3, finish }, finishLate,
      all { dice == 1, failTurn }, all { dice == 1, loseConnection },
    }
  }

  // The popup is open exactly while a question waits for the user.
  val popupMatchesQuestion = (popup == 1) iff (question == Open)
  // WaitingForInput means an open question, and an open question means waiting.
  val waitingMeansOpen = (status == WaitingForInput) iff (question == Open)
  // No question is answered twice, and a cancelled one is never answered.
  val answeredAtMostOnce = answers <= 1 and (question == Cancelled implies answers == 0)
  // Nothing waits on a question after the turn ended, and no answer is left
  // over for a later question.
  val noQuestionWhenIdle = not(busy) implies (question != Open and call == NoCall)
  val callHasQuestion = and {
    call == Waiting implies question == Open,
    call == Returned implies (question == Open or question == Answered),
  }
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
    popupMatchesQuestion, waitingMeansOpen, answeredAtMostOnce, noQuestionWhenIdle, callHasQuestion,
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
    .then(steer).then(repeatCall).then(answer).then(inject).then(injected).then(failTurn)
    .expect(safety and answers == 1 and status == Error)
  // The model ends its turn with the question open, or answered too late.
  run abandonedQuestionTest = initWith(true).then(send).then(askFor(Question))
    .then(continueWaiting).then(finish)
    .expect(safety and question == Cancelled and popup == 0 and status == Idle)
    .then(send).then(askFor(Question)).then(continueWaiting).then(answer).then(finish)
    .expect(safety and question == Cancelled and answers == 0)
    .then(send).then(askFor(Question)).expect(safety and question == Open and popup == 1)
  run permissionTest = initWith(true).then(send).then(askFor(Permission)).then(finish)
    .expect(safety and question == Cancelled and status == Idle)
    .then(send).then(askFor(Permission)).then(steer).then(failTurn)
    .expect(safety and returned == Set(2))
  run interruptedQuestionTest = initWith(false).then(send).then(askFor(Question)).then(steer)
    .then(interrupt).expect(safety and question == Cancelled and returned == Set(1))
}
