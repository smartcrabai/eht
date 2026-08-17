import { assert, assertEquals, assertRejects } from "@std/assert";
import { AdapterHost, AdapterHostError } from "./adapter_host.ts";

const ADAPTER = new URL("./testdata/echo_adapter.ts", import.meta.url).pathname;

/** Resolve once a host event fires for `method`. Register BEFORE start(). */
function waitEvent(host: AdapterHost, method: string): Promise<unknown> {
  return new Promise((resolve) =>
    host.onEvent(method, (params) => resolve(params))
  );
}

function newHost(): AdapterHost {
  return new AdapterHost({ provider: "claude", adapterModule: ADAPTER });
}

Deno.test("adapter host: boots, emits 'started' notification, answers ping", async () => {
  const host = newHost();
  const started = waitEvent(host, "started");
  await host.start();
  await started; // notification emitted on boot (child -> host -> main)
  const pong = await host.call("ping");
  assertEquals(pong, "pong");
  await host.stop();
});

Deno.test("adapter host: 'fail' request rejects with the adapter error", async () => {
  const host = newHost();
  await host.start();
  // Must reject (not resolve); the rejection carries the adapter's message.
  const err = await host.call("fail").then(
    () => {
      throw new Error("expected 'fail' to reject");
    },
    (e: unknown) => e,
  );
  assert(err instanceof Error);
  assert(err.message.includes("boom"));
  await host.stop();
});

Deno.test("adapter host: unexpected child exit rejects pending calls and fires onCrash", async () => {
  const host = newHost();
  const crashed = new Promise<void>((resolve) => host.onCrash(() => resolve()));
  await host.start();
  host.notify("die"); // fixture exits the child
  // Pending request made while the child is going down must reject, not hang.
  await assertRejects(() => host.call("ping"), AdapterHostError);
  await crashed; // crash callback fired
  await host.stop();
});

Deno.test("adapter host: call after crash rejects immediately", async () => {
  const host = newHost();
  host.onCrash(() => {});
  await host.start();
  host.notify("die");
  await assertRejects(() => host.call("ping"), AdapterHostError);
  await assertRejects(() => host.call("ping"), AdapterHostError);
  await host.stop();
});

Deno.test("adapter host: stop() kills the child without firing onCrash", async () => {
  const host = newHost();
  let crashed = false;
  host.onCrash(() => {
    crashed = true;
  });
  await host.start();
  assertEquals(await host.call("ping"), "pong");
  await host.stop();
  // Let any late exit-status resolution run before asserting no crash fired.
  await new Promise((resolve) => setTimeout(resolve, 50));
  assertEquals(crashed, false);
  // Calls after stop are refused, not hung.
  await assertRejects(() => host.call("ping"), AdapterHostError);
});

Deno.test("adapter host: call() before start() rejects, never hangs", async () => {
  const host = newHost();
  await assertRejects(() => host.call("ping"), AdapterHostError);
});

Deno.test("adapter host: malformed stdout line surfaces as crash, rejects pending calls", async () => {
  const host = new AdapterHost({
    provider: "claude",
    adapterModule: ADAPTER,
    args: ["banner"],
  });
  const crashed = new Promise<void>((resolve) => host.onCrash(() => resolve()));
  await host.start();
  await crashed; // banner line killed the channel loudly
  await assertRejects(() => host.call("ping"), AdapterHostError);
  await host.stop();
});

Deno.test("adapter host: stop() rejects in-flight calls", async () => {
  const host = newHost();
  await host.start();
  const pending = host.call("sleep");
  const rejection = assertRejects(() => pending, AdapterHostError, "stopped");
  await host.stop();
  await rejection; // settled by stop(), not by the 5s fixture reply
});

Deno.test("adapter host: restart after crash works and crash isolation survives", async () => {
  const host = newHost();
  let crashes = 0;
  host.onCrash(() => {
    crashes += 1;
  });
  await host.start();
  host.notify("die");
  await new Promise((resolve) => setTimeout(resolve, 100));
  await host.stop();
  // Restart on the same instance: flags must have been reset by start().
  const started = waitEvent(host, "started");
  await host.start();
  await started;
  assertEquals(await host.call("ping"), "pong");
  // A second crash of the new child still fires onCrash and rejects calls.
  host.notify("die");
  await assertRejects(() => host.call("ping"), AdapterHostError);
  await new Promise((resolve) => setTimeout(resolve, 100));
  assertEquals(crashes, 2);
  await host.stop();
});

Deno.test("adapter host: onEvent registered after start() receives later notifications", async () => {
  const host = newHost();
  await host.start();
  const custom = waitEvent(host, "custom"); // registered AFTER start
  await host.call("emit", { hello: 1 });
  assertEquals(await custom, { hello: 1 });
  await host.stop();
});

Deno.test("adapter host: node runtime runs the adapter escape hatch", async () => {
  const host = new AdapterHost({
    provider: "claude",
    adapterModule: new URL("./testdata/echo_adapter.mjs", import.meta.url)
      .pathname,
    runtime: "node",
  });
  const started = waitEvent(host, "started");
  await host.start();
  await started;
  assertEquals(await host.call("ping"), "pong");
  await host.stop();
});

Deno.test("adapter host: crash fires onCrash exactly once per generation", async () => {
  const host = new AdapterHost({
    provider: "claude",
    adapterModule: ADAPTER,
    args: ["banner"],
  });
  let crashes = 0;
  host.onCrash(() => {
    crashes += 1;
  });
  await host.start();
  // Protocol error from the banner line fails the generation…
  await new Promise((resolve) => setTimeout(resolve, 100));
  assertEquals(crashes, 1);
  // …and the child's later exit must not fire a second crash.
  host.notify("die");
  await new Promise((resolve) => setTimeout(resolve, 100));
  assertEquals(crashes, 1);
  await host.stop();
});
