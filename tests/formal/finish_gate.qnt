// Finish gate (PR7): a run completes only when the gate is green; a red gate
// consumes retry budget, and exhausting it blocks the run instead of
// completing it.
module finish_gate {
  type Phase = Active | Done | Blocked

  var phase: Phase
  var gateGreen: bool       // current truth of the project's tests
  var retries: int

  action init = all {
    phase' = Active,
    gateGreen' = false,
    retries' = 0,
  }

  // Work happens between reports: the gate truth may change either way.
  action workPass = all {
    phase == Active,
    gateGreen' = true,
    phase' = phase,
    retries' = retries,
  }

  action workFail = all {
    phase == Active,
    gateGreen' = false,
    phase' = phase,
    retries' = retries,
  }

  // done with a green gate completes the run.
  action reportDoneGreen = all {
    phase == Active,
    gateGreen,
    phase' = Done,
    gateGreen' = gateGreen,
    retries' = retries,
  }

  // done with a red gate burns budget: under the cap the run stays active,
  // at the cap it blocks — never completes.
  action reportDoneRed = all {
    phase == Active,
    not(gateGreen),
    retries' = retries + 1,
    phase' = if (retries + 1 >= 2) Blocked else Active,
    gateGreen' = gateGreen,
  }

  action step = any { workPass, workFail, reportDoneGreen, reportDoneRed }

  val doneRequiresGreen = (phase == Done) implies gateGreen
  val blockedMeansBudgetSpent = (phase == Blocked) implies (retries >= 2)
  val boundedRetries = retries <= 2
  // Terminal states are absorbing because every action guards on Active.
  val safety =
    doneRequiresGreen and blockedMeansBudgetSpent and boundedRetries
}
