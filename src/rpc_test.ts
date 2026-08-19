// ADR-0006: NDJSON-RPC layer between the EHT main process and Adapter Hosts.
// Hermetic tests: no network, no real transports — peers are piped together
// through in-memory send/feed functions.
import { assertEquals, assertInstanceOf, assertThrows } from "@std/assert";
import { encodeMessage, NdjsonRpcPeer, RpcProtocolError } from "./rpc.ts";
import type { RpcMessage } from "./types.ts";

/** Build two peers whose send callbacks feed each other (in-memory pipe). */
function pipePeers(): [NdjsonRpcPeer, NdjsonRpcPeer] {
  // deno-lint-ignore prefer-const -- a is captured by b's sink before it can be initialized
  let a: NdjsonRpcPeer;
  const b = new NdjsonRpcPeer({ send: (line) => a.feed(line) });
  a = new NdjsonRpcPeer({ send: (line) => b.feed(line) });
  return [a, b];
}

/** Resolve with the rejection reason of a promise, or fail if it resolves. */
async function rejectionOf(p: Promise<unknown>): Promise<unknown> {
  try {
    await p;
  } catch (err) {
    return err;
  }
  throw new Error("expected promise to reject");
}

Deno.test("encodeMessage emits one JSON line with a trailing newline", () => {
  const msg: RpcMessage = { id: 1, method: "ping", params: { x: 1 } };
  const line = encodeMessage(msg);
  assertEquals(line, `{"id":1,"method":"ping","params":{"x":1}}\n`);
  assertEquals(JSON.parse(line), msg);
});

Deno.test("request/response round-trips in both directions through a pipe", async () => {
  const [host, adapter] = pipePeers();
  adapter.onRequest("add", (params: unknown) => {
    const p = params as { a: number; b: number }; // test fixture: known params shape
    return p.a + p.b;
  });
  host.onRequest("hello", () => "from-host");

  assertEquals(await host.request("add", { a: 2, b: 3 }), 5);
  assertEquals(await adapter.request("hello"), "from-host");
});

Deno.test("notification without id reaches onNotification and gets no reply", async () => {
  const [host, adapter] = pipePeers();
  const seen: unknown[] = [];
  adapter.onNotification("started", (params) => seen.push(params));

  host.notify("started", { ok: true });
  assertEquals(seen, [{ ok: true }]);
});

Deno.test("notification with no handler is ignored without a reply", () => {
  const sent: string[] = [];
  const peer = new NdjsonRpcPeer({ send: (line) => sent.push(line) });
  peer.feed('{"method": "unregistered"}\n');
  assertEquals(sent, []);
});

Deno.test("requests and notifications route by presence of id, not method name", async () => {
  const [host, adapter] = pipePeers();
  const notifications: unknown[] = [];
  let requestCount = 0;
  adapter.onNotification("ping", (params) => notifications.push(params));
  adapter.onRequest("ping", (params: unknown) => {
    requestCount++;
    return `pong:${params}`;
  });

  host.notify("ping", "as-notification");
  assertEquals(notifications, ["as-notification"]);
  assertEquals(await host.request("ping", "as-request"), "pong:as-request");
  assertEquals(requestCount, 1);
  assertEquals(notifications, ["as-notification"]);
});

Deno.test("feed buffers a message split across three chunks", () => {
  const sent: string[] = [];
  const peer = new NdjsonRpcPeer({ send: (line) => sent.push(line) });
  peer.onRequest("echo", (params: unknown) => params);

  const line = encodeMessage({ id: 7, method: "echo", params: { ok: true } });
  const third = Math.floor(line.length / 3);
  const chunkA = line.slice(0, third);
  const chunkB = line.slice(third, third * 2);
  const chunkC = line.slice(third * 2);

  peer.feed(chunkA);
  assertEquals(sent, []); // nothing complete yet
  peer.feed(chunkB);
  assertEquals(sent, []);
  peer.feed(chunkC);
  assertEquals(sent.length, 1);
  assertEquals(JSON.parse(sent[0]), { id: 7, result: { ok: true } });
});

Deno.test("feed dispatches multiple messages from a single chunk and skips empty lines", () => {
  const sent: string[] = [];
  const peer = new NdjsonRpcPeer({ send: (line) => sent.push(line) });
  peer.onRequest("echo", (params: unknown) => params);

  peer.feed(
    encodeMessage({ id: 1, method: "echo", params: "a" }) +
      encodeMessage({ id: 2, method: "echo", params: "b" }) +
      "\n \n" +
      encodeMessage({ id: 3, method: "echo", params: "c" }),
  );
  assertEquals(sent.length, 3);
  assertEquals(JSON.parse(sent[0]), { id: 1, result: "a" });
  assertEquals(JSON.parse(sent[1]), { id: 2, result: "b" });
  assertEquals(JSON.parse(sent[2]), { id: 3, result: "c" });
});

Deno.test("feed throws RpcProtocolError on a malformed JSON line, naming the line", () => {
  const peer = new NdjsonRpcPeer({ send: () => {} });
  assertThrows(
    () => peer.feed('{"id": 1, "method": "oops"\n'),
    RpcProtocolError,
    '{"id": 1, "method": "oops"',
  );
});

Deno.test("feed rejects lines that are valid JSON but not RPC messages", () => {
  const peer = new NdjsonRpcPeer({ send: () => {} });
  assertThrows(() => peer.feed('{"foo": 1}\n'), RpcProtocolError);
  assertThrows(() => peer.feed("42\n"), RpcProtocolError);
  assertThrows(() => peer.feed('{"id": 5}\n'), RpcProtocolError); // neither result nor error
});

Deno.test("request to an unknown method rejects with -32601", async () => {
  const [host] = pipePeers();
  const err = await rejectionOf(host.request("no-such-method", { x: 1 }));
  assertInstanceOf(err, Error);
  const rpcErr = err as Error & { code?: number }; // Error lacks code; RPC errors carry one
  assertEquals(rpcErr.code, -32601);
  assertEquals(rpcErr.message, "Method not found: no-such-method");
});

Deno.test("a throwing request handler yields an internal error response (-32603)", async () => {
  const [host, adapter] = pipePeers();
  adapter.onRequest("boom", () => {
    throw new Error("kaboom");
  });
  adapter.onRequest("async-boom", async () => {
    throw new Error("async kaboom");
  });

  const syncErr = await rejectionOf(host.request("boom"));
  assertInstanceOf(syncErr, Error);
  const syncRpcErr = syncErr as Error & { code?: number }; // Error lacks code; RPC errors carry one
  assertEquals(syncRpcErr.code, -32603);
  assertEquals(syncRpcErr.message, "kaboom");

  const asyncErr = await rejectionOf(host.request("async-boom"));
  assertInstanceOf(asyncErr, Error);
  const asyncRpcErr = asyncErr as Error & { code?: number }; // Error lacks code; RPC errors carry one
  assertEquals(asyncRpcErr.code, -32603);
  assertEquals(asyncRpcErr.message, "async kaboom");
});

Deno.test("an explicit error response rejects the matching request with code and message", async () => {
  const sent: string[] = [];
  const peer = new NdjsonRpcPeer({ send: (line) => sent.push(line) });
  const p = peer.request("anything");
  assertEquals(sent.length, 1);

  peer.feed(
    '{"id": 1, "error": {"code": -32000, "message": "custom failure"}}\n',
  );
  const err = await rejectionOf(p);
  assertInstanceOf(err, Error);
  const rpcErr = err as Error & { code?: number }; // Error lacks code; RPC errors carry one
  assertEquals(rpcErr.code, -32000);
  assertEquals(rpcErr.message, "custom failure");
});

Deno.test("request assigns incrementing ids and omits absent params", async () => {
  const sent: string[] = [];
  const peer = new NdjsonRpcPeer({ send: (line) => sent.push(line) });
  const p1 = peer.request("a");
  const p2 = peer.request("b", {});
  assertEquals(JSON.parse(sent[0]), { id: 1, method: "a" });
  assertEquals(JSON.parse(sent[1]), { id: 2, method: "b", params: {} });
  // Settle the pending promises so no dangling state remains.
  peer.feed('{"id": 1, "result": null}\n{"id": 2, "result": null}\n');
  assertEquals(await p1, null);
  assertEquals(await p2, null);
});

Deno.test("outstanding requests resolve independently and out of order", async () => {
  const [host, adapter] = pipePeers();
  const release: Array<() => void> = [];
  adapter.onRequest("slow", (params: unknown) => {
    const n = (params as { n: number }).n; // test fixture: known params shape
    const { promise, resolve } = Promise.withResolvers<number>();
    release.push(() => resolve(n));
    return promise;
  });

  const p1 = host.request("slow", { n: 1 });
  const p2 = host.request("slow", { n: 2 });
  const p3 = host.request("slow", { n: 3 });
  assertEquals(release.length, 3);

  release[2](); // respond to the third request first
  assertEquals(await p3, 3);
  release[0]();
  assertEquals(await p1, 1);
  release[1]();
  assertEquals(await p2, 2);
});

Deno.test("responses for unknown ids are ignored without error", () => {
  const sent: string[] = [];
  const peer = new NdjsonRpcPeer({ send: (line) => sent.push(line) });
  peer.feed('{"id": 999, "result": 42}\n');
  assertEquals(sent, []);
});

Deno.test("attach consumes an AsyncIterable of chunks", async () => {
  const sent: string[] = [];
  const peer = new NdjsonRpcPeer({ send: (line) => sent.push(line) });
  peer.onRequest("echo", (params: unknown) => params);

  async function* chunks(): AsyncIterable<string> {
    yield '{"id": 7, "meth';
    yield 'od": "echo", "params": {"v": 1}}\n';
  }
  await peer.attach(chunks());
  assertEquals(sent.length, 1);
  assertEquals(JSON.parse(sent[0]), { id: 7, result: { v: 1 } });
});

Deno.test("handler returning undefined resolves as null and the channel survives", async () => {
  const [host, adapter] = pipePeers();
  adapter.onRequest("ack", () => undefined);
  adapter.onRequest("async-ack", () => Promise.resolve(undefined));
  assertEquals(await host.request("ack"), null);
  assertEquals(await host.request("async-ack"), null);
  adapter.onRequest("ping", () => "pong");
  assertEquals(await host.request("ping"), "pong"); // channel still alive
});

Deno.test("feed throws RpcProtocolError past the 1 MiB buffer cap", () => {
  const peer = new NdjsonRpcPeer({ send: () => {} });
  assertThrows(
    () => peer.feed("x".repeat(1024 * 1024 + 1)),
    RpcProtocolError,
  );
});

Deno.test("feed rejects a request with a non-string, non-numeric id", () => {
  const peer = new NdjsonRpcPeer({ send: () => {} });
  assertThrows(
    () => peer.feed('{"method":"x","id":true}\n'),
    RpcProtocolError,
  );
  assertThrows(
    () => peer.feed('{"method":"x","id":{}}\n'),
    RpcProtocolError,
  );
});

Deno.test("feed accepts string request ids (JSON-RPC 2.0, MCP clients)", () => {
  const sent: string[] = [];
  const peer = new NdjsonRpcPeer({ send: (line) => sent.push(line) });
  peer.onRequest("ping", () => "pong");
  peer.feed('{"method":"ping","id":"abc-1"}\n');
  assertEquals(sent, ['{"id":"abc-1","result":"pong"}\n']);
});

Deno.test("feed rejects malformed error responses without settling", () => {
  const peer = new NdjsonRpcPeer({ send: () => {} });
  assertThrows(
    () => peer.feed('{"id":1,"error":{"code":"bad","message":"x"}}\n'),
    RpcProtocolError,
  );
  assertThrows(
    () => peer.feed('{"id":1,"error":{"code":1}}\n'),
    RpcProtocolError,
  );
});

Deno.test("a throwing notification handler does not kill the transport", async () => {
  const [host, adapter] = pipePeers();
  adapter.onNotification("boom", () => {
    throw new Error("handler exploded");
  });
  adapter.onNotification(
    "async-boom",
    () => Promise.reject(new Error("async explosion")),
  );
  adapter.onRequest("ping", () => "pong");
  host.notify("boom");
  host.notify("async-boom");
  assertEquals(await host.request("ping"), "pong");
});

Deno.test("attach consumes a ReadableStream of chunks", async () => {
  const sent: string[] = [];
  const peer = new NdjsonRpcPeer({ send: (line) => sent.push(line) });
  peer.onRequest("echo", (params: unknown) => params);
  const stream = new ReadableStream<string>({
    start(controller) {
      controller.enqueue('{"id": 7, "meth');
      controller.enqueue('od": "echo", "params": {"v": 1}}\n');
      controller.close();
    },
  });
  await peer.attach(stream);
  assertEquals(sent.length, 1);
  assertEquals(JSON.parse(sent[0]), { id: 7, result: { v: 1 } });
});
