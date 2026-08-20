/**
 * ADR-0003: serves the webview UI (src/ui/) to the Deno Desktop
 * BrowserWindow over loopback HTTP on the port selected by Deno Desktop, and
 * exposes the tool bridge (POST /tool, ADR-0007) that the shared MCP server
 * process (src/tools/mcp_stdio.ts) uses to execute EHT tools against the UI.
 *
 * ADR-0006: the same local server owns the authenticated WebSocket stream.
 * Deno Desktop reserves the `DENO_SERVE_ADDRESS` listener for its UI, so the
 * UI, tool bridge, and stream must share one Deno.serve() instance.
 *
 * Loopback + random token: any local process that learns the token can drive
 * the UI or stream, so the token never leaves the main process except via the
 * webview binding and Adapter Host spawn env.
 */

/** Executes one EHT tool by name; implemented by EhtApp.executeTool. */
export interface ToolBridgeHandler {
  (
    call: { name: string; input: unknown; sessionRef?: string },
  ): Promise<unknown>;
}

const CONTENT_TYPES: Record<string, string> = {
  "index.html": "text/html; charset=utf-8",
  "app.js": "text/javascript; charset=utf-8",
  "style.css": "text/css; charset=utf-8",
};

export class UiServer {
  #server: Deno.HttpServer | null = null;
  #token = "";
  #closed = false;
  #sockets = new Set<WebSocket>();
  #onStreamConnect?: () => void;

  /**
   * Start serving on loopback. Outside Deno Desktop, port 0 requests an
   * ephemeral port; inside Deno Desktop, Deno.serve uses its reserved address.
   * The returned token authenticates both `/tool` and `/stream`.
   * `onStreamConnect` fires for every new authenticated /stream client —
   * including webview reloads, which lose client-side event state.
   */
  start(
    onTool: ToolBridgeHandler,
    opts: { onStreamConnect?: () => void } = {},
  ): Promise<{ port: number; token: string }> {
    if (this.#server) throw new Error("ui server already started");
    this.#token = crypto.randomUUID().replaceAll("-", "");
    this.#closed = false;
    this.#onStreamConnect = opts.onStreamConnect;
    const { promise, resolve } = Promise.withResolvers<
      { port: number; token: string }
    >();
    const onListen = ({ port }: { port: number }) =>
      resolve({ port, token: this.#token });
    const options =
      typeof (Deno as { BrowserWindow?: unknown }).BrowserWindow !==
          "undefined"
        ? { onListen }
        : { hostname: "127.0.0.1", port: 0, onListen };
    this.#server = Deno.serve(options, (req) => this.#handle(req, onTool));
    return promise;
  }

  /** Broadcast one stream event to every connected webview. */
  broadcast(event: string, payload: unknown): void {
    const message = JSON.stringify({ event, payload });
    for (const socket of this.#sockets) {
      if (socket.readyState === WebSocket.OPEN) {
        socket.send(message);
      }
    }
  }

  /** Stop the HTTP server and disconnect all stream clients. */
  async close(): Promise<void> {
    this.#closed = true;
    for (const socket of this.#sockets) {
      try {
        socket.close();
      } catch {
        // Already closed.
      }
    }
    this.#sockets.clear();
    const server = this.#server;
    this.#server = null;
    if (server) {
      await server.shutdown();
      await server.finished;
    }
  }

  async #handle(req: Request, onTool: ToolBridgeHandler): Promise<Response> {
    if (this.#closed) return new Response("server closed", { status: 503 });
    const url = new URL(req.url);

    if (url.pathname === "/tool") {
      return await this.#handleTool(req, onTool);
    }
    if (url.pathname === "/stream") {
      return this.#handleStream(req, url);
    }

    // Static UI assets: "/" and "/index.html" → index.html; siblings by name.
    const name = url.pathname === "/" ? "index.html" : url.pathname.slice(1);
    const contentType = CONTENT_TYPES[name];
    if (req.method !== "GET" || !contentType) {
      return new Response("not found", { status: 404 });
    }
    try {
      // import.meta URL so the assets resolve inside a compiled binary too
      // (deno desktop --include src/ui embeds them in the VFS).
      const body = await Deno.readTextFile(
        new URL(`./ui/${name}`, import.meta.url),
      );
      return new Response(body, {
        headers: { "content-type": contentType },
      });
    } catch (err) {
      if (err instanceof Deno.errors.NotFound) {
        return new Response("not found", { status: 404 });
      }
      throw err;
    }
  }

  /** GET /stream — the ADR-0006 authenticated WebSocket stream. */
  #handleStream(req: Request, url: URL): Response {
    if (url.searchParams.get("token") !== this.#token) {
      return new Response("unauthorized", { status: 401 });
    }
    if (req.headers.get("upgrade")?.toLowerCase() !== "websocket") {
      return new Response("websocket upgrade required", { status: 400 });
    }
    const { socket, response } = Deno.upgradeWebSocket(req);
    this.#sockets.add(socket);
    socket.onclose = () => this.#sockets.delete(socket);
    socket.onerror = () => this.#sockets.delete(socket);
    this.#onStreamConnect?.();
    return response;
  }

  /** POST /tool — the ADR-0007 bridge used by src/tools/mcp_stdio.ts. */
  async #handleTool(
    req: Request,
    onTool: ToolBridgeHandler,
  ): Promise<Response> {
    if (req.method !== "POST") {
      return new Response("method not allowed", { status: 405 });
    }
    let body: unknown;
    try {
      body = await req.json();
    } catch {
      return Response.json({ error: "invalid JSON body" }, { status: 400 });
    }
    const call = body as Record<string, unknown>;
    if (call.token !== this.#token) {
      return Response.json({ error: "unauthorized" }, { status: 401 });
    }
    if (typeof call.name !== "string") {
      return Response.json({ error: "name must be a string" }, { status: 400 });
    }
    try {
      const result = await onTool({
        name: call.name,
        input: call.input,
        sessionRef: typeof call.sessionRef === "string"
          ? call.sessionRef
          : undefined,
      });
      return Response.json({ result: result ?? null });
    } catch (err) {
      return Response.json(
        { error: err instanceof Error ? err.message : String(err) },
        { status: 500 },
      );
    }
  }
}
