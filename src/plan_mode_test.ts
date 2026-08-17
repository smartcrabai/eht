// ADR-0004: Plan Mode replaces native plan-presentation tools with the EHT
// plan tool and forces the plan phase by removing write-class tools from the
// tool allowlist (mechanical deny fallback where per-tool disable is
// unavailable). Vocabulary follows CONTEXT.md: Provider, Adapter, ToolSpec,
// Capability Flags, Plan Mode.
import {
  assert,
  assertEquals,
  assertRejects,
  assertStrictEquals,
} from "@std/assert";
import type { CapabilityFlags, ToolSpec } from "./types.ts";
import {
  applyPlanMode,
  createEhtPlanTool,
  EHT_PLAN_TOOL_NAME,
  NATIVE_PLAN_TOOL_NAMES,
  type PlanDecision,
} from "./plan_mode.ts";

function caps(overrides: Partial<CapabilityFlags> = {}): CapabilityFlags {
  return {
    supportsNativePlanMode: false,
    supportsMidSessionModelSwitch: false,
    supportsPerToolDisable: false,
    supportsCustomToolApi: false,
    supportsPermissionCallback: false,
    nativeSessionStoreVerified: false,
    ...overrides,
  };
}

function tool(name: string): ToolSpec {
  return {
    name,
    description: `tool ${name}`,
    inputSchema: { type: "object" },
    execute: async () => ({ ok: true }),
  };
}

Deno.test("NATIVE_PLAN_TOOL_NAMES maps known native plan tools per Provider", () => {
  assertEquals(NATIVE_PLAN_TOOL_NAMES.claude, ["ExitPlanMode"]);
  assertEquals(NATIVE_PLAN_TOOL_NAMES.mastra, ["submit_plan"]);
  for (
    const p of ["pi", "omp", "copilot", "kimi", "cursor", "cline"] as const
  ) {
    assertEquals(NATIVE_PLAN_TOOL_NAMES[p], []);
  }
});

Deno.test("claude full capability: native plan + write tools removed, eht_plan injected, enforced", () => {
  const ehtPlan = createEhtPlanTool(() => {});
  const tools = [
    tool("ExitPlanMode"),
    tool("Write"),
    tool("edit_file"),
    tool("Bash"),
    tool("str_replace_editor"),
    tool("read_file"),
    tool("Glob"),
  ];

  const result = applyPlanMode(
    tools,
    caps({ supportsNativePlanMode: true, supportsPerToolDisable: true }),
    "claude",
    true,
    ehtPlan,
  );

  assert(
    result.enforced,
    "Plan Mode must be enforced when per-tool disable works",
  );
  assertEquals(result.deniedTools, []);
  const names = result.tools.map((t) => t.name);
  for (
    const gone of [
      "ExitPlanMode",
      "Write",
      "edit_file",
      "Bash",
      "str_replace_editor",
    ]
  ) {
    assert(!names.includes(gone), `write/native tool ${gone} must be removed`);
  }
  for (const kept of ["read_file", "Glob"]) {
    assert(names.includes(kept), `read tool ${kept} must survive`);
  }
  assertEquals(names.filter((n) => n === EHT_PLAN_TOOL_NAME).length, 1);
  assert(
    result.tools.includes(ehtPlan),
    "the injected eht_plan instance must be present",
  );
});

Deno.test("mastra: native submit_plan removed with per-tool disable", () => {
  const tools = [tool("submit_plan"), tool("read_file"), tool("write_file")];
  const result = applyPlanMode(
    tools,
    caps({ supportsPerToolDisable: true }),
    "mastra",
    true,
    createEhtPlanTool(() => {}),
  );
  assert(result.enforced);
  const names = result.tools.map((t) => t.name);
  assert(!names.includes("submit_plan"));
  assert(!names.includes("write_file"));
  assert(names.includes("eht_plan"));
});

Deno.test("cline-like: no per-tool disable but permission callback → tools kept, write tools denied", () => {
  const tools = [
    tool("write_file"),
    tool("execute_command"),
    tool("read_file"),
  ];
  const result = applyPlanMode(
    tools,
    caps({ supportsPermissionCallback: true }),
    "cline",
    true,
    createEhtPlanTool(() => {}),
  );

  assert(result.enforced, "mechanical deny fallback still enforces Plan Mode");
  // Removal is impossible without per-tool disable: tools are kept, but the
  // permission-callback layer must mechanically deny the write-class names.
  assertEquals(
    result.tools.map((t) => t.name).sort(),
    [
      "eht_plan",
      "execute_command",
      "read_file",
      "write_file",
    ].sort(),
  );
  assertEquals(
    result.deniedTools.sort(),
    ["execute_command", "write_file"].sort(),
  );
});

Deno.test("claude fallback: native plan tool kept and denied with write tools, enforced", () => {
  const ehtPlan = createEhtPlanTool(() => {});
  const tools = [tool("ExitPlanMode"), tool("Write"), tool("read_file")];
  const result = applyPlanMode(
    tools,
    caps({ supportsPermissionCallback: true }),
    "claude",
    true,
    ehtPlan,
  );

  assert(result.enforced, "deny fallback still enforces Plan Mode");
  // A provider without per-tool disable cannot drop the native plan tool, so
  // it stays in the list — but it must be mechanically denied, otherwise the
  // undroppable ExitPlanMode would bypass the EHT plan gate.
  assertEquals(
    result.tools.map((t) => t.name).sort(),
    ["ExitPlanMode", "Write", "eht_plan", "read_file"].sort(),
  );
  assertEquals(
    result.deniedTools.sort(),
    ["ExitPlanMode", "Write"].sort(),
  );
});

Deno.test("write-class heuristic covers remove/rename/move/patch/replace/chmod/mkdir/upload", () => {
  const writeNames = [
    "remove_file",
    "rename",
    "move_file",
    "patch",
    "replace_text",
    "chmod",
    "mkdir",
    "upload_artifact",
  ];

  const disabled = applyPlanMode(
    writeNames.map(tool),
    caps({ supportsPerToolDisable: true }),
    "cline",
    true,
    createEhtPlanTool(() => {}),
  );
  const names = disabled.tools.map((t) => t.name);
  for (const n of writeNames) {
    assert(!names.includes(n), `write tool ${n} must be removed`);
  }

  const denied = applyPlanMode(
    writeNames.map(tool),
    caps({ supportsPermissionCallback: true }),
    "cline",
    true,
    createEhtPlanTool(() => {}),
  );
  for (const n of writeNames) {
    assert(denied.deniedTools.includes(n), `write tool ${n} must be denied`);
  }
});

Deno.test("deny callback receives every denied tool name in order", () => {
  const denied: string[] = [];
  const result = applyPlanMode(
    [
      tool("ExitPlanMode"),
      tool("Write"),
      tool("remove_file"),
      tool("read_file"),
    ],
    caps({ supportsPermissionCallback: true }),
    "claude",
    true,
    createEhtPlanTool(() => {}),
    (name) => denied.push(name),
  );

  // Native plan tool names first, then write-class names in tool-list order.
  assertEquals(denied, ["ExitPlanMode", "Write", "remove_file"]);
  assertEquals(result.deniedTools, denied);
});

Deno.test("pre-existing eht_plan is dropped; the injected instance is the only eht_plan", () => {
  const injected = createEhtPlanTool(() => {});
  const preExisting = tool(EHT_PLAN_TOOL_NAME);
  const input = [preExisting, tool("read_file")];

  const branches: Partial<CapabilityFlags>[] = [
    { supportsPerToolDisable: true },
    { supportsPermissionCallback: true },
  ];
  for (const overrides of branches) {
    const result = applyPlanMode(
      input,
      caps(overrides),
      "cline",
      true,
      injected,
    );
    const ehtPlans = result.tools.filter((t) => t.name === EHT_PLAN_TOOL_NAME);
    assertEquals(ehtPlans.length, 1, "exactly one eht_plan must remain");
    assertStrictEquals(
      ehtPlans[0],
      injected,
      "the injected instance must be the surviving eht_plan",
    );
  }
});

Deno.test("eht_plan execute rejects non-string options and missing/non-string title without firing onDecision", async () => {
  const decisions: PlanDecision[] = [];
  const t = createEhtPlanTool((d) => decisions.push(d));
  const base = {
    html: "<p>plan</p>",
    options: ["a", "b", "c", "d", "e"],
    choice: 1,
  };

  // options must be exactly 5 strings — numeric labels are rejected
  await assertRejects(() => t.execute({ ...base, options: [1, 2, 3, 4, 5] }));
  // title is required
  await assertRejects(() => t.execute({ ...base }));
  // title must be a string
  await assertRejects(() => t.execute({ ...base, title: 42 }));

  assertEquals(
    decisions.length,
    0,
    "onDecision must not fire for rejected input",
  );
});

Deno.test("no-caps provider: Plan Mode not offered, tool list untouched, not enforced", () => {
  const tools = [tool("ExitPlanMode"), tool("write_file"), tool("read_file")];
  const result = applyPlanMode(
    tools,
    caps(),
    "claude",
    true,
    createEhtPlanTool(() => {}),
  );

  assertEquals(result.enforced, false);
  assertEquals(result.deniedTools, []);
  assertEquals(result.tools, tools, "tool list must be left untouched");
});

Deno.test("inactive: passthrough without removal, denial or enforcement", () => {
  const tools = [tool("ExitPlanMode"), tool("Write"), tool("read_file")];
  const result = applyPlanMode(
    tools,
    caps({ supportsPerToolDisable: true }),
    "claude",
    false,
    createEhtPlanTool(() => {}),
  );

  assertEquals(result.enforced, false);
  assertEquals(result.deniedTools, []);
  assertEquals(result.tools, tools);
});

Deno.test("eht_plan inputSchema requires title, html, options and choice", () => {
  const t = createEhtPlanTool(() => {});
  assertEquals(t.name, EHT_PLAN_TOOL_NAME);
  const schema = t.inputSchema as { required?: string[] };
  for (const field of ["title", "html", "options", "choice"]) {
    assert(
      schema.required?.includes(field),
      `inputSchema must require ${field}`,
    );
  }
});

Deno.test("eht_plan execute rejects choice outside 1..5 and malformed input", async () => {
  const decisions: PlanDecision[] = [];
  const t = createEhtPlanTool((d) => decisions.push(d));
  const base = {
    title: "T",
    html: "<p>plan</p>",
    options: ["a", "b", "c", "d", "e"],
  };

  await assertRejects(() => t.execute({ ...base, choice: 0 }));
  await assertRejects(() => t.execute({ ...base, choice: 6 }));
  await assertRejects(() => t.execute({ ...base, choice: 1.5 }));
  await assertRejects(() => t.execute({ ...base, choice: "1" }));
  await assertRejects(() => t.execute({ ...base }));
  await assertRejects(() =>
    t.execute({
      title: "T",
      html: "<p>plan</p>",
      options: ["a", "b", "c", "d"],
      choice: 1,
    })
  );
  await assertRejects(() =>
    t.execute({
      title: "T",
      html: "<p>plan</p>",
      options: ["a", "b", "c", "d", "e", "f"],
      choice: 1,
    })
  );
  await assertRejects(() =>
    t.execute({
      title: "T",
      html: 42,
      options: ["a", "b", "c", "d", "e"],
      choice: 1,
    })
  );
  assertEquals(
    decisions.length,
    0,
    "onDecision must not fire for rejected input",
  );
});

Deno.test("eht_plan execute reports the chosen option index and label", async () => {
  const decisions: PlanDecision[] = [];
  const t = createEhtPlanTool((d) => decisions.push(d));

  const result = await t.execute({
    title: "Migration plan",
    html: "<h1>Migration</h1>",
    options: ["Refactor", "Rewrite", "Defer", "Split", "Cancel"],
    choice: 3,
  });

  assertEquals(decisions, [{ choice: 3, label: "Defer" }]);
  assertEquals(result, { ok: true, choice: 3, label: "Defer" });
});
