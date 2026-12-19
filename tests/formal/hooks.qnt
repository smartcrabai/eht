// Hooks (PR11): a gate block prevents the tool handler from running, every
// gate failure (timeout, other exit codes, spawn errors) fails OPEN - the
// handler still runs - and observers never change whether the handler ran.
module hooks {
    type GateResult = GAllow | GBlock | GFail

    var gate: GateResult
    var handlerRan: bool
    var observerRan: bool

    action init = all {
        gate' = GAllow,
        handlerRan' = false,
        observerRan' = false,
    }

    // The gate chain finishes one way or another; fail-open covers exit
    // codes other than 0/2, timeouts, missing binaries, and spawn errors.
    action decide(result) = all {
        not(handlerRan),
        gate' = result,
        handlerRan' = handlerRan,
        observerRan' = observerRan,
    }

    // The handler runs exactly when the gate did not block.
    action runHandler = all {
        not(handlerRan),
        gate != GBlock,
        handlerRan' = true,
        gate' = gate,
        observerRan' = observerRan,
    }

    // Observers are fire-and-forget: they may run or not, in either case.
    action observe = all {
        not(observerRan),
        observerRan' = true,
        gate' = gate,
        handlerRan' = handlerRan,
    }

    action step = any {
        decide(GAllow),
        decide(GBlock),
        decide(GFail),
        runHandler,
        observe,
    }

    // A blocked call never executes the handler.
    val blockPreventsExecution = (gate == GBlock) implies not(handlerRan)

    // Whenever the handler ran, the gate had either allowed or failed open:
    // execution and blocking are mutually exclusive in both directions.
    val executionMeansNotBlocked = handlerRan implies (gate != GBlock)

    // Observers never write handlerRan (frame condition, by inspection), so
    // they cannot influence execution either way.

    val safety = blockPreventsExecution and executionMeansNotBlocked
}
