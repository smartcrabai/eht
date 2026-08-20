import { fromFileUrl } from "@std/path";
import { runDesktopE2e } from "./scripts/desktop_e2e.ts";
import { EhtApp } from "./src/app.ts";
import { MAGIC_WORDS } from "./src/domain/magic_words.ts";
import { SessionStore, WorkspaceStore } from "./src/session.ts";
import { UiServer } from "./src/ui_server.ts";
import type {
  ProviderId,
  Session,
  VisibilityCategory,
  VisibilityMode,
  VisibilitySettings,
} from "./src/types.ts";
import { PROVIDER_IDS } from "./src/types.ts";

/**
 * Dependencies injected into the shell so every binding stays testable
 * without a webview (ADR-0003: shell is thin, logic lives in modules).
 * Structural subset of EhtApp — the orchestrator owns the real behavior.
 */
export interface ShellDeps {
  app: Pick<
    EhtApp,
    | "listProviders"
    | "listWorkspaces"
    | "openWorkspace"
    | "listSessions"
    | "createSession"
    | "resumeSession"
    | "sendPrompt"
    | "interrupt"
    | "setPlanMode"
    | "setModel"
    | "answerQuestion"
  >;
  /** Live Visibility Mode state; setVisibility mutates it (CONTEXT.md). */
  visibility: VisibilitySettings;
  /** ADR-0006 stream coordinates for the webview (ephemeral port + token). */
  stream: () => { port: number; token: string };
}

const VISIBILITY_CATEGORIES: readonly VisibilityCategory[] = [
  "toolCall",
  "userOutput",
  "thought",
];
const VISIBILITY_MODES: readonly VisibilityMode[] = [
  "hidden",
  "rolling",
  "full",
];

function requireStringArg(name: string, value: unknown): string {
  if (typeof value !== "string" || value === "") {
    throw new TypeError(`${name}: argument must be a non-empty string`);
  }
  return value;
}

/** Sidebar/UI shape of one Session (flattened workspace, native ref kept). */
function sessionView(s: Session) {
  return {
    id: s.id,
    provider: s.provider,
    status: s.status,
    nativeRef: s.nativeRef,
    createdAt: s.createdAt,
    workspace: { path: s.workspace.path },
  };
}

/**
 * ADR-0003: the Deno Desktop shell. Pure function returning the window
 * title and the binding map exposed to the webview as `bindings.<name>()`.
 */
export function buildShell(deps: ShellDeps): {
  title: string;
  bindings: Record<string, (...args: unknown[]) => unknown>;
} {
  const { app } = deps;
  return {
    title: "EHT",
    bindings: {
      /** Provider picker: capabilities null until the first host starts. */
      listProviders: () => app.listProviders(),

      listWorkspaces: () => app.listWorkspaces(),

      /** Opens a Workspace folder (CONTEXT.md); rejects non-absolute paths. */
      openWorkspace: (path: unknown) =>
        app.openWorkspace(requireStringArg("openWorkspace", path)),

      /** Sidebar session list (CONTEXT.md: Session / Session Status). */
      listSessions: () => app.listSessions().map(sessionView),

      /** ADR-0002: the Session is bound to this Provider for life. */
      createSession: (provider: unknown, workspacePath: unknown) => {
        const p = requireStringArg("createSession provider", provider);
        if (!(PROVIDER_IDS as readonly string[]).includes(p)) {
          throw new TypeError(`createSession: unknown provider "${p}"`);
        }
        return app.createSession(
          p as ProviderId, // membership checked above
          requireStringArg("createSession workspacePath", workspacePath),
        );
      },

      /** ADR-0001: native passthrough resume. */
      resumeSession: (sessionId: unknown) =>
        app.resumeSession(requireStringArg("resumeSession", sessionId)),

      /** Fire-and-forget; the turn streams over the WebSocket. */
      sendPrompt: (sessionId: unknown, text: unknown) =>
        app.sendPrompt(
          requireStringArg("sendPrompt sessionId", sessionId),
          requireStringArg("sendPrompt text", text),
        ),

      interrupt: (sessionId: unknown) =>
        app.interrupt(requireStringArg("interrupt", sessionId)),

      /** ADR-0004: enforced=false means Plan Mode is not offered. */
      setPlanMode: (sessionId: unknown, active: unknown) => {
        if (typeof active !== "boolean") {
          throw new TypeError("setPlanMode: active must be a boolean");
        }
        return app.setPlanMode(
          requireStringArg("setPlanMode sessionId", sessionId),
          active,
        );
      },

      setModel: (sessionId: unknown, model: unknown) =>
        app.setModel(
          requireStringArg("setModel sessionId", sessionId),
          requireStringArg("setModel model", model),
        ),

      /** Answers a pending eht_question modal in the UI. */
      answerQuestion: (requestId: unknown, answer: unknown) =>
        app.answerQuestion(
          requireStringArg("answerQuestion requestId", requestId),
          requireStringArg("answerQuestion answer", answer),
        ),

      /** CONTEXT.md: Magic Words — hardcoded, not configurable. */
      magicWords: () => MAGIC_WORDS,

      getVisibility: () => ({ ...deps.visibility }),

      /**
       * CONTEXT.md: Visibility Mode per output category. Validates against
       * the Visibility Mode / Visibility Category unions, then mutates the
       * shared settings the UI rendering path reads.
       */
      setVisibility: (category: unknown, mode: unknown) => {
        if (!(VISIBILITY_CATEGORIES as readonly unknown[]).includes(category)) {
          throw new TypeError(
            `setVisibility: invalid category ${JSON.stringify(category)}`,
          );
        }
        if (!(VISIBILITY_MODES as readonly unknown[]).includes(mode)) {
          throw new TypeError(
            `setVisibility: invalid mode ${JSON.stringify(mode)}`,
          );
        }
        deps.visibility[category as VisibilityCategory] =
          mode as VisibilityMode; // unions validated above
        return { ok: true };
      },

      /** ADR-0006: where the webview opens its streaming WebSocket. */
      streamInfo: () => deps.stream(),
    },
  };
}

/** True when the Deno Desktop webview API is present (typeof check, no throw). */
export function isDenoDesktopAvailable(): boolean {
  return typeof (Deno as { BrowserWindow?: unknown }).BrowserWindow !==
    "undefined";
}

if (import.meta.main) {
  if (!isDenoDesktopAvailable()) {
    console.log(
      "EHT: the webview shell requires Deno Desktop (experimental); exiting.",
    );
    Deno.exit(0);
  }

  const sessions = new SessionStore();
  const workspaces = new WorkspaceStore();
  const ui = new UiServer();

  // The tool bridge URL is known only after UiServer starts; EhtApp reads
  // it lazily per createSession (ADR-0007). UiServer also owns the
  // authenticated WebSocket stream because Deno Desktop reserves one
  // Deno.serve() listener for the webview.
  let bridgeInfo: { url: string; token: string } | null = null;
  const app = new EhtApp({
    sessions,
    workspaces,
    stream: ui,
    bridge: () => bridgeInfo,
    mcpServerModule: fromFileUrl(
      new URL("./src/tools/mcp_stdio.ts", import.meta.url),
    ),
  });

  const { port, token } = await ui.start((call) => app.executeTool(call), {
    // A webview reload drops pending question modals; re-broadcast them.
    onStreamConnect: () => app.streamReconnected(),
  });
  bridgeInfo = { url: `http://127.0.0.1:${port}/tool`, token };

  const shell = buildShell({
    app,
    visibility: {
      toolCall: "rolling",
      userOutput: "rolling",
      thought: "hidden",
      rollingMaxLines: 50,
    },
    stream: () => ({ port, token }),
  });

  let shuttingDown = false;
  const shutdown = () => {
    if (shuttingDown) return;
    shuttingDown = true;
    void app.shutdown()
      .then(() => ui.close())
      .then(() => Deno.exit(0));
  };
  Deno.addSignalListener("SIGINT", shutdown);
  Deno.addSignalListener("SIGTERM", shutdown);

  // The first BrowserWindow adopts Deno Desktop's startup window. Bindings
  // are registered with win.bind(); constructor `{ bindings: ... }` is not a
  // Deno Desktop API.
  const desktop = Deno as unknown as {
    BrowserWindow: new (options: { title: string }) => {
      bind(
        name: string,
        handler: (...args: unknown[]) => unknown,
      ): void;
      executeJs(script: string): Promise<unknown>;
      addEventListener(type: "close", listener: () => void): void;
    };
  };
  const win = new desktop.BrowserWindow({ title: "EHT" });
  for (const [name, handler] of Object.entries(shell.bindings)) {
    win.bind(name, handler);
  }
  win.addEventListener("close", shutdown);
  if (Deno.args.includes("--e2e")) {
    let exitCode = 0;
    try {
      await runDesktopE2e(win);
      console.log("desktop e2e passed");
    } catch (error) {
      console.error("desktop e2e failed:", error);
      exitCode = 1;
    }
    await app.shutdown();
    await ui.close();
    Deno.exit(exitCode);
  }
}
