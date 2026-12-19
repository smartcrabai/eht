// One Session driven from the terminal UI: turns, eht_question popups, answers,
// interrupts, and the 110 s continuation that keeps a question open across
// repeated tool calls (src/app.rs, src/tui/model.rs).
module tui_session {
  type Status = Idle | Running | WaitingForInput | Error
  // Question lifecycle as the UI and the backend see it.
  type Q = NoQuestion | Open | Answered | Cancelled
  var status: Status
  var question: Q
  // Questions shown in the popup (0 or 1 for one Session).
  var popup: int
  // Answers the model received; at most one per question.
  var delivered: int
  var turns: int

  action init = all {
    status' = Idle, question' = NoQuestion, popup' = 0, delivered' = 0, turns' = 0,
  }

  action send = all {
    status == Idle or status == Error, turns < 3,
    status' = Running, question' = NoQuestion, popup' = popup, delivered' = 0,
    turns' = turns + 1,
  }
  // The model calls eht_question: the popup opens and the Session waits.
  action ask = all {
    status == Running, question == NoQuestion,
    status' = WaitingForInput, question' = Open, popup' = 1,
    delivered' = delivered, turns' = turns,
  }
  // Continuation: the callback deadline passes; the same question stays open.
  action continueWaiting = all {
    status == WaitingForInput, question == Open,
    status' = status, question' = question, popup' = popup,
    delivered' = delivered, turns' = turns,
  }
  // Enter in the popup: the popup closes at once, the answer is delivered once.
  action answer = all {
    question == Open, popup == 1,
    status' = Running, question' = Answered, popup' = 0,
    delivered' = delivered + 1, turns' = turns,
  }
  // Ctrl-C: cancellation rejects the open question and removes the popup.
  action interrupt = all {
    status == Running or status == WaitingForInput,
    status' = Idle, question' = if (question == Open) Cancelled else question,
    popup' = 0, delivered' = delivered, turns' = turns,
  }
  action finish = all {
    status == Running, question != Open,
    nondet ok = Set(true, false).oneOf()
    status' = if (ok) Idle else Error,
    question' = question, popup' = popup, delivered' = delivered, turns' = turns,
  }
  action step = any { send, ask, continueWaiting, answer, interrupt, finish }

  // The popup is open exactly while a question waits for the user.
  val popupMatchesQuestion = (popup == 1) iff (question == Open)
  // WaitingForInput means an open question, and an open question means waiting.
  val waitingMeansOpen = (status == WaitingForInput) iff (question == Open)
  // No question is answered twice, and a cancelled one is never answered.
  val answeredAtMostOnce = delivered <= 1 and (question == Cancelled implies delivered == 0)
  // Nothing waits on a question after the turn ended.
  val noQuestionWhenIdle = (status == Idle or status == Error) implies question != Open
  val safety = popupMatchesQuestion and waitingMeansOpen and answeredAtMostOnce and noQuestionWhenIdle
}
