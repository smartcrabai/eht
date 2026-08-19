import type { ProviderId } from "./types.ts";
import { NdjsonRpcPeer } from "./rpc.ts";

/** ADR-0006: options for spawning one Adapter Host child process. */
export interface AdapterHostOptions {
  /** CONTEXT.md: Provider this host adapts; the adapter process is bound to it for life. */
  provider: ProviderId;
  /** Path to the adapter entry module (run as `deno run -A <module>`). */
  adapterModule: string;
  /** Extra args appended after the module path. */
  args?: string[];
  /**
   * Child runtime. Defaults to "deno". "bun" is used for Oh My Pi, whose
   * published package requires Bun and its native addon; "node" remains the
   * escape hatch for SDKs that fail under Deno node-compat (ADR-0006).
   */
  runtime?: "deno" | "node" | "bun";
}

/** Raised when the Adapter Host child exits unexpectedly or is not running. */
export class AdapterHostError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "AdapterHostError";
  }
}

/** stop() waits this long for the "die" notification to exit the child. */
const GRACEFUL_DIE_MS = 5_000;
/** stop() waits this long for SIGTERM before escalating to SIGKILL. */
const SIGTERM_MS = 2_000;

/**
 * ADR-0006: owns one Adapter Host child process and its NDJSON-RPC channel.
 *
 * Crash isolation: an unexpected child exit rejects in-flight `call()`s with
 * AdapterHostError and fires `onCrash` handlers; the main process keeps
 * running (rationale 2 — a provider SDK crash must not take down the app).
 */
export class AdapterHost {
  private readonly options: AdapterHostOptions;
  private child: Deno.ChildProcess | null = null;
  private peer: NdjsonRpcPeer | null = null;
  // Retained for the child's lifetime: an unreferenced stdin writer is
  // GC-collected, which closes the pipe and kills the adapter with a
  // clean-but-fake "crash" (exit 0).
  private stdinWriter: WritableStreamDefaultWriter<Uint8Array> | null = null;
  private crashed = false;
  private stopping = false;
  private readonly encoder = new TextEncoder();
  private readonly eventHandlers = new Map<
    string,
    Set<(params: unknown) => void>
  >();
  private readonly registeredMethods = new Set<string>();
  private readonly requestHandlers = new Map<
    string,
    (params: unknown) => unknown
  >();
  private readonly crashHandlers = new Set<() => void>();
  private readonly pendingRejects = new Set<(err: unknown) => void>();
  private stdoutDone: Promise<void> = Promise.resolve();
  private stderrDone: Promise<void> = Promise.resolve();

  constructor(options: AdapterHostOptions) {
    this.options = options;
  }

  /** Register a handler for notifications the adapter child pushes (session status, streaming…). */
  onEvent(method: string, handler: (params: unknown) => void): void {
    let handlers = this.eventHandlers.get(method);
    if (!handlers) {
      handlers = new Set();
      this.eventHandlers.set(method, handlers);
    }
    handlers.add(handler);
    if (!this.registeredMethods.has(method)) {
      this.registeredMethods.add(method);
      this.peer?.onNotification(
        method,
        (params) => this.dispatchEvent(method, params),
      );
    }
  }

  /** Register a callback fired when the child exits unexpectedly (not via stop()). */
  onCrash(handler: () => void): void {
    this.crashHandlers.add(handler);
  }

  /**
   * Serve a child-initiated request (e.g. "tool.execute" asking the main
   * process to run an EHT tool against the UI). Registrations made before
   * start() are replayed on every (re)start, like onEvent.
   */
  onRequest(method: string, handler: (params: unknown) => unknown): void {
    this.requestHandlers.set(method, handler);
    this.peer?.onRequest(method, handler);
  }

  /** Spawn the adapter child and wire the NDJSON-RPC channel over its stdio. */
  async start(): Promise<void> {
    if (this.child) {
      throw new Error("adapter host already started");
    }
    // A restart after crash/stop must not inherit the poisoned flags.
    this.crashed = false;
    this.stopping = false;
    const { runtime = "deno", adapterModule, args: extra = [] } = this.options;
    const args = runtime === "deno"
      ? ["run", "-A", adapterModule, ...extra]
      : [adapterModule, ...extra];
    const child = new Deno.Command(runtime, {
      args,
      stdin: "piped",
      stdout: "piped",
      stderr: "piped",
    }).spawn();
    this.child = child;

    const stdinWriter = child.stdin.getWriter();
    this.stdinWriter = stdinWriter;
    this.peer = new NdjsonRpcPeer({
      send: (line) => this.writeLine(stdinWriter, line),
    });
    for (const method of this.registeredMethods) {
      this.peer.onNotification(
        method,
        (params) => this.dispatchEvent(method, params),
      );
    }
    for (const [method, handler] of this.requestHandlers) {
      this.peer.onRequest(method, handler);
    }

    this.stdoutDone = this.pumpStdout(child);
    this.stderrDone = this.drainStderr(child);

    void child.status.then((status) => {
      // Stale exit event from a previous generation (crash → restart already
      // spawned a new child) must not crash the current one.
      if (this.child !== child || this.stopping) return;
      this.handleCrash(status.code ?? status.signal);
    });
  }

  /** Invoke a method on the adapter; rejects with AdapterHostError on crash/stop. */
  call<T = unknown>(method: string, params?: unknown): Promise<T> {
    if (!this.peer || this.crashed) {
      return Promise.reject(new AdapterHostError("adapter host not running"));
    }
    const { promise, resolve, reject } = Promise.withResolvers<T>();
    this.pendingRejects.add(reject);
    const settle = () => this.pendingRejects.delete(reject);
    (this.peer.request(method, params) as Promise<T>).then(
      (value) => {
        settle();
        resolve(value);
      },
      (err: unknown) => {
        settle();
        reject(err);
      },
    );
    return promise;
  }

  /** Fire-and-forget notification to the adapter (e.g. "die"). */
  notify(method: string, params?: unknown): void {
    this.peer?.notify(method, params);
  }

  /**
   * Stop the child: ask it to die gracefully first (the "die" notification
   * lets the driver dispose SDK resources — e.g. Cline restores the user's
   * MCP settings), escalate to SIGTERM, then SIGKILL. Bounded at every step:
   * one wedged child must not hang the whole app's shutdown.
   */
  async stop(): Promise<void> {
    const child = this.child;
    if (!child) {
      return;
    }
    this.stopping = true;
    // In-flight calls must not dangle after a graceful stop.
    const err = new AdapterHostError("adapter host stopped");
    for (const reject of this.pendingRejects) {
      reject(err);
    }
    this.pendingRejects.clear();
    const exited = Promise.all([child.status, this.stdoutDone, this.stderrDone])
      .then(() => true)
      .catch(() => true);
    const within = (ms: number) =>
      Promise.race([
        exited,
        new Promise<false>((resolve) => setTimeout(() => resolve(false), ms)),
      ]);
    try {
      this.peer?.notify("die");
    } catch {
      // Channel already broken; escalate below.
    }
    if (!(await within(GRACEFUL_DIE_MS))) {
      try {
        child.kill("SIGTERM");
      } catch {
        // Already exited.
      }
      if (!(await within(SIGTERM_MS))) {
        try {
          child.kill("SIGKILL");
        } catch {
          // Already exited.
        }
        await exited;
      }
    }
    this.child = null;
    this.peer = null;
    try {
      this.stdinWriter?.releaseLock();
    } catch {
      // Writer already errored/closed with the child.
    }
    this.stdinWriter = null;
  }

  private handleCrash(exit: number | Deno.Signal | null): void {
    // Exactly-once: a protocol error already failed this generation, and a
    // late exit-status resolution must not re-fire onCrash (double restart).
    if (this.crashed || this.stopping) return;
    this.crashed = true;
    this.#failAll(
      new AdapterHostError(
        `adapter host exited unexpectedly (code ${exit ?? "unknown"})`,
      ),
    );
  }

  /** Reject every in-flight call and notify crash handlers. */
  #failAll(err: AdapterHostError): void {
    for (const reject of this.pendingRejects) {
      reject(err);
    }
    this.pendingRejects.clear();
    for (const handler of this.crashHandlers) {
      handler();
    }
  }

  private dispatchEvent(method: string, params: unknown): void {
    const handlers = this.eventHandlers.get(method);
    if (!handlers) {
      return;
    }
    for (const handler of handlers) {
      handler(params);
    }
  }

  private writeLine(
    stdinWriter: WritableStreamDefaultWriter<Uint8Array>,
    line: string,
  ): void {
    // Peer `send` delivers the full encoded NDJSON line, trailing "\n" included.
    void stdinWriter.write(this.encoder.encode(line)).catch(() => {
      // Child already gone; crash handling rejects in-flight calls.
    });
  }

  /**
   * Read stdout and feed raw chunks to the peer, which does its own
   * newline splitting and partial-line buffering (rpc.ts feed contract).
   * The Adapter Host process MUST keep stdout NDJSON-clean: a malformed
   * line means the adapter is broken, so it is surfaced as a crash
   * (pending calls rejected, onCrash fired) instead of a silent wedge.
   */
  private async pumpStdout(child: Deno.ChildProcess): Promise<void> {
    try {
      await this.peer?.attach(
        child.stdout.pipeThrough(new TextDecoderStream()),
      );
    } catch (err) {
      if (!this.stopping && !this.crashed) {
        this.crashed = true;
        this.#failAll(
          new AdapterHostError(
            `adapter host protocol error: ${
              err instanceof Error ? err.message : String(err)
            }`,
          ),
        );
      }
    }
  }

  /** Consume stderr so a chatty adapter cannot block on a full pipe. */
  private async drainStderr(child: Deno.ChildProcess): Promise<void> {
    try {
      for await (const _chunk of child.stderr) {
        // Intentionally dropped.
      }
    } catch {
      // Ignore.
    }
  }
}
