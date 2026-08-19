/**
 * EHT shared domain types — the single contract every module codes against.
 * Vocabulary follows CONTEXT.md. Do not fork these types; extend them here.
 */

/** CONTEXT.md: Provider — external coding-agent SDK/CLI EHT drives. */
export const PROVIDER_IDS = [
  "claude",
  "pi",
  "omp",
  "copilot",
  "kimi",
  "mastra",
  "cursor",
  "cline",
] as const;
export type ProviderId = typeof PROVIDER_IDS[number];

/** CONTEXT.md: Session Status shown in the sidebar. */
export const SESSION_STATUSES = [
  "running",
  "waitingForInput",
  "idle",
  "error",
] as const;
export type SessionStatus = typeof SESSION_STATUSES[number];

/**
 * CONTEXT.md: Capability Flags — declared by an Adapter; EHT UI and Plan
 * Mode logic branch on these. ADR-0004/0006/0007 require custom-tool API,
 * per-tool disable and permission-callback capability bits.
 */
export interface CapabilityFlags {
  /** Provider has a native plan-presentation tool (ExitPlanMode etc.). */
  supportsNativePlanMode: boolean;
  /** Model can be switched mid-session. */
  supportsMidSessionModelSwitch: boolean;
  /** Individual tools can be removed from the tool allowlist. */
  supportsPerToolDisable: boolean;
  /** Provider accepts in-process custom tool registration (factory fn). */
  supportsCustomToolApi: boolean;
  /** Provider exposes a permission callback we can deny from (ADR-0004 fallback). */
  supportsPermissionCallback: boolean;
  /** Native session store location/shape verified on real machine (ADR-0001). */
  nativeSessionStoreVerified: boolean;
}

/**
 * CONTEXT.md: ToolSpec — provider-neutral tool definition. Adapters convert
 * this into each provider's custom-tool registration form.
 */
export interface ToolSpec {
  name: string;
  description: string;
  /** JSON Schema object for the tool input. */
  inputSchema: Record<string, unknown>;
  /** May block for minutes (question tool); see ADR-0007 timeout note. */
  execute: (input: unknown) => Promise<unknown>;
}

/**
 * CONTEXT.md: Adapter — adapts one Provider to EHT's core interface;
 * converts ToolSpec to the provider's registration form and declares
 * Capability Flags. Runs inside an Adapter Host (ADR-0006).
 */
export interface Adapter {
  readonly provider: ProviderId;
  readonly capabilities: CapabilityFlags;
  /** Register a custom tool natively; null when unsupported (use MCP, ADR-0007). */
  registerTool?: (spec: ToolSpec) => unknown;
  /** Permission callback deny hook; null when unsupported. */
  denyTool?: (toolName: string) => void;
  /** Resume a session natively from its on-disk store (ADR-0001 passthrough). */
  resume: (session: Session) => Promise<void>;
}

/** CONTEXT.md: Workspace — project folder opened in EHT; cwd for calls. */
export interface Workspace {
  /** Absolute path; also where Provider-native session stores land. */
  path: string;
}

/**
 * CONTEXT.md: Session — one conversation thread, bound for life to the
 * Provider chosen at creation (ADR-0002), persisted in the Provider's
 * native on-disk format (ADR-0001).
 */
export interface Session {
  id: string;
  provider: ProviderId;
  workspace: Workspace;
  status: SessionStatus;
  /** Provider-native store reference (jsonl path, db id, agentId…). */
  nativeRef: string;
  createdAt: string; // ISO 8601
}

/** CONTEXT.md: Grid Block — one content region for the HTML tool. */
export interface GridBlock {
  /** 0-indexed, top-left origin. */
  row: number;
  col: number;
  colSpan: number;
  rowSpan: number;
  contentType: "html" | "markdown" | "text" | "image";
  content: string;
}

/** CONTEXT.md: Visibility Mode per output category. */
export type VisibilityMode = "hidden" | "rolling" | "full";

/** CONTEXT.md: the three independently-controlled output categories. */
export type VisibilityCategory = "toolCall" | "userOutput" | "thought";

export interface VisibilitySettings {
  toolCall: VisibilityMode;
  userOutput: VisibilityMode;
  thought: VisibilityMode;
  /** Rolling mode folds output past this many lines (expandable). */
  rollingMaxLines: number;
}

/**
 * ADR-0006: NDJSON-RPC message shapes between main process and Adapter Host.
 * JSON-RPC 2.0 allows string request ids (MCP clients use them), so ids are
 * `number | string` on the wire; this codebase only ever SENDS numeric ids.
 */
export type RpcId = number | string;
export type RpcRequest = { id: RpcId; method: string; params?: unknown };
export type RpcResult = { id: RpcId; result: unknown };
export type RpcError = {
  id: RpcId;
  error: { code: number; message: string };
};
export type RpcNotification = { method: string; params?: unknown };
export type RpcMessage = RpcRequest | RpcResult | RpcError | RpcNotification;

/** ADR-0009: Claude adapter authentication method. */
export type ClaudeAuthMethod = "apiKey" | "subscriptionOAuth";
