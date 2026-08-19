// Fixture adapter for EhtApp tests: speaks the full Adapter Host surface
// (src/adapters/host_kit.ts contract) over NDJSON-RPC stdio.
//
//  - notification "started" {provider:"fake"} on boot
//  - request "capabilities" -> fixed CapabilityFlags
//  - request "createSession" {workspacePath, mcp?} -> {nativeRef:"ref:<workspacePath>"}
//    (echoes params.mcp back as notification "mcp" when present)
//  - request "resume" {session} -> {ok:true}
//  - request "prompt" {sessionRef, text} -> emits "stream" (userOutput +
//    thought) and "status" running->idle notifications, result {ok:true};
//    text "crash" exits with code 1 instead (crash-isolation test)
//  - request "setPlanMode" -> {enforced:true, deniedTools:["Write"]}
//  - request "interrupt"/"setModel" -> {ok:true}
//  - request "askQuestion" {sessionRef} -> round-trips a child-initiated
//    "tool.execute" {name:"eht_question"} request and returns its answer
//  - request "renderHtml" {sessionRef, blocks} -> tool.execute eht_html
//  - notification "die" -> exit 0
//
// Standalone on purpose (no src/rpc.ts dependency).

const encoder = new TextEncoder();
const decoder = new TextDecoder();
let buffer = "";
let nextId = 1;
const pending = new Map<number, (msg: Record<string, unknown>) => void>();

function send(message: unknown): void {
  Deno.stdout.writeSync(encoder.encode(JSON.stringify(message) + "\n"));
}

function request(method: string, params: unknown): Promise<unknown> {
  const id = nextId++;
  const { promise, resolve, reject } = Promise.withResolvers<unknown>();
  pending.set(id, (msg) => {
    const err = msg.error;
    if (
      typeof err === "object" && err !== null && "message" in err
    ) {
      reject(new Error(String(err.message)));
    } else {
      resolve(msg.result);
    }
  });
  send({ id, method, params });
  return promise;
}

const CAPABILITIES = {
  supportsNativePlanMode: false,
  supportsMidSessionModelSwitch: true,
  supportsPerToolDisable: true,
  supportsCustomToolApi: true,
  supportsPermissionCallback: true,
  nativeSessionStoreVerified: true,
};

async function handle(
  message: { id?: number; method?: string; params?: Record<string, unknown> },
): Promise<void> {
  if (message.method === "die" && message.id === undefined) {
    Deno.exit(0);
  }
  if (message.id === undefined) return; // unknown notification
  const id = message.id;
  const p = message.params ?? {};
  try {
    switch (message.method) {
      case "capabilities":
        send({ id, result: CAPABILITIES });
        return;
      case "createSession": {
        if (p.mcp) send({ method: "mcp", params: p.mcp });
        send({ id, result: { nativeRef: `ref:${p.workspacePath}` } });
        return;
      }
      case "resume":
      case "interrupt":
      case "setModel":
        send({ id, result: { ok: true } });
        return;
      case "setPlanMode":
        send({ id, result: { enforced: true, deniedTools: ["Write"] } });
        return;
      case "prompt": {
        const sessionRef = String(p.sessionRef);
        if (p.text === "crash") Deno.exit(1);
        send({ method: "status", params: { sessionRef, status: "running" } });
        send({
          method: "stream",
          params: {
            sessionRef,
            category: "userOutput",
            text: `echo:${p.text}`,
          },
        });
        send({
          method: "stream",
          params: { sessionRef, category: "thought", text: "thinking" },
        });
        send({ method: "status", params: { sessionRef, status: "idle" } });
        send({ id, result: { ok: true } });
        return;
      }
      case "askQuestion": {
        const answer = await request("tool.execute", {
          name: "eht_question",
          input: { question: "pick one", options: ["a", "b"] },
          sessionRef: p.sessionRef,
        });
        send({ id, result: { answer } });
        return;
      }
      case "renderHtml": {
        const result = await request("tool.execute", {
          name: "eht_html",
          input: { blocks: p.blocks },
          sessionRef: p.sessionRef,
        });
        send({ id, result });
        return;
      }
      default:
        send({ id, result: null });
    }
  } catch (err) {
    send({
      id,
      error: {
        code: 1,
        message: err instanceof Error ? err.message : String(err),
      },
    });
  }
}

send({ method: "started", params: { provider: "fake" } });

for await (const chunk of Deno.stdin.readable) {
  buffer += decoder.decode(chunk, { stream: true });
  let nl: number;
  while ((nl = buffer.indexOf("\n")) >= 0) {
    const line = buffer.slice(0, nl);
    buffer = buffer.slice(nl + 1);
    if (!line.trim()) continue;
    let msg: Record<string, unknown>;
    try {
      msg = JSON.parse(line);
    } catch {
      continue;
    }
    if (typeof msg.id === "number" && msg.method === undefined) {
      // Response to a child-initiated request.
      pending.get(msg.id)?.(msg);
      pending.delete(msg.id);
      continue;
    }
    // Fire-and-forget: awaiting here would deadlock child-initiated
    // round-trips (askQuestion awaits a response that only this loop can
    // read) and an idle loop lets Deno exit 0 mid-request.
    void handle(
      msg as {
        id?: number;
        method?: string;
        params?: Record<string, unknown>;
      },
    );
  }
}
