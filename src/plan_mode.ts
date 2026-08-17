// ADR-0004: Plan Mode — replace each Provider's native plan-presentation tool
// (ExitPlanMode / submit_plan) with EHT's own plan tool and force the plan
// phase by removing write-class tools from the tool allowlist. Providers that
// cannot disable individual tools fall back to a mechanical deny via the
// permission callback; when neither is possible, Plan Mode is simply not
// offered on that Provider.
//
// Vocabulary follows CONTEXT.md: Provider, Adapter, ToolSpec, Capability
// Flags, Plan Mode.
import type { CapabilityFlags, ProviderId, ToolSpec } from "./types.ts";

/**
 * Native plan-presentation tools per Provider (ADR-0004). These are always
 * replaced by the EHT plan tool when Plan Mode is active; Providers without a
 * known native equivalent map to an empty list.
 */
export const NATIVE_PLAN_TOOL_NAMES: Readonly<
  Record<ProviderId, readonly string[]>
> = {
  claude: ["ExitPlanMode"],
  mastra: ["submit_plan"],
  pi: [],
  omp: [],
  copilot: [],
  kimi: [],
  cursor: [],
  cline: [],
};

/** The EHT plan tool name (ADR-0004), uniform across Providers. */
export const EHT_PLAN_TOOL_NAME = "eht_plan";

/** A decision made through the EHT plan tool: 1-based option index + label. */
export interface PlanDecision {
  choice: number;
  label: string;
}

/**
 * Build the EHT plan tool. inputSchema requires `title` (string), `html`
 * (the plan rendered as HTML), `options` (exactly 5 strings) and `choice`
 * (integer 1..5). execute validates the input, then calls `onDecision` with
 * the chosen option index and label; invalid input rejects without firing
 * `onDecision`.
 */
export function createEhtPlanTool(
  onDecision: (choice: PlanDecision) => void,
): ToolSpec {
  return {
    name: EHT_PLAN_TOOL_NAME,
    description:
      "Present the plan for approval: rendered HTML plus exactly 5 choices. " +
      "Choose one option (1..5) to commit to it.",
    inputSchema: {
      type: "object",
      properties: {
        title: { type: "string", description: "Short plan title." },
        html: {
          type: "string",
          description: "The plan rendered as HTML.",
        },
        options: {
          type: "array",
          items: { type: "string" },
          minItems: 5,
          maxItems: 5,
          description: "Exactly 5 choice labels.",
        },
        choice: {
          type: "integer",
          minimum: 1,
          maximum: 5,
          description: "1-based index of the chosen option.",
        },
      },
      required: ["title", "html", "options", "choice"],
    },
    execute: async (input: unknown): Promise<unknown> => {
      const value = (input ?? {}) as Record<string, unknown>;
      const { title, html, options, choice } = value;

      if (typeof title !== "string" || typeof html !== "string") {
        throw new Error("eht_plan: title and html must be strings");
      }
      if (
        !Array.isArray(options) || options.length !== 5 ||
        !options.every((o) => typeof o === "string")
      ) {
        throw new Error("eht_plan: options must be exactly 5 strings");
      }
      if (
        typeof choice !== "number" || !Number.isInteger(choice) ||
        choice < 1 || choice > 5
      ) {
        throw new Error("eht_plan: choice must be an integer in 1..5");
      }

      const label = (options as string[])[choice - 1];
      onDecision({ choice, label });
      return { ok: true, choice, label };
    },
  };
}

/** Result of {@link applyPlanMode}. */
export interface ApplyPlanModeResult {
  tools: ToolSpec[];
  /** Tool names to mechanically deny when they cannot be removed (native plan tools + write-class tools). */
  deniedTools: string[];
  /** True when Plan Mode forcing is active on this Provider. */
  enforced: boolean;
}

/**
 * Write-class tool names matched (case-insensitively) while Plan Mode is
 * active: any tool whose name contains one of these markers is removed from
 * the allowlist or mechanically denied.
 */
// ponytail: name heuristic — misses novel write-tool names; adapters should
// mark write-class tools explicitly when a capability bit lands.
const WRITE_TOOL_RE =
  /write|edit|create|delete|bash|shell|exec|apply_patch|str_replace|insert|remove|rename|move|patch|replace|chmod|mkdir|upload/i;

/**
 * ADR-0004 applyPlanMode — the caller passes the EHT plan tool instance
 * (`ehtPlanTool`, typically from {@link createEhtPlanTool}) so decisions flow
 * through the caller's wiring.
 *
 * - `active` is false → passthrough: tools untouched, nothing denied, not
 *   enforced.
 * - `supportsPerToolDisable` → native plan tools and write-class tools are
 *   removed from the allowlist, the EHT plan tool is injected, enforced.
 * - Otherwise `supportsPermissionCallback` → removal is impossible, so all
 *   tools are kept (including the native plan tool) but native plan tool
 *   names AND write-class tool names are returned in `deniedTools` for a
 *   mechanical deny at the permission-callback layer; the EHT plan tool is
 *   injected, enforced. `deny`, when passed, is invoked for each denied name.
 * - Neither → Plan Mode is not offered on this Provider: the tool list is
 *   left untouched and `enforced` is false.
 */
export function applyPlanMode(
  tools: ToolSpec[],
  caps: CapabilityFlags,
  provider: ProviderId,
  active: boolean,
  ehtPlanTool: ToolSpec,
  deny?: (toolName: string) => void,
): ApplyPlanModeResult {
  if (!active) {
    return { tools, deniedTools: [], enforced: false };
  }

  const nativeNames = NATIVE_PLAN_TOOL_NAMES[provider];
  const isNativePlanTool = (t: ToolSpec) => nativeNames.includes(t.name);
  const isWriteTool = (t: ToolSpec) => WRITE_TOOL_RE.test(t.name);
  const isEhtPlan = (t: ToolSpec) => t.name === EHT_PLAN_TOOL_NAME;

  // Drop any pre-existing eht_plan so the injected instance is the only one.
  const withoutEhtPlan = tools.filter((t) => !isEhtPlan(t));

  if (caps.supportsPerToolDisable) {
    const kept = withoutEhtPlan.filter((t) =>
      !isNativePlanTool(t) && !isWriteTool(t)
    );
    return {
      tools: [...kept, ehtPlanTool],
      deniedTools: [],
      enforced: true,
    };
  }

  if (caps.supportsPermissionCallback) {
    // Removal is impossible: keep every tool, deny the native plan tools and
    // write-class tools mechanically at the permission-callback layer.
    const deniedTools = [
      ...withoutEhtPlan.filter(isNativePlanTool).map((t) => t.name),
      ...withoutEhtPlan.filter(isWriteTool).map((t) => t.name),
    ];
    for (const name of deniedTools) deny?.(name);
    return {
      tools: [...withoutEhtPlan, ehtPlanTool],
      deniedTools,
      enforced: true,
    };
  }

  // Plan Mode is not offered on this Provider: neither removal nor a deny
  // fallback is possible, so the list is left untouched.
  return { tools, deniedTools: [], enforced: false };
}
