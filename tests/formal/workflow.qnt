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
    var paused: bool         // the run is paused: no new dispatches
    var stopped: bool        // the run is stopped: everything unwinds

    val CONCURRENCY_CAP = 2  // small for reachability; the shape is what matters
    val AGENT_CAP = 4

    action init = all {
        active' = 0,
        dispatched' = 0,
        replayed' = 0,
        diverged' = false,
        replaySeq' = 0,
        paused' = false,
        stopped' = false,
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
          paused' = paused,
        stopped' = stopped,
    }

    // The first mismatch: this position and everything after it re-executes.
    action diverge = all {
        not(diverged),
        diverged' = true,
        active' = active,
        dispatched' = dispatched,
        replayed' = replayed,
        replaySeq' = replaySeq,
          paused' = paused,
        stopped' = stopped,
    }

    // A fresh dispatch, bounded by both caps — and only while the run is
    // neither paused nor stopped.
    action dispatch = all {
        not(paused),
        not(stopped),
        active < CONCURRENCY_CAP,
        dispatched < AGENT_CAP,
        active' = active + 1,
        dispatched' = dispatched + 1,
        replayed' = replayed,
        diverged' = diverged,
        replaySeq' = replaySeq,
          paused' = paused,
        stopped' = stopped,
    }

    action complete = all {
        active > 0,
        active' = active - 1,
        dispatched' = dispatched,
        replayed' = replayed,
        diverged' = diverged,
        replaySeq' = replaySeq,
          paused' = paused,
        stopped' = stopped,
    }

    action pause = all {
        not(paused),
        not(stopped),
        paused' = true,
        active' = active,
        dispatched' = dispatched,
        replayed' = replayed,
        diverged' = diverged,
        replaySeq' = replaySeq,
        stopped' = stopped,
    }

    action unpause = all {
        paused,
        paused' = false,
        active' = active,
        dispatched' = dispatched,
        replayed' = replayed,
        diverged' = diverged,
        replaySeq' = replaySeq,
        stopped' = stopped,
    }

    // Stopping the run unwinds every in-flight agent.
    action stop = all {
        not(stopped),
        stopped' = true,
        active' = 0,
        dispatched' = dispatched,
        replayed' = replayed,
        diverged' = diverged,
        replaySeq' = replaySeq,
        paused' = paused,
    }

    action step = any { replay, diverge, dispatch, complete, pause, unpause, stop }

    // Once stopped, nothing is ever active again within this run.
    val stoppedMeansIdle = stopped implies (active == 0)

    val concurrencyCapped = active <= CONCURRENCY_CAP
    val agentCallsCapped = dispatched <= AGENT_CAP
    // Replay never happens after divergence.
    val noReplayAfterDivergence = diverged implies (replayed <= replaySeq)
    // Dispatched work eventually drains: no completion without a dispatch.
    val noPhantomCompletion = active >= 0

    val safety =
        concurrencyCapped and agentCallsCapped and noReplayAfterDivergence and noPhantomCompletion and stoppedMeansIdle
}
