// Choosing a slash command's argument from a list in the bottom dock: a command
// without an argument opens it, `/model` first loads the models, and neither a
// late reply nor a question that arrives meanwhile may act on the user's next
// key (src/tui/model.rs, src/tui/view.rs). Tab switches the mode and Shift+Tab
// the reasoning effort only while nothing at all is open.
module choice_list {
  type Screen = Closed | Loading | Choosing | SecondStep
  type Focus = Composer | ListPane | QuestionPane

  var list: Screen
  var focus: Focus
  var question: bool
  // Which request the open list belongs to; a reply for another one is dropped.
  var request: int
  var replies: Set[int]
  // Times a choice was applied and a question was answered.
  var applied: int
  var answered: int
  // The composer holds `/model ` for typing a name.
  var typing: bool

  // Open besides the list and the question: suggestions, /workflows, a login.
  var others: Set[str]
  var mode: str
  // "default" is no explicit choice.
  var effort: str

  // Read by the diagram renderer.
  var diagram: { state: str, via: str }

  pure def label(l: Screen, f: Focus, q: bool, t: bool): str =
    match l {
      | Closed => if (t) (if (f == QuestionPane) "No list (reason shown, /model in composer) / in the question" else if (q) "No list (reason shown, /model in composer) / question shown" else "No list (reason shown, /model in composer)")
        else (if (f == QuestionPane) "No list / in the question" else if (q) "No list / question shown" else "No list")
      | Loading => if (f == QuestionPane) "Loading models / in the question" else if (f == Composer) "Loading models / in the composer" else if (q) "Loading models / question shown (keys stay on the list)" else "Loading models"
      | Choosing => if (f == QuestionPane) "Choosing in the list / in the question" else if (f == Composer) "Choosing in the list / in the composer" else if (q) "Choosing in the list / question shown (keys stay on the list)" else "Choosing in the list"
      | SecondStep => if (f == QuestionPane) "Choosing /show's second step / in the question" else if (f == Composer) "Choosing /show's second step / in the composer" else if (q) "Choosing /show's second step / question shown (keys stay on the list)" else "Choosing /show's second step"
    }

  pure val RING = Set("default", "low", "medium", "high")
  pure val OUTSIDE = Set("none", "minimal", "xhigh", "max")
  pure def nextEffort(e: str): str =
    if (e == "default") "low" else if (e == "low") "medium" else if (e == "medium") "high"
    else "default"
  pure def nextMode(m: str): str = if (m == "interactive") "plangoal" else "interactive"

  action keepSettings = all { others' = others, mode' = mode, effort' = effort }
  action draw(l: Screen, f: Focus, q: bool, t: bool, via: str): bool = all {
    keepSettings,
    list' = l, focus' = f, question' = q, typing' = t,
    diagram' = { state: label(l, f, q, t), via: via },
  }
  action keep = all { request' = request, replies' = replies, applied' = applied, answered' = answered }

  action init = all {
    list' = Closed, focus' = Composer, question' = false, request' = 0, replies' = Set(),
    applied' = 0, answered' = 0, typing' = false,
    others' = Set(), mode' = "interactive", effort' = "default",
    diagram' = { state: label(Closed, Composer, false, false), via: "start" },
  }

  action openModel = all {
    list == Closed, focus == Composer, request < 3,
    request' = request + 1, replies' = replies.union(Set(request + 1)),
    applied' = applied, answered' = answered,
    draw(Loading, ListPane, question, false, "Enter on /model without an argument"),
  }
  action openFixed = all {
    list == Closed, focus == Composer, keep,
    draw(Choosing, ListPane, question, false, "/effort /mode /plan /show without an argument"),
  }
  action loaded = all {
    list == Loading, replies.contains(request),
    replies' = replies.exclude(Set(request)),
    request' = request, applied' = applied, answered' = answered,
    draw(Choosing, focus, question, false, "Models of logged-in providers arrive"),
  }
  action failed = all {
    list == Loading, replies.contains(request),
    replies' = replies.exclude(Set(request)),
    request' = request, applied' = applied, answered' = answered,
    draw(Closed, Composer, question, true, "Loading fails"),
  }
  // A reply that no open list waits for changes nothing.
  action late = {
    nondet r = replies.oneOf()
    all {
      list != Loading or r != request,
      replies' = replies.exclude(Set(r)),
      request' = request, applied' = applied, answered' = answered,
      draw(list, focus, question, typing, "A late result is dropped"),
    }
  }
  action narrow = all {
    list == Choosing or list == SecondStep, focus == ListPane, keep,
    draw(list, focus, question, typing, "Narrow with arrows and typing"),
  }
  action nextStep = all {
    list == Choosing, focus == ListPane, keep,
    draw(SecondStep, focus, question, typing, "Enter on a /show category"),
  }
  action choose = all {
    list == Choosing or list == SecondStep, focus == ListPane,
    applied' = applied + 1, answered' = answered, request' = request, replies' = replies,
    draw(Closed, Composer, question, false, "Enter decides (same handling as the typed command)"),
  }
  action cancel = all {
    list != Closed, focus == ListPane, keep,
    draw(Closed, Composer, question, false, "Esc (the AI keeps running)"),
  }
  action ctrlC = all {
    list != Closed, keep,
    draw(Closed, Composer, question, false, "Ctrl+C (close the list, then the first press)"),
  }
  action sessionChanged = all {
    list != Closed, keep,
    draw(Closed, if (focus == QuestionPane) focus else Composer, question, false, "The conversation switches"),
  }
  action tab = all {
    list != Closed or question, keep,
    draw(list,
      if (focus == ListPane) (if (question) QuestionPane else Composer)
      else if (focus == QuestionPane) Composer
      else if (list != Closed) ListPane
      else QuestionPane,
      question, typing, "Tab moves"),
  }
  // Unlike today without a list, a question does not take the keys from it.
  action ask = all {
    not(question), keep,
    draw(list, if (list == Closed) QuestionPane else focus, true, typing, "A question or permission request arrives"),
  }
  action answer = all {
    question, focus == QuestionPane,
    answered' = answered + 1, applied' = applied, request' = request, replies' = replies,
    draw(list, if (list == Closed) Composer else ListPane, false, typing, "Answer the question"),
  }

  val nothingOpen = list == Closed and not(question) and others == Set()

  action keepScreen(via: str): bool = all {
    list' = list, focus' = focus, question' = question, typing' = typing, keep,
    diagram' = { state: label(list, focus, question, typing), via: via },
  }
  action setSettings(o: Set[str], m: str, e: str, via: str): bool = all {
    others' = o, mode' = m, effort' = e, keepScreen(via),
  }
  action openOther = {
    nondet what = Set("suggestions", "workflows", "login").oneOf()
    setSettings(others.union(Set(what)), mode, effort, "Something else opens")
  }
  action closeOther = all { others != Set(), setSettings(Set(), mode, effort, "It closes") }
  // With something open the two keys keep their old meaning (`tab` above).
  action switchMode = all {
    nothingOpen, setSettings(others, nextMode(mode), effort, "Tab switches the mode"),
  }
  action switchEffort = all {
    nothingOpen, setSettings(others, mode, nextEffort(effort), "Shift+Tab steps the effort"),
  }
  // /effort can set a level outside the ring.
  action typeEffort(level: str): bool = all {
    focus == Composer, setSettings(others, mode, level, "/effort sets a level"),
  }
  action typeAnyEffort = {
    nondet level = OUTSIDE.union(Set("low", "medium", "high")).oneOf()
    typeEffort(level)
  }

  action step = any {
    openModel, openFixed, loaded, failed, late, narrow, nextStep, choose, cancel, ctrlC,
    sessionChanged, tab, ask, answer, openOther, closeOther, switchMode, switchEffort,
    typeAnyEffort
  }

  val closedHasNoFocus = list == Closed implies focus != ListPane
  // A question never takes the keys from an open list by itself.
  val noStolenKeys = (diagram.via == "A question or permission request arrives" and list != Closed)
    implies focus != QuestionPane
  val loadingIsAnswerable = list == Loading implies replies.contains(request)
  // Nothing open changes on a switch, so this holds of the state before too.
  val switchOnlyWhenNothingOpen =
    Set("Tab switches the mode", "Shift+Tab steps the effort").contains(diagram.via)
      implies nothingOpen
  val shiftTabStaysInRing = diagram.via == "Shift+Tab steps the effort" implies RING.contains(effort)
  val safety = and {
    closedHasNoFocus, noStolenKeys, loadingIsAnswerable, switchOnlyWhenNothingOpen,
    shiftTabStaysInRing,
  }

  run chooseTest = init.then(openModel).then(loaded).then(narrow).then(choose)
    .expect(safety and applied == 1)
  run cancelLoadingTest = init.then(openModel).then(cancel).then(late)
    .expect(safety and list == Closed)
    .then(openModel).then(ctrlC).then(late).expect(safety and applied == 0)
  run failedTest = init.then(openModel).then(failed).expect(safety and typing)
  run showTest = init.then(openFixed).then(nextStep).then(narrow).then(choose)
    .expect(safety and applied == 1)
    .then(openFixed).then(cancel).expect(safety and applied == 1)
  run questionTest = init.then(openFixed).then(ask).expect(safety and focus == ListPane)
    .then(choose).expect(safety and applied == 1 and answered == 0)
    .then(tab).expect(safety)
  run tabTest = init.then(openFixed).then(ask).then(tab).then(answer)
    .expect(safety and answered == 1 and focus == ListPane)
    .then(tab).then(tab).then(sessionChanged).expect(safety and list == Closed)
  run switchTest = init.then(switchMode).expect(safety and mode == "plangoal")
    .then(switchMode).expect(safety and mode == "interactive")
    .then(switchEffort).expect(effort == "low")
    .then(switchEffort).expect(effort == "medium")
    .then(switchEffort).expect(effort == "high")
    .then(switchEffort).expect(safety and effort == "default")
  run outsideRingTest = init.then(typeEffort("xhigh")).then(switchEffort)
    .expect(safety and effort == "default")
    .then(typeEffort("none")).then(switchEffort).expect(safety and effort == "default")
    .then(typeEffort("minimal")).then(switchEffort).expect(safety and effort == "default")
    .then(typeEffort("max")).then(switchEffort).expect(safety and effort == "default")
  run noSwitchWhileOpenTest = init.then(openFixed).then(switchMode).fail()
  run noSwitchWithQuestionTest = init.then(ask).then(switchEffort).fail()
  run noSwitchWithOtherTest = init
    .then(setSettings(Set("suggestions"), mode, effort, "Something else opens"))
    .then(switchMode).fail()
}
