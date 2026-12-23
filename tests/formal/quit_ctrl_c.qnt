// Quitting with two Ctrl+C presses in the terminal UI: the first press
// interrupts a turn that runs or is being sent and keeps the draft, or clears
// the draft when there is none; a second one within 2 s quits. Quitting restores
// the terminal and waits a bounded time until the daemon has been asked to stop
// the turn (src/tui/model.rs, src/tui/mod.rs, src/app.rs).
module quit_ctrl_c {
  // `Sending`: the prompt has not reached the daemon yet, so it cannot be
  // cancelled yet. `Stopping`: interrupted, the cancel is still to be sent.
  type Turn = Idle | Sending | Running | Stopping | Stopped
  type Ui = Ready | Armed | Leaving | Exited

  var turn: Turn
  var ui: Ui
  var draft: bool
  // An input entered during the turn that the model has not received.
  var queued: bool
  // The daemon still runs a turn after eht has gone.
  var orphaned: bool

  // Read by the diagram renderer.
  var diagram: { state: str, via: str }

  pure def label(u: Ui, t: Turn): str =
    match u {
      | Ready => match t {
        | Idle => "normal / AI stopped"
        | Sending => "normal / sending to AI"
        | Running => "normal / AI running"
        | Stopping => "normal / interrupting AI"
        | Stopped => "normal / AI stopped"
      }
      | Armed => match t {
        | Idle => "press Ctrl+C again to exit (2 s) / AI stopped"
        | Sending => "press Ctrl+C again to exit (2 s) / sending to AI"
        | Running => "press Ctrl+C again to exit (2 s) / AI running"
        | Stopping => "press Ctrl+C again to exit (2 s) / interrupting AI"
        | Stopped => "press Ctrl+C again to exit (2 s) / AI stopped"
      }
      | Leaving => match t {
        | Idle => "terminal restored, waiting to send the interrupt (about 2 s at most) / AI stopped"
        | Sending => "terminal restored, waiting to send the interrupt (about 2 s at most) / sending to AI"
        | Running => "terminal restored, waiting to send the interrupt (about 2 s at most) / AI running"
        | Stopping => "terminal restored, waiting to send the interrupt (about 2 s at most) / interrupting AI"
        | Stopped => "terminal restored, waiting to send the interrupt (about 2 s at most) / AI stopped"
      }
      | Exited => "exited"
    }

  action draw(u: Ui, t: Turn, via: str): bool = all {
    ui' = u, turn' = t, diagram' = { state: label(u, t), via: via },
  }
  val here = ui == Ready or ui == Armed
  val live = turn == Sending or turn == Running

  action init = all {
    turn' = Idle, ui' = Ready, draft' = false, queued' = false, orphaned' = false,
    diagram' = { state: label(Ready, Idle), via: "start" },
  }

  // Typing or pasting. It also disarms, so a later Ctrl+C only clears.
  action typeText = all {
    here, draft' = true, queued' = queued, orphaned' = orphaned,
    draw(Ready, turn, "another key or a paste"),
  }
  action send = all {
    here, draft, turn == Idle or turn == Stopped,
    draft' = false, queued' = false, orphaned' = orphaned,
    draw(Ready, Sending, "Enter sends"),
  }
  action steer = all {
    here, draft, live,
    draft' = false, queued' = true, orphaned' = orphaned,
    draw(Ready, turn, "Enter during a turn (additional input)"),
  }
  action sent = all {
    turn == Sending, draft' = draft, queued' = queued, orphaned' = orphaned,
    draw(ui, Running, "send completed"),
  }
  action finish = all {
    turn == Running, draft' = draft, queued' = false, orphaned' = orphaned,
    draw(ui, Idle, "AI response completed"),
  }

  // First press: never quits. While the AI works it only interrupts and keeps
  // the draft; otherwise it clears the draft.
  action ctrlCInterrupt = all {
    ui == Ready, live or turn == Stopping,
    draft' = draft, queued' = queued, orphaned' = orphaned,
    draw(Armed, Stopping, "first Ctrl+C: interrupt (draft kept)"),
  }
  action ctrlCClear = all {
    ui == Ready, turn == Idle or turn == Stopped,
    draft' = false, queued' = queued, orphaned' = orphaned,
    draw(Armed, turn, "first Ctrl+C: clear the draft"),
  }
  action ctrlC = any { ctrlCInterrupt, ctrlCClear }
  // The interrupt reaches the daemon; what the model never got comes back.
  action stopped = all {
    turn == Stopping, ui != Exited,
    draft' = if (queued) true else draft, queued' = false, orphaned' = orphaned,
    if (ui == Leaving) draw(Exited, Stopped, "interrupt sent")
    else draw(ui, Stopped, "interrupted (unsent additional input returns to the composer)"),
  }
  action expire = all {
    ui == Armed, draft' = draft, queued' = queued, orphaned' = orphaned,
    draw(Ready, turn, "2 s passed"),
  }

  action leave(via: str): bool = all {
    draft' = draft, queued' = queued, orphaned' = orphaned,
    if (turn == Stopping) draw(Leaving, turn, via)
    else if (live) draw(Leaving, Stopping, via)
    else draw(Exited, turn, via),
  }
  action ctrlCAgain = all { ui == Armed, leave("second Ctrl+C") }
  // Unchanged: Ctrl+D on an empty message.
  action ctrlD = all { here, not(draft), leave("Ctrl+D (empty composer)") }
  // The daemon does not answer: eht still exits.
  action giveUp = all {
    ui == Leaving, draft' = draft, queued' = queued, orphaned' = true,
    draw(Exited, turn, "about 2 s limit"),
  }

  action step = any {
    typeText, send, steer, sent, finish, ctrlC, stopped, expire, ctrlCAgain, ctrlD, giveUp
  }

  val firstPressStays = (diagram.via == "first Ctrl+C: interrupt (draft kept)"
    or diagram.via == "first Ctrl+C: clear the draft") implies ui == Armed
  // A turn is left running only when the bounded wait ran out.
  val noSilentOrphan = (ui == Exited and turn == Stopping) implies orphaned
  val leavingOnlyWhileStopping = ui == Leaving implies turn == Stopping
  val safety = and { firstPressStays, noSilentOrphan, leavingOnlyWhileStopping }

  run idleTest = init.then(typeText).then(ctrlC).then(ctrlCAgain).expect(safety and ui == Exited)
  run expireTest = init.then(ctrlC).then(expire).then(ctrlC).then(typeText)
    .expect(safety and ui == Ready)
    .then(ctrlC).then(ctrlCAgain).expect(safety and ui == Exited)
  run runningTest = init.then(typeText).then(send).then(sent).then(ctrlC).then(stopped)
    .then(ctrlCAgain).expect(safety and ui == Exited and not(orphaned))
  run quickQuitTest = init.then(typeText).then(send).then(sent).then(ctrlC).then(ctrlCAgain)
    .then(stopped).expect(safety and ui == Exited and not(orphaned))
  run sendingQuitTest = init.then(typeText).then(send).then(ctrlC).then(ctrlCAgain)
    .then(giveUp).expect(safety and orphaned)
  run queuedReturnsTest = init.then(typeText).then(send).then(sent).then(typeText).then(steer)
    .then(ctrlC).then(stopped).expect(safety and draft)
    .then(expire).then(ctrlC).expect(safety and not(draft))
  run draftKeptTest = init.then(typeText).then(send).then(sent).then(typeText).then(ctrlC)
    .expect(safety and draft).then(stopped).expect(safety and draft)
    .then(ctrlCAgain).expect(safety and ui == Exited)
  run completeTest = init.then(typeText).then(send).then(sent).then(finish).then(ctrlD)
    .expect(safety and ui == Exited)
  run ctrlDRunningTest = init.then(typeText).then(send).then(sent).then(ctrlD).then(stopped)
    .expect(safety and ui == Exited and not(orphaned))
}
