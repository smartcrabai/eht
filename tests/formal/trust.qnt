// Folder trust (ADR-0029): a session or turn only starts when the user allowed
// the version of the project files together with the protections of their own
// config that it turns off and the folder files that commands run.
// `openSession` stands for every path that creates or attaches a session or
// starts a turn.
//
// Opening a trusted folder also imports the session index of eht 0.4.0 from it,
// once (ADR-0033). `source` is what the old file is when it is looked at, and
// `listed` the native sessions of the new index, one entry per listing.
module trust {
    var config: int                    // version of the project files
    var user: int                      // the user's protections; 0 = none
    var program: int                   // version of a folder file a command runs; 0 = none
    var approved: Set[(int, int, int)] // (files, turned off, program) seen and allowed
    var asking: bool
    var quit: bool
    var opened: Set[(int, int, int)]   // gated triples that started

    // "ok", "absent", "planted" (tracked, linked, another owner's) or "broken"
    var source: str
    var theirs: Set[int]               // native sessions of this folder the file names
    var other: Set[int]                // ids it names that are not this folder's
    var importState: str               // "none", "inProgress", "done" or "refused"
    var listed: List[int]
    var crashed: bool                  // eht died during the import; open again
    var readUntrusted: bool            // ghost: the file was read without trust
    var tookRefused: bool              // ghost: sessions came from a refused source
    var finished: bool                 // ghost: "done" was recorded
    var looked: bool                   // ghost: the last step read the file

    // 0: nothing gated, 1: commands, 2: turns protections off, 3: both
    pure def runsCommands(c: int): bool = c == 1 or c == 3
    pure def turnsOff(c: int, u: int): int = if (c >= 2) u else 0
    pure def gated(c: int, u: int, p: int): bool =
        runsCommands(c) or turnsOff(c, u) != 0 or p != 0

    val current: (int, int, int) = (config, turnsOff(config, user), program)
    val allowed: bool = not(gated(config, user, program)) or approved.contains(current)

    // Ids 0 and 1 are this folder's conversations, 2 and 3 are not.
    val ours: Set[int] = Set(0, 1)

    pure def has(l: List[int], x: int): bool = l.indices().exists(i => l[i] == x)
    // Listing what is not listed yet, by native session id.
    pure def merge(l: List[int], found: Set[int]): List[int] =
        found.fold(l, (acc, x) => if (has(acc, x)) acc else acc.append(x))

    // What no action of the folder's files changes.
    action keepImport = all {
        source' = source,
        theirs' = theirs,
        other' = other,
        importState' = importState,
        listed' = listed,
        crashed' = crashed,
        readUntrusted' = readUntrusted,
        tookRefused' = tookRefused,
        finished' = finished,
        looked' = false,
    }

    action keepTrust = all {
        config' = config,
        user' = user,
        program' = program,
        approved' = approved,
        asking' = asking,
        quit' = quit,
        opened' = opened,
    }

    action init = all {
        config' = 1,
        user' = 1,
        program' = 1,
        approved' = Set(),
        asking' = false,
        quit' = false,
        opened' = Set(),
        source' = "absent",
        theirs' = Set(),
        other' = Set(),
        importState' = "none",
        listed' = List(),
        crashed' = false,
        readUntrusted' = false,
        tookRefused' = false,
        finished' = false,
        looked' = false,
    }

    // git pull, or the model rewriting the file
    action edit = {
        nondet v = 0.to(3).oneOf()
        all {
            not(quit),
            config' = v,
            user' = user,
            program' = program,
            approved' = approved,
            asking' = false,
            quit' = quit,
            opened' = opened,
            keepImport,
        }
    }

    // the user, or the model, rewriting the user config
    action editUser = {
        nondet v = 0.to(2).oneOf()
        all {
            not(quit),
            config' = config,
            user' = v,
            program' = program,
            approved' = approved,
            asking' = false,
            quit' = quit,
            opened' = opened,
            keepImport,
        }
    }

    // the file a command runs replaced, added or removed
    action editProgram = {
        nondet v = 0.to(2).oneOf()
        all {
            not(quit),
            config' = config,
            user' = user,
            program' = v,
            approved' = approved,
            asking' = false,
            quit' = quit,
            opened' = opened,
            keepImport,
        }
    }

    action ask = all {
        not(quit),
        not(asking),
        not(allowed),
        asking' = true,
        config' = config,
        user' = user,
        program' = program,
        approved' = approved,
        quit' = quit,
        opened' = opened,
        keepImport,
    }

    action approve = all {
        asking,
        program' = program,
        approved' = approved.union(Set(current)),
        asking' = false,
        config' = config,
        user' = user,
        quit' = quit,
        opened' = opened,
        keepImport,
    }

    action refuse = all {
        asking,
        quit' = true,
        asking' = false,
        config' = config,
        user' = user,
        program' = program,
        approved' = approved,
        opened' = opened,
        keepImport,
    }

    action openSession = all {
        not(quit),
        not(asking),
        allowed,
        opened' = if (gated(config, user, program)) opened.union(Set(current)) else opened,
        config' = config,
        user' = user,
        program' = program,
        approved' = approved,
        asking' = asking,
        quit' = quit,
        keepImport,
    }

    // the old file appears, changes or goes: git pull, a copy, 0.4.0 itself
    action editOld = {
        nondet s = Set("ok", "absent", "planted", "broken").oneOf()
        nondet t = ours.powerset().oneOf()
        nondet o = Set(2, 3).powerset().oneOf()
        all {
            source' = s,
            theirs' = t,
            other' = o,
            importState' = importState,
            listed' = listed,
            crashed' = crashed,
            readUntrusted' = readUntrusted,
            tookRefused' = tookRefused,
            finished' = finished,
            looked' = false,
            keepTrust,
        }
    }

    // The folder is opened, at the start or by `/open`; the lock makes one
    // process do this at a time.
    val opening: bool = and {
        not(quit),
        allowed,
        source != "absent",
        importState != "done",
        importState != "inProgress" or crashed,
    }

    // The source is checked and read, then "in progress" is recorded.
    action beginImport = all {
        opening,
        source == "ok",
        importState' = "inProgress",
        crashed' = false,
        readUntrusted' = (readUntrusted or not(allowed)),
        looked' = true,
        listed' = listed,
        tookRefused' = (tookRefused or source != "ok"),
        finished' = finished,
        source' = source,
        theirs' = theirs,
        other' = other,
        keepTrust,
    }

    action refuseImport = all {
        opening,
        source != "ok",
        importState' = "refused",
        crashed' = false,
        readUntrusted' = (readUntrusted or not(allowed)),
        // A planted file is turned down on its metadata alone.
        looked' = source == "broken",
        listed' = listed,
        tookRefused' = tookRefused,
        finished' = finished,
        source' = source,
        theirs' = theirs,
        other' = other,
        keepTrust,
    }

    // The index is replaced at once. A source that changed after it was read
    // does not matter: what was read is what is merged.
    action mergeImport = all {
        importState == "inProgress",
        not(crashed),
        listed' = merge(listed, theirs.intersect(ours)),
        tookRefused' = tookRefused,
        importState' = importState,
        crashed' = crashed,
        readUntrusted' = readUntrusted,
        finished' = finished,
        looked' = false,
        source' = source,
        theirs' = theirs,
        other' = other,
        keepTrust,
    }

    action finishImport = all {
        importState == "inProgress",
        not(crashed),
        theirs.forall(x => has(listed, x)),
        importState' = "done",
        finished' = true,
        listed' = listed,
        tookRefused' = (tookRefused or listed.indices().exists(i => not(ours.contains(listed[i])))),
        crashed' = crashed,
        readUntrusted' = readUntrusted,
        looked' = false,
        source' = source,
        theirs' = theirs,
        other' = other,
        keepTrust,
    }

    // at any point of the import; the next open starts over
    action crash = all {
        importState == "inProgress",
        not(crashed),
        crashed' = true,
        importState' = importState,
        listed' = listed,
        readUntrusted' = readUntrusted,
        tookRefused' = tookRefused,
        finished' = finished,
        looked' = false,
        source' = source,
        theirs' = theirs,
        other' = other,
        keepTrust,
    }

    // a new conversation of this folder, which the old file may name too
    action newSession = {
        nondet x = ours.oneOf()
        all {
            not(quit),
            not(asking),
            allowed,
            listed' = merge(listed, Set(x)),
            source' = source,
            theirs' = theirs,
            other' = other,
            importState' = importState,
            crashed' = crashed,
            readUntrusted' = readUntrusted,
            tookRefused' = tookRefused,
            finished' = finished,
            looked' = false,
            keepTrust,
        }
    }

    action step = any {
        edit, editUser, editProgram, ask, approve, refuse, openSession,
        editOld, beginImport, refuseImport, mergeImport, finishImport, crash, newSession,
    }

    val noDuplicates = listed.indices().forall(i =>
        listed.indices().forall(j => listed[i] != listed[j] or i == j))

    val inv = all {
        opened.subseteq(approved),
        // nothing is read before trust
        not(readUntrusted),
        looked implies allowed,
        // nothing is imported from a refused source, nor of another folder
        not(tookRefused),
        listed.indices().forall(i => ours.contains(listed[i])),
        noDuplicates,
        // done is final
        finished implies importState == "done",
    }
}
