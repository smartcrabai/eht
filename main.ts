import type {
  VisibilityCategory,
  VisibilityMode,
  VisibilitySettings,
} from "./src/types.ts";
import { SessionStore, WorkspaceStore } from "./src/session.ts";
import { StreamServer } from "./src/ws_stream.ts";

/**
 * Dependencies injected into the shell so every binding stays testable
 * without a webview (ADR-0003: shell is thin, logic lives in modules).
 */
export interface ShellDeps {
  sessions: Pick<SessionStore, "list">;
  workspaces: Pick<WorkspaceStore, "open">;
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

/**
 * ADR-0003: the Deno Desktop shell. Pure function returning the window
 * title and the binding map exposed to the webview as `bindings.<name>()`.
 */
export function buildShell(deps: ShellDeps): {
  title: string;
  bindings: Record<string, (...args: unknown[]) => unknown>;
} {
  return {
    title: "EHT",
    bindings: {
      /** Sidebar session list (CONTEXT.md: Session / Session Status). */
      listSessions: () =>
        deps.sessions.list().map((s) => ({
          id: s.id,
          provider: s.provider,
          status: s.status,
        })),

      /** Opens a Workspace folder (CONTEXT.md); rejects non-absolute paths. */
      openWorkspace: (path: unknown) => {
        if (typeof path !== "string") {
          throw new TypeError("openWorkspace: path must be a string");
        }
        const workspace = deps.workspaces.open(path);
        return { ok: true, path: workspace.path };
      },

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
  const stream = new StreamServer();
  const { port, token } = await stream.start();
  const shell = buildShell({
    sessions,
    workspaces: new WorkspaceStore(),
    visibility: {
      toolCall: "rolling",
      userOutput: "rolling",
      thought: "hidden",
      rollingMaxLines: 50,
    },
    stream: () => ({ port, token }),
  });
  // Deno Desktop's BrowserWindow is experimental and not part of the stable
  // Deno types yet; the cast keeps this module type-checkable on its own.
  const desktop = Deno as unknown as {
    BrowserWindow: new (options: {
      url: string;
      bindings: Record<string, (...args: unknown[]) => unknown>;
    }) => unknown;
  };
  const html =
    "<!doctype html><title>EHT</title><h1>EHT</h1><script>console.log(bindings)</script>";
  new desktop.BrowserWindow({
    url: `data:text/html,${encodeURIComponent(html)}`,
    bindings: shell.bindings,
  });
}
