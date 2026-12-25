module monitor {
  // eht_monitor (ADR-0034). Time passes in hours: the hourly window moves, and
  // the deadline comes TERM hours after an approval.
  val TOTAL = 3
  val HOURLY = 2
  val TERM = 3

  var st: str          // "none" | "asking" | "running" | "stopped"
  var approved: bool
  var events: int      // notifications delivered
  var recent: int      // of those, within the current hour
  var buffered: bool   // lines that are not delivered yet
  var exited: bool     // the command ended
  var asking: bool     // an approval prompt is on screen
  var left: int        // hours to the deadline
  var quit: bool

  action init = all {
    st' = "none", approved' = false, events' = 0, recent' = 0, buffered' = false,
    exited' = false, asking' = false, left' = 0, quit' = false,
  }

  action request = all {
    not(quit), not(asking), st == "none" or st == "stopped",
    st' = "asking", asking' = true, approved' = false, events' = 0, recent' = 0,
    buffered' = false, exited' = false, left' = 0, quit' = quit,
  }

  action allow = all {
    st == "asking",
    st' = "running", approved' = true, asking' = false, left' = TERM,
    events' = events, recent' = recent, buffered' = buffered, exited' = exited, quit' = quit,
  }

  action deny = all {
    st == "asking",
    st' = "stopped", asking' = false,
    approved' = approved, events' = events, recent' = recent, buffered' = buffered,
    exited' = exited, left' = left, quit' = quit,
  }

  action line = all {
    st == "running", not(exited),
    buffered' = true,
    st' = st, approved' = approved, events' = events, recent' = recent, exited' = exited,
    asking' = asking, left' = left, quit' = quit,
  }

  // Never while a prompt waits; held while the hourly cap is used up.
  action deliver = {
    val last = events + 1 == TOTAL or exited
    all {
      st == "running", buffered, not(asking), events < TOTAL, recent < HOURLY,
      events' = events + 1, buffered' = false,
      st' = if (last) "stopped" else "running",
      recent' = if (last) 0 else recent + 1,
      left' = if (last) 0 else left,
      approved' = approved, exited' = exited, asking' = asking, quit' = quit,
    }
  }

  action finish = all {
    st == "running", not(exited),
    exited' = true,
    st' = if (buffered) "running" else "stopped",
    recent' = if (buffered) recent else 0,
    left' = if (buffered) left else 0,
    approved' = approved, events' = events, buffered' = buffered, asking' = asking, quit' = quit,
  }

  action hour = all {
    st == "running",
    recent' = 0, left' = left - 1,
    st' = if (left == 1) "stopped" else "running",
    buffered' = if (left == 1) false else buffered,
    approved' = approved, events' = events, exited' = exited, asking' = asking, quit' = quit,
  }

  action extend = all {
    st == "running", not(exited), not(asking),
    asking' = true,
    st' = st, approved' = approved, events' = events, recent' = recent, buffered' = buffered,
    exited' = exited, left' = left, quit' = quit,
  }

  action extendAllow = all {
    st == "running", asking,
    asking' = false, left' = TERM,
    st' = st, approved' = approved, events' = events, recent' = recent, buffered' = buffered,
    exited' = exited, quit' = quit,
  }

  action extendDeny = all {
    st == "running", asking,
    asking' = false,
    st' = st, approved' = approved, events' = events, recent' = recent, buffered' = buffered,
    exited' = exited, left' = left, quit' = quit,
  }

  // Allowing what was stopped in the meantime starts nothing.
  action staleAllow = all {
    st == "stopped", asking,
    asking' = false,
    st' = st, approved' = approved, events' = events, recent' = recent, buffered' = buffered,
    exited' = exited, left' = left, quit' = quit,
  }

  // /monitor stop and stop all, a flood, /new and /open.
  action kill = all {
    st == "running" or st == "asking",
    st' = "stopped", buffered' = false, recent' = 0, left' = 0,
    approved' = approved, events' = events, exited' = exited, asking' = asking, quit' = quit,
  }

  action exit = all {
    not(quit),
    quit' = true, st' = "stopped", buffered' = false, asking' = false, recent' = 0, left' = 0,
    approved' = approved, events' = events, exited' = exited,
  }

  action step = any {
    request, allow, deny, line, deliver, finish, hour, extend, extendAllow, extendDeny,
    staleAllow, kill, exit,
  }

  val neverRunsUnapproved = st == "running" implies approved
  val capped = events <= TOTAL and recent <= HOURLY
  val beforeTheDeadline = st == "running" implies left > 0
  val nothingAfterStop = st == "stopped" implies not(buffered)
  val nothingAfterQuit = quit implies (st == "stopped" and not(buffered) and not(asking))
  val inv = neverRunsUnapproved and capped and beforeTheDeadline and nothingAfterStop and nothingAfterQuit
}
