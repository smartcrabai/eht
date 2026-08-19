// ADR-0006: NDJSON-RPC layer between the EHT main process and Adapter Hosts.
// One JSON value per line, newline-terminated. Message shapes come from the
// shared contract (src/types.ts: RpcRequest | RpcResult | RpcError |
// RpcNotification). Dependency-free: feed() does its own line buffering.
import type {
  RpcId,
  RpcMessage,
  RpcNotification,
  RpcRequest,
} from "./types.ts";

/** JSON-RPC 2.0 error codes used by this layer. */
const METHOD_NOT_FOUND = -32601;
const INTERNAL_ERROR = -32603;

/**
 * Transport sink for a peer. The callback receives each message already
 * encoded as a complete NDJSON line — JSON text plus trailing `\n` — and
 * must deliver it verbatim (e.g. write to the child process stdin).
 */
export interface NdjsonRpcSink {
  send: (line: string) => void;
}

/** Thrown when an incoming line is not a well-formed RPC message. */
export class RpcProtocolError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "RpcProtocolError";
  }
}

/** Encode one RPC message as a single NDJSON line (trailing `\n`). */
export function encodeMessage(msg: RpcMessage): string {
  return JSON.stringify(msg) + "\n";
}

type RequestHandler = (params: unknown) => unknown;
type NotificationHandler = (params: unknown) => unknown;

interface PendingRequest {
  resolve: (value: unknown) => void;
  reject: (reason: Error) => void;
}

/**
 * One endpoint of the NDJSON-RPC channel. Send via {@link request} /
 * {@link notify}, receive via {@link feed} (or {@link attach}); requests
 * and notifications from the other side are dispatched to handlers
 * registered with {@link onRequest} / {@link onNotification}.
 */
export class NdjsonRpcPeer {
  readonly #sink: (line: string) => void;
  #buffer = "";
  #nextId = 1;
  #pending = new Map<RpcId, PendingRequest>();
  #requestHandlers = new Map<string, RequestHandler>();
  #notificationHandlers = new Map<string, NotificationHandler>();

  constructor(sink: NdjsonRpcSink) {
    this.#sink = sink.send;
  }

  /**
   * Send a request and resolve with the matching result. Rejects with an
   * Error carrying the remote `code` when the other side answers with an
   * error object. Multiple outstanding requests settle independently.
   */
  request(method: string, params?: unknown): Promise<unknown> {
    const id = this.#nextId++;
    const { promise, resolve, reject } = Promise.withResolvers<unknown>();
    this.#pending.set(id, { resolve, reject });
    const msg: RpcRequest = params === undefined
      ? { id, method }
      : { id, method, params };
    this.#send(msg);
    return promise;
  }

  /** Fire-and-forget notification: no id, no response expected. */
  notify(method: string, params?: unknown): void {
    const msg: RpcNotification = params === undefined
      ? { method }
      : { method, params };
    this.#send(msg);
  }

  /**
   * Register the handler for a request method; later registrations replace
   * earlier ones. Requests to unregistered methods get an automatic
   * -32601 (method not found) response.
   */
  onRequest(method: string, handler: RequestHandler): void {
    this.#requestHandlers.set(method, handler);
  }

  /**
   * Register the handler for a notification method. Unregistered
   * notifications are ignored (JSON-RPC semantics: no reply possible).
   */
  onNotification(method: string, handler: NotificationHandler): void {
    this.#notificationHandlers.set(method, handler);
  }

  /**
   * Feed incremental transport text. Chunks may split lines arbitrarily;
   * partial lines are buffered until the terminating `\n`. Empty lines are
   * skipped. Throws {@link RpcProtocolError} on a malformed line.
   */
  feed(chunk: string): void {
    this.#buffer += chunk;
    if (this.#buffer.length > 1024 * 1024) {
      // A peer streaming without newlines would grow memory without bound.
      throw new RpcProtocolError("RPC line exceeds 1 MiB buffer cap");
    }
    for (;;) {
      const nl = this.#buffer.indexOf("\n");
      if (nl === -1) break;
      const line = this.#buffer.slice(0, nl);
      this.#buffer = this.#buffer.slice(nl + 1);
      if (line.trim() === "") continue; // skip empty lines
      this.#handleLine(line);
    }
  }

  /**
   * Consume an incoming chunk source (stream or async iterable) until it
   * ends. Resolves on exhaustion; rejects if a line fails to parse.
   */
  async attach(
    source: ReadableStream<string> | AsyncIterable<string>,
  ): Promise<void> {
    const stream = source as ReadableStream<string>; // duck-type: stream vs iterable
    if (typeof stream.getReader === "function") {
      const reader = stream.getReader();
      try {
        for (;;) {
          const { done, value } = await reader.read();
          if (done) break;
          this.feed(value);
        }
      } finally {
        reader.releaseLock();
      }
      return;
    }
    for await (const chunk of source as AsyncIterable<string>) {
      this.feed(chunk);
    }
  }

  #send(msg: RpcMessage): void {
    this.#sink(encodeMessage(msg));
  }

  #handleLine(line: string): void {
    let parsed: unknown;
    try {
      parsed = JSON.parse(line);
    } catch {
      throw new RpcProtocolError(`Invalid JSON on RPC line: ${line}`);
    }
    this.#dispatch(this.#validate(parsed, line));
  }

  /** Coerce a parsed JSON value to an RpcMessage or fail loudly. */
  #validate(parsed: unknown, line: string): RpcMessage {
    if (
      typeof parsed !== "object" || parsed === null || Array.isArray(parsed)
    ) {
      throw new RpcProtocolError(`RPC line is not a message object: ${line}`);
    }
    const msg = parsed as Record<string, unknown>; // guarded above: object
    if (typeof msg.method === "string") {
      if (msg.id === undefined) {
        return { method: msg.method, params: msg.params }; // notification
      }
      if (typeof msg.id === "number" || typeof msg.id === "string") {
        return { id: msg.id, method: msg.method, params: msg.params };
      }
      throw new RpcProtocolError(
        `RPC request id must be a number or string: ${line}`,
      );
    }
    if (typeof msg.id === "number" || typeof msg.id === "string") {
      const id = msg.id; // narrowed above
      if ("result" in msg) {
        return { id, result: msg.result };
      }
      if ("error" in msg) {
        const error = msg.error;
        if (
          typeof error === "object" && error !== null &&
          "code" in error && typeof error.code === "number" &&
          "message" in error && typeof error.message === "string"
        ) {
          return {
            id,
            error: { code: error.code, message: error.message },
          };
        }
      }
      throw new RpcProtocolError(
        `RPC response must carry a result or a {code, message} error: ${line}`,
      );
    }
    throw new RpcProtocolError(`RPC line lacks a method or id: ${line}`);
  }

  #dispatch(msg: RpcMessage): void {
    if ("method" in msg) {
      if ("id" in msg) {
        this.#handleRequest(msg.id, msg.method, msg.params);
      } else {
        this.#handleNotification(msg.method, msg.params);
      }
    } else if ("error" in msg) {
      this.#settleError(msg.id, msg.error);
    } else {
      this.#settleResult(msg.id, msg.result);
    }
  }

  #handleRequest(id: RpcId, method: string, params: unknown): void {
    const handler = this.#requestHandlers.get(method);
    if (handler === undefined) {
      this.#send({
        id,
        error: {
          code: METHOD_NOT_FOUND,
          message: `Method not found: ${method}`,
        },
      });
      return;
    }
    let result: unknown;
    try {
      result = handler(params);
    } catch (err) {
      this.#send({
        id,
        error: {
          code: INTERNAL_ERROR,
          message: err instanceof Error ? err.message : String(err),
        },
      });
      return;
    }
    if (result instanceof Promise) {
      // Async handler: respond when it settles; a rejection becomes an
      // internal-error response. undefined settles as null — JSON.stringify
      // would drop an undefined result key and the receiver would reject
      // the line as malformed.
      result.then(
        (value) =>
          this.#send({ id, result: value === undefined ? null : value }),
        (err: unknown) =>
          this.#send({
            id,
            error: {
              code: INTERNAL_ERROR,
              message: err instanceof Error ? err.message : String(err),
            },
          }),
      );
    } else {
      // Synchronous handler: reply inline so in-process round-trips are
      // deterministic (no microtask hop).
      this.#send({ id, result: result === undefined ? null : result });
    }
  }

  #handleNotification(method: string, params: unknown): void {
    const handler = this.#notificationHandlers.get(method);
    if (handler === undefined) return; // ignored: no reply channel
    try {
      Promise.resolve(handler(params)).catch(() => {});
    } catch {
      // Fire-and-forget: a throwing handler must not kill the transport loop.
    }
  }

  #settleResult(id: RpcId, result: unknown): void {
    const pending = this.#pending.get(id);
    if (pending === undefined) return; // late or duplicate response: ignore
    this.#pending.delete(id);
    pending.resolve(result);
  }

  #settleError(id: RpcId, error: { code: number; message: string }): void {
    const pending = this.#pending.get(id);
    if (pending === undefined) return;
    this.#pending.delete(id);
    const err = new Error(error.message);
    err.name = "RpcError";
    const rpcErr = err as Error & { code: number }; // attach JSON-RPC error code for callers
    rpcErr.code = error.code;
    pending.reject(rpcErr);
  }
}
