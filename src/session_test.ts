// Session/Workspace domain tests — CONTEXT.md + ADR-0001/0002.
import {
  assert,
  assertEquals,
  assertRejects,
  assertStrictEquals,
  assertThrows,
} from "@std/assert";
import {
  SessionStore,
  UnverifiedStoreError,
  WorkspaceStore,
} from "./session.ts";
import type {
  Adapter,
  CapabilityFlags,
  ProviderId,
  Session,
  SessionStatus,
  Workspace,
} from "./types.ts";

function baseCapabilities(
  overrides: Partial<CapabilityFlags> = {},
): CapabilityFlags {
  return {
    supportsNativePlanMode: false,
    supportsMidSessionModelSwitch: false,
    supportsPerToolDisable: false,
    supportsCustomToolApi: false,
    supportsPermissionCallback: false,
    nativeSessionStoreVerified: true,
    ...overrides,
  };
}

/** Spy adapter: records every session handed to `resume`. */
function spyAdapter(
  provider: ProviderId,
  capabilities: CapabilityFlags = baseCapabilities(),
): { adapter: Adapter; resumed: Session[] } {
  const resumed: Session[] = [];
  const adapter: Adapter = {
    provider,
    capabilities,
    resume: async (session: Session) => {
      resumed.push(session);
    },
  };
  return { adapter, resumed };
}

/** Run `fn` against a throwaway absolute workspace dir (hermetic). */
async function withTempWorkspace(
  fn: (dir: string) => Promise<void>,
): Promise<void> {
  const dir = await Deno.makeTempDir();
  try {
    await fn(dir);
  } finally {
    await Deno.remove(dir, { recursive: true });
  }
}

// --- WorkspaceStore ---------------------------------------------------------

Deno.test("WorkspaceStore.open rejects non-absolute paths", () => {
  const store = new WorkspaceStore();
  assertThrows(() => store.open("relative/path"), Error, "absolute");
  assertThrows(() => store.open(""), Error, "absolute");
  assertThrows(() => store.open("~/projects/eht"), Error, "absolute");
});

Deno.test("WorkspaceStore.open/get return the same workspace for one absolute path", () => {
  const store = new WorkspaceStore();
  const ws = store.open("/tmp/eht-project");
  assertEquals(ws.path, "/tmp/eht-project");
  // same path, and a normalized variant, resolve to the same instance
  assertStrictEquals(store.open("/tmp/eht-project"), ws);
  assertStrictEquals(store.open("/tmp/eht-project/"), ws);
  assertStrictEquals(store.get("/tmp/eht-project"), ws);
  assertEquals(store.get("/tmp/never-opened"), undefined);
});

// --- SessionStore.create: ADR-0002 binding ----------------------------------

Deno.test("SessionStore.create returns a frozen session bound to its provider", async () => {
  await withTempWorkspace(async (dir) => {
    const store = new SessionStore();
    const workspace: Workspace = { path: dir };
    const session = store.create(
      "claude",
      workspace,
      `${dir}/.claude/abc.jsonl`,
    );

    assertEquals(session.provider, "claude");
    assertEquals(session.status, "idle");
    assertEquals(session.workspace, workspace);
    assertEquals(session.nativeRef, `${dir}/.claude/abc.jsonl`);
    assert(typeof session.createdAt === "string");
    assert(!Number.isNaN(Date.parse(session.createdAt)));
    assert(
      /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/
        .test(
          session.id,
        ),
      "id must be a v4 UUID",
    );

    // ADR-0002: the returned session is immutable…
    assert(Object.isFrozen(session));
    assertThrows(() => {
      session.provider = "pi";
    }, TypeError);
    assertThrows(() => {
      session.status = "running";
    }, TypeError);
    // …and there is no API to rebind a session to another provider.
    assert(!("changeProvider" in store));
  });
});

// --- SessionStore.resume: ADR-0001 passthrough ------------------------------

Deno.test("SessionStore.resume passes the exact stored session to adapter.resume", async () => {
  await withTempWorkspace(async (dir) => {
    const store = new SessionStore();
    const session = store.create("claude", { path: dir }, "native-ref-1");
    const { adapter, resumed } = spyAdapter("claude");

    await store.resume(session.id, adapter);

    assertEquals(resumed.length, 1);
    assertStrictEquals(resumed[0], session);
  });
});

Deno.test("SessionStore.resume rejects when the adapter provider differs from the session's", async () => {
  await withTempWorkspace(async (dir) => {
    const store = new SessionStore();
    const session = store.create("claude", { path: dir }, "native-ref-1");
    const { adapter, resumed } = spyAdapter("pi");

    const err = await assertRejects(() => store.resume(session.id, adapter));
    assert(err instanceof Error);
    assert(
      err.message.includes("claude"),
      "message must name the session's provider",
    );
    assert(
      err.message.includes("pi"),
      "message must name the adapter's provider",
    );
    assertEquals(resumed.length, 0, "adapter.resume must not be called");
  });
});

Deno.test("SessionStore.resume rejects unverified native stores (ADR-0001 caveat)", async () => {
  await withTempWorkspace(async (dir) => {
    const store = new SessionStore();
    const session = store.create("cursor", { path: dir }, "cursor://agent-42");
    const { adapter, resumed } = spyAdapter(
      "cursor",
      baseCapabilities({ nativeSessionStoreVerified: false }),
    );

    const err = await assertRejects(() => store.resume(session.id, adapter));
    assert(err instanceof UnverifiedStoreError);
    assert(
      err.message.includes("実機検証が必要"),
      "must tell the user that on-machine verification is required",
    );
    assertEquals(resumed.length, 0, "adapter.resume must not be called");
  });
});

Deno.test("SessionStore.resume rejects unknown session ids", async () => {
  const store = new SessionStore();
  const { adapter } = spyAdapter("claude");
  await assertRejects(
    () => store.resume("no-such-id", adapter),
    Error,
    "no-such-id",
  );
});

// --- SessionStore.setStatus: sidebar states ---------------------------------

Deno.test("SessionStore.setStatus drives sidebar states through the lifecycle", async () => {
  await withTempWorkspace(async (dir) => {
    const store = new SessionStore();
    const session = store.create("kimi", { path: dir }, "kimi-ref");

    const transitions: SessionStatus[] = [
      "running",
      "waitingForInput",
      "idle",
      "error",
    ];
    for (const status of transitions) {
      store.setStatus(session.id, status);
      assertEquals(store.get(session.id)?.status, status);
    }
    // the frozen object handed to the caller is untouched by status changes
    assertEquals(session.status, "idle");

    assertThrows(
      () => store.setStatus("no-such-id", "running"),
      Error,
      "no-such-id",
    );
  });
});

// --- SessionStore index: on-disk pointers round-trip ------------------------

Deno.test("SessionStore index round-trips through a temp workspace dir", async () => {
  await withTempWorkspace(async (dir) => {
    const workspace: Workspace = { path: dir };
    const store1 = new SessionStore();
    const a = store1.create("claude", workspace, "native/claude/1.jsonl");
    const b = store1.create("kimi", workspace, "kimi-store-id-2");
    store1.setStatus(a.id, "waitingForInput");
    store1.setStatus(b.id, "error");

    // EHT's own index exists: pointers only, no session content
    const indexPath = `${dir}/.eht/sessions.json`;
    const entries = JSON.parse(await Deno.readTextFile(indexPath)) as unknown[];
    assertEquals(entries.length, 2);

    const store2 = new SessionStore();
    const loaded = store2.load(workspace);
    assertEquals(loaded.length, 2);
    const byId = new Map(loaded.map((s) => [s.id, s]));
    const a2 = byId.get(a.id);
    const b2 = byId.get(b.id);
    assert(a2 !== undefined, "rehydrated session a");
    assert(b2 !== undefined, "rehydrated session b");
    assertEquals(a2.provider, "claude");
    assertEquals(a2.status, "waitingForInput");
    assertEquals(a2.nativeRef, "native/claude/1.jsonl");
    assertEquals(a2.workspace.path, dir);
    assertEquals(b2.provider, "kimi");
    assertEquals(b2.status, "error");
    assertEquals(b2.nativeRef, "kimi-store-id-2");
    assertEquals(store2.get(a.id)?.status, "waitingForInput");
    assert(Object.isFrozen(a2));

    // rehydrated sessions resume through a spy adapter
    const { adapter, resumed } = spyAdapter("kimi");
    await store2.resume(b.id, adapter);
    assertEquals(resumed.length, 1);
    assertStrictEquals(resumed[0], b2);
  });
});

Deno.test("SessionStore.load on a workspace without an index returns []", async () => {
  await withTempWorkspace(async (dir) => {
    const store = new SessionStore();
    assertEquals(store.load({ path: dir }), []);
  });
});

/** Write raw bytes as the workspace's session index (hermetic). */
function writeSessionIndex(workspacePath: string, content: string): void {
  Deno.mkdirSync(`${workspacePath}/.eht`, { recursive: true });
  Deno.writeTextFileSync(`${workspacePath}/.eht/sessions.json`, content);
}

/** A structurally valid index entry; override any field to corrupt it. */
function sessionEntry(
  workspacePath: string,
  overrides: Record<string, unknown> = {},
): Record<string, unknown> {
  return {
    id: "00000000-0000-4000-8000-000000000000",
    provider: "claude",
    status: "idle",
    nativeRef: "native-ref",
    createdAt: "2026-01-01T00:00:00.000Z",
    workspace: { path: workspacePath },
    ...overrides,
  };
}

Deno.test("SessionStore.load throws on invalid JSON in the index", async () => {
  await withTempWorkspace(async (dir) => {
    writeSessionIndex(dir, "{ not json");
    const store = new SessionStore();
    assertThrows(
      () => store.load({ path: dir }),
      Error,
      "Corrupt session index",
    );
  });
});

Deno.test("SessionStore.load throws when the index is not an array", async () => {
  await withTempWorkspace(async (dir) => {
    writeSessionIndex(dir, JSON.stringify({ a: 1 }));
    const store = new SessionStore();
    assertThrows(
      () => store.load({ path: dir }),
      Error,
      "Corrupt session index",
    );
  });
});

Deno.test("SessionStore.load throws on structurally invalid index entries", async () => {
  await withTempWorkspace(async (dir) => {
    const store = new SessionStore();
    const assertCorrupt = (content: string) => {
      writeSessionIndex(dir, content);
      assertThrows(
        () => store.load({ path: dir }),
        Error,
        "Corrupt session index",
      );
    };

    // missing fields (no provider/status/workspace/nativeRef)
    assertCorrupt(JSON.stringify([{ id: "x" }]));
    // unknown provider
    assertCorrupt(
      JSON.stringify([sessionEntry(dir, { provider: "deepseek" })]),
    );
    // invalid status
    assertCorrupt(
      JSON.stringify([sessionEntry(dir, { status: "paused" })]),
    );
  });
});

Deno.test("SessionStore.load rejects entries whose workspace.path escapes the workspace", async () => {
  await withTempWorkspace(async (dir) => {
    writeSessionIndex(
      dir,
      JSON.stringify([sessionEntry("../../../../tmp/x")]),
    );
    const store = new SessionStore();
    assertThrows(
      () => store.load({ path: dir }),
      Error,
      "Corrupt session index",
    );
  });
});

Deno.test("SessionStore.load rejects entries pointing at a different workspace", async () => {
  const other = await Deno.makeTempDir();
  try {
    await withTempWorkspace(async (dir) => {
      writeSessionIndex(dir, JSON.stringify([sessionEntry(other)]));
      const store = new SessionStore();
      assertThrows(
        () => store.load({ path: dir }),
        Error,
        "Corrupt session index",
      );
    });
  } finally {
    await Deno.remove(other, { recursive: true });
  }
});

Deno.test("SessionStore index writes are atomic: no .tmp left behind", async () => {
  await withTempWorkspace(async (dir) => {
    const store = new SessionStore();
    const session = store.create("claude", { path: dir }, "ref-1");
    store.setStatus(session.id, "running");

    const indexPath = `${dir}/.eht/sessions.json`;
    // the temp file must have been renamed away
    let tmpLeftBehind = true;
    try {
      Deno.statSync(`${indexPath}.tmp`);
    } catch (err) {
      if (err instanceof Deno.errors.NotFound) tmpLeftBehind = false;
      else throw err;
    }
    assert(!tmpLeftBehind, "no sessions.json.tmp may remain after persist");

    // and the index still parses into the expected state
    const store2 = new SessionStore();
    const loaded = store2.load({ path: dir });
    assertEquals(loaded.length, 1);
    assertEquals(loaded[0].id, session.id);
    assertEquals(loaded[0].status, "running");
  });
});

Deno.test("SessionStore persists per-workspace index entries", async () => {
  const ws1 = await Deno.makeTempDir();
  const ws2 = await Deno.makeTempDir();
  try {
    const store = new SessionStore();
    const a = store.create("claude", { path: ws1 }, "ref-1");
    const b = store.create("pi", { path: ws2 }, "ref-2");
    store.setStatus(a.id, "running");
    store.setStatus(b.id, "error");

    // each workspace's index contains exactly its own session
    const idx1 = JSON.parse(
      await Deno.readTextFile(`${ws1}/.eht/sessions.json`),
    ) as { id: string }[];
    const idx2 = JSON.parse(
      await Deno.readTextFile(`${ws2}/.eht/sessions.json`),
    ) as { id: string }[];
    assertEquals(idx1.map((e) => e.id), [a.id]);
    assertEquals(idx2.map((e) => e.id), [b.id]);

    // load(ws1) returns only ws1's sessions
    const store2 = new SessionStore();
    const loaded1 = store2.load({ path: ws1 });
    assertEquals(loaded1.map((s) => s.id), [a.id]);
    assertEquals(loaded1[0].status, "running");
    assertEquals(store2.get(b.id), undefined);
  } finally {
    await Deno.remove(ws1, { recursive: true });
    await Deno.remove(ws2, { recursive: true });
  }
});
