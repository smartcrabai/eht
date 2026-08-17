/**
 * Session/Workspace domain services (CONTEXT.md).
 *
 * - ADR-0001 (native session passthrough): resume hands the stored Session to
 *   the Adapter's native resume verbatim. EHT never parses a Provider's native
 *   store (jsonl/SQLite/agentId) and never converts formats. The only thing
 *   EHT writes per workspace is its OWN index — pointers to native refs, never
 *   session content.
 * - ADR-0002 (session bound to its Provider for life): every Session object
 *   this module hands out is frozen, and there is no API to rebind a Session
 *   to another Provider. Cross-provider handoff is a separate
 *   new-session-plus-summary feature, out of scope here.
 */
import { isAbsolute, join, resolve } from "@std/path";
import { PROVIDER_IDS, SESSION_STATUSES } from "./types.ts";
import type {
  Adapter,
  ProviderId,
  Session,
  SessionStatus,
  Workspace,
} from "./types.ts";

/**
 * ADR-0001 caveat: Providers whose native shared-store is unverified
 * (cursor/cline/mastra/pi/omp per CapabilityFlags.nativeSessionStoreVerified
 * = false) cannot be resumed until checked on a real machine.
 */
export class UnverifiedStoreError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "UnverifiedStoreError";
  }
}

/**
 * Structural check for index entries written back by #persistIndex — narrows
 * parsed JSON into a Session shape before it reaches the store.
 */
function isSessionRecord(value: unknown): value is Session {
  if (typeof value !== "object" || value === null) return false;
  if (!("id" in value) || typeof value.id !== "string") return false;
  if (
    !("provider" in value) ||
    typeof value.provider !== "string" ||
    !(PROVIDER_IDS as readonly string[]).includes(value.provider)
  ) {
    return false;
  }
  if (
    !("status" in value) ||
    typeof value.status !== "string" ||
    !(SESSION_STATUSES as readonly string[]).includes(value.status)
  ) {
    return false;
  }
  if (!("nativeRef" in value) || typeof value.nativeRef !== "string") {
    return false;
  }
  if (!("createdAt" in value) || typeof value.createdAt !== "string") {
    return false;
  }
  if (
    !("workspace" in value) ||
    typeof value.workspace !== "object" ||
    value.workspace === null
  ) {
    return false;
  }
  return "path" in value.workspace && typeof value.workspace.path === "string";
}

/** Workspaces EHT has open, keyed by normalized absolute path (CONTEXT.md). */
export class WorkspaceStore {
  readonly #workspaces = new Map<string, Workspace>();

  /** Open (or return the already-open) Workspace for an absolute path. */
  open(path: string): Workspace {
    if (!isAbsolute(path)) {
      throw new Error(`Workspace path must be absolute, got: "${path}"`);
    }
    const key = resolve(path);
    let workspace = this.#workspaces.get(key);
    if (!workspace) {
      workspace = Object.freeze({ path: key });
      this.#workspaces.set(key, workspace);
    }
    return workspace;
  }

  /** The opened Workspace for an absolute path, or undefined. */
  get(path: string): Workspace | undefined {
    if (!isAbsolute(path)) return undefined;
    return this.#workspaces.get(resolve(path));
  }
}

/**
 * Sessions across workspaces. Status lives in-memory plus an on-disk index
 * at `<workspace>/.eht/sessions.json` so a restart rehydrates the sidebar;
 * the native store stays the single source of truth (ADR-0001).
 */
export class SessionStore {
  /** Status advances replace the entry with a fresh frozen Session. */
  readonly #sessions = new Map<string, Session>();

  /**
   * Create a Session bound for life to `provider` (ADR-0002). The returned
   * object is frozen; the only way a Session ever changes is setStatus
   * replacing the stored entry. There is no rebind API.
   */
  create(
    provider: ProviderId,
    workspace: Workspace,
    nativeRef: string,
  ): Session {
    const session: Session = Object.freeze({
      id: crypto.randomUUID(),
      provider,
      workspace,
      status: "idle",
      nativeRef,
      createdAt: new Date().toISOString(),
    });
    this.#sessions.set(session.id, session);
    this.#persistIndex(session.workspace);
    return session;
  }

  /** Current Session (sidebar state source), or undefined for unknown ids. */
  get(sessionId: string): Session | undefined {
    return this.#sessions.get(sessionId);
  }

  /** All known Sessions across workspaces (sidebar listing). */
  list(): Session[] {
    return [...this.#sessions.values()];
  }

  /**
   * ADR-0001 passthrough: validates the stored Session's provider against
   * the Adapter (ADR-0002), then delegates to `adapter.resume(session)` with
   * the exact stored object — no format conversion anywhere, EHT never parses
   * native stores (jsonl/SQLite/agentId).
   */
  async resume(sessionId: string, adapter: Adapter): Promise<void> {
    const session = this.#require(sessionId);
    if (session.provider !== adapter.provider) {
      throw new Error(
        `Session "${sessionId}" is bound to provider "${session.provider}" ` +
          `(ADR-0002) and cannot be resumed via the "${adapter.provider}" adapter`,
      );
    }
    if (!adapter.capabilities.nativeSessionStoreVerified) {
      throw new UnverifiedStoreError(
        `Native session store for provider "${adapter.provider}" is unverified — ` +
          "実機検証が必要 before resume is supported (ADR-0001)",
      );
    }
    await adapter.resume(session);
  }

  /** Advance a Session's sidebar status (CONTEXT.md Session Status). */
  setStatus(sessionId: string, status: SessionStatus): Session {
    const session = this.#require(sessionId);
    const next: Session = Object.freeze({ ...session, status });
    this.#sessions.set(sessionId, next);
    this.#persistIndex(next.workspace);
    return next;
  }

  /**
   * Rehydrate a workspace's sessions from EHT's own index file
   * (`<workspace>/.eht/sessions.json`). Returns the loaded Sessions; a
   * workspace with no index yet yields [].
   */
  load(workspace: Workspace): Session[] {
    const file = join(workspace.path, ".eht", "sessions.json");
    let raw: string;
    try {
      raw = Deno.readTextFileSync(file);
    } catch (err) {
      if (err instanceof Deno.errors.NotFound) return [];
      throw err;
    }
    let entries: unknown;
    try {
      entries = JSON.parse(raw);
    } catch {
      throw new Error(`Corrupt session index: ${file}`);
    }
    if (!Array.isArray(entries)) {
      throw new Error(`Corrupt session index: ${file}`);
    }
    const loaded: Session[] = [];
    const expectedPath = resolve(workspace.path);
    for (const entry of entries) {
      if (!isSessionRecord(entry)) {
        throw new Error(`Corrupt session index: ${file}`);
      }
      // Entries must belong to this workspace: a crafted index pointing
      // elsewhere (relative ../ or a foreign absolute path) would make
      // #persistIndex write outside the workspace on the next status change.
      if (
        !isAbsolute(entry.workspace.path) ||
        resolve(entry.workspace.path) !== expectedPath
      ) {
        throw new Error(`Corrupt session index: ${file}`);
      }
      const session: Session = Object.freeze({ ...entry });
      this.#sessions.set(session.id, session);
      loaded.push(session);
    }
    return loaded;
  }

  #require(sessionId: string): Session {
    const session = this.#sessions.get(sessionId);
    if (!session) throw new Error(`Unknown session: ${sessionId}`);
    return session;
  }

  /**
   * Write EHT's own index for the workspace: pointers to native refs only
   * (id/provider/status/nativeRef), never session content — ADR-0001 intact.
   * Written on create and on every status change so `load` rehydrates the
   * full workspace.
   */
  #persistIndex(workspace: Workspace): void {
    const file = join(workspace.path, ".eht", "sessions.json");
    Deno.mkdirSync(join(workspace.path, ".eht"), { recursive: true });
    const entries = [...this.#sessions.values()]
      .filter((s) => s.workspace.path === workspace.path)
      .map((s) => ({
        id: s.id,
        provider: s.provider,
        workspace: { path: s.workspace.path },
        status: s.status,
        nativeRef: s.nativeRef,
        createdAt: s.createdAt,
      }));
    // Atomic: a torn write would make load() fail on "Corrupt session index"
    // forever, so write a temp file and rename over the target.
    Deno.writeTextFileSync(`${file}.tmp`, JSON.stringify(entries, null, 2));
    Deno.renameSync(`${file}.tmp`, file);
  }
}
