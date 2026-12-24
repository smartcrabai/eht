// `/login` and `/logout` inside the terminal UI (ADR-0026). The credential
// rules are those of `eht login`; this adds what the screen is responsible for:
// cancelling, secrets, and a turn that keeps running underneath.
module tui_login {
    type Phase =
        Closed | Picking | ConfirmReplace | ConfirmLogout | WaitBrowser |
        WaitDevice | WaitKey | Exchanging | Saved | Removed | Cancelled |
        Unknown | Failed
    type Cred = NoCred | OldCred | NewCred

    var phase: Phase
    var cred: Cred
    // The credential and the confirmation of the attempt in progress.
    var before: Cred
    var confirmed: bool
    var turnRunning: bool
    var secretKept: bool
    var diagram: { state: str, via: str }

    pure def name(p: Phase): str =
        match p {
            | Closed => "Chat"
            | Picking => "Provider list"
            | ConfirmReplace => "Replace login? [y/N]"
            | ConfirmLogout => "Log out? [y/N]"
            | WaitBrowser => "URL shown + hidden paste"
            | WaitDevice => "URL and device code"
            | WaitKey => "Hidden API key"
            | Exchanging => "Signing in"
            | Saved => "Chat: logged in"
            | Removed => "Chat: logged out"
            | Cancelled => "Chat: cancelled, unchanged"
            | Unknown => "Chat: may be saved, check /auth"
            | Failed => "Chat: reason shown"
        }

    pure def ended(p: Phase): bool =
        Set(Closed, Saved, Removed, Cancelled, Unknown, Failed).contains(p)

    action go(dest: Phase, via: str): bool = all {
        phase' = dest,
        diagram' = { state: name(dest), via: via },
        // A secret lives only in the input field of the open panel.
        secretKept' = false,
    }
    action keep = all { cred' = cred, before' = before, confirmed' = confirmed }
    // A new attempt starts from the store as it is now, unconfirmed.
    action begin = all {
        cred' = cred,
        before' = if (ended(phase)) cred else before,
        confirmed' = if (ended(phase)) false else confirmed,
    }

    action initWith(start: Cred, running: bool): bool = all {
        phase' = Closed, cred' = start, before' = start, confirmed' = false,
        turnRunning' = running, secretKept' = false,
        diagram' = { state: name(Closed), via: "start" },
    }
    action init = {
        nondet start = Set(NoCred, OldCred).oneOf()
        nondet running = Set(true, false).oneOf()
        initWith(start, running)
    }

    action openList = all { ended(phase), go(Picking, "/login"), begin, turnRunning' = turnRunning }

    action choose(dest: Phase, via: str): bool = all {
        phase == Picking or ended(phase),
        go(if (cred == NoCred) dest else ConfirmReplace, via),
        begin, turnRunning' = turnRunning,
    }
    action accept(dest: Phase): bool = all {
        phase == ConfirmReplace, go(dest, "y"),
        confirmed' = true, cred' = cred, before' = before, turnRunning' = turnRunning,
    }
    action askLogout = all {
        ended(phase), cred != NoCred, go(ConfirmLogout, "/logout <provider>"),
        begin, turnRunning' = turnRunning,
    }
    action acceptLogout = all {
        phase == ConfirmLogout, go(Removed, "y"),
        cred' = NoCred, confirmed' = true, before' = before, turnRunning' = turnRunning,
    }
    // Pasted value, or the browser redirect arriving.
    action exchange = all {
        phase == WaitBrowser, go(Exchanging, "paste + Enter / redirect"),
        keep, turnRunning' = turnRunning,
    }
    action save(from: Phase, via: str): bool = all {
        phase == from, go(Saved, via),
        cred' = NewCred, before' = before, confirmed' = confirmed, turnRunning' = turnRunning,
    }
    // Esc (or Ctrl+C) closes the panel and never interrupts the turn.
    action cancel = all {
        Set(Picking, ConfirmReplace, ConfirmLogout, WaitBrowser, WaitKey).contains(phase),
        go(Cancelled, "Esc"), keep, turnRunning' = turnRunning,
    }
    // Too late to know whether jcode stored it: a device login asks for the
    // token as soon as its code is on screen.
    action cancelLate = {
        nondet stored = Set(cred, NewCred).oneOf()
        all {
            Set(Exchanging, WaitDevice).contains(phase), go(Unknown, "Esc"),
            cred' = stored, before' = before, confirmed' = confirmed,
            turnRunning' = turnRunning,
        }
    }
    action reject = all {
        Set(WaitBrowser, WaitDevice, WaitKey, Exchanging).contains(phase),
        go(Failed, "timeout / rejected"), keep, turnRunning' = turnRunning,
    }
    // The turn ends on its own, whatever the panel is doing.
    action turnEnds = all {
        turnRunning, turnRunning' = false, phase' = phase, diagram' = diagram,
        secretKept' = secretKept, keep,
    }

    action step = any {
        openList,
        choose(WaitBrowser, "OAuth provider"),
        choose(WaitDevice, "device-code provider"),
        choose(WaitKey, "API-key provider"),
        accept(WaitBrowser), accept(WaitDevice), accept(WaitKey),
        askLogout, acceptLogout, exchange,
        save(Exchanging, "success"),
        save(WaitDevice, "approved"),
        save(WaitKey, "Enter"),
        cancel, cancelLate, reject, turnEnds,
    }

    val oldKeptUnlessConfirmed = (before != NoCred and cred != before) implies confirmed
    val noSecretAfterInput = not(secretKept)
    val cancelledChangesNothing = (phase == Cancelled) implies cred == before
    val safety = all { oldKeptUnlessConfirmed, noSecretAfterInput, cancelledChangesNothing }

    run test_oauth = initWith(NoCred, false).then(openList).then(choose(WaitBrowser, "OAuth provider"))
        .then(exchange).then(save(Exchanging, "success"))
    run test_redirect_fail = initWith(NoCred, false).then(choose(WaitBrowser, "OAuth provider"))
        .then(exchange).then(reject)
    run test_url_timeout = initWith(NoCred, false).then(choose(WaitBrowser, "OAuth provider")).then(reject)
    run test_replace = initWith(OldCred, true).then(openList).then(choose(WaitBrowser, "OAuth provider"))
        .then(accept(WaitBrowser)).then(exchange).then(cancelLate)
    run test_replace_device = initWith(OldCred, false).then(choose(WaitDevice, "device-code provider"))
        .then(accept(WaitDevice)).then(save(WaitDevice, "approved"))
    run test_replace_key = initWith(OldCred, false).then(choose(WaitKey, "API-key provider"))
        .then(accept(WaitKey)).then(save(WaitKey, "Enter"))
    run test_new_device = initWith(NoCred, false).then(openList)
        .then(choose(WaitDevice, "device-code provider")).then(cancelLate)
    run test_device_fail = initWith(NoCred, false).then(choose(WaitDevice, "device-code provider")).then(reject)
    run test_new_key = initWith(NoCred, false).then(openList)
        .then(choose(WaitKey, "API-key provider")).then(reject)
    run test_key_saved = initWith(NoCred, false).then(choose(WaitKey, "API-key provider"))
        .then(save(WaitKey, "Enter"))
    run test_cancel_list = initWith(NoCred, true).then(openList).then(cancel)
    run test_cancel_confirm = initWith(OldCred, false).then(choose(WaitKey, "API-key provider")).then(cancel)
    run test_cancel_url = initWith(NoCred, false).then(choose(WaitBrowser, "OAuth provider")).then(cancel)
    run test_logout = initWith(OldCred, false).then(askLogout).then(acceptLogout)
    run test_logout_cancel = initWith(OldCred, false).then(askLogout).then(cancel)
}
