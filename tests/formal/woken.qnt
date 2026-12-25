module woken {
  // Listening for turns that jcode starts on its own (ADR-0035). One Session:
  // who reads its events, and with which tools the daemon was configured.
  var turn: str          // "none" | "user" | "loop" | "woken"
  var listening: bool    // EHT reads the idle Session's events
  var looped: bool       // the Session had a /loop turn
  var planning: bool     // plan mode is on now
  var fullTools: bool    // the daemon was last given more than plan mode allows

  action init = all {
    turn' = "none", listening' = false, looped' = false, planning' = false, fullTools' = false,
  }

  // May EHT listen after a turn that ends well?
  val mayListen = not(looped) and not(planning and fullTools)

  action userTurn = all {
    turn == "none",
    turn' = "user", listening' = false, fullTools' = not(planning),
    looped' = looped, planning' = planning,
  }

  action loopTurn = all {
    turn == "none",
    turn' = "loop", listening' = false, looped' = true, fullTools' = not(planning),
    planning' = planning,
  }

  action finish = all {
    turn != "none",
    turn' = "none", listening' = mayListen,
    looped' = looped, planning' = planning, fullTools' = fullTools,
  }

  action cancel = all {
    turn != "none",
    turn' = "none", listening' = false,
    looped' = looped, planning' = planning, fullTools' = fullTools,
  }

  // A background task ends. jcode starts a turn only for an attached client.
  action wake = all {
    turn == "none", listening,
    turn' = "woken", listening' = false,
    looped' = looped, planning' = planning, fullTools' = fullTools,
  }

  // Changing what a turn may do ends the listening.
  action togglePlan = all {
    planning' = not(planning), listening' = false,
    turn' = turn, looped' = looped, fullTools' = fullTools,
  }

  action step = any { userTurn, loopTurn, finish, cancel, wake, togglePlan }

  val oneReader = listening implies turn == "none"
  val neverAfterALoop = (listening or turn == "woken") implies not(looped)
  val neverLooser = listening implies not(planning and fullTools)
  val inv = oneReader and neverAfterALoop and neverLooser
}
