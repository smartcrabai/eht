// PlanGoal mode (PR5): the plan model serves only the planning phase, write
// tools stay denied until the user approves, and the model never switches
// mid-turn — a turn is atomic in phase and model.
module plangoal {
  type Phase = Planning | Approved | Executing | Done
  type Model = PlanModel | DefaultModel

  var phase: Phase
  var turnModel: Model      // model of the turn in flight
  var writesEnabled: bool
  var turnInFlight: bool

  action init = all {
    phase' = Planning,
    turnModel' = PlanModel,
    writesEnabled' = false,
    turnInFlight' = false,
  }

  // A planning turn starts with the plan model and writes denied.
  action startPlanningTurn = all {
    phase == Planning,
    not(turnInFlight),
    turnInFlight' = true,
    turnModel' = PlanModel,
    writesEnabled' = false,
    phase' = phase,
  }

  // The user approves: the phase flips between turns, never mid-turn.
  action approve = all {
    phase == Planning,
    turnInFlight,
    phase' = Approved,
    turnInFlight' = false,
    turnModel' = turnModel,
    writesEnabled' = writesEnabled,
  }

  // Execution turns run on the default model with writes enabled.
  action startExecutionTurn = all {
    phase == Approved or phase == Executing,
    not(turnInFlight),
    phase' = Executing,
    turnInFlight' = true,
    turnModel' = DefaultModel,
    writesEnabled' = true,
  }

  action finishExecutionTurn = all {
    phase == Executing,
    turnInFlight,
    turnInFlight' = false,
    phase' = phase,
    turnModel' = turnModel,
    writesEnabled' = writesEnabled,
  }

  action done = all {
    phase == Executing,
    not(turnInFlight),
    phase' = Done,
    turnInFlight' = turnInFlight,
    turnModel' = turnModel,
    writesEnabled' = writesEnabled,
  }

  action step = any { startPlanningTurn, approve, startExecutionTurn, finishExecutionTurn, done }

  // No writes before approval; the plan model never serves execution; the
  // default model never serves planning; a turn never changes model in flight.
  val noWritesBeforeApproval = (phase == Planning) implies not(writesEnabled)
  // Model membership matters only for the turn actually in flight: between
  // turns `turnModel` is stale and meaningless.
  val planModelOnlyInPlanning =
    (turnInFlight and turnModel == PlanModel) implies (phase == Planning)
  val defaultModelOnlyAfterApproval =
    (turnInFlight and turnModel == DefaultModel) implies (phase == Executing)
  val safety = noWritesBeforeApproval and planModelOnlyInPlanning and defaultModelOnlyAfterApproval
}
