// Folder trust (ADR-0029): jcode only ever starts the commands of a version of
// the project files that the user saw and allowed. `openSession` stands for
// every path that creates or attaches a session or starts a turn.
module trust {
    var config: int            // version of the project files; 0 = nothing to run
    var approved: Set[int]     // versions the user saw and allowed
    var asking: bool
    var quit: bool
    var spawned: Set[int]      // versions jcode actually started

    action init = all {
        config' = 1,
        approved' = Set(0),
        asking' = false,
        quit' = false,
        spawned' = Set(),
    }

    // git pull, or the model rewriting the file
    action edit = {
        nondet v = 0.to(2).oneOf()
        all {
            not(quit),
            config' = v,
            approved' = approved,
            asking' = false,
            quit' = quit,
            spawned' = spawned,
        }
    }

    action ask = all {
        not(quit),
        not(asking),
        not(approved.contains(config)),
        asking' = true,
        config' = config,
        approved' = approved,
        quit' = quit,
        spawned' = spawned,
    }

    action approve = all {
        asking,
        approved' = approved.union(Set(config)),
        asking' = false,
        config' = config,
        quit' = quit,
        spawned' = spawned,
    }

    action refuse = all {
        asking,
        quit' = true,
        asking' = false,
        config' = config,
        approved' = approved,
        spawned' = spawned,
    }

    action openSession = all {
        not(quit),
        not(asking),
        approved.contains(config),
        spawned' = if (config == 0) spawned else spawned.union(Set(config)),
        config' = config,
        approved' = approved,
        asking' = asking,
        quit' = quit,
    }

    action step = any { edit, ask, approve, refuse, openSession }

    val inv = spawned.subseteq(approved)
}
