// Node-runtime fixture adapter (ADR-0006 escape hatch): same protocol as
// echo_adapter.ts but plain JS so `node echo_adapter.mjs` can run it.
import process from "node:process";

let buffer = "";

function send(message) {
  process.stdout.write(JSON.stringify(message) + "\n");
}

function handle(message) {
  if (message.method === "die" && message.id === undefined) {
    process.exit(0);
  }
  if (message.id === undefined) return;
  if (message.method === "ping") {
    send({ id: message.id, result: "pong" });
  } else {
    send({ id: message.id, result: null });
  }
}

send({ method: "started" });

process.stdin.on("data", (chunk) => {
  buffer += chunk.toString("utf8");
  let nl;
  while ((nl = buffer.indexOf("\n")) >= 0) {
    const line = buffer.slice(0, nl);
    buffer = buffer.slice(nl + 1);
    if (!line.trim()) continue;
    try {
      handle(JSON.parse(line));
    } catch {
      // Malformed line — ignore.
    }
  }
});
