// Fixture adapter for AdapterHost tests (ADR-0006): speaks NDJSON-RPC on stdio.
//
//  - emits notification {method:"started"} on boot
//  - request "ping" -> result "pong"
//  - request "fail" -> error {code:1, message:"boom"}
//  - notification "die" (no id) -> exits with code 0
//
// Standalone on purpose: it must not depend on src/rpc.ts so it can be
// spawned before/without the main-process module graph.

const encoder = new TextEncoder();
const decoder = new TextDecoder();
let buffer = "";

function send(message: unknown): void {
  Deno.stdout.writeSync(encoder.encode(JSON.stringify(message) + "\n"));
}

function sendRaw(text: string): void {
  Deno.stdout.writeSync(encoder.encode(text));
}

function handle(
  message: { id?: number; method?: string; params?: unknown },
): void {
  if (message.method === "die" && message.id === undefined) {
    Deno.exit(0);
  }
  if (message.id === undefined) {
    return; // Unknown notification — ignore.
  }
  try {
    if (message.method === "ping") {
      send({ id: message.id, result: "pong" });
    } else if (message.method === "fail") {
      throw new Error("boom");
    } else if (message.method === "sleep") {
      // Answers long after any reasonable stop() — tests stop-settles-call.
      setTimeout(() => send({ id: message.id, result: "slept" }), 5000);
    } else if (message.method === "emit") {
      send({ id: message.id, result: null });
      send({ method: "custom", params: message.params ?? null });
    } else {
      send({ id: message.id, result: null });
    }
  } catch (err) {
    const detail = err instanceof Error ? err.message : String(err);
    send({ id: message.id, error: { code: 1, message: detail } });
  }
}

// "banner" argv mode: print a non-NDJSON line first (a chatty SDK would).
if (Deno.args.includes("banner")) {
  sendRaw("adapter boot banner - not json\n");
}

send({ method: "started" });

for await (const chunk of Deno.stdin.readable) {
  buffer += decoder.decode(chunk, { stream: true });
  let nl: number;
  while ((nl = buffer.indexOf("\n")) >= 0) {
    const line = buffer.slice(0, nl);
    buffer = buffer.slice(nl + 1);
    if (!line.trim()) {
      continue;
    }
    try {
      handle(JSON.parse(line));
    } catch {
      // Malformed line — ignore; do not crash the fixture.
    }
  }
}
