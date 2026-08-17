import {
  assert,
  assertEquals,
  assertNotEquals,
  assertRejects,
  assertThrows,
} from "@std/assert";
import { StreamServer } from "./ws_stream.ts";

/** Open a WebSocket connection, resolving on open. */
function connect(url: string, timeoutMs = 3000): Promise<WebSocket> {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(url);
    const timer = setTimeout(
      () => reject(new Error("connect timeout")),
      timeoutMs,
    );
    ws.onopen = () => {
      clearTimeout(timer);
      resolve(ws);
    };
    ws.onerror = () => {
      clearTimeout(timer);
      reject(new Error("websocket connect failed"));
    };
  });
}

/** Resolve with the next `count` parsed JSON messages, reject on timeout. */
function collect(
  ws: WebSocket,
  count: number,
  timeoutMs = 3000,
): Promise<unknown[]> {
  return new Promise((resolve, reject) => {
    const msgs: unknown[] = [];
    const timer = setTimeout(() => {
      reject(new Error(`timed out after ${msgs.length}/${count} messages`));
    }, timeoutMs);
    ws.onmessage = (ev) => {
      msgs.push(JSON.parse(String(ev.data)));
      if (msgs.length === count) {
        clearTimeout(timer);
        resolve(msgs);
      }
    };
  });
}

/** Close a client socket, resolving once the close handshake is done. */
function closeSocket(ws: WebSocket): Promise<void> {
  return new Promise((resolve) => {
    if (ws.readyState === WebSocket.CLOSED) {
      resolve();
      return;
    }
    ws.onclose = () => resolve();
    ws.close();
  });
}

Deno.test("stream server: correct token connects and receives broadcasts", async () => {
  const server = new StreamServer();
  const { port, token } = await server.start();
  try {
    const ws = await connect(`ws://127.0.0.1:${port}/stream?token=${token}`);
    try {
      const got = collect(ws, 2);
      server.broadcast("sessionStatus", { status: "running" });
      server.broadcast("streamChunk", { text: "hello" });
      const [a, b] = await got;
      assertEquals(a, {
        event: "sessionStatus",
        payload: { status: "running" },
      });
      assertEquals(b, { event: "streamChunk", payload: { text: "hello" } });
    } finally {
      await closeSocket(ws);
    }
  } finally {
    await server.close();
  }
});

Deno.test("stream server: wrong token rejected with 401", async () => {
  const server = new StreamServer();
  const { port } = await server.start();
  try {
    const res = await fetch(`http://127.0.0.1:${port}/stream?token=deadbeef`);
    assertEquals(res.status, 401);
  } finally {
    await server.close();
  }
});

Deno.test("stream server: missing token rejected with 401", async () => {
  const server = new StreamServer();
  const { port } = await server.start();
  try {
    const res = await fetch(`http://127.0.0.1:${port}/stream`);
    assertEquals(res.status, 401);
  } finally {
    await server.close();
  }
});

Deno.test("stream server: unknown path returns 404", async () => {
  const server = new StreamServer();
  const { port } = await server.start();
  try {
    const res = await fetch(`http://127.0.0.1:${port}/other`);
    assertEquals(res.status, 404);
  } finally {
    await server.close();
  }
});

Deno.test("stream server: token is >= 32 hex chars and port actually listens", async () => {
  const server = new StreamServer();
  const { port, token } = await server.start();
  try {
    assert(port > 0);
    assert(token.length >= 32);
    assert(/^[0-9a-f]+$/.test(token));
    // Server is listening: any request hits the handler (404 for unknown path).
    const res = await fetch(`http://127.0.0.1:${port}/`);
    assertEquals(res.status, 404);
  } finally {
    await server.close();
  }
});

Deno.test("stream server: close() disconnects sockets and stops listening", async () => {
  const server = new StreamServer();
  const { port, token } = await server.start();
  const ws = await connect(`ws://127.0.0.1:${port}/stream?token=${token}`);
  await server.close();
  // Server closed the socket: the client close handshake completes.
  await closeSocket(ws);
  // Port no longer accepts connections.
  await assertRejects(() => fetch(`http://127.0.0.1:${port}/`));
});

Deno.test("stream server: valid token without upgrade gets 400", async () => {
  const server = new StreamServer();
  const { port, token } = await server.start();
  const res = await fetch(
    `http://127.0.0.1:${port}/stream?token=${token}`,
  );
  assertEquals(res.status, 400);
  await res.body?.cancel();
  await server.close();
});

Deno.test("stream server: start twice throws; start after close works", async () => {
  const server = new StreamServer();
  const first = await server.start();
  assertThrows(() => server.start(), Error, "already started");
  await server.close();
  const second = await server.start();
  assert(second.port > 0);
  assertNotEquals(second.token, first.token);
  await server.close();
});
