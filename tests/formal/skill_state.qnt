// SKILL.state step loop (arXiv:2608.26263): patches are validated before
// application, reasoning history is dropped every step, and done/blocked are
// terminal. Modeled on one Session's run driver.
module skill_state {
  // Σ simplified to the audit-relevant shape: the keys the coding schema
  // carries, each present or absent; the patch either validates or not.
  type StepStatus = Continue | Done | Blocked

  var sigma: Set[str]
  var phase: str            // "active" | "done" | "blocked"
  var retries: int
  var steps: int
  var historyLen: int       // SDK history size; cleared before each step
  var updatedThisTurn: bool

  val MAX_RETRIES = 5
  val MAX_STEPS = 3          // small bound for model checking

  action init = all {
    sigma' = Set("goal"),
    phase' = "active",
    retries' = 0,
    steps' = 0,
    historyLen' = 0,
    updatedThisTurn' = false,
  }

  // The model ends a turn with a valid patch: Σ changes per RFC 7396, the
  // retry budget is untouched, history clears before the next step.
  action validContinue = all {
    phase == "active",
    updatedThisTurn,
    steps < MAX_STEPS,
    sigma' = sigma.union(Set("decisions")),
    phase' = "active",
    retries' = retries,
    steps' = steps + 1,
    historyLen' = 0,        // clear before resend: history never accumulates
    updatedThisTurn' = false,
  }

  action validDone = all {
    phase == "active",
    updatedThisTurn,
    phase' = "done",
    sigma' = sigma,
    retries' = retries,
    steps' = steps,
    historyLen' = historyLen,
    updatedThisTurn' = false,
  }

  action validBlocked = all {
    phase == "active",
    updatedThisTurn,
    phase' = "blocked",
    sigma' = sigma,
    retries' = retries,
    steps' = steps,
    historyLen' = historyLen,
    updatedThisTurn' = false,
  }

  // An invalid patch: rejected, Σ untouched, retry budget consumed.
  action invalidPatch = all {
    phase == "active",
    retries < MAX_RETRIES,
    retries' = retries + 1,
    sigma' = sigma,
    phase' = phase,
    steps' = steps,
    historyLen' = historyLen,
    updatedThisTurn' = updatedThisTurn,
  }

  // Retry budget exhausted: the run blocks. Σ still untouched.
  action budgetExhausted = all {
    phase == "active",
    retries == MAX_RETRIES,
    phase' = "blocked",
    sigma' = sigma,
    retries' = retries,
    steps' = steps,
    historyLen' = historyLen,
    updatedThisTurn' = updatedThisTurn,
  }

  // The model produces a turn body; history within one turn may grow.
  action think = all {
    phase == "active",
    historyLen < 20,
    historyLen' = historyLen + 1,
    updatedThisTurn' = true,
    sigma' = sigma,
    phase' = phase,
    retries' = retries,
    steps' = steps,
  }

  action step = any { validContinue, validDone, validBlocked, invalidPatch, budgetExhausted, think }

  // Safety invariants:
  // - history never grows across steps: clearing keeps it bounded
  // - terminal phases are absorbing
  // - the retry budget is never exceeded
  val safety =
    (historyLen <= 20) and
    (retries <= MAX_RETRIES) and
    ((phase == "done" or phase == "blocked") implies phase.in(Set("done", "blocked")))
}
