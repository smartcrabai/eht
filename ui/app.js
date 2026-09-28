/**
 * EHT webview frontend (ADR-0010).
 *
 * Runs as a plain ES module inside the Tauri webview (ADR-0010): no build
 * step, no framework, no external assets. The Rust side exposes its API as
 * Tauri commands (`invoke("snake_case_name", {camelCaseArgs})`) and pushes
 * events as one Tauri event, `eht://event`.
 *
 * Vocabulary follows CONTEXT.md: Provider, Session, Workspace, Session Status,
 * Capability Flags, Plan Mode, Magic Word, Grid Block, Visibility Mode.
 */

/** @param {string} id */
const byId = (id) => document.getElementById(id);

/** CONTEXT.md Session Status — exact labels shown in the UI. */
const STATUS_LABELS = {
  running: "Running",
  waitingForInput: "WaitingForInput",
  idle: "Idle",
  error: "Error",
};

/** CONTEXT.md Visibility Mode categories, in display order. */
const CATEGORY_LABELS = {
  toolCall: "Tool Calls",
  userOutput: "Output",
  thought: "Thoughts",
};


const state = {
  /** @type {Array<{id: string, status: string, capabilities: Record<string, boolean>, available: boolean}>} */
  providers: [],
  /** @type {string[]} */
  workspaces: [],
  /** @type {string|null} null = every Workspace. */
  currentWorkspace: null,
  /** @type {Array<{id: string, provider: string, status: string, nativeRef: string, createdAt: string, workspace?: {path: string}, model?: string|null, fastMode?: boolean, reasoningEffort?: string|null}>} */
  sessions: [],
  /** @type {string|null} */
  currentSessionId: null,
  /** Optimistic per-session options awaiting the matching command response. */
  pendingRunOptions: new Map(),
  visibility: {
    toolCall: "rolling",
    userOutput: "rolling",
    thought: "hidden",
    rollingMaxLines: 50,
  },
  /** @type {string[]} */
  magicWords: [],
  /**
   * Client-side only stream logs, keyed by `sessionRef` (the Provider-native
   * ref carried by `stream`/`tool.*` events; a Session maps to it through
   * `session.nativeRef`). Refreshing the window loses them — acceptable.
   * @type {Map<string, {toolCall: string, userOutput: string, thought: string}>}
   */
  logs: new Map(),
  /** Rolling-mode expander state, keyed by `${ref}:${category}`. @type {Set<string>} */
  expanded: new Set(),
  /** Latest Grid Block layout per sessionRef. @type {Map<string, object[]>} */
  grids: new Map(),
  /** Latest plan card per sessionRef. @type {Map<string, object>} */
  plans: new Map(),
  /** Plan Mode badge state per stable Session id. @type {Map<string, {active: boolean, enforced: boolean}>} */
  planMode: new Map(),
  /** Open questions, oldest first. @type {Array<{requestId: string, sessionRef: string, question: string, options?: string[]}>} */
  questions: [],
};

/* ------------------------------------------------------------------ *
 * Tauri commands
 * ------------------------------------------------------------------ */

/** True when the page runs inside the Tauri shell (ADR-0010). */
function hasTauri() {
  const t = globalThis.__TAURI__;
  return (typeof t === "object" || typeof t === "function") && t !== null;
}

/**
 * Invokes a Tauri command. Names are snake_case; arguments are one object
 * with camelCase keys, which Tauri maps onto the Rust snake_case parameters.
 * @param {string} name
 * @param {Record<string, unknown>} [args]
 */
async function call(name, args) {
  const t = globalThis.__TAURI__;
  const invoke = t && t.core ? t.core.invoke : undefined;
  if (typeof invoke !== "function") {
    throw new Error(`command "${name}" is unavailable in this shell`);
  }
  return await invoke(name, args || {});
}

/** @param {unknown} err */
function errText(err) {
  if (err && typeof err === "object" && "message" in err) {
    return String(/** @type {{message: unknown}} */ (err).message);
  }
  return String(err);
}

/**
 * Text of the most recent swallowed command failure. Boot resets it and reads
 * it back to decide whether the connection indicator may claim `online`.
 * @type {string|null}
 */
let lastCallError = null;

/**
 * Runs a command, surfacing any failure as a dismissible toast.
 * @param {() => Promise<T>} fn
 * @returns {Promise<T|undefined>}
 * @template T
 */
async function attempt(fn) {
  try {
    return await fn();
  } catch (err) {
    lastCallError = errText(err);
    toast(lastCallError, "error");
    return undefined;
  }
}

/* ------------------------------------------------------------------ *
 * Toasts
 * ------------------------------------------------------------------ */

/**
 * @param {string} message
 * @param {"error"|"warn"|"info"} [kind]
 */
function toast(message, kind = "info") {
  const host = byId("toasts");
  const node = document.createElement("div");
  node.className = `toast toast-${kind}`;
  const text = document.createElement("span");
  text.className = "toast-text";
  text.textContent = message;
  const close = document.createElement("button");
  close.type = "button";
  close.className = "toast-close";
  close.textContent = "✕";
  close.setAttribute("aria-label", "Dismiss");
  const dismiss = () => node.remove();
  close.addEventListener("click", dismiss);
  node.append(text, close);
  host.append(node);
  setTimeout(dismiss, 10000);
}

/* ------------------------------------------------------------------ *
 * Small helpers
 * ------------------------------------------------------------------ */

const ESCAPES = {
  "&": "&amp;",
  "<": "&lt;",
  ">": "&gt;",
  '"': "&quot;",
  "'": "&#39;",
};

/** @param {string} value */
function escapeHtml(value) {
  return value.replace(/[&<>"']/g, (ch) => ESCAPES[ch]);
}

/** Blocks `javascript:`/`data:` hrefs from model-supplied markdown. */
function safeUrl(url) {
  const trimmed = url.trim();
  return /^(?:https?:|mailto:|[.#/])/i.test(trimmed) ? trimmed : "#";
}

/** @param {string} sessionId */
function sessionById(sessionId) {
  return state.sessions.find((s) => s.id === sessionId);
}

/** Maps a Provider-native `sessionRef` back to a Session id. */
function sessionIdByRef(ref) {
  const found = state.sessions.find((s) => s.nativeRef === ref);
  return found ? found.id : null;
}

function currentSession() {
  return state.currentSessionId
    ? sessionById(state.currentSessionId)
    : undefined;
}

/** The stream key (nativeRef) of the selected Session. */
function currentRef() {
  const session = currentSession();
  return session ? session.nativeRef : null;
}

/** @param {string} ref */
function logsFor(ref) {
  let bucket = state.logs.get(ref);
  if (!bucket) {
    bucket = { toolCall: "", userOutput: "", thought: "" };
    state.logs.set(ref, bucket);
  }
  return bucket;
}

/** Capability Flags of the Provider a Session is bound to. */
function capabilitiesOf(session) {
  const provider = state.providers.find((p) => p.id === session.provider);
  return (provider && provider.capabilities) || {};
}

/** Sessions of the current Workspace (all Workspaces when none is selected). */
function visibleSessions() {
  if (!state.currentWorkspace) return state.sessions;
  return state.sessions.filter(
    (s) => s.workspace && s.workspace.path === state.currentWorkspace,
  );
}

/** Refs whose Session is blocked on an open question (shows WaitingForInput). */
function waitingRefs() {
  return new Set(state.questions.map((q) => q.sessionRef));
}

/** The single open Workspace, or null when the choice is ambiguous. */
function singleWorkspaceFallback() {
  return state.workspaces.length === 1 ? state.workspaces[0] : null;
}

/** @param {string} iso */
function shortTime(iso) {
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return "";
  // toTimeString() is local time ("HH:MM:SS GMT…"), same as the old padding.
  return date.toTimeString().slice(0, 5);
}

/* ------------------------------------------------------------------ *
 * Magic Words (CONTEXT.md — hardcoded list, provided by magicWords())
 * ------------------------------------------------------------------ */

const WORD_CHAR = /[A-Za-z0-9_]/;

/**
 * Whole-word, case-insensitive Magic Word matches, in order of appearance.
 * Mirrors src/domain/magic_words.ts (adjacent word characters disqualify).
 * @param {string} input
 * @param {string[]} words
 */
function findMagicWords(input, words) {
  const lower = input.toLowerCase();
  const matches = [];
  for (const word of words) {
    const needle = String(word).toLowerCase();
    if (needle === "") continue;
    let from = 0;
    for (;;) {
      const start = lower.indexOf(needle, from);
      if (start === -1) break;
      const end = start + needle.length;
      const beforeOk = start === 0 || !WORD_CHAR.test(lower[start - 1]);
      const afterOk = end >= lower.length || !WORD_CHAR.test(lower[end]);
      if (beforeOk && afterOk) matches.push({ word: needle, start, end });
      from = end;
    }
  }
  matches.sort((a, b) => a.start - b.start || a.end - b.end);
  return matches;
}

/** Repaints the composer backdrop so Magic Words highlight as you type. */
function renderComposerHighlight() {
  const composer = byId("composer");
  const backdrop = byId("composer-backdrop");
  const text = composer.value;
  const matches = findMagicWords(text, state.magicWords);
  let html = "";
  let last = 0;
  for (const match of matches) {
    if (match.start < last) continue; // overlapping words: first wins
    html += escapeHtml(text.slice(last, match.start));
    html += `<mark>${escapeHtml(text.slice(match.start, match.end))}</mark>`;
    last = match.end;
  }
  // Trailing newline keeps the backdrop's last line aligned with the textarea.
  html += `${escapeHtml(text.slice(last))}\n`;
  backdrop.innerHTML = html;
  backdrop.scrollTop = composer.scrollTop;

  const hint = byId("magic-hint");
  const found = [...new Set(matches.map((m) => m.word))];
  hint.textContent = found.length ? `Magic Word: ${found.join(", ")}` : "";
}

/* ------------------------------------------------------------------ *
 * Minimal markdown renderer (Grid Block contentType "markdown")
 * ------------------------------------------------------------------ */

/**
 * Inline formatting: code, links, bold, italic; everything else is escaped.
 * Code spans are parked behind U+FFFC (object replacement character) markers
 * so emphasis rules cannot reach inside them.
 */
function renderInline(source) {
  const codes = [];
  let text = source.replace(/`([^`]+)`/g, (_, code) => {
    codes.push(code);
    return `\uFFFC${codes.length - 1}\uFFFC`;
  });
  text = escapeHtml(text);
  text = text.replace(
    /\[([^\]]*)\]\(([^)\s]+)\)/g,
    (_, label, href) => `<a href="${safeUrl(href)}">${label}</a>`,
  );
  text = text.replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
  text = text.replace(/__([^_]+)__/g, "<strong>$1</strong>");
  text = text.replace(/\*([^*]+)\*/g, "<em>$1</em>");
  text = text.replace(/(^|\W)_([^_]+)_(?=\W|$)/g, "$1<em>$2</em>");
  return text.replace(
    /\uFFFC(\d+)\uFFFC/g,
    (_, i) => `<code>${escapeHtml(codes[Number(i)])}</code>`,
  );
}

/**
 * Minimal block renderer: headings, fenced code, bullet/ordered lists and
 * paragraphs. Deliberately small — Grid Block markdown is short content.
 * @param {string} source
 */
function renderMarkdown(source) {
  const lines = String(source).replace(/\r\n?/g, "\n").split("\n");
  const out = [];
  let list = null; // "ul" | "ol"
  let paragraph = [];
  let fence = null; // collected code lines while inside ```

  const flushParagraph = () => {
    if (paragraph.length) {
      out.push(`<p>${renderInline(paragraph.join(" "))}</p>`);
      paragraph = [];
    }
  };
  const closeList = () => {
    if (list) {
      out.push(`</${list}>`);
      list = null;
    }
  };

  for (const line of lines) {
    if (fence !== null) {
      if (/^```/.test(line)) {
        out.push(`<pre><code>${escapeHtml(fence.join("\n"))}</code></pre>`);
        fence = null;
      } else {
        fence.push(line);
      }
      continue;
    }
    if (/^```/.test(line)) {
      flushParagraph();
      closeList();
      fence = [];
      continue;
    }
    const heading = /^(#{1,6})\s+(.*)$/.exec(line);
    if (heading) {
      flushParagraph();
      closeList();
      const level = heading[1].length;
      out.push(`<h${level}>${renderInline(heading[2])}</h${level}>`);
      continue;
    }
    const bullet = /^\s*[-*+]\s+(.*)$/.exec(line);
    const ordered = /^\s*\d+[.)]\s+(.*)$/.exec(line);
    if (bullet || ordered) {
      flushParagraph();
      const wanted = bullet ? "ul" : "ol";
      if (list !== wanted) {
        closeList();
        out.push(`<${wanted}>`);
        list = wanted;
      }
      out.push(`<li>${renderInline((bullet || ordered)[1])}</li>`);
      continue;
    }
    if (line.trim() === "") {
      flushParagraph();
      closeList();
      continue;
    }
    paragraph.push(line.trim());
  }
  if (fence !== null) {
    out.push(`<pre><code>${escapeHtml(fence.join("\n"))}</code></pre>`);
  }
  flushParagraph();
  closeList();
  return out.join("\n");
}

/** Wraps rendered HTML in a self-contained document for `iframe srcdoc`. */
function frameDoc(bodyHtml) {
  return `<!DOCTYPE html><html><head><meta charset="utf-8"><style>
:root { color-scheme: dark; }
body { margin: 0; padding: 10px 12px; background: #1b1e24; color: #d8dbe2;
  font: 13px/1.55 system-ui, -apple-system, "Segoe UI", sans-serif; }
h1, h2, h3, h4, h5, h6 { margin: 0 0 6px; font-size: 14px; letter-spacing: -0.01em; }
h1 { font-size: 17px; } h2 { font-size: 15px; }
p, ul, ol, pre { margin: 0 0 8px; }
ul, ol { padding-left: 18px; }
li { margin: 2px 0; }
a { color: #97a4ff; }
code { font: 12px/1.5 ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  background: #24282f; border-radius: 3px; padding: 1px 4px; }
pre { background: #14161a; border: 1px solid #2b303a; border-radius: 3px;
  padding: 8px 10px; overflow: auto; }
pre code { background: none; padding: 0; }
img { max-width: 100%; }
table { border-collapse: collapse; }
td, th { border: 1px solid #2b303a; padding: 3px 6px; }
</style></head><body>${bodyHtml}</body></html>`;
}

/* ------------------------------------------------------------------ *
 * Workspace bar
 * ------------------------------------------------------------------ */

function renderWorkspaces() {
  const host = byId("workspace-chips");
  host.textContent = "";
  for (const path of [null, ...state.workspaces]) {
    const button = document.createElement("button");
    button.type = "button";
    button.className = "chip";
    if (path) button.classList.add("mono");
    button.textContent = path ? path.replace(/\/+$/, "") : "All Workspaces";
    button.title = path || "Show Sessions from every Workspace";
    button.setAttribute(
      "aria-pressed",
      String(state.currentWorkspace === path),
    );
    button.addEventListener("click", () => {
      state.currentWorkspace = path;
      renderWorkspaces();
      applySessions();
    });
    host.append(button);
  }
}

/* ------------------------------------------------------------------ *
 * Sidebar
 * ------------------------------------------------------------------ */

function renderSidebar() {
  const host = byId("session-list");
  host.textContent = "";
  const sessions = visibleSessions();
  if (sessions.length === 0) {
    const empty = document.createElement("li");
    empty.className = "session-empty-row muted";
    empty.textContent = state.currentWorkspace
      ? "No Sessions in this Workspace."
      : "No Sessions yet.";
    host.append(empty);
    return;
  }
  const waiting = waitingRefs();
  for (const session of sessions) {
    const status = waiting.has(session.nativeRef)
      ? "waitingForInput"
      : session.status;
    const item = document.createElement("li");
    const button = document.createElement("button");
    button.type = "button";
    button.className = "session-row";
    if (session.id === state.currentSessionId) {
      button.classList.add("is-current");
    }
    button.setAttribute(
      "aria-current",
      String(session.id === state.currentSessionId),
    );

    const top = document.createElement("div");
    top.className = "session-row-top";
    const provider = document.createElement("span");
    provider.className = "badge badge-provider";
    provider.textContent = session.provider;
    top.append(provider);
    // Sidebar shows the badge only for enforced Plan Mode; the session header
    // is where a non-enforced Provider is spelled out.
    const plan = state.planMode.get(session.id);
    if (plan && plan.active && plan.enforced) {
      const planBadge = document.createElement("span");
      planBadge.className = "badge badge-plan";
      planBadge.textContent = "Plan";
      top.append(planBadge);
    }
    const time = document.createElement("span");
    time.className = "faint session-time";
    time.textContent = shortTime(session.createdAt);
    top.append(time);

    const bottom = document.createElement("div");
    bottom.className = "session-row-bottom";
    bottom.append(statusEl(status));
    const id = document.createElement("span");
    id.className = "mono faint session-ref";
    id.textContent = session.id.slice(0, 8);
    bottom.append(id);

    button.append(top, bottom);
    button.addEventListener("click", () => selectSession(session.id));
    item.append(button);
    host.append(item);
  }
}

/** Session Status indicator: colored dot + CONTEXT.md label. */
function statusEl(status) {
  const wrap = document.createElement("span");
  wrap.className = "status";
  wrap.dataset.status = status;
  const dot = document.createElement("span");
  dot.className = "dot";
  const label = document.createElement("span");
  label.className = "status-label";
  label.textContent = STATUS_LABELS[status] || status;
  wrap.append(dot, label);
  return wrap;
}

/* ------------------------------------------------------------------ *
 * Provider picker
 * ------------------------------------------------------------------ */

function toggleProviderPicker(force) {
  const picker = byId("provider-picker");
  const open = force === undefined ? picker.hidden : force;
  picker.hidden = !open;
  byId("new-session").setAttribute("aria-expanded", String(open));
  if (open) renderProviderPicker();
}
function renderAuthProviders() {
  const select = byId("auth-provider");
  if (!select) return;
  const previous = select.value;
  const concreteProviders = state.providers.filter((provider) => provider.id !== "auto");
  select.textContent = "";
  if (concreteProviders.length === 0) {
    const empty = document.createElement("option");
    empty.value = "";
    empty.textContent = "No concrete providers reported";
    select.append(empty);
    select.disabled = true;
    byId("auth-command").value = "";
    byId("auth-status").textContent =
      "No concrete providers reported. Refresh after installing or authenticating jcode.";
    return;
  }
  select.disabled = false;
  for (const provider of concreteProviders) {
    const option = document.createElement("option");
    option.value = provider.id;
    option.textContent = provider.available
      ? provider.id
      : `${provider.id} (${provider.status || "not signed in"})`;
    select.append(option);
  }
  select.value = concreteProviders.some((provider) => provider.id === previous)
    ? previous
    : concreteProviders[0].id;
}

/** @param {string} providerId */
function loadAuthCommand(providerId) {
  if (!providerId) return;
  if (providerId === "auto") {
    byId("auth-command").value = "";
    byId("auth-status").textContent =
      "Auto lets jcode pick a signed-in provider and has no login command.";
    return;
  }
  const provider = state.providers.find((entry) => entry.id === providerId);
  byId("auth-command").value = provider?.loginCommand || "";
  byId("auth-status").textContent = provider?.available
    ? "Signed in to jcode. Refresh after changing your jcode login."
    : "Not signed in. Run the command above, then refresh auth status.";
}

function renderProviderPicker() {
  const host = byId("provider-list");
  host.textContent = "";
  if (state.providers.length === 0) {
    const empty = document.createElement("div");
    empty.className = "muted picker-row";
    empty.textContent = "No Providers reported.";
    host.append(empty);
    return;
  }
  for (const provider of state.providers) {
    const row = document.createElement("button");
    row.type = "button";
    row.className = "picker-row";
    row.setAttribute("aria-disabled", String(!provider.available));

    const name = document.createElement("span");
    name.className = "picker-name";
    name.textContent = provider.id;
    row.append(name);

    const note = document.createElement("span");
    note.className = "picker-note faint";
    if (!provider.available) {
      note.textContent = provider.status || "not signed in";
    } else {
      const caps = provider.capabilities || {};
      const bits = [];
      if (caps.supportsNativePlanMode) bits.push("native plan");
      if (caps.supportsMidSessionModelSwitch) bits.push("model switch");
      if (caps.supportsPerToolDisable) bits.push("per-tool disable");
      note.textContent = bits.join(" · ");
    }
    row.append(note);

    row.addEventListener("click", () => {
      if (provider.available) createSession(provider.id);
      else showLoginHint(provider.id);
    });
    host.append(row);
  }
}

/**
 * Displays the `jcode login` line for a Provider in the Authentication panel
 * and a warning toast.
 * @param {string} providerId
 */
function showLoginHint(providerId) {
  const select = byId("auth-provider");
  if ([...select.options].some((option) => option.value === providerId)) {
    select.value = providerId;
  }
  loadAuthCommand(providerId);
  const command = byId("auth-command").value;
  if (command) toast(`Sign in to jcode first: ${command}`, "warn");
}

/** @param {string} providerId */
async function createSession(providerId) {
  const workspacePath = state.currentWorkspace || singleWorkspaceFallback();
  if (!workspacePath) {
    toast(
      "Select a Workspace first — a Session is created in one Workspace.",
      "warn",
    );
    return;
  }
  let session;
  try {
    session = await call("create_session", {
      provider: providerId,
      workspacePath,
    });
  } catch (err) {
    toast(errText(err), "error");
    if (
      state.providers.find((provider) => provider.id === providerId)?.available ===
      false
    ) {
      showLoginHint(providerId);
    }
    return;
  }
  if (!session) return;
  toggleProviderPicker(false);
  await loadSessions();
  if (session.id) selectSession(session.id);
}

/* ------------------------------------------------------------------ *
 * Session view
 * ------------------------------------------------------------------ */

/** @type {Array<{section: HTMLElement, category: string, log: HTMLElement, expander: HTMLElement}>} */
let outputSections = [];

/**
 * Builds one `.output` section per CATEGORY_LABELS entry, in display order,
 * before the Grid Block panel in the scroller. Replaces what used to be
 * three identical copies of the section in index.html.
 */
function renderOutputSections() {
  const anchor = byId("grid-panel");
  for (const [category, label] of Object.entries(CATEGORY_LABELS)) {
    const section = document.createElement("section");
    section.className = "output";
    section.dataset.category = category;

    const head = document.createElement("header");
    head.className = "output-head";
    const title = document.createElement("h3");
    title.textContent = label;
    const seg = document.createElement("div");
    seg.className = "seg";
    seg.setAttribute("role", "group");
    seg.setAttribute("aria-label", `Visibility Mode for ${label}`);
    for (const mode of ["hidden", "rolling", "full"]) {
      const button = document.createElement("button");
      button.type = "button";
      button.dataset.mode = mode;
      button.textContent = mode[0].toUpperCase() + mode.slice(1);
      seg.append(button);
    }
    head.append(title, seg);

    const body = document.createElement("div");
    body.className = "output-body";
    const expander = document.createElement("button");
    expander.type = "button";
    expander.className = "expander";
    expander.hidden = true;
    const log = document.createElement("pre");
    log.className = "log mono";
    body.append(expander, log);

    section.append(head, body);
    anchor.before(section);
  }
}

function collectOutputSections() {
  outputSections = [...document.querySelectorAll(".output")].map((section) => ({
    section,
    category: section.dataset.category,
    log: section.querySelector(".log"),
    expander: section.querySelector(".expander"),
  }));
}

/** @param {string|null} sessionId */
function selectSession(sessionId) {
  state.currentSessionId = sessionId;
  toggleProviderPicker(false);
  renderSidebar();
  renderSessionView();
}

let modelDraftSessionId = null;
let modelDirty = false;

function renderSessionView() {
  const session = currentSession();
  byId("session-empty").hidden = Boolean(session);
  byId("session-body").hidden = !session;
  if (!session) {
    modelDraftSessionId = null;
    modelDirty = false;
    return;
  }

  const ref = session.nativeRef;
  byId("sv-provider").textContent = session.provider;
  byId("sv-ref").textContent = ref;

  const status = waitingRefs().has(ref) ? "waitingForInput" : session.status;
  const holder = byId("sv-status");
  holder.dataset.status = status;
  holder.querySelector(".status-label").textContent = STATUS_LABELS[status] ||
    status;

  const plan = state.planMode.get(session.id) || { active: false, enforced: true };
  const badge = byId("sv-plan-badge");
  badge.hidden = !plan.active;
  badge.textContent = plan.enforced ? "Plan Mode" : "Plan Mode (not enforced)";
  byId("sv-plan-toggle").checked = plan.active;

  // Model input is a local draft: switching Sessions resets it, while push
  // events do not erase text the user is actively editing.
  const modelInput = byId("sv-model");
  if (modelDraftSessionId !== session.id) {
    modelInput.value = session.model || "";
    modelDraftSessionId = session.id;
    modelDirty = false;
  } else if (!modelDirty && document.activeElement !== modelInput) {
    modelInput.value = session.model || "";
  }

  const caps = capabilitiesOf(session);
  byId("sv-model-form").hidden = !caps.supportsMidSessionModelSwitch;
  const optionsPending = state.pendingRunOptions.has(session.id);
  const fastToggle = byId("sv-fast-toggle");
  const reasoningSelect = byId("sv-reasoning-effort");
  fastToggle.checked = Boolean(session.fastMode);
  fastToggle.disabled = optionsPending || !session.fastMode;
  fastToggle.title = session.fastMode
    ? "Fast mode is not supported by jcode-sdk; turn it off to clear the saved preference."
    : "Fast mode is unavailable because jcode-sdk has no per-turn service-tier API.";
  reasoningSelect.value = session.reasoningEffort || "";
  reasoningSelect.disabled = optionsPending;
  const defaultEffort = reasoningSelect.querySelector('option[value=""]');
  defaultEffort.disabled = Boolean(session.reasoningEffort);
  reasoningSelect.title = session.reasoningEffort
    ? "The SDK cannot clear an existing reasoning override; choose None instead."
    : "";

  renderOutputs();
  renderGrid();
  renderPlan();
}

/**
 * Renders the three output categories per Visibility Mode:
 * Hidden → collapsed, Rolling → last `rollingMaxLines` lines with a
 * "show N more" expander (the full log is kept client-side), Full → all.
 */
function renderOutputs() {
  const ref = currentRef();
  const scroller = byId("scroller");
  const pinned = scroller.scrollHeight - scroller.scrollTop -
      scroller.clientHeight < 40;

  for (const entry of outputSections) {
    const mode = state.visibility[entry.category] || "rolling";
    for (const button of entry.section.querySelectorAll(".seg button")) {
      button.setAttribute("aria-pressed", String(button.dataset.mode === mode));
    }
    entry.section.dataset.mode = mode;
    const collapsed = mode === "hidden";
    entry.section.classList.toggle("is-collapsed", collapsed);
    const body = entry.section.querySelector(".output-body");
    body.hidden = collapsed;
    if (collapsed) continue;

    const text = ref ? logsFor(ref)[entry.category] : "";
    const key = `${ref}:${entry.category}`;
    const expanded = state.expanded.has(key);
    const max = Math.max(
      0,
      Math.floor(Number(state.visibility.rollingMaxLines) || 0),
    );
    // A trailing newline is a line terminator, not an extra empty line.
    const trimmed = text.replace(/\r?\n$/, "");
    const lines = trimmed === "" ? [] : trimmed.split(/\r?\n/);
    const rolling = mode === "rolling" && !expanded && lines.length > max;

    entry.log.textContent = rolling
      ? lines.slice(lines.length - max).join("\n")
      : text;
    const hiddenCount = rolling ? lines.length - max : 0;
    if (mode === "rolling" && (rolling || expanded)) {
      entry.expander.hidden = false;
      entry.expander.textContent = expanded
        ? "show last lines only"
        : `show ${hiddenCount} more`;
      entry.expander.dataset.key = key;
    } else {
      entry.expander.hidden = true;
    }
  }
  if (pinned) scroller.scrollTop = scroller.scrollHeight;
}

/** CONTEXT.md Grid Block: 0-indexed row/col origin, colSpan/rowSpan. */
function renderGrid() {
  const ref = currentRef();
  const blocks = ref ? state.grids.get(ref) : null;
  const panel = byId("grid-panel");
  const host = byId("grid-host");
  if (!blocks || blocks.length === 0) {
    panel.hidden = true;
    host.textContent = "";
    return;
  }
  panel.hidden = false;
  host.textContent = "";

  const totalCols = blocks.reduce(
    (max, b) => Math.max(max, (Number(b.col) || 0) + (Number(b.colSpan) || 1)),
    1,
  );
  host.style.gridTemplateColumns = `repeat(${totalCols}, minmax(0, 1fr))`;
  byId("grid-meta").textContent = `${blocks.length} blocks · ${totalCols} cols`;

  const sorted = [...blocks].sort((a, b) => a.row - b.row || a.col - b.col);
  for (const block of sorted) {
    const cell = document.createElement("div");
    cell.className = "grid-cell";
    cell.style.gridColumn = `${(Number(block.col) || 0) + 1} / span ${
      Number(block.colSpan) || 1
    }`;
    cell.style.gridRow = `${(Number(block.row) || 0) + 1} / span ${
      Number(block.rowSpan) || 1
    }`;
    cell.append(gridContent(block));
    host.append(cell);
  }
}

/**
 * Model-supplied Grid Block content never touches the host DOM: html and
 * markdown render inside a sandboxed `iframe srcdoc` (opaque origin, so the
 * Tauri command API stays out of reach), text renders as `<pre>`, image as
 * `<img>` from the content URL.
 */
function gridContent(block) {
  const type = block.contentType;
  if (type === "image") {
    const img = document.createElement("img");
    img.className = "grid-image";
    img.src = safeUrl(String(block.content));
    img.alt = "";
    return img;
  }
  if (type === "html" || type === "markdown") {
    const frame = document.createElement("iframe");
    frame.className = "grid-frame";
    frame.title = type === "html" ? "Generated HTML" : "Generated markdown";
    if (type === "html") {
      // allow-scripts keeps generated HTML apps working; no allow-same-origin.
      frame.setAttribute("sandbox", "allow-scripts");
      frame.srcdoc = String(block.content);
    } else {
      frame.setAttribute("sandbox", "");
      frame.srcdoc = frameDoc(renderMarkdown(String(block.content)));
    }
    return frame;
  }
  const pre = document.createElement("pre");
  pre.className = "grid-text mono";
  pre.textContent = String(block.content);
  return pre;
}

/** ADR-0004 plan card: rendered plan HTML + the 5 options, chosen highlighted. */
function renderPlan() {
  const ref = currentRef();
  const plan = ref ? state.plans.get(ref) : null;
  const panel = byId("plan-panel");
  if (!plan) {
    panel.hidden = true;
    return;
  }
  panel.hidden = false;
  byId("plan-title").textContent = plan.title || "Plan";
  const chosen = byId("plan-chosen");
  chosen.textContent = plan.label
    ? `Chosen: ${plan.choice}. ${plan.label}`
    : "";
  chosen.hidden = !plan.label;
  byId("plan-frame").srcdoc = frameDoc(String(plan.html || ""));

  const list = byId("plan-options");
  list.textContent = "";
  for (const [index, option] of (plan.options || []).entries()) {
    const item = document.createElement("li");
    item.className = "plan-option";
    if (index + 1 === plan.choice) item.classList.add("is-chosen");
    item.textContent = String(option);
    list.append(item);
  }
}

/* ------------------------------------------------------------------ *
 * Question modal (tool.question)
 * ------------------------------------------------------------------ */

function renderQuestion() {
  const layer = byId("modal-layer");
  const pending = state.questions[0];
  if (!pending) {
    layer.close();
    return;
  }
  // showModal() throws when the dialog is already open.
  if (!layer.open) layer.showModal();
  byId("modal-question").textContent = pending.question;
  const sessionId = sessionIdByRef(pending.sessionRef);
  byId("modal-session").textContent = sessionId
    ? `${sessionId.slice(0, 8)} · ${pending.sessionRef}`
    : pending.sessionRef;
  const extra = state.questions.length - 1;
  byId("modal-queue").textContent = extra > 0 ? `+${extra} more waiting` : "";

  const optionHost = byId("modal-options");
  const form = byId("modal-form");
  optionHost.textContent = "";
  const options = Array.isArray(pending.options) ? pending.options : [];
  if (options.length > 0) {
    optionHost.hidden = false;
    form.hidden = true;
    for (const option of options) {
      const button = document.createElement("button");
      button.type = "button";
      button.className = "btn modal-option";
      button.textContent = String(option);
      button.addEventListener("click", () => submitAnswer(String(option)));
      optionHost.append(button);
    }
    optionHost.firstElementChild.focus();
  } else {
    optionHost.hidden = true;
    form.hidden = false;
    const answer = byId("modal-answer");
    answer.value = "";
    answer.focus();
  }
}

/** @param {string} answer */
async function submitAnswer(answer) {
  const pending = state.questions[0];
  if (!pending) return;
  const ok = await attempt(() =>
    call("answer_question", { requestId: pending.requestId, answer })
  );
  if (!ok) return; // modal stays open so the answer is not lost
  state.questions.shift();
  renderQuestion();
  renderSidebar();
  renderSessionView();
}

/* ------------------------------------------------------------------ *
 * Loaders
 * ------------------------------------------------------------------ */

function replaceSessions(sessions) {
  const previousById = new Map(state.sessions.map((session) => [session.id, session]));
  for (const session of sessions) {
    const previous = previousById.get(session.id);
    if (!previous || previous.nativeRef === session.nativeRef) continue;

    const oldLogs = state.logs.get(previous.nativeRef);
    if (oldLogs) {
      const newLogs = state.logs.get(session.nativeRef);
      if (!newLogs) {
        state.logs.set(session.nativeRef, oldLogs);
      } else {
        for (const category of Object.keys(CATEGORY_LABELS)) {
          newLogs[category] = `${oldLogs[category] || ""}${newLogs[category] || ""}`;
        }
      }
      state.logs.delete(previous.nativeRef);
    }
    for (const cache of [state.grids, state.plans]) {
      if (!cache.has(previous.nativeRef)) continue;
      if (!cache.has(session.nativeRef)) {
        cache.set(session.nativeRef, cache.get(previous.nativeRef));
      }
      cache.delete(previous.nativeRef);
    }
  }
  state.sessions = sessions.map((session) => {
    const pending = state.pendingRunOptions.get(session.id);
    return pending ? { ...session, ...pending.desired } : session;
  });
}

async function loadProviders() {
  const providers = await attempt(() => call("list_providers"));
  if (!Array.isArray(providers)) return false;
  state.providers = providers;
  renderAuthProviders();
  if (!byId("provider-picker").hidden) renderProviderPicker();
  const selected = byId("auth-provider").value;
  if (selected) loadAuthCommand(selected);
  return true;
}

async function loadWorkspaces() {
  const workspaces = await attempt(() => call("list_workspaces"));
  if (Array.isArray(workspaces)) state.workspaces = workspaces.map(String);
  if (
    state.currentWorkspace &&
    !state.workspaces.includes(state.currentWorkspace)
  ) {
    state.currentWorkspace = null;
  }
  if (!state.currentWorkspace) {
    state.currentWorkspace = singleWorkspaceFallback();
  }
  renderWorkspaces();
}

async function loadSessions() {
  const sessions = await attempt(() => call("list_sessions"));
  if (Array.isArray(sessions)) replaceSessions(sessions);
  applySessions();
}

/**
 * Re-renders everything that depends on the Session list, keeping the
 * selection on a Session the sidebar filter actually shows.
 */
function applySessions() {
  const visible = visibleSessions();
  const stillListed = state.currentSessionId !== null &&
    visible.some((s) => s.id === state.currentSessionId);
  if (!stillListed) {
    state.currentSessionId = visible.length > 0 ? visible[0].id : null;
  }
  renderSidebar();
  renderSessionView();
}

async function loadVisibility() {
  const visibility = await attempt(() => call("get_visibility"));
  if (visibility && typeof visibility === "object") {
    state.visibility = { ...state.visibility, ...visibility };
  }
  renderOutputs();
}

async function loadMagicWords() {
  const words = await attempt(() => call("magic_words"));
  if (Array.isArray(words)) state.magicWords = words.map(String);
  renderComposerHighlight();
}

/* ------------------------------------------------------------------ *
 * Stream (one Tauri event — ADR-0010 replaces the ADR-0006 socket)
 * ------------------------------------------------------------------ */

/**
 * Updates the connection indicator: dot color from `kind`, text from `label`.
 * @param {"online"|"connecting"|"offline"} kind
 * @param {string} label
 */
function setConnection(kind, label) {
  const host = byId("conn");
  host.dataset.state = kind;
  byId("conn-label").textContent = label;
}

/**
 * Subscribes to the single push channel: the Rust side emits every UI event
 * as `eht://event` carrying `{event, payload}`. The listener lives exactly as
 * long as the webview does; after a reload, the Rust side replays live state.
 * @returns {Promise<() => void>} the unlisten handle
 */
async function subscribeStream() {
  const t = globalThis.__TAURI__;
  if (!t || !t.event || typeof t.event.listen !== "function") {
    throw new Error("the Tauri event API is unavailable in this shell");
  }
  return await t.event.listen("eht://event", (message) => {
    const frame = (message && message.payload) || {};
    handleEvent(frame.event, frame.payload || {});
  });
}

/**
 * @param {string} name
 * @param {Record<string, any>} payload
 */
function handleEvent(name, payload) {
  switch (name) {
    case "sessions": {
      if (Array.isArray(payload.sessions)) replaceSessions(payload.sessions);
      applySessions();
      return;
    }
    case "stream": {
      const category = payload.category;
      if (!(category in CATEGORY_LABELS)) return;
      const bucket = logsFor(String(payload.sessionRef));
      bucket[category] += String(payload.text ?? "");
      if (payload.sessionRef === currentRef()) renderOutputs();
      return;
    }
    case "tool.html": {
      if (!Array.isArray(payload.blocks)) return;
      state.grids.set(String(payload.sessionRef), payload.blocks);
      if (payload.sessionRef === currentRef()) renderGrid();
      return;
    }
    case "tool.question": {
      if (!payload.requestId) return;
      const requestId = String(payload.requestId);
      if (state.questions.some((q) => q.requestId === requestId)) return;
      state.questions.push({
        requestId,
        sessionId: payload.sessionId ? String(payload.sessionId) : undefined,
        sessionRef: String(payload.sessionRef),
        question: String(payload.question ?? ""),
        options: Array.isArray(payload.options)
          ? payload.options.map(String)
          : undefined,
      });
      renderQuestion();
      renderSidebar();
      renderSessionView();
      return;
    }
    case "tool.question.cancelled": {
      if (!payload.requestId) return;
      const requestId = String(payload.requestId);
      state.questions = state.questions.filter(
        (question) => question.requestId !== requestId,
      );
      renderQuestion();
      renderSidebar();
      renderSessionView();
      return;
    }
    case "tool.plan": {
      state.plans.set(String(payload.sessionRef), payload);
      if (payload.sessionRef === currentRef()) renderPlan();
      return;
    }
    case "plan.mode": {
      if (!payload.sessionId) return;
      const sessionId = String(payload.sessionId);
      state.planMode.set(sessionId, {
        active: Boolean(payload.active),
        enforced: payload.enforced !== false,
      });
      renderSidebar();
      if (sessionId === state.currentSessionId) renderSessionView();
      return;
    }
    default:
      return;
  }
}

/* ------------------------------------------------------------------ *
 * Event wiring
 * ------------------------------------------------------------------ */

function wireWorkspaceBar() {
  byId("workspace-form").addEventListener("submit", async (event) => {
    event.preventDefault();
    const input = byId("workspace-path");
    let path = input.value.trim();
    if (path === "") {
      const selected = await attempt(() => call("pick_workspace"));
      if (typeof selected !== "string" || selected === "") return;
      path = selected;
    }
    const result = await attempt(() => call("open_workspace", { path }));
    if (!result) return;
    input.value = "";
    const opened = result.path || path;
    await loadWorkspaces();
    // list_workspaces normally already contains it; keep the chip either way.
    if (!state.workspaces.includes(opened)) {
      state.workspaces = [...state.workspaces, opened];
    }
    state.currentWorkspace = opened;
    renderWorkspaces();
    await loadSessions();
  });
}

function wireSidebar() {
  byId("new-session").addEventListener("click", () => toggleProviderPicker());
}

function wireOutputs() {
  for (const entry of outputSections) {
    for (const button of entry.section.querySelectorAll(".seg button")) {
      button.addEventListener("click", async () => {
        const mode = button.dataset.mode;
        const previous = state.visibility[entry.category];
        state.visibility[entry.category] = mode;
        state.expanded.delete(`${currentRef()}:${entry.category}`);
        renderOutputs();
        const ok = await attempt(() =>
          call("set_visibility", { category: entry.category, mode })
        );
        if (!ok) {
          state.visibility[entry.category] = previous;
          renderOutputs();
        }
      });
    }
    entry.expander.addEventListener("click", () => {
      const key = entry.expander.dataset.key;
      if (!key) return;
      if (state.expanded.has(key)) state.expanded.delete(key);
      else state.expanded.add(key);
      renderOutputs();
    });
  }
}

async function saveRunOptions(sessionId, fastMode, reasoningEffort) {
  const session = sessionById(sessionId);
  if (!session || state.pendingRunOptions.has(sessionId)) return;
  const previous = {
    fastMode: Boolean(session.fastMode),
    reasoningEffort: session.reasoningEffort ?? null,
  };
  const desired = { fastMode: Boolean(fastMode), reasoningEffort };
  state.pendingRunOptions.set(sessionId, { previous, desired });
  Object.assign(session, desired);
  if (state.currentSessionId === sessionId) renderSessionView();

  const result = await attempt(() =>
    call("set_run_options", {
      sessionId,
      fastMode: desired.fastMode,
      reasoningEffort: desired.reasoningEffort,
    })
  );
  const pending = state.pendingRunOptions.get(sessionId);
  if (!pending) return;
  state.pendingRunOptions.delete(sessionId);
  const target = sessionById(sessionId);
  if (!result || typeof result !== "object") {
    if (target) Object.assign(target, pending.previous);
    if (state.currentSessionId === sessionId) renderSessionView();
    return;
  }
  if (target) {
    Object.assign(target, {
      fastMode: Boolean(result.fastMode),
      reasoningEffort: result.reasoningEffort ?? null,
    });
  }
  if (state.currentSessionId === sessionId) renderSessionView();
}

function wireAuth() {
  byId("auth-provider").addEventListener("change", (event) => {
    loadAuthCommand(event.currentTarget.value);
  });
  byId("auth-refresh").addEventListener("click", async () => {
    const refreshed = await loadProviders();
    if (refreshed) toast("Authentication status refreshed.", "info");
  });
  byId("auth-copy").addEventListener("click", async () => {
    const input = byId("auth-command");
    if (!input.value) return;
    try {
      await navigator.clipboard.writeText(input.value);
      toast("Login command copied.", "info");
    } catch {
      input.focus();
      input.select();
      toast("Select the login command to copy it.", "info");
    }
  });
}

function wireSessionActions() {
  byId("sv-interrupt").addEventListener("click", async () => {
    const session = currentSession();
    if (!session) return;
    await attempt(() => call("interrupt", { sessionId: session.id }));
  });

  byId("sv-resume").addEventListener("click", async () => {
    const session = currentSession();
    if (!session) return;
    const ok = await attempt(() =>
      call("resume_session", { sessionId: session.id })
    );
    if (ok)
      toast(
        `Session ${session.id.slice(0, 8)} is ready to resume on the next prompt.`,
        "info",
      );
  });

  byId("sv-plan-toggle").addEventListener("change", async (event) => {
    const session = currentSession();
    const toggle = event.currentTarget;
    if (!session) {
      toggle.checked = false;
      return;
    }
    const requested = toggle.checked;
    const result = await attempt(() =>
      call("set_plan_mode", { sessionId: session.id, active: requested })
    );
    if (!result) {
      toggle.checked = !requested;
      return;
    }
    const enforced = result.enforced !== false;
    const active = requested && enforced;
    if (requested && !enforced) {
      toast("Plan Mode not offered on this Provider", "warn");
    }
    toggle.checked = active;
    state.planMode.set(session.id, { active, enforced });
    renderSidebar();
    renderSessionView();
  });

  byId("sv-fast-toggle").addEventListener("change", (event) => {
    const session = currentSession();
    if (!session) {
      event.currentTarget.checked = false;
      return;
    }
    const effort = byId("sv-reasoning-effort").value || null;
    saveRunOptions(session.id, event.currentTarget.checked, effort);
  });

  byId("sv-reasoning-effort").addEventListener("change", (event) => {
    const session = currentSession();
    if (!session) return;
    const effort = event.currentTarget.value || null;
    saveRunOptions(session.id, Boolean(byId("sv-fast-toggle").checked), effort);
  });

  byId("sv-model").addEventListener("input", () => {
    if (modelDraftSessionId === state.currentSessionId) modelDirty = true;
  });

  byId("sv-model-form").addEventListener("submit", async (event) => {
    event.preventDefault();
    const session = currentSession();
    if (!session) return;
    const sessionId = session.id;
    const input = byId("sv-model");
    const model = input.value.trim();
    if (model === "") return;
    const ok = await attempt(() =>
      call("set_model", { sessionId, model })
    );
    if (ok) {
      const target = sessionById(sessionId);
      if (target) target.model = model;
      if (state.currentSessionId === sessionId) {
        modelDirty = false;
        renderSessionView();
      }
      toast(`Model switched to ${model}.`, "info");
    }
  });
}

function wireComposer() {
  const composer = byId("composer");
  composer.addEventListener("input", renderComposerHighlight);
  composer.addEventListener("scroll", () => {
    byId("composer-backdrop").scrollTop = composer.scrollTop;
  });
  composer.addEventListener("keydown", (event) => {
    if (event.key === "Enter" && !event.shiftKey) {
      event.preventDefault();
      sendPrompt();
    }
  });
  byId("send").addEventListener("click", sendPrompt);
}

async function sendPrompt() {
  const session = currentSession();
  const composer = byId("composer");
  const text = composer.value;
  if (!session || text.trim() === "") return;
  const sessionId = session.id;
  const ok = await attempt(() =>
    call("send_prompt", { sessionId, text })
  );
  if (!ok) return;
  // Echo locally: the composer is cleared, so the prompt would otherwise
  // vanish until the Provider streams it back.
  const current = sessionById(sessionId);
  if (!current) return;
  const bucket = logsFor(current.nativeRef);
  bucket.userOutput += `${bucket.userOutput === "" ? "" : "\n"}› ${text}\n`;
  composer.value = "";
  renderComposerHighlight();
  renderOutputs();
}

function wireQuestionModal() {
  byId("modal-form").addEventListener("submit", (event) => {
    event.preventDefault();
    submitAnswer(byId("modal-answer").value);
  });
}

/* ------------------------------------------------------------------ *
 * Boot
 * ------------------------------------------------------------------ */

async function main() {
  if (!hasTauri()) {
    byId("shell-missing").hidden = false;
    return;
  }
  byId("app").hidden = false;
  setConnection("connecting", "starting");
  renderOutputSections();
  collectOutputSections();
  wireWorkspaceBar();
  wireSidebar();
  wireAuth();
  wireOutputs();
  wireSessionActions();
  wireComposer();
  wireQuestionModal();

  try {
    await subscribeStream();
    await call("stream_reconnected");
  } catch (err) {
    setConnection("offline", errText(err));
    toast(errText(err), "error");
    return;
  }

  lastCallError = null;
  await Promise.all([
    loadProviders(),
    loadWorkspaces(),
    loadVisibility(),
    loadMagicWords(),
  ]);
  await loadSessions();
  renderSessionView();
  // The listener is live; only a failed initial load can still leave the
  // window showing nothing, so that is what the indicator reports.
  if (lastCallError) setConnection("offline", lastCallError);
  else setConnection("online", "live");
}

main();
