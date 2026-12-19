// Jev routing (PR10): the decision is always one of the configured
// candidates, happens at most once per run before its first prompt, and a
// routing failure never blocks the run - the default model serves instead.
module routing {
    type Phase = Unrouted | Routed | Failed | Running

    var phase: Phase
    var decidedModel: str
    var promptsSent: int

    val candidates = Set("cheap", "strong")

    action init = all {
        phase' = Unrouted,
        decidedModel' = "",
        promptsSent' = 0,
    }

    // Jev answers; only a verbatim candidate is accepted (parse_decision).
    action decideOk = all {
        phase == Unrouted,
        nondet model = candidates.oneOf()
        all {
            phase' = Routed,
            decidedModel' = model,
            promptsSent' = promptsSent,
        },
    }

    // Transport error, garbage JSON, or a model outside the candidates:
    // the run falls back to the default and still starts.
    action decideFail = all {
        phase == Unrouted,
        phase' = Failed,
        decidedModel' = decidedModel,
        promptsSent' = promptsSent,
    }

    // The first prompt starts the run, routed or not.
    action startRun = all {
        phase != Running,
        phase' = Running,
        decidedModel' = decidedModel,
        promptsSent' = promptsSent + 1,
    }

    // The run keeps working; routing is never revisited.
    action work = all {
        phase == Running,
        phase' = Running,
        decidedModel' = decidedModel,
        promptsSent' = promptsSent,
    }

    action step = any { decideOk, decideFail, startRun, work }

    // A routed model is always one of the candidates.
    val decisionIsCandidate =
        ((phase == Routed) or ((phase == Running) and (decidedModel != "")))
            implies candidates.contains(decidedModel)

    // Routing never happens after the run started: no re-classification.
    val noRoutingAfterStart =
        (phase == Running) implies (candidates.contains(decidedModel) or (decidedModel == ""))

    // A failed routing never picks a model - the default serves.
    val failureKeepsDefault = (phase == Failed) implies (decidedModel == "")

    val safety = decisionIsCandidate and failureKeepsDefault
}
