// `eht login` / `eht logout`: jcode's own credential store is the only store.
// A saved credential changes only through a login the user started (and
// confirmed, when one already exists) or a logout the user confirmed.
module login {
    type Phase =
        Idle | ConfirmReplace | WaitBrowser | WaitDevice | WaitKey |
        ConfirmLogout | Saved | Removed | Cancelled | Failed
    type Method = Browser | Device | ApiKey
    type Cred = NoCred | OldCred | NewCred

    var phase: Phase
    var method: Method
    var cred: Cred
    var initial: Cred
    var confirmed: bool
    var proof: bool

    action init = {
        nondet start = Set(NoCred, OldCred).oneOf()
        all {
            phase' = Idle,
            method' = Browser,
            cred' = start,
            initial' = start,
            confirmed' = false,
            proof' = false,
        }
    }

    pure def waiting(m: Method): Phase =
        match m {
            | Browser => WaitBrowser
            | Device => WaitDevice
            | ApiKey => WaitKey
        }

    action startLogin = all {
        phase == Idle,
        nondet m = Set(Browser, Device, ApiKey).oneOf()
        all {
            method' = m,
            phase' = if (cred == NoCred) waiting(m) else ConfirmReplace,
        },
        cred' = cred, initial' = initial, confirmed' = confirmed, proof' = proof,
    }

    action acceptReplace = all {
        phase == ConfirmReplace,
        phase' = waiting(method), confirmed' = true,
        method' = method, cred' = cred, initial' = initial, proof' = proof,
    }

    action goTo(dest: Phase): bool = all {
        phase' = dest,
        method' = method, cred' = cred, initial' = initial,
        confirmed' = confirmed, proof' = proof,
    }

    action save = all {
        phase' = Saved, cred' = NewCred, proof' = true,
        method' = method, initial' = initial, confirmed' = confirmed,
    }

    // Loopback callback: a matching state saves, anything else is answered
    // with 400 and the wait goes on.
    action callbackStateMatches = all { phase == WaitBrowser, save }
    action callbackStateDiffers = all { phase == WaitBrowser, goTo(WaitBrowser) }
    // Pasted redirect URL (SSH / no local browser): jcode checks the state.
    action pasteStateMatches = all { phase == WaitBrowser, save }
    action pasteStateDiffers = all { phase == WaitBrowser, goTo(Failed) }
    action deviceApproved = all { phase == WaitDevice, save }
    action keyEntered = all { phase == WaitKey, save }

    action cancel = all {
        Set(ConfirmReplace, WaitBrowser, WaitDevice, WaitKey, ConfirmLogout).contains(phase),
        goTo(Cancelled),
    }
    action expireOrReject = all {
        Set(WaitBrowser, WaitDevice, WaitKey).contains(phase),
        goTo(Failed),
    }

    action startLogout = all { phase == Idle, cred != NoCred, goTo(ConfirmLogout) }
    // Gemini, Antigravity, Google, Copilot: jcode has no removal entry point.
    action logoutUnsupported = all { phase == Idle, goTo(Failed) }
    action acceptLogout = all {
        phase == ConfirmLogout,
        phase' = Removed, cred' = NoCred, confirmed' = true,
        method' = method, initial' = initial, proof' = proof,
    }

    action step = any {
        startLogin, acceptReplace,
        callbackStateMatches, callbackStateDiffers,
        pasteStateMatches, pasteStateDiffers,
        deviceApproved, keyEntered,
        cancel, expireOrReject,
        startLogout, logoutUnsupported, acceptLogout,
        all { Set(Saved, Removed, Cancelled, Failed).contains(phase), goTo(phase) },
    }

    val newOnlyAfterProof = (cred == NewCred) implies proof
    val oldKeptUnlessConfirmed = (initial == OldCred and cred != OldCred) implies confirmed
    val removedOnlyByConfirmedLogout =
        (initial == OldCred and cred == NoCred) implies (phase == Removed and confirmed)
    val failureKeepsCredential =
        Set(Cancelled, Failed).contains(phase) implies cred == initial
}
