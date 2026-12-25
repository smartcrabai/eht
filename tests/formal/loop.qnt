module loop {
  val MAX = 3
  val BUDGET = 5
  var on: bool
  var due: bool          // 期限が来た(何回過ぎても1つ)
  var busy: str          // "idle" | "loopTurn" | "userTurn"
  var runs: int
  var spent: int
  var quit: bool
  action init = all { on' = false, due' = false, busy' = "idle", runs' = 0, spent' = 0, quit' = false }
  action start = all { not(quit), not(on), on' = true, due' = true, runs' = 0, spent' = 0, busy' = busy, quit' = quit }
  action tick = all { on, due' = true, on' = on, busy' = busy, runs' = runs, spent' = spent, quit' = quit }
  action fire = all { on, due, busy == "idle", not(quit), runs < MAX, spent < BUDGET,
    busy' = "loopTurn", due' = false, runs' = runs + 1, on' = on, spent' = spent, quit' = quit }
  action userTurn = all { not(quit), busy == "idle", busy' = "userTurn", on' = on, due' = due, runs' = runs, spent' = spent, quit' = quit }
  action done = { nondet cost = 1.to(3).oneOf()
    val s = if (busy == "loopTurn") spent + cost else spent
    all { busy != "idle", busy' = "idle", spent' = s,
          on' = (on and runs < MAX and s < BUDGET),
          due' = (due and on and runs < MAX and s < BUDGET), runs' = runs, quit' = quit } }
  // 失敗・中断・/loop stop は止める
  action failOrInterrupt = all { busy == "loopTurn", busy' = "idle", on' = false, due' = false, runs' = runs, spent' = spent, quit' = quit }
  action stop = all { on, on' = false, due' = false, busy' = busy, runs' = runs, spent' = spent, quit' = quit }
  action exit = all { quit' = true, on' = false, due' = false, busy' = "idle", runs' = runs, spent' = spent }
  action step = any { start, tick, fire, userTurn, done, failOrInterrupt, stop, exit }
  val capped = runs <= MAX
  val dueOnlyWhenOn = due implies on
  val nothingAfterQuit = quit implies (not(on) and busy == "idle")
  val inv = capped and dueOnlyWhenOn and nothingAfterQuit
}
