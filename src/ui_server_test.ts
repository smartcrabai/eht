import { assert, assertEquals, assertStringIncludes } from "@std/assert";
import { EhtApp } from "./app.ts";
import { SessionStore, WorkspaceStore } from "./session.ts";
import { UiServer } from "./ui_server.ts";

/** Start a UiServer with an echo tool handler; returns base URL + helpers. */
async function makeServer(
  onTool: (call: { name: string; input: unknown }) => unknown = (call) => ({
    echoed: call.name,
  }),
) {
  const ui = new UiServer();
  const { port, token } = await ui.start((call) =>
    Promise.resolve(onTool(call))
  );
  return { ui, base: `http://127.0.0.1:${port}`, token };
}

Deno.test("GET / serves the webview UI", async () => {
  const { ui, base } = await makeServer();
  try {
    const res = await fetch(`${base}/`);
    assertEquals(res.status, 200);
    assertStringIncludes(res.headers.get("content-type")!, "text/html");
    assertStringIncludes(await res.text(), "<");
  } finally {
    await ui.close();
  }
});

Deno.test("GET serves sibling assets with content types", async () => {
  const { ui, base } = await makeServer();
  try {
    const js = await fetch(`${base}/app.js`);
    assertEquals(js.status, 200);
    assertStringIncludes(js.headers.get("content-type")!, "text/javascript");
    await js.body?.cancel();
    const css = await fetch(`${base}/style.css`);
    assertEquals(css.status, 200);
    assertStringIncludes(css.headers.get("content-type")!, "text/css");
    await css.body?.cancel();
  } finally {
    await ui.close();
  }
});

Deno.test("GET unknown paths and non-GET asset requests 404", async () => {
  const { ui, base } = await makeServer();
  try {
    assertEquals((await fetch(`${base}/nope`)).status, 404);
    assertEquals(
      (await fetch(`${base}/index.html`, { method: "POST" })).status,
      404,
    );
  } finally {
    await ui.close();
  }
});

Deno.test("POST /tool routes to the handler and returns its result", async () => {
  const { ui, base, token } = await makeServer((call) => ({
    echoed: call.name,
    input: call.input,
  }));
  try {
    const res = await fetch(`${base}/tool`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ token, name: "eht_html", input: { n: 1 } }),
    });
    assertEquals(res.status, 200);
    assertEquals(await res.json(), {
      result: { echoed: "eht_html", input: { n: 1 } },
    });
  } finally {
    await ui.close();
  }
});

Deno.test("POST /tool rejects a wrong token and non-POST methods", async () => {
  const { ui, base } = await makeServer();
  try {
    const wrong = await fetch(`${base}/tool`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ token: "nope", name: "eht_html", input: {} }),
    });
    assertEquals(wrong.status, 401);
    assertEquals((await fetch(`${base}/tool`)).status, 405);
  } finally {
    await ui.close();
  }
});

Deno.test("POST /tool validates the body", async () => {
  const { ui, base, token } = await makeServer();
  try {
    const badJson = await fetch(`${base}/tool`, {
      method: "POST",
      body: "not json",
    });
    assertEquals(badJson.status, 400);
    const noName = await fetch(`${base}/tool`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ token, input: {} }),
    });
    assertEquals(noName.status, 400);
  } finally {
    await ui.close();
  }
});

Deno.test("POST /tool maps handler failures to 500 with the message", async () => {
  const { ui, base, token } = await makeServer(() => {
    throw new Error("boom");
  });
  try {
    const res = await fetch(`${base}/tool`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ token, name: "eht_question", input: {} }),
    });
    assertEquals(res.status, 500);
    assertEquals(await res.json(), { error: "boom" });
  } finally {
    await ui.close();
  }
});

Deno.test("POST /tool reaches EhtApp and broadcasts rendered Grid Blocks", async () => {
  const events: Array<{ event: string; payload: unknown }> = [];
  const app = new EhtApp({
    sessions: new SessionStore(),
    workspaces: new WorkspaceStore(),
    stream: {
      broadcast: (event, payload) => events.push({ event, payload }),
    },
    bridge: () => null,
    mcpServerModule: "/unused/mcp_stdio.ts",
  });
  const ui = new UiServer();
  const { port, token } = await ui.start((call) => app.executeTool(call));
  const blocks = [{
    row: 0,
    col: 0,
    colSpan: 1,
    rowSpan: 1,
    contentType: "text",
    content: "from HTTP",
  }];
  try {
    const res = await fetch(`http://127.0.0.1:${port}/tool`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        token,
        name: "eht_html",
        sessionRef: "native-1",
        input: { blocks },
      }),
    });
    assertEquals(res.status, 200);
    assertEquals(await res.json(), { result: { ok: true, rendered: 1 } });
    assertEquals(events, [{
      event: "tool.html",
      payload: { sessionRef: "native-1", blocks },
    }]);
  } finally {
    await ui.close();
    await app.shutdown();
  }
});

Deno.test("authenticated /stream receives broadcasts on the UI server", async () => {
  const { ui, base, token } = await makeServer();
  const socket = new WebSocket(
    `${base.replace("http://", "ws://")}/stream?token=${token}`,
  );
  try {
    await new Promise<void>((resolve, reject) => {
      socket.onopen = () => resolve();
      socket.onerror = () => reject(new Error("WebSocket failed to open"));
    });
    const message = new Promise<string>((resolve) => {
      socket.onmessage = (event) => resolve(String(event.data));
    });
    ui.broadcast("sessions", { sessions: [{ id: "s1" }] });
    assertEquals(JSON.parse(await message), {
      event: "sessions",
      payload: { sessions: [{ id: "s1" }] },
    });
    assertEquals(
      (await fetch(`${base}/stream?token=wrong`)).status,
      401,
    );
    assertEquals(
      (await fetch(`${base}/stream?token=${token}`)).status,
      400,
    );
  } finally {
    socket.close();
    await ui.close();
  }
});

Deno.test("double start throws; close stops serving", async () => {
  const { ui, base } = await makeServer();
  await assertRejectsStarts(ui);
  await ui.close();
  const res = await fetch(`${base}/`).catch((err) => err);
  assert(res instanceof Error); // connection refused after shutdown
});

async function assertRejectsStarts(ui: UiServer): Promise<void> {
  let threw = false;
  try {
    await ui.start(() => Promise.resolve(null));
  } catch {
    threw = true;
  }
  assert(threw, "second start must throw");
}

Deno.test("/stream connect fires onStreamConnect (webview reload hook)", async () => {
  const ui = new UiServer();
  let connects = 0;
  const { port, token } = await ui.start(() => Promise.resolve(null), {
    onStreamConnect: () => {
      connects++;
    },
  });
  try {
    const socket = new WebSocket(
      `ws://127.0.0.1:${port}/stream?token=${token}`,
    );
    await new Promise<void>((resolve, reject) => {
      socket.onopen = () => resolve();
      socket.onerror = () => reject(new Error("WebSocket failed to open"));
    });
    assertEquals(connects, 1);
    socket.close();
  } finally {
    await ui.close();
  }
});
