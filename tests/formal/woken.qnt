module woken {
  // Listening for turns that jcode starts on its own (ADR-0035). One Session:
  // who reads its events, and with which tools the daemon was configured.
  var turn: str          // "none" | "user" | "loop" | "woken"
  var listening: bool    // EHT stays attached to the idle Session
  var looped: bool       // the Session had a /loop turn
  var planning: bool     // plan mode is on now
  var fullTools: bool    // the daemon was last given more than plan mode allows
  var pending: bool      // a background task may still wake the Session

  action init = all {
    turn' = "none", listening' = false, looped' = false, planning' = false, fullTools' = false,
    pending' = false,
  }

  // May EHT listen after a turn that ends well?
  val mayListen = pending and not(looped) and not(planning and fullTools)

  action userTurn = all {
    turn == "none",
    turn' = "user", listening' = false, fullTools' = not(planning),
    looped' = looped, planning' = planning, pending' = pending,
  }

  action loopTurn = all {
    turn == "none",
    turn' = "loop", listening' = false, looped' = true, fullTools' = not(planning),
    planning' = planning, pending' = pending,
  }

  // The model runs a command in the background.
  action startTask = all {
    turn != "none", not(pending),
    pending' = true,
    turn' = turn, listening' = listening, looped' = looped, planning' = planning,
    fullTools' = fullTools,
  }

  // A task ends and wakes nobody: EHT releases the connection.
  action dropTask = all {
    pending,
    pending' = false, listening' = false,
    turn' = turn, looped' = looped, planning' = planning, fullTools' = fullTools,
  }

  action finish = all {
    turn != "none",
    turn' = "none", listening' = mayListen,
    looped' = looped, planning' = planning, fullTools' = fullTools, pending' = pending,
  }

  action cancel = all {
    turn != "none",
    turn' = "none", listening' = false,
    looped' = looped, planning' = planning, fullTools' = fullTools, pending' = pending,
  }

  // A background task ends. jcode starts a turn only for an attached client.
  action wake = all {
    turn == "none", listening, pending,
    turn' = "woken", listening' = false, pending' = false,
    looped' = looped, planning' = planning, fullTools' = fullTools,
  }

  // Changing what a turn may do ends the listening.
  action togglePlan = all {
    planning' = not(planning), listening' = false,
    turn' = turn, looped' = looped, fullTools' = fullTools, pending' = pending,
  }

  action step = any {
    userTurn, loopTurn, startTask, dropTask, finish, cancel, wake, togglePlan,
  }

  val oneReader = listening implies turn == "none"
  val onlyWhilePending = listening implies pending
  val neverAfterALoop = (listening or turn == "woken") implies not(looped)
  val neverLooser = listening implies not(planning and fullTools)
  val inv = oneReader and onlyWhilePending and neverAfterALoop and neverLooser
}
