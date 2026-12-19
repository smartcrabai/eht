// Subagents (PR8): concurrent children never exceed the cap, a cancelled
// parent implies a cancelled child, and children never outlive the parent's
// turn — nesting does not exist because child sessions have no custom tools.
module subagent {
  type ChildState = Running | Finished | Cancelled

  var active: int           // running children
  var parentCancelling: bool

  action init = all {
    active' = 0,
    parentCancelling' = false,
  }

  // Spawn is allowed only under the cap.
  action spawn = all {
    active < 2,
    not(parentCancelling),
    active' = active + 1,
    parentCancelling' = parentCancelling,
  }

  action finish = all {
    active > 0,
    active' = active - 1,
    parentCancelling' = parentCancelling,
  }

  // Parent cancellation cancels every running child before completing.
  action parentCancel = all {
    not(parentCancelling),
    parentCancelling' = true,
    active' = 0,
  }

  // After cancellation completes the parent may run again.
  action parentRestart = all {
    parentCancelling,
    active == 0,
    parentCancelling' = false,
    active' = active,
  }

  action step = any { spawn, finish, parentCancel, parentRestart }

  val capRespected = active >= 0 and active <= 2
  val noChildrenWhileCancelling = parentCancelling implies (active == 0)
  val safety = capRespected and noChildrenWhileCancelling
}
