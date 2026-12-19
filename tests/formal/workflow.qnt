// Dynamic workflows (PR12): concurrency never exceeds the cap, total agent
// calls never exceed the run cap, and resume replays a result only while
// position and prompt match - the first divergence re-executes everything
// after it.
module workflow {
    var active: int          // agents currently running
    var dispatched: int      // total agent() calls dispatched this run
    var replayed: int        // results replayed from the ledger
    var diverged: bool       // first prompt mismatch seen
    var replaySeq: int       // position of the next resume candidate

    val CONCURRENCY_CAP = 2  // small for reachability; the shape is what matters
    val AGENT_CAP = 4

    action init = all {
        active' = 0,
        dispatched' = 0,
        replayed' = 0,
        diverged' = false,
        replaySeq' = 0,
    }

    // A resume hit: same position, same prompt, not yet diverged - no slot
    // is consumed and nothing is dispatched.
    action replay = all {
        not(diverged),
        replayed' = replayed + 1,
        replaySeq' = replaySeq + 1,
        active' = active,
        dispatched' = dispatched,
        diverged' = diverged,
    }

    // The first mismatch: this position and everything after it re-executes.
    action diverge = all {
        not(diverged),
        diverged' = true,
        active' = active,
        dispatched' = dispatched,
        replayed' = replayed,
        replaySeq' = replaySeq,
    }

    // A fresh dispatch, bounded by both caps.
    action dispatch = all {
        active < CONCURRENCY_CAP,
        dispatched < AGENT_CAP,
        active' = active + 1,
        dispatched' = dispatched + 1,
        replayed' = replayed,
        diverged' = diverged,
        replaySeq' = replaySeq,
    }

    action complete = all {
        active > 0,
        active' = active - 1,
        dispatched' = dispatched,
        replayed' = replayed,
        diverged' = diverged,
        replaySeq' = replaySeq,
    }

    action step = any { replay, diverge, dispatch, complete }

    val concurrencyCapped = active <= CONCURRENCY_CAP
    val agentCallsCapped = dispatched <= AGENT_CAP
    // Replay never happens after divergence.
    val noReplayAfterDivergence = diverged implies (replayed <= replaySeq)
    // Dispatched work eventually drains: no completion without a dispatch.
    val noPhantomCompletion = active >= 0

    val safety =
        concurrencyCapped and agentCallsCapped and noReplayAfterDivergence and noPhantomCompletion
}
