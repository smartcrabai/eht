// `/name` calls of Agent Skills (ADR-0030, src/skills.rs, src/app/skill_call.rs):
// a body reaches the model only for a name that is listed when it is sent.
module skills {
  var turnRunning: bool
  var listed: Set[str]      // names that jcode could load
  var pending: Set[str]     // typed, not sent yet
  var sent: Set[str]        // the model was given the body
  val NAMES = Set("a", "b", "broken")
  action init = all { turnRunning' = false, listed' = Set("a", "b"), pending' = Set(), sent' = Set() }
  action invoke = { nondet n = NAMES.oneOf()
    all { listed.contains(n), pending' = pending.union(Set(n)),
          turnRunning' = turnRunning, listed' = listed, sent' = sent } }
  action deliver = { nondet n = pending.oneOf()
    all { not(turnRunning), listed.contains(n), sent' = sent.union(Set(n)),
          pending' = pending.exclude(Set(n)), turnRunning' = true, listed' = listed } }
  // The file is gone or broken: the list is read again right before sending.
  action vanish = { nondet n = listed.oneOf()
    all { listed' = listed.exclude(Set(n)), pending' = pending.exclude(Set(n)),
          turnRunning' = turnRunning, sent' = sent } }
  action turnDone = all { turnRunning, turnRunning' = false, listed' = listed, pending' = pending, sent' = sent }
  action step = any { invoke, deliver, vanish, turnDone }
  val neverBroken = not(sent.contains("broken")) and not(pending.contains("broken"))
  val pendingIsListed = pending.subseteq(listed)
  val inv = neverBroken and pendingIsListed
}
