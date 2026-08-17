/**
 * ADR-0006: UI streaming channel. Deno Desktop's `bind()` cannot push, so the
 * main process streams session status / tool output to the UI over a local
 * WebSocket on an ephemeral port guarded by a random auth token.
 */
export class StreamServer {
  private server: Deno.HttpServer | null = null;
  private token = "";
  private closed = false;
  private sockets = new Set<WebSocket>();

  /**
   * Start listening on 127.0.0.1 with an OS-assigned (ephemeral) port.
   * Resolves once the server is actually accepting connections.
   */
  start(): Promise<{ port: number; token: string }> {
    if (this.server) {
      throw new Error("stream server already started");
    }
    this.token = crypto.randomUUID().replaceAll("-", ""); // 32 hex chars
    this.closed = false;
    const { promise, resolve } = Promise.withResolvers<
      { port: number; token: string }
    >();
    const server = Deno.serve(
      {
        hostname: "127.0.0.1",
        port: 0,
        onListen: ({ port }) => resolve({ port, token: this.token }),
      },
      (req) => this.handleRequest(req),
    );
    this.server = server;
    return promise;
  }

  /** Send {event, payload} to every connected WebSocket client. */
  broadcast(event: string, payload: unknown): void {
    const message = JSON.stringify({ event, payload });
    for (const socket of this.sockets) {
      if (socket.readyState === WebSocket.OPEN) {
        socket.send(message);
      }
    }
  }

  /** Disconnect all clients and stop the HTTP+WebSocket server. */
  async close(): Promise<void> {
    // Set before clearing: an upgrade accepted mid-close must not add a
    // socket nothing will ever close (server.finished would hang).
    this.closed = true;
    for (const socket of this.sockets) {
      try {
        socket.close();
      } catch {
        // Already closed.
      }
    }
    this.sockets.clear();
    const server = this.server;
    this.server = null;
    if (server) {
      await server.shutdown();
      await server.finished;
    }
  }

  private handleRequest(req: Request): Response {
    if (this.closed) {
      return new Response("server closed", { status: 503 });
    }
    const url = new URL(req.url);
    if (url.pathname !== "/stream") {
      return new Response("not found", { status: 404 });
    }
    if (url.searchParams.get("token") !== this.token) {
      return new Response("unauthorized", { status: 401 });
    }
    if (req.headers.get("upgrade")?.toLowerCase() !== "websocket") {
      return new Response("websocket upgrade required", { status: 400 });
    }
    const { socket, response } = Deno.upgradeWebSocket(req);
    this.sockets.add(socket);
    socket.onclose = () => this.sockets.delete(socket);
    socket.onerror = () => this.sockets.delete(socket);
    return response;
  }
}
