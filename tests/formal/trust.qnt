// Folder trust (ADR-0029): a session or turn only starts when the user allowed
// the version of the project files together with the protections of their own
// config that it turns off. `openSession` stands for every path that creates or
// attaches a session or starts a turn.
module trust {
    var config: int                    // version of the project files
    var user: int                      // the user's protections; 0 = none
    var approved: Set[(int, int)]      // (files, turned off) seen and allowed
    var asking: bool
    var quit: bool
    var opened: Set[(int, int)]        // gated (files, turned off) that started

    // 0: nothing gated, 1: commands, 2: turns protections off, 3: both
    pure def runsCommands(c: int): bool = c == 1 or c == 3
    pure def turnsOff(c: int, u: int): int = if (c >= 2) u else 0
    pure def gated(c: int, u: int): bool = runsCommands(c) or turnsOff(c, u) != 0

    val current: (int, int) = (config, turnsOff(config, user))
    val allowed: bool = not(gated(config, user)) or approved.contains(current)

    action init = all {
        config' = 1,
        user' = 1,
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
        approved' = approved,
        quit' = quit,
        opened' = opened,
    }

    action approve = all {
        asking,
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
        approved' = approved,
        opened' = opened,
    }

    action openSession = all {
        not(quit),
        not(asking),
        allowed,
        opened' = if (gated(config, user)) opened.union(Set(current)) else opened,
        config' = config,
        user' = user,
        approved' = approved,
        asking' = asking,
        quit' = quit,
    }

    action step = any { edit, editUser, ask, approve, refuse, openSession }

    val inv = opened.subseteq(approved)
}
