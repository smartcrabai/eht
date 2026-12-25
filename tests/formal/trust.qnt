// Folder trust (ADR-0029): a session or turn only starts when the user allowed
// the version of the project files together with the protections of their own
// config that it turns off and the folder files that commands run.
// `openSession` stands for every path that creates or attaches a session or
// starts a turn.
module trust {
    var config: int                    // version of the project files
    var user: int                      // the user's protections; 0 = none
    var program: int                   // version of a folder file a command runs; 0 = none
    var approved: Set[(int, int, int)] // (files, turned off, program) seen and allowed
    var asking: bool
    var quit: bool
    var opened: Set[(int, int, int)]   // gated triples that started

    // 0: nothing gated, 1: commands, 2: turns protections off, 3: both
    pure def runsCommands(c: int): bool = c == 1 or c == 3
    pure def turnsOff(c: int, u: int): int = if (c >= 2) u else 0
    pure def gated(c: int, u: int, p: int): bool =
        runsCommands(c) or turnsOff(c, u) != 0 or p != 0

    val current: (int, int, int) = (config, turnsOff(config, user), program)
    val allowed: bool = not(gated(config, user, program)) or approved.contains(current)

    action init = all {
        config' = 1,
        user' = 1,
        program' = 1,
        approved' = Set(),
        asking' = false,
        quit' = false,
        opened' = Set(),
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
    }

    action step = any { edit, editUser, editProgram, ask, approve, refuse, openSession }

    val inv = opened.subseteq(approved)
}
