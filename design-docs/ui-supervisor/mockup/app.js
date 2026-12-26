"use strict";
/* llxprt-chat. */

const $ = (sel, root) => (root || document).querySelector(sel);
const $$ = (sel, root) => Array.from((root || document).querySelectorAll(sel));

const state = {
  chatId: "design",
  profile: "glimmer-mi300x",
  profileLabel: "glimmer-1.5",
  config: null,
  auth: { codex: "signed out", openai: "signed out", anthropic: "signed out", google: "signed out", local: "none needed" },
  turn: 1000,
  paused: false,
  running: false,
  queue: [],
  queueOpen: true,
  thinkingMode: "folded",
  expandedThinking: new Set(),
  expandedTools: new Set(),
  expandedToolItems: new Set(),
  lastPrompt: {
    turn: 1000, profile: "glimmer-mi300x", model: "glimmer-1.5", status: "completed",
    text: "Why did the reader jump to the bottom when new output arrived while I was reading an older reply? I want the viewport to stay put and only follow when I am already at the bottom. Also show me where tool calls belong in the conversation, not as a separate log."
  },
  pastes: new Map(),
  nextPasteId: 1,
  liveNodes: []
};

/* ---------- Status values and worktrees (local data) ---------- */
const DISK_FREE_GIB = 42;
const MEM_USED_GIB = 9.2;
const MEM_TOTAL_GIB = 16;

let worktrees = [
  { id: "wt-main", branch: "main", path: "~/projects/llxprt-code-rs", repository: "llxprt-code-rs", project: "llxprt-code-rs", session: "design", owner: "you", created: "2026-11-02 09:12", lastWrite: "2026-12-22 08:04", lastUsed: "2026-12-22 08:02", scope: "tracked", isMain: true, isCurrent: true, queued: false, locked: false, dirty: false, ahead: 0, pushed: true, upstream: "origin/main", mergedInto: null, untracked: 0, ignored: 2, hasValuableLocalFiles: false, freshness: "known" },
  { id: "wt-status", branch: "feat/status-bar", path: "~/projects/llxprt-code-rs-worktrees/status-bar", repository: "llxprt-code-rs", project: "llxprt-code-rs", session: "design", owner: "you", created: "2026-12-21 16:40", lastWrite: "2026-12-22 08:01", lastUsed: "2026-12-22 07:41", scope: "tracked", isMain: false, isCurrent: false, queued: false, locked: false, dirty: true, ahead: 1, pushed: true, upstream: "origin/feat/status-bar", mergedInto: null, untracked: 1, ignored: 3, hasValuableLocalFiles: false, freshness: "known" },
  { id: "wt-queue", branch: "feat/queue-polish", path: "~/projects/llxprt-code-rs-worktrees/queue-polish", repository: "llxprt-code-rs", project: "llxprt-code-rs", session: "queue and pastes", owner: "you", created: "2026-12-05 11:18", lastWrite: "2026-12-07 15:02", lastUsed: "2026-12-08 14:20", scope: "tracked", isMain: false, isCurrent: false, queued: false, locked: false, dirty: false, ahead: 0, pushed: true, upstream: "origin/feat/queue-polish", mergedInto: "main", untracked: 0, ignored: 0, hasValuableLocalFiles: false, freshness: "known" },
  { id: "wt-docs", branch: "feat/docs-sync", path: "~/projects/llxprt-code-rs-worktrees/docs-sync", repository: "llxprt-code-rs", project: "llxprt-code-rs", session: "profiles and auth", owner: "you", created: "2026-12-19 10:05", lastWrite: "2026-12-21 12:44", lastUsed: "2026-12-21 12:44", scope: "tracked", isMain: false, isCurrent: false, queued: false, locked: false, dirty: false, ahead: 2, pushed: true, upstream: "origin/feat/docs-sync", mergedInto: null, untracked: 0, ignored: 0, hasValuableLocalFiles: false, freshness: "known" },
  { id: "wt-scroll", branch: "fix/scrollback-anchor", path: "~/projects/llxprt-code-rs-worktrees/scrollback-anchor", repository: "llxprt-code-rs", project: "llxprt-code-rs", session: "scrollback reading", owner: "you", created: "2026-12-15 13:30", lastWrite: "2026-12-19 09:12", lastUsed: "2026-12-19 09:12", scope: "tracked", isMain: false, isCurrent: false, queued: false, locked: false, dirty: false, ahead: 1, pushed: null, upstream: null, mergedInto: "unknown", untracked: 3, ignored: 2, hasValuableLocalFiles: false, freshness: "stale" },
  { id: "wt-live", branch: "feat/scroll-preview", path: "~/projects/llxprt-code-rs-worktrees/scroll-preview", repository: "llxprt-code-rs", project: "llxprt-code-rs", session: "scrollback reading", owner: "you", created: "2026-12-22 07:55", lastWrite: "2026-12-22 08:05", lastUsed: "2026-12-22 08:05", scope: "tracked", isMain: false, isCurrent: false, queued: false, locked: false, dirty: false, ahead: 0, pushed: false, upstream: null, mergedInto: null, untracked: 0, ignored: 0, hasValuableLocalFiles: false, freshness: "known" },
  { id: "wt-exp", branch: "exp/local-notes", path: "~/worktrees/exp-local-notes", repository: "llxprt-code-rs", project: "llxprt-code-rs", session: "none", owner: "you", created: "2026-12-18 18:20", lastWrite: "2026-12-20 21:03", lastUsed: "2026-12-20 21:03", scope: "external", isMain: false, isCurrent: false, queued: false, locked: true, dirty: false, ahead: 0, pushed: null, upstream: null, mergedInto: "unknown", untracked: 12, ignored: 4, hasValuableLocalFiles: true, freshness: "known" },
  { id: "wt-old", branch: "old/experiment", path: "~/projects/llxprt-code-rs-worktrees/old-experiment", repository: "llxprt-code-rs", project: "llxprt-code-rs", session: "none", owner: "unknown", created: "2026-11-20 14:00", lastWrite: "2026-11-28 10:11", lastUsed: "unknown", scope: "tracked", isMain: false, isCurrent: false, queued: false, locked: false, dirty: false, ahead: 0, pushed: null, upstream: null, mergedInto: "unknown", untracked: 0, ignored: 0, hasValuableLocalFiles: false, freshness: "unknown" }
];
let lastRemovalNote = "";

const PROVIDERS = [
  { id: "local", label: "Local (loopback)", authKind: "none needed",
    models: [
      { id: "glimmer-1.5", desc: "Local model" },
      { id: "dsflash", desc: "Local default model" },
      { id: "qwen4-mi300x", desc: "Local Qwen model" }
    ] },
  { id: "openai", label: "OpenAI", authKind: "device login",
    models: [
      { id: "gpt-5.1", desc: "General model" },
      { id: "gpt-5-codex", desc: "Code model" },
      { id: "o4-mini", desc: "Reasoning model" }
    ] },
  { id: "anthropic", label: "Anthropic", authKind: "device login",
    models: [
      { id: "claude-opus-4.5", desc: "Large model" },
      { id: "claude-sonnet-4.5", desc: "Balanced model" },
      { id: "claude-haiku-4.5", desc: "Fast model" }
    ] },
  { id: "google", label: "Google", authKind: "device login",
    models: [
      { id: "gemini-3-pro", desc: "Large model" },
      { id: "gemini-3-flash", desc: "Fast model" },
      { id: "gemini-2.5-pro", desc: "Previous model" }
    ] }
];
function providerById(id) { return PROVIDERS.find((p) => p.id === id) || PROVIDERS[0]; }
const STATUS_FIELDS = [
  { id: "dir", label: "Directory" },
  { id: "branch", label: "Branch" },
  { id: "disk", label: "Disk free" },
  { id: "memory", label: "Memory" },
  { id: "context", label: "Context" },
  { id: "worktrees", label: "Worktrees" },
  { id: "session", label: "Session" },
  { id: "model", label: "Model" },
  { id: "mode", label: "Mode" },
  { id: "turn", label: "Turn" },
  { id: "follow", label: "Follow" },
  { id: "queue", label: "Queue" },
  { id: "hint", label: "Ctrl+K hint" }
];
// mode, turn, follow, and queue stay toggleable but off by default so the
// default bar fits in two rows at 80 usable columns.
const STATUS_DEFAULTS = ["dir", "branch", "disk", "memory", "context", "worktrees", "session", "model", "hint"];
let statusConfig = STATUS_DEFAULTS.slice();
let statusDraft = null;
function currentWorktree() {
  return worktrees.find((wt) => wt.isCurrent) || worktrees.find((wt) => wt.isMain) || worktrees[0] || null;
}
function shortPath(p) {
  const parts = String(p).split("/").filter(Boolean);
  return parts.length > 3 ? parts.slice(-2).join("/") : p;
}
function statusFieldValue(id) {
  const chat = currentChat();
  const wt = currentWorktree();
  switch (id) {
    case "dir": return wt ? shortPath(wt.path) : "no worktree";
    case "branch": return wt ? "git:" + wt.branch : "no worktree";
    case "disk": return DISK_FREE_GIB + "GiB free";
    case "memory": return "mem " + MEM_USED_GIB.toFixed(1) + "/" + MEM_TOTAL_GIB + "GiB";
    case "context": {
      const limit = state.config ? state.config.contextWindow : 131072;
      const used = contextUsedFor(chat);
      return "ctx " + formatTokens(used) + "/" + formatTokens(limit);
    }
    case "worktrees": return "wt " + worktrees.length;
    case "session": return chat ? chat.name : state.chatId;
    case "model": return state.config ? state.config.model : state.profileLabel;
    case "mode": return state.paused ? "paused" : state.running ? "running" : "idle";
    case "turn": return "turn " + state.turn;
    case "follow": return state.following ? "following" : "reading";
    case "queue": return state.queue.length ? "queued " + state.queue.length : "queue 0";
    case "hint": return "Ctrl+K";
    default: return id;
  }
}
function contextUsedFor(chat) {
  if (!chat) return 0;
  if (chat.id === "design") return 41230;
  if (chat.id === "queue-pastes") return 18210;
  if (chat.id === "profiles-auth") return 24480;
  if (chat.id === "scrollback") return 12840;
  return Math.max(0, (chat.turn || 0) * 1200);
}
function formatTokens(n) {
  if (n >= 1000) return (n / 1000).toFixed(n % 1000 === 0 ? 0 : 1).replace(/\.0$/, "") + "k";
  return String(n);
}
function defaultConfig(provider, model) {
  return { provider: provider || "local", model: model || "glimmer-1.5", temperature: 0.7, maxTokens: 4096, contextWindow: 131072, thinking: "medium", topP: 0.95, streaming: true, systemPrompt: "" };
}
function configLabel(cfg) { return providerById(cfg.provider).label + " · " + cfg.model; }
let savedProfiles = [
  { name: "glimmer-mi300x", config: defaultConfig("local", "glimmer-1.5") },
  { name: "CODEX_PROFILE", config: defaultConfig("openai", "gpt-5-codex") },
  { name: "dsflash-mi300x", config: defaultConfig("local", "dsflash") }
];
let newChatCounter = 0;
// One in-flight turn per chat. Each entry owns its timer and its
// live elements, so a turn completes in the chat that started it even
// after a switch away. state holds only the current chat's view.
const turnTimers = new Map(); // chatId -> timer id
const liveByChat = new Map(); // chatId -> { user, live, turnNo, kind, steps, wasFollowing }

function blankChatSnapshot() {
  return {
    turn: 0, paused: false, running: false, queue: [], queueOpen: true,
    thinkingMode: "folded", expandedThinking: new Set(), expandedTools: new Set(),
    expandedToolItems: new Set(), following: true, lastPrompt: null,
    pastes: new Map(), nextPasteId: 1, liveNodes: [], liveUserNodes: [], draft: "", caretStart: 0, caretEnd: 0,
    scrollTop: 0, winLo: 1, winHi: 0
  };
}
function chatsStore() {
  if (!chatsStore.list) {
    chatsStore.list = [
      Object.assign({ id: "design", name: "design", kind: "design", total: 1000, config: defaultConfig("local", "glimmer-1.5"), profile: "glimmer-mi300x" }, blankChatSnapshot()),
      Object.assign({ id: "queue-pastes", name: "queue and pastes", kind: "history", total: 6, config: defaultConfig("local", "glimmer-1.5"), profile: "glimmer-mi300x" }, blankChatSnapshot()),
      Object.assign({ id: "profiles-auth", name: "profiles and auth", kind: "history", total: 5, config: defaultConfig("openai", "gpt-5-codex"), profile: "CODEX_PROFILE" }, blankChatSnapshot()),
      Object.assign({ id: "scrollback", name: "scrollback reading", kind: "history", total: 4, config: defaultConfig("local", "dsflash"), profile: "dsflash-mi300x" }, blankChatSnapshot())
    ];
    // design chat starts at the latest history window, as before
    const d = chatsStore.list[0];
    d.turn = 1000; d.winLo = 996; d.winHi = 1000;
    d.lastPrompt = { turn: 1000, profile: "glimmer-mi300x", model: "glimmer-1.5", status: "completed", text: state.lastPrompt.text };
    ["queue-pastes", "profiles-auth", "scrollback"].forEach((id) => {
      const c = chatsStore.list.find((x) => x.id === id);
      c.turn = c.total; c.winLo = 1; c.winHi = c.total;
      const first = historyTurns(id)[1];
      if (first) c.lastPrompt = { turn: 1, profile: c.profile, model: c.config.model, status: "completed", text: first[0].paragraphs[0] };
    });
  }
  return chatsStore.list;
}
function currentChat() { return chatsStore().find((c) => c.id === state.chatId) || chatsStore()[0]; }
function currentTotal() { return currentChat().total; }
function historyTurns(id) {
  const M = (m) => m;
  const data = {
    "queue-pastes": {
      1: [ { role: "user", id: "qp1u", meta: "turn 1 · glimmer-1.5", paragraphs: ["Queue two prompts while a turn runs. What order do they run in?"] },
           { role: "assistant", id: "qp1a", meta: "turn 1 · glimmer-1.5", thinking: "FIFO, one outstanding turn per chat.", paragraphs: ["First in, first out. A queued prompt starts only after the running turn ends."], summary: "0 tool calls · 8.1 s" } ],
      2: [ { role: "user", id: "qp2u", meta: "turn 2 · glimmer-1.5", paragraphs: ["Can I keep typing while a turn runs?"] },
           { role: "assistant", id: "qp2a", meta: "turn 2 · glimmer-1.5", thinking: "Draft is independent of the running turn.", paragraphs: ["Yes. Type while a turn runs. Send queues the prompt instead of starting a second turn."], summary: "0 tool calls · 6.4 s" } ],
      3: [ { role: "user", id: "qp3u", meta: "turn 3 · glimmer-1.5", paragraphs: ["Paste a long block and show me what the composer does."] },
           { role: "assistant", id: "qp3a", meta: "turn 3 · glimmer-1.5", thinking: "Large pastes become inline markers.", paragraphs: ["Four or more lines, or 1000 or more characters, becomes a marker inline. The body expands exactly where the marker sits, on send or queue."], summary: "0 tool calls · 7.2 s" } ],
      4: [ { role: "user", id: "qp4u", meta: "turn 4 · glimmer-1.5", paragraphs: ["Show the paste marker format for a four line block."] },
           { role: "assistant", id: "qp4a", meta: "turn 4 · glimmer-1.5", thinking: "Marker carries line count and id.", paragraphs: ["It reads [4 lines pasted #1]. The marker stays in the draft until send, queue, edit, or removal."], summary: "0 tool calls · 5.9 s" } ],
      5: [ { role: "user", id: "qp5u", meta: "turn 5 · glimmer-1.5", paragraphs: ["What happens when I remove a paste marker?"] },
           { role: "assistant", id: "qp5a", meta: "turn 5 · glimmer-1.5", thinking: "Removing the marker drops only its body.", paragraphs: ["The marker and its body go away. Nothing is appended elsewhere, and the rest of the draft stays put."], summary: "0 tool calls · 6.1 s" } ],
      6: [ { role: "user", id: "qp6u", meta: "turn 6 · glimmer-1.5", paragraphs: ["Pause the queue and tell me what resumes it."] },
           { role: "assistant", id: "qp6a", meta: "turn 6 · glimmer-1.5", thinking: "Pause holds queued prompts, not the draft.", paragraphs: ["Pause holds the queue. Resume starts the next queued prompt when no turn is running."], summary: "0 tool calls · 5.5 s" } ]
    },
    "profiles-auth": {
      1: [ { role: "user", id: "pa1u", meta: "turn 1 · gpt-5-codex", paragraphs: ["Which profile should I switch to for a code task?"] },
           { role: "assistant", id: "pa1a", meta: "turn 1 · gpt-5-codex", thinking: "Check saved profiles before answering.", paragraphs: ["CODEX_PROFILE uses the OpenAI code model. Sign in with device login first, then switch profile between turns."], summary: "0 tool calls · 7.0 s" } ],
      2: [ { role: "user", id: "pa2u", meta: "turn 2 · gpt-5-codex", paragraphs: ["Does signing in store a password in chat?"] },
           { role: "assistant", id: "pa2a", meta: "turn 2 · gpt-5-codex", thinking: "Chat shows state only.", paragraphs: ["No. Chat shows only signed in or signed out. The CLI store holds the credential, and chat passes the local login flag on each turn."], summary: "0 tool calls · 6.8 s" } ],
      3: [ { role: "user", id: "pa3u", meta: "turn 3 · gpt-5-codex", paragraphs: ["List the models by provider so I can pick one."] },
           { role: "assistant", id: "pa3a", meta: "turn 3 · gpt-5-codex", thinking: "Pick provider, then model, then configure.", paragraphs: ["Choose a provider, browse its models, then open Configure model to set temperature, limits, and thinking before using it."], summary: "0 tool calls · 7.4 s" } ],
      4: [ { role: "user", id: "pa4u", meta: "turn 4 · gpt-5-codex", paragraphs: ["Can I try a configuration without saving a profile?"] },
           { role: "assistant", id: "pa4a", meta: "turn 4 · gpt-5-codex", thinking: "Use applies only to this chat.", paragraphs: ["Yes. Configure model, then use this configuration. It applies to this chat only. Save profile only when you want to keep it."], summary: "0 tool calls · 6.2 s" } ],
      5: [ { role: "user", id: "pa5u", meta: "turn 5 · gpt-5-codex", paragraphs: ["If I change profile while a prompt is queued, what happens to that prompt?"] },
           { role: "assistant", id: "pa5a", meta: "turn 5 · gpt-5-codex", thinking: "Queued prompts keep their snapshot.", paragraphs: ["The queued prompt keeps the profile and model it was queued with. The new profile applies to prompts sent after the change."], summary: "0 tool calls · 6.9 s" } ]
    },
    "scrollback": {
      1: [ { role: "user", id: "sb1u", meta: "turn 1 · dsflash", paragraphs: ["When new output arrives while I read an older reply, should the view move?"] },
           { role: "assistant", id: "sb1a", meta: "turn 1 · dsflash", thinking: "Pin the first visible offset.", paragraphs: ["No. Pin the first visible source offset. Show a new-output row and let End return to live text."], summary: "0 tool calls · 6.0 s" } ],
      2: [ { role: "user", id: "sb2u", meta: "turn 2 · dsflash", paragraphs: ["How do I page through older turns?"] },
           { role: "assistant", id: "sb2a", meta: "turn 2 · dsflash", thinking: "Page near an edge, on demand.", paragraphs: ["Page up or down near an edge loads the next page on demand. The transcript does not load every turn up front."], summary: "0 tool calls · 5.8 s" } ],
      3: [ { role: "user", id: "sb3u", meta: "turn 3 · dsflash", paragraphs: ["Where do tool calls belong in the reply?"] },
           { role: "assistant", id: "sb3a", meta: "turn 3 · dsflash", thinking: "Fold tools inline.", paragraphs: ["Inline in the reply, one folded row per group. Expand in place for arguments and results."], tools: [{ name: "read_file", arg: "design-docs/ui-supervisor/transcript-scrollback.md", args: '{ "path": "design-docs/ui-supervisor/transcript-scrollback.md" }', result: "Anchor first visible offset. Page near an edge." }], summary: "1 tool call · 9.3 s" } ],
      4: [ { role: "user", id: "sb4u", meta: "turn 4 · dsflash", paragraphs: ["What is the reading position when I switch chats and come back?"] },
           { role: "assistant", id: "sb4a", meta: "turn 4 · dsflash", thinking: "Restore paging and scroll per chat.", paragraphs: ["Each chat keeps its own paging window and reading position. Switching back restores where you left off."], summary: "0 tool calls · 6.5 s" } ]
    }
  };
  return data[id] || {};
}
function historyTurnFor(n) {
  const chat = currentChat();
  if (chat.kind === "design") return historyTurn(n);
  return historyTurns(chat.id)[n] || [];
}

function esc(s) {
  return String(s).replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
}
function later(fn, ms) { return setTimeout(fn, ms); }

/* ---------- Elements ---------- */
const transcriptEl = $("#transcript");
const innerEl = $("#transcript-inner");
const composer = $("#composer");
const statusEl = $("#status");
const overlay = $("#overlay");
const panelHost = $("#panel-host");

/* ---------- Per-chat snapshot / restore ---------- */
function snapshotCurrentChat() {
  const chat = chatsStore().find((c) => c.id === state.chatId);
  if (!chat) return;
  chat.turn = state.turn; chat.paused = state.paused; chat.running = state.running;
  chat.queue = state.queue; chat.queueOpen = state.queueOpen;
  chat.thinkingMode = state.thinkingMode; chat.expandedThinking = state.expandedThinking;
  chat.expandedTools = state.expandedTools; chat.expandedToolItems = state.expandedToolItems;
  chat.following = state.following; chat.lastPrompt = state.lastPrompt;
  chat.pastes = state.pastes; chat.nextPasteId = state.nextPasteId;
  const info = liveByChat.get(chat.id);
  chat.liveNodes = state.liveNodes.slice();
  chat.liveUserNodes = (state.liveUserNodes || []).slice();
  if (info) {
    if (info.live && !chat.liveNodes.includes(info.live)) chat.liveNodes.push(info.live);
    if (info.user && !chat.liveUserNodes.includes(info.user)) chat.liveUserNodes.push(info.user);
  }
  chat.draft = composer.value; chat.caretStart = composer.selectionStart || 0; chat.caretEnd = composer.selectionEnd || 0;
  chat.scrollTop = transcriptEl.scrollTop; chat.winLo = win.lo; chat.winHi = win.hi;
  chat.profile = state.profile; chat.profileLabel = state.profileLabel;
  if (state.config) chat.config = JSON.parse(JSON.stringify(state.config));
}
function loadChatIntoState(chat) {
  state.chatId = chat.id; state.turn = chat.turn; state.paused = chat.paused; state.running = chat.running;
  state.queue = chat.queue; state.queueOpen = chat.queueOpen; state.thinkingMode = chat.thinkingMode;
  state.expandedThinking = chat.expandedThinking; state.expandedTools = chat.expandedTools;
  state.expandedToolItems = chat.expandedToolItems; state.following = chat.following;
  state.lastPrompt = chat.lastPrompt; state.pastes = chat.pastes; state.nextPasteId = chat.nextPasteId;
  state.liveNodes = chat.liveNodes; state.liveUserNodes = chat.liveUserNodes || []; state.profile = chat.profile; state.profileLabel = chat.profileLabel;
  state.config = chat.config ? JSON.parse(JSON.stringify(chat.config)) : defaultConfig("local", "glimmer-1.5");
  if (!state.profileLabel) state.profileLabel = state.config.model;
  win.lo = chat.winLo; win.hi = chat.winHi;
}
function applyConfig(cfg, name) {
  state.config = JSON.parse(JSON.stringify(cfg));
  state.profile = name || state.profile;
  state.profileLabel = cfg.model;
  updateStatus();
}

/* ---------- Status ---------- */
function statusBarWidthCh() {
  // Usable columns inside #app: viewport minus the 1ch padding on each side.
  // Measured from the element, not assumed, so resize and font changes reflow.
  const app = document.getElementById("app");
  if (!app || !statusEl) return 80;
  const cs = getComputedStyle(statusEl);
  const probe = document.createElement("span");
  probe.style.cssText = "position:absolute;visibility:hidden;white-space:pre;font:inherit";
  probe.textContent = "0".repeat(10);
  statusEl.appendChild(probe);
  const ch = probe.getBoundingClientRect().width / 10 || 8;
  probe.remove();
  const pad = (parseFloat(cs.paddingLeft) || 0) + (parseFloat(cs.paddingRight) || 0);
  const usable = Math.floor((app.getBoundingClientRect().width - pad) / ch);
  return Math.max(10, usable);
}
function renderStatusBar(fields, preview) {
  const parts = (fields || statusConfig).map(statusFieldValue);
  const max = statusBarWidthCh();
  const rows = [];
  let cur = "";
  parts.forEach((p) => {
    if (!cur) cur = p;
    else if ((cur + "  " + p).length <= max) cur += "  " + p;
    else { rows.push(cur); cur = p; }
  });
  if (cur) rows.push(cur);
  if (!rows.length) rows.push("status bar hidden");
  statusEl.innerHTML = rows.map((r) => '<span class="st-row">' + esc(r) + "</span>").join("");
  statusEl.classList.toggle("preview", Boolean(preview));
  statusEl.setAttribute("aria-label", "status bar" + (preview ? " preview" : ""));
  return rows;
}
function updateStatus() {
  if (!statusDraft) renderStatusBar(statusConfig);
  renderQueueHeader();
}
function renderQueueHeader() {
  const q = $("#queue"); if (!q) return;
  const count = $("#queue-count"); if (count) count.textContent = state.queue.length ? "(" + state.queue.length + ")" : "";
  const st = $("#queue-state"); if (st) st.textContent = state.paused ? "· paused" : state.running ? "· running" : "";
  const toggle = $("#queue-toggle"); if (toggle) toggle.setAttribute("aria-expanded", String(state.queueOpen));
  const caret = toggle && $(".caret", toggle); if (caret) caret.textContent = state.queueOpen ? "▾" : "▸";
  const list = $("#queue-list"); if (list) list.hidden = !state.queueOpen;
  const pb = $("#queue-pause-btn"); if (pb) pb.textContent = state.paused ? "resume" : "pause";
}
function setSep() { $("#sep").textContent = "─".repeat(200); }
let resizeSettling = false;
let resizeTimer = null;
window.addEventListener("resize", () => {
  setSep();
  if (resizeTimer) clearTimeout(resizeTimer);
  resizeTimer = setTimeout(onResizeReflow, 60);
  // The browser may re-clamp scrollTop on the next layout pass after this
  // handler returns; guard against the scroll handler flipping follow.
  resizeSettling = true;
  setTimeout(() => { resizeSettling = false; }, 500);
});

/* ---------- Transcript rendering ---------- */
function renderMessage(m) {
  const div = document.createElement("article");
  div.className = "msg";
  if (m.id) div.dataset.id = m.id;
  const head = document.createElement("div");
  head.className = "msg-head";
  const role = document.createElement("span");
  role.className = "role";
  role.textContent = m.role === "user" ? "You" : "llxprt";
  head.appendChild(role);
  if (m.meta) {
    const meta = document.createElement("span");
    meta.className = "msg-meta";
    meta.textContent = m.meta;
    head.appendChild(meta);
  }
  if (m.replay) {
    const b = document.createElement("span"); b.className = "tag"; b.textContent = "replayed"; head.appendChild(b);
  }
  if (m.live) {
    const b = document.createElement("span"); b.className = "live-dot"; b.textContent = "* running"; head.appendChild(b);
  }
  div.appendChild(head);

  const body = document.createElement("div");
  body.className = "body";
  if (m.thinking && state.thinkingMode !== "hidden") {
    body.appendChild(renderThinking(m.thinking, m.id || ""));
  }
  (m.paragraphs || []).forEach((p) => {
    const el = document.createElement("p"); el.textContent = p; body.appendChild(el);
  });
  if (m.code) {
    const pre = document.createElement("pre"); pre.textContent = m.code; body.appendChild(pre);
  }
  if (m.tools && m.tools.length) body.appendChild(renderToolGroup(m.tools, m.id || ""));
  if (m.error) {
    const e = document.createElement("div");
    e.className = "err-line";
    e.textContent = "! " + m.error;
    body.appendChild(e);
  }
  if (m.summary) {
    const s = document.createElement("div");
    s.className = "summary-line";
    s.textContent = m.summary;
    body.appendChild(s);
  }
  div.appendChild(body);
  return div;
}

function renderThinking(text, ownerId) {
  const wrap = document.createElement("div");
  wrap.className = "think";
  const key = ownerId + ":thinking";
  const open = state.thinkingMode === "expanded" || state.expandedThinking.has(key);
  const head = document.createElement("button");
  head.type = "button";
  head.className = "think-head";
  head.setAttribute("aria-expanded", String(open));
  head.innerHTML = '<span class="caret" aria-hidden="true">' + (open ? "▾" : "▸") + '</span><span class="tlabel">thinking</span>';
  const bodyEl = document.createElement("div");
  bodyEl.className = "think-body";
  bodyEl.textContent = text;
  if (!open) bodyEl.hidden = true;
  head.addEventListener("click", () => {
    if (state.thinkingMode === "expanded") return;
    const nowOpen = !state.expandedThinking.has(key);
    if (nowOpen) state.expandedThinking.add(key); else state.expandedThinking.delete(key);
    bodyEl.hidden = !nowOpen;
    head.setAttribute("aria-expanded", String(nowOpen));
    const caret = $(".caret", head); if (caret) caret.textContent = nowOpen ? "▾" : "▸";
  });
  wrap.appendChild(head);
  wrap.appendChild(bodyEl);
  return wrap;
}

function renderToolGroup(tools, ownerId) {

  const wrap = document.createElement("div");
  wrap.className = "tool-group";
  const key = ownerId + ":group";
  const open = state.expandedTools.has(key);
  const failed = tools.filter((t) => t.failed).length;
  const head = document.createElement("button");
  head.type = "button";
  head.className = "tool-head";
  head.setAttribute("aria-expanded", String(open));
  head.innerHTML =
    '<span class="caret" aria-hidden="true">' + (open ? "▾" : "▸") + "</span>" +
    '<span class="summary">' + tools.length + " tool call" + (tools.length === 1 ? "" : "s") + " · " + esc(tools.map((t) => t.name).join(", ")) + "</span>" +
    '<span class="st' + (failed ? " st-fail" : "") + '">' + (failed ? failed + " failed" : "ok") + "</span>";
  const details = document.createElement("div");
  details.className = "tool-details";
  if (!open) details.hidden = true;
  tools.forEach((t, i) => details.appendChild(renderToolItem(t, ownerId + ":" + i)));
  head.addEventListener("click", () => toggleToolGroup(key, wrap, head, details));
  wrap.appendChild(head);
  wrap.appendChild(details);
  return wrap;
}
function toggleToolGroup(key, wrap, head, details) {
  const open = !state.expandedTools.has(key);
  if (open) state.expandedTools.add(key); else state.expandedTools.delete(key);
  details.hidden = !open;
  head.setAttribute("aria-expanded", String(open));
  const caret = $(".caret", head); if (caret) caret.textContent = open ? "▾" : "▸";
}
function renderToolItem(t, key) {
  const item = document.createElement("div");
  item.className = "tool-item";
  const open = state.expandedToolItems.has(key);
  const head = document.createElement("button");
  head.type = "button";
  head.className = "tool-item-head";
  head.setAttribute("aria-expanded", String(open));
  head.innerHTML =
    '<span class="caret" aria-hidden="true">' + (open ? "▾" : "▸") + "</span>" +
    '<span class="arg">' + esc(t.name) + " " + esc(t.arg) + "</span>" +
    '<span class="st' + (t.failed ? " st-fail" : "") + '">' + (t.failed ? "failed" : "ok") + "</span>";
  const body = document.createElement("div");
  body.className = "tool-item-body";
  if (!open) body.hidden = true;
  const mk = (label, text) => {
    const l = document.createElement("div"); l.textContent = label; body.appendChild(l);
    const pre = document.createElement("pre"); pre.textContent = text; body.appendChild(pre);
  };
  mk("args", t.args || "{}");
  if (t.result) mk("result", t.result);
  if (t.failed) {
    const n = document.createElement("div");
    n.className = "tool-fail";
    n.textContent = "! " + (t.failNote || "failed, kept inline");
    body.appendChild(n);
  }
  head.addEventListener("click", () => {
    const nowOpen = !state.expandedToolItems.has(key);
    if (nowOpen) state.expandedToolItems.add(key); else state.expandedToolItems.delete(key);
    body.hidden = !nowOpen;
    head.setAttribute("aria-expanded", String(nowOpen));
    const caret = $(".caret", head); if (caret) caret.textContent = nowOpen ? "▾" : "▸";
  });
  item.appendChild(head);
  item.appendChild(body);
  return item;
}

/* ---------- Bounded history: 1000 turns generated on demand ---------- */
const TOTAL_TURNS = 1000;
const PAGE_TURNS = 5;
const MAX_DOM = 44;
const win = { lo: TOTAL_TURNS - PAGE_TURNS + 1, hi: TOTAL_TURNS };

function historyTurn(n) {
  if (n >= 996) return curatedTurn(n);
  const topic = n % 6;
  const q = ["Reserve before the model runs.", "Replay on an exact prompt match.", "Where do tool failures surface?", "Anchor the reader while output arrives.", "Inline tools versus a separate log.", "Keep the queue FIFO while a turn runs."][topic];
  const a = ["The check pins the workspace and session identity first. The answer stays short and names the source file.", "A matching parent, turn, and prompt digest replays the saved answer. No new model call runs.", "The failure stays inline under its call. The turn finishes from the evidence that did arrive.", "Pin the first visible source offset and page near the edge. New output does not move a reader away from the bottom.", "Tools fold into one row per group, inline in the reply. Expand in place for arguments and results.", "One outstanding turn per session. A queued prompt starts only after the running turn ends."][topic];
  const file = ["src/session/reserve.rs", "src/transcript/lookback.rs", "src/cli/run.rs", "src/limits.rs", "docs/local-oauth.md", "design-docs/ui-supervisor/transcript-scrollback.md"][topic];
  const tools = (n % 3 === 0 || n === 1)
    ? [{ name: "read_file", arg: file, args: '{ "path": "' + file + '" }', result: "Saved slice for turn " + n + ". Generated on demand, not stored." }] : null;
  return [
    { role: "user", id: "h" + n + "u", meta: "turn " + n + " · glimmer-1.5", paragraphs: [q] },
    { role: "assistant", id: "h" + n + "a", meta: "turn " + n + (tools ? " · 1 call" : ""), thinking: "Turn " + n + ": read the question, then check the named file before answering.", paragraphs: [a], tools, summary: tools ? "1 tool call · 12.0 s" : "0 tool calls · 9.0 s" }
  ];
}

function curatedTurn(n) {
  const M = "glimmer-1.5";
  if (n === 996) return [
    { role: "user", id: "h996u", meta: "turn 996 · " + M, paragraphs: ["The transcript jumps when a turn finishes. I was reading turn 994 and the view snapped to the bottom."] },
    { role: "assistant", id: "h996a", meta: "turn 996 · " + M, thinking: "Check how append decides whether to scroll.",
      paragraphs: ["Append only scrolls when the viewport is already within one page of the bottom. Otherwise the first visible offset stays pinned and a single new-output row appears."],
      tools: [
        { name: "read_file", arg: "src/transcript/lookback.rs", args: '{ "path": "src/transcript/lookback.rs" }', result: "Defaults to the active journal. Pages by turn today." },
        { name: "search_file_content", arg: "scrollTop", args: '{ "pattern": "scrollTop" }', result: "Two call sites: append and resize. Both read the anchor first." }
      ],
      summary: "2 tool calls · 14.2 s" }
  ];
  if (n === 997) return [
    { role: "user", id: "h997u", meta: "turn 997 · " + M, paragraphs: ["Fold tool calls into the reply. I do not want a second log to keep in sync."] },
    { role: "assistant", id: "h997a", meta: "turn 997 · " + M, thinking: "One disclosure row per group, inline.",
      paragraphs: ["Consecutive calls fold into one row. Expand in place for arguments and results. Failures stay on their row, one line, no modal."],
      tools: [
        { name: "read_file", arg: "src/cli.rs", args: '{ "path": "src/cli.rs" }', result: "Profile forms: --profile NAME and --profile-load PATH. No --model flag." },
        { name: "search_file_content", arg: "localoauth", args: '{ "pattern": "localoauth" }', result: "Flag present on every turn using the local store." },
        { name: "read_file", arg: "docs/local-oauth.md", args: '{ "path": "docs/local-oauth.md" }', result: "Device login prints the URL and code on stderr during login only." }
      ],
      summary: "3 tool calls · 18.6 s" }
  ];
  if (n === 998) return [
    { role: "user", id: "h998u", meta: "turn 998 · " + M, paragraphs: ["What happens if a read fails halfway through a turn?"] },
    { role: "assistant", id: "h998a", meta: "turn 998 · " + M, thinking: "Show the failure inline, keep going from evidence.",
      paragraphs: ["The call marks failed on its row and the turn continues from the evidence that did arrive. Nothing is silently retried."],
      tools: [
        { name: "read_file", arg: "src/session/reserve.rs", args: '{ "path": "src/session/reserve.rs" }', result: "Reservation pins workspace identity before the model runs." },
        { name: "read_file", arg: "src/missing.rs", args: '{ "path": "src/missing.rs" }', failed: true, failNote: "file not found", result: "no such file in workspace" }
      ],
      summary: "2 tool calls · 1 failed · 11.3 s" }
  ];
  if (n === 999) return [
    { role: "user", id: "h999u", meta: "turn 999 · " + M, paragraphs: ["Queue two prompts while a turn runs and tell me the order."] },
    { role: "assistant", id: "h999a", meta: "turn 999 · " + M, thinking: "FIFO, one outstanding turn per session.",
      paragraphs: ["First in, first out. A queued prompt starts only after the running turn ends. You can keep typing while a turn runs."],
      summary: "0 tool calls · 8.1 s" }
  ];
  return [
    { role: "user", id: "h1000u", meta: "turn 1000 · " + M,
      paragraphs: ["Why did the reader jump to the bottom when new output arrived while I was reading an older reply? I want the viewport to stay put and only follow when I am already at the bottom. Also show me where tool calls belong in the conversation, not as a separate log."] },
    { role: "assistant", id: "h1000a", meta: "turn 1000 · " + M, thinking: "Reader should pin the first visible source offset and page near the edge.",
      paragraphs: ["Pin the first visible source offset and page near the edge. While away from the bottom, show new output and let End return to live text. Tools fold into one row per group, inline in the reply."],
      tools: [
        { name: "read_file", arg: "src/transcript/lookback.rs", args: '{ "path": "src/transcript/lookback.rs" }', result: "Defaults to the active journal. Pages by turn today." },
        { name: "read_file", arg: "src/limits.rs", args: '{ "path": "src/limits.rs" }', result: "1 MiB per turn for thinking and text. Arguments have another 1 MiB." }
      ],
      summary: "2 tool calls · 16.4 s" }
  ];
}

function edgeMarker(kind, n) {
  const total = currentTotal();
  const d = document.createElement("div");
  d.className = "edge";
  d.dataset.sentinel = kind;
  d.textContent = kind === "hist-top"
    ? (n <= 1 ? "turn 1 · beginning" : "older above · turn " + (n - 1) + " and earlier")
    : (n >= total ? "turn " + total + " · latest" : "newer below · turn " + (n + 1) + " and later");
  return d;
}
function captureAnchor() {
  const kids = Array.from(innerEl.children);
  for (const el of kids) {
    if (el.classList.contains("msg") && el.getBoundingClientRect().bottom > transcriptEl.getBoundingClientRect().top) {
      const id = el.dataset.id;
      const off = transcriptEl.getBoundingClientRect().top - el.getBoundingClientRect().top;
      return { restore() {
        const t = innerEl.querySelector('[data-id="' + id + '"]');
        if (t) transcriptEl.scrollTop += t.getBoundingClientRect().top - transcriptEl.getBoundingClientRect().top - off;
      } };
    }
  }
  return null;
}
function renderLiveNodes() {
  (state.liveUserNodes || []).forEach((el) => innerEl.appendChild(el));
  state.liveNodes.forEach((el) => innerEl.appendChild(el));
}
function renderWindow(opts) {
  opts = opts || {};
  const anchor = opts.anchor || null;
  innerEl.innerHTML = "";
  innerEl.appendChild(edgeMarker("hist-top", win.lo));
  for (let n = win.lo; n <= win.hi; n++) historyTurnFor(n).forEach((m) => innerEl.appendChild(renderMessage(m)));
  renderLiveNodes();
  innerEl.appendChild(edgeMarker("hist-bottom", win.hi));
  if (anchor) anchor.restore();
  else if (opts.toBottom) {
    requestAnimationFrame(() => {
      transcriptEl.scrollTop = transcriptEl.scrollHeight;
      state.following = true;
      updateFollowUI();
      requestAnimationFrame(() => { transcriptEl.scrollTop = transcriptEl.scrollHeight; });
    });
  }
  else if (opts.toTop) requestAnimationFrame(() => { transcriptEl.scrollTop = 0; state.following = false; updateFollowUI(); });
  else if (opts.scrollTop !== undefined) requestAnimationFrame(() => { transcriptEl.scrollTop = opts.scrollTop; });
  updateStatus();
}
function shiftWindow(delta) {
  const total = currentTotal();
  if (delta < 0 && win.lo <= 1) return;
  if (delta > 0 && win.hi >= total && state.turn <= total) return;
  const anchor = captureAnchor();
  win.lo = Math.max(1, win.lo + delta);
  win.hi = Math.min(total, win.lo + PAGE_TURNS - 1);
  renderWindow({ anchor });
}
let wheelBusy = false;
transcriptEl.addEventListener("wheel", (e) => {
  if (wheelBusy) return;
  const st = transcriptEl.scrollTop;
  const max = transcriptEl.scrollHeight - transcriptEl.clientHeight;
  if (e.deltaY < -8 && st < 200 && win.lo > 1) {
    wheelBusy = true; e.preventDefault(); shiftWindow(-PAGE_TURNS);
    setTimeout(() => { wheelBusy = false; }, 140);
  } else if (e.deltaY > 8 && max - st < 200 && win.hi < currentTotal()) {
    wheelBusy = true; e.preventDefault(); shiftWindow(PAGE_TURNS);
    setTimeout(() => { wheelBusy = false; }, 140);
  }
}, { passive: false });

function appendMessage(m, record) {
  const el = renderMessage(m);
  const bottom = innerEl.querySelector('[data-sentinel="hist-bottom"]');
  if (m.id && m.id.indexOf("live") === 0) {
    if (record === "assistant") {
      state.liveNodes.push(el);
      if (state.liveNodes.length > 12) { const old = state.liveNodes.shift(); old.remove(); }
    } else if (record === "user") {
      state.liveUserNodes = state.liveUserNodes || [];
      state.liveUserNodes.push(el);
      if (state.liveUserNodes.length > 12) { const old = state.liveUserNodes.shift(); old.remove(); }
    }
    if (bottom) innerEl.insertBefore(el, bottom); else innerEl.appendChild(el);
    const msgs = $$(".msg", innerEl);
    if (msgs.length > MAX_DOM) {
      for (let i = 0; i < msgs.length - MAX_DOM; i++) {
        if (msgs[i].dataset.id && msgs[i].dataset.id[0] === "h") msgs[i].remove();
      }
    }
  } else if (bottom) innerEl.insertBefore(el, bottom);
  else innerEl.appendChild(el);
  if (state.following) scrollToBottom(false);
  else updateNewOutput();
  updateStatus();
  return el;
}
function scrollToBottom(smooth) {
  const total = currentTotal();
  if (win.hi < total) {
    win.lo = Math.max(1, total - PAGE_TURNS + 1); win.hi = total;
    renderWindow({ toBottom: true });
    return;
  }
  requestAnimationFrame(() => {
    transcriptEl.scrollTop = transcriptEl.scrollHeight;
    state.following = true;
    updateFollowUI();
    requestAnimationFrame(() => { transcriptEl.scrollTop = transcriptEl.scrollHeight; });
  });
}
function scrollToTop() {
  if (win.lo > 1) {
    win.lo = 1; win.hi = PAGE_TURNS;
    renderWindow({ toTop: true });
    return;
  }
  requestAnimationFrame(() => {
    transcriptEl.scrollTop = 0;
    state.following = false;
    updateFollowUI();
  });
}
function onResizeReflow() {
  setSep();
  updateStatus();
  const wasFollowing = state.following;
  if (!wasFollowing) {
    if (transcriptEl.scrollTop <= 0 && win.lo === 1) transcriptEl.scrollTop = 0;
    updateFollowUI();
    return;
  }
  // Reflow changes scrollHeight asynchronously; keep re-pinning until the
  // scroll stays at max for two consecutive frames, then restore follow.
  resizeSettling = true;
  let stable = 0;
  const settle = () => {
    transcriptEl.scrollTop = transcriptEl.scrollHeight;
    const max = transcriptEl.scrollHeight - transcriptEl.clientHeight;
    if (Math.abs(transcriptEl.scrollTop - max) <= 1) stable++; else stable = 0;
    if (stable < 2) {
      requestAnimationFrame(settle);
    } else {
      resizeSettling = false;
      state.following = true;
      updateFollowUI();
    }
  };
  requestAnimationFrame(settle);
}
function updateFollowUI() {
  updateNewOutput();
  updateStatus();
}
function updateNewOutput() {
  const btn = $("#new-output");
  const nearBottom = transcriptEl.scrollHeight - transcriptEl.scrollTop - transcriptEl.clientHeight < 90;
  if (!state.following && !nearBottom) btn.hidden = false;
  else {
    btn.hidden = true;
    if (nearBottom) state.following = true;
  }
}
transcriptEl.addEventListener("scroll", () => {
  if (resizeSettling) return;
  const nearBottom = transcriptEl.scrollHeight - transcriptEl.scrollTop - transcriptEl.clientHeight < 90;
  if (nearBottom) state.following = true;
  else if (transcriptEl.scrollTop > 8) state.following = false;
  updateFollowUI();
}, { passive: true });
$("#new-output").addEventListener("click", () => scrollToBottom(true));
$("#new-output").addEventListener("keydown", (e) => { if (e.key === "Enter") { e.preventDefault(); scrollToBottom(true); } });

function seedHistory() {
  const chat = chatsStore()[0];
  loadChatIntoState(chat);
  state.config = defaultConfig("local", "glimmer-1.5");
  state.profile = "glimmer-mi300x";
  state.profileLabel = "glimmer-1.5";
  composer.value = "";
  renderWindow({ toBottom: true });
}

/* ---------- Overlay panels ---------- */
let panelStack = [];
let lastFocus = null;

function openOverlay() {
  if (!panelStack.length) lastFocus = document.activeElement;
  // Always un-hide: palette leaves call closePanel() first, which hides the
  // overlay when the stack empties; a follow-up openListPanel must re-show.
  overlay.hidden = false;
}
function closePanel() {
  const entry = panelStack.pop();
  if (!entry) return;
  entry.cleanup && entry.cleanup();
  if (entry.el) entry.el.remove();
  if (!panelStack.length) {
    overlay.hidden = true;
    if (lastFocus && document.contains(lastFocus)) lastFocus.focus();
    else composer.focus();
  } else {
    const top = panelStack[panelStack.length - 1];
    if (top.focus) top.focus();
  }
}
function closeAllPanels() { while (panelStack.length) closePanel(); }

function panelShell(title, sub) {
  const p = document.createElement("section");
  p.className = "panel";
  p.setAttribute("role", "dialog");
  p.setAttribute("aria-modal", "true");
  p.setAttribute("aria-label", title);
  const head = document.createElement("div");
  head.className = "p-head";
  const t = document.createElement("span"); t.className = "title"; t.textContent = title;
  head.appendChild(t);
  if (sub) { const s = document.createElement("span"); s.className = "sub"; s.textContent = sub; head.appendChild(s); }
  const close = document.createElement("button");
  close.type = "button"; close.className = "p-close"; close.textContent = "[esc]";
  close.addEventListener("click", closePanel);
  head.appendChild(close);
  p.appendChild(head);
  const body = document.createElement("div"); body.className = "p-body"; p.appendChild(body);
  const foot = document.createElement("div"); foot.className = "p-foot";
  p.appendChild(foot);
  panelHost.appendChild(p);
  return { panel: p, body, foot };
}

/* List panel: arrows move, Enter selects, Esc closes. */
function openListPanel(opts) {
  openOverlay();
  const shell = panelShell(opts.title, opts.sub || "");
  const body = shell.body, foot = shell.foot;
  if (opts.intro) {
    opts.intro.forEach((node) => {
      if (typeof node === "string") {
        const d = document.createElement("div"); d.textContent = node; body.appendChild(d);
      } else body.appendChild(node);
    });
  }
  const list = document.createElement("div");
  list.setAttribute("role", "listbox");
  body.appendChild(list);
  let items = opts.items.slice();
  let active = 0;
  function render() {
    list.innerHTML = "";
    items.forEach((it, i) => {
      const b = document.createElement("button");
      b.type = "button";
      b.className = "opt" + (i === active ? " active" : "") + (it.current ? " current" : "");
      b.setAttribute("role", "option");
      b.setAttribute("aria-selected", String(i === active));
      b.innerHTML = '<span class="o-main">' + esc(it.label) + '</span><span class="o-meta">' + esc(it.meta || "") + "</span>";
      b.addEventListener("click", () => { active = i; select(); });
      list.appendChild(b);
    });
  }
  function select() {
    const it = items[active];
    if (!it) return;
    if (it.onSelect) it.onSelect();
  }
  function focus() {
    const el = list.children[active];
    if (el) el.focus();
  }
  const entry = { el: shell.panel, focus, kind: "list",
    handleKey(e) {
      if (e.key === "ArrowDown") { e.preventDefault(); active = Math.min(active + 1, items.length - 1); render(); focus(); }
      else if (e.key === "ArrowUp") { e.preventDefault(); active = Math.max(active - 1, 0); render(); focus(); }
      else if (e.key === "Enter") { e.preventDefault(); select(); }
      else if (e.key === "Home") { e.preventDefault(); active = 0; render(); focus(); }
      else if (e.key === "End") { e.preventDefault(); active = items.length - 1; render(); focus(); }
    } };
  panelStack.push(entry);
  if (opts.foot) foot.textContent = opts.foot;
  render();
  focus();
  return entry;
}

/* ---------- Palette: flat, sectioned actions ---------- */
function buildPaletteActions() {
  const actions = [
    { section: "Actions", label: "Sessions", hint: "switch chat", run: openSessions },
    { section: "Actions", label: "Authentication", hint: "sign in and sign out by provider", run: openAuth },
    { section: "Actions", label: "Switch profile", hint: "select saved model profiles", run: openProfiles },
    { section: "Actions", label: "List models by provider", hint: "pick provider, browse models", run: openListModels },
    { section: "Actions", label: "Configure model", hint: "use in this chat or save as profile", run: () => openConfigureModel() },
    { section: "Actions", label: "Inspect last prompt", hint: "Ctrl+Up", run: openLastPrompt },
    { section: "Actions", label: "Configure status bar", hint: "choose fields, space toggles", run: openConfigureStatus },
    { section: "Actions", label: "Worktrees", hint: "browse worktrees", run: openWorktrees },
    { section: "Actions", label: "Cancel turn", hint: "Ctrl+C", run: cancelTurn },
    { section: "Actions", label: "Keyboard shortcuts", hint: "", run: openHelp },
    { section: "History", label: "Jump to top", hint: "Home · Ctrl+Home", run: scrollToTop },
    { section: "History", label: "Jump to latest", hint: "End · Ctrl+End", run: () => scrollToBottom(true) },
    { section: "History", label: "Load older page", hint: "on-demand paging", run: loadOlderPage },
    { section: "View", label: "Thinking display", hint: "Ctrl+T · folded / hidden / expanded", run: openThinkingMode },
    { section: "View", label: "Expand all tools", hint: "", run: () => setAllTools(true) },
    { section: "View", label: "Collapse all tools", hint: "", run: () => setAllTools(false) },
    { section: "Queue", label: "Show queue", hint: "Ctrl+Q", run: () => setQueueOpen(true) },
    { section: "Queue", label: "Hide queue", hint: "count stays", run: () => setQueueOpen(false) },
    { section: "Queue", label: "Toggle queue drawer", hint: "Ctrl+Q", run: toggleQueueOpen },
    { section: "Queue", label: "Pause queue", hint: "Ctrl+Alt+Q", run: () => { if (!state.paused) pauseQueue(); } },
    { section: "Queue", label: "Resume queue", hint: "Ctrl+Alt+Q", run: resumeQueue },
    { section: "Queue", label: "Clear queue", hint: "", run: () => { state.queue = []; renderQueue(); updateStatus(); } }
  ];
  // Contextual only: inspect pastes appears when a paste block is pending.
  prunePastes();
  if (state.pastes.size) {
    actions.splice(5, 0, { section: "Actions", label: "Inspect pastes", hint: "Ctrl+P · edit / remove", run: openPasteList });
  }
  return actions;
}
function openPalette() {
  openOverlay();
  const shell = panelShell("actions", "Find an action · filters commands, not transcript · arrows · enter · esc");
  const body = shell.body;
  const input = document.createElement("input");
  input.id = "pal-input";
  input.type = "text";
  input.setAttribute("aria-label", "Find an action");
  input.autocomplete = "off";
  input.placeholder = "Find an action";
  body.appendChild(input);
  const list = document.createElement("ul");
  list.id = "pal-list";
  list.setAttribute("role", "listbox");
  body.appendChild(list);

  const all = buildPaletteActions();
  let filtered = all.slice();
  let active = 0;

  function render() {
    list.innerHTML = "";
    if (!filtered.length) {
      const li = document.createElement("li"); li.id = "pal-empty"; li.textContent = "no match"; list.appendChild(li);
      return;
    }
    let lastSection = null;
    filtered.forEach((a, i) => {
      if (a.section !== lastSection) {
        lastSection = a.section;
        const h = document.createElement("li");
        h.className = "pal-section";
        h.setAttribute("aria-hidden", "true");
        h.innerHTML = '<span class="lab">' + esc(a.section) + "</span>";
        list.appendChild(h);
      }
      const li = document.createElement("li");
      li.setAttribute("role", "option");
      li.setAttribute("aria-selected", String(i === active));
      if (i === active) li.className = "active";
      li.innerHTML = '<span class="lab">' + esc(a.label) + '</span><span class="hint">' + esc(a.hint || "") + "</span>";
      li.addEventListener("click", () => { active = i; runCurrent(); });
      list.appendChild(li);
    });
  }
  function runCurrent() {
    const a = filtered[active];
    if (!a) return;
    // Close first, then run: actions that open a panel (sign-in, profiles)
    // must not be wiped by the close. closePanel only restores focus when
    // the stack empties, so an action that re-opens a panel keeps focus.
    closePanel();
    if (a.run) a.run();
  }
  function filter() {
    const q = input.value.trim().toLowerCase();
    if (!q) { filtered = all.slice(); active = 0; render(); return; }
    // Filters commands only. Transcript history is not searched here.
    filtered = all.filter((a) => (a.section + " " + a.label + " " + (a.hint || "")).toLowerCase().includes(q));
    active = 0;
    render();
  }
  input.addEventListener("input", filter);
  input.addEventListener("keydown", (e) => {
    if (["ArrowDown", "ArrowUp", "Enter", "Home", "End", "Escape"].includes(e.key)) {
      e.preventDefault();
      if (e.key === "ArrowDown") active = Math.min(active + 1, filtered.length - 1);
      else if (e.key === "ArrowUp") active = Math.max(active - 1, 0);
      else if (e.key === "Home") active = 0;
      else if (e.key === "End") active = Math.max(0, filtered.length - 1);
      else if (e.key === "Enter") { runCurrent(); return; }
      else if (e.key === "Escape") { closePanel(); return; }
      render();
    }
  });
  const entry = { el: shell.panel, kind: "palette", focus: () => input.focus(),
    handleKey(e) {
      if (e.key === "ArrowDown") { e.preventDefault(); active = Math.min(active + 1, filtered.length - 1); render(); }
      else if (e.key === "ArrowUp") { e.preventDefault(); active = Math.max(active - 1, 0); render(); }
      else if (e.key === "Enter") { e.preventDefault(); runCurrent(); }
      else if (e.key === "Escape") { e.preventDefault(); closePanel(); }
      else if (e.key === "Home") { e.preventDefault(); active = 0; render(); }
      else if (e.key === "End") { e.preventDefault(); active = Math.max(0, filtered.length - 1); render(); }
    } };
  panelStack.push(entry);
  render();
  input.focus();
}

/* ---------- Configure status bar ---------- */
function openConfigureStatus() {
  openOverlay();
  const shell = panelShell("Configure status bar", "Enter applies across chats, Esc discards");
  const body = shell.body;
  const search = document.createElement("input");
  search.type = "text";
  search.className = "edit";
  search.id = "status-search";
  search.setAttribute("aria-label", "Search status bar fields");
  search.placeholder = "Search fields";
  body.appendChild(search);
  const previewEl = document.createElement("div");
  previewEl.className = "view";
  previewEl.textContent = "preview";
  body.appendChild(previewEl);
  const list = document.createElement("div");
  list.setAttribute("role", "listbox");
  list.setAttribute("aria-label", "Status bar fields");
  body.appendChild(list);
  const note = document.createElement("div");
  note.textContent = "Changes apply to every chat. Context uses this chat's configured contextWindow; usage is tracked per chat.";
  body.appendChild(note);
  const btnRow = document.createElement("div");
  btnRow.className = "btn-row";
  const defaultsBtn = document.createElement("button");
  defaultsBtn.type = "button"; defaultsBtn.className = "abtn"; defaultsBtn.textContent = "defaults";
  const resetBtn = document.createElement("button");
  resetBtn.type = "button"; resetBtn.className = "abtn"; resetBtn.textContent = "reset";
  const applyBtn = document.createElement("button");
  applyBtn.type = "button"; applyBtn.className = "abtn"; applyBtn.textContent = "apply";
  const discardBtn = document.createElement("button");
  discardBtn.type = "button"; discardBtn.className = "abtn"; discardBtn.textContent = "discard";
  btnRow.append(defaultsBtn, resetBtn, applyBtn, discardBtn);
  body.appendChild(btnRow);
  shell.foot.textContent = "up/down move · space toggles · ctrl+up/down or shift+up/down reorder · d defaults · r reset · enter apply · esc discard";
  const draft = statusConfig.slice();
  let filtered = STATUS_FIELDS.slice();
  let active = 0;
  function filteredIndexToField(i) { return filtered[i]; }
  function enabled(id) { return draft.includes(id); }
  function renderPreview() {
    const rows = renderStatusBar(draft, true);
    previewEl.textContent = "preview: " + rows.join(" / ");
  }
  function render() {
    list.innerHTML = "";
    filtered.forEach((f, i) => {
      const b = document.createElement("button");
      b.type = "button";
      b.className = "opt" + (i === active ? " active" : "") + (enabled(f.id) ? " current" : "");
      b.setAttribute("role", "option");
      b.setAttribute("aria-selected", String(i === active));
      b.innerHTML = '<span class="o-main">' + (enabled(f.id) ? "[x] " : "[ ] ") + esc(f.label) + '</span><span class="o-meta">' + esc(statusFieldValue(f.id)) + "</span>";
      b.addEventListener("click", () => { active = i; toggle(); });
      list.appendChild(b);
    });
    renderPreview();
  }
  function focusList() {
    const el = list.children[active];
    if (el) el.focus();
  }
  function toggle() {
    const f = filteredIndexToField(active);
    if (!f) return;
    const idx = draft.indexOf(f.id);
    if (idx >= 0) draft.splice(idx, 1);
    else draft.push(f.id);
    render();
    focusList();
  }
  function move(delta) {
    const f = filteredIndexToField(active);
    if (!f) return;
    const idx = draft.indexOf(f.id);
    if (idx < 0) return;
    const j = idx + delta;
    if (j < 0 || j >= draft.length) return;
    const tmp = draft[idx]; draft[idx] = draft[j]; draft[j] = tmp;
    const newPos = filtered.findIndex((x) => x.id === f.id);
    active = newPos >= 0 ? newPos : active;
    render();
    focusList();
  }
  function moveInFiltered(delta) {
    // Reorder within the visible (possibly filtered) list without changing
    // which fields are enabled. This is the macOS-safe alternative to
    // Ctrl+Up/Down, which Mission Control may intercept before the page.
    const j = active + delta;
    if (j < 0 || j >= filtered.length) return;
    const f = filtered[active];
    const idx = draft.indexOf(f.id);
    if (idx < 0) { active = j; render(); focusList(); return; }
    const target = filtered[j];
    const tidx = draft.indexOf(target.id);
    if (tidx < 0) { active = j; render(); focusList(); return; }
    draft.splice(idx, 1);
    // After removal, tidx may have shifted if idx < tidx.
    const insertAt = idx < tidx ? tidx : tidx;
    draft.splice(insertAt, 0, f.id);
    active = j;
    render();
    focusList();
  }
  function apply() {
    statusConfig = draft.slice();
    statusDraft = null;
    renderStatusBar(statusConfig);
    closePanel();
  }
  function discard() {
    statusDraft = null;
    renderStatusBar(statusConfig);
    closePanel();
  }
  function restoreDraft() {
    draft.length = 0;
    statusConfig.forEach((id) => draft.push(id));
    active = 0;
    render();
    focusList();
  }
  defaultsBtn.addEventListener("click", () => { draft.length = 0; STATUS_DEFAULTS.forEach((id) => draft.push(id)); render(); focusList(); });
  resetBtn.addEventListener("click", restoreDraft);
  applyBtn.addEventListener("click", apply);
  discardBtn.addEventListener("click", discard);
  search.addEventListener("input", () => {
    const q = search.value.trim().toLowerCase();
    filtered = STATUS_FIELDS.filter((f) => (f.label + " " + f.id).toLowerCase().includes(q));
    active = 0;
    render();
  });
  search.addEventListener("keydown", (e) => {
    if (e.key === "ArrowDown" && (e.shiftKey || e.ctrlKey)) { e.preventDefault(); moveInFiltered(1); }
    else if (e.key === "ArrowUp" && (e.shiftKey || e.ctrlKey)) { e.preventDefault(); moveInFiltered(-1); }
    else if (e.key === "ArrowDown") { e.preventDefault(); active = Math.min(active + 1, filtered.length - 1); render(); focusList(); }
    else if (e.key === "ArrowUp") { e.preventDefault(); active = Math.max(active - 1, 0); render(); focusList(); }
    else if (e.key === "Enter") { e.preventDefault(); apply(); }
    else if (e.key === "Escape") { e.preventDefault(); discard(); }
  });
  const entry = { el: shell.panel, kind: "configure-status", focus: () => { const el = list.children[active]; if (el) el.focus(); else search.focus(); },
    handleKey(e) {
      if (document.activeElement === search && e.key !== "Escape" && e.key !== "Enter" && !(e.shiftKey || e.ctrlKey)) return;
      if (e.key === "ArrowDown" && (e.shiftKey || e.ctrlKey)) { e.preventDefault(); moveInFiltered(1); }
      else if (e.key === "ArrowUp" && (e.shiftKey || e.ctrlKey)) { e.preventDefault(); moveInFiltered(-1); }
      else if (e.key === "ArrowDown" && !e.ctrlKey && !e.shiftKey) { e.preventDefault(); active = Math.min(active + 1, filtered.length - 1); render(); focusList(); }
      else if (e.key === "ArrowUp" && !e.ctrlKey && !e.shiftKey) { e.preventDefault(); active = Math.max(active - 1, 0); render(); focusList(); }
      else if (e.key === " " || e.key === "Spacebar") { e.preventDefault(); toggle(); }
      else if (e.key === "Home") { e.preventDefault(); active = 0; render(); focusList(); }
      else if (e.key === "End") { e.preventDefault(); active = Math.max(0, filtered.length - 1); render(); focusList(); }
      else if (e.key === "Enter") { e.preventDefault(); apply(); }
      else if (e.key === "Escape") { e.preventDefault(); discard(); }
      else if (e.key.toLowerCase() === "d") { draft.length = 0; STATUS_DEFAULTS.forEach((id) => draft.push(id)); render(); focusList(); }
      else if (e.key.toLowerCase() === "r") { restoreDraft(); }
    } };
  panelStack.push(entry);
  statusDraft = draft;
  render();
  search.focus();
}

/* ---------- Worktrees ---------- */
function worktreeStatus(wt) {
  if (wt.isMain) return "main";
  if (wt.isCurrent) return "current";
  if (wt.freshness === "unknown") return "unknown";
  if (wt.freshness === "stale") return "stale";
  if (wt.locked) return "locked";
  if (wt.dirty) return "dirty";
  if (wt.mergedInto && wt.mergedInto !== "unknown") return "merged into " + wt.mergedInto;
  if (wt.ahead > 0) return "ahead " + wt.ahead;
  if (wt.pushed) return "pushed";
  return "local";
}
function pushedLabel(p) { return p === true ? "yes" : p === false ? "no" : "unknown"; }
function mergedLabel(m) { return m === "unknown" ? "unknown" : m ? m : "not merged"; }
function worktreeSessionActivity(wt) {
  const name = wt.session;
  if (!name || name === "none") return { active: false, queued: false, reason: "" };
  const chat = chatsStore().find((c) => c.name === name);
  if (!chat) return { active: false, queued: false, reason: "" };
  const active = Boolean(chat.running);
  const queued = (chat.queue || []).length > 0;
  return { active, queued, reason: active ? "active session in " + name : queued ? "queued turn in " + name : "" };
}
function worktreeEligibility(wt) {
  const reasons = [];
  if (wt.freshness === "unknown" || wt.freshness === "stale") reasons.push("unknown or stale facts");
  if (wt.isMain) reasons.push("main worktree");
  if (wt.isCurrent) reasons.push("active or current");
  if (wt.queued) reasons.push("queued");
  const act = worktreeSessionActivity(wt);
  if (act.active || act.queued) reasons.push(act.reason);
  if (wt.locked) reasons.push("locked");
  if (wt.dirty) reasons.push("dirty");
  if (wt.mergedInto === "unknown") reasons.push("unknown merge");
  else if (!wt.mergedInto) reasons.push("unmerged");
  if (wt.untracked > 0) reasons.push("untracked files");
  if (wt.hasValuableLocalFiles) reasons.push("valuable local files");
  return { removable: reasons.length === 0, reasons };
}
function worktreeDetail(wt) {
  const el = worktreeEligibility(wt);
  const upstream = wt.upstream || "none known";
  const lines = [
    "branch: " + wt.branch,
    "path: " + wt.path,
    "repository: " + wt.repository + " · project: " + wt.project,
    "session: " + wt.session + " · owner: " + wt.owner,
    "created: " + wt.created + " · last write: " + wt.lastWrite + " · last known use: " + wt.lastUsed,
    "scope: " + wt.scope + " worktree",
    "locked: " + (wt.locked ? "yes" : "no") + " · untracked: " + wt.untracked + " · ignored: " + wt.ignored,
    "upstream: " + upstream + " · ahead: " + wt.ahead + " · pushed: " + pushedLabel(wt.pushed),
    "merged into: " + mergedLabel(wt.mergedInto) + " · status: " + worktreeStatus(wt) + " · facts: " + wt.freshness,
    "removable: " + (el.removable ? "yes" : "no" + (el.reasons.length ? " (" + el.reasons.join(", ") + ")" : ""))
  ];
  if (lastRemovalNote) lines.push(lastRemovalNote);
  return lines;
}
function openWorktrees() {
  openOverlay();
  const shell = panelShell("Worktrees", "enter reviews removal · esc returns");
  const body = shell.body;
  const search = document.createElement("input");
  search.type = "text";
  search.className = "edit";
  search.id = "worktree-search";
  search.setAttribute("aria-label", "Search worktrees");
  search.placeholder = "Search branch or path";
  body.appendChild(search);
  const list = document.createElement("div");
  list.setAttribute("role", "listbox");
  list.setAttribute("aria-label", "Worktrees");
  body.appendChild(list);
  const detailEl = document.createElement("div");
  detailEl.className = "view";
  body.appendChild(detailEl);
  shell.foot.textContent = "arrows move · enter review removal · esc returns";
  let filtered = worktrees.slice();
  let active = 0;
  function currentWt() { return filtered[active]; }
  function renderDetail() {
    const wt = currentWt();
    if (!wt) { detailEl.textContent = "no worktree selected"; return; }
    detailEl.textContent = worktreeDetail(wt).join("\n");
  }
  function render() {
    list.innerHTML = "";
    filtered.forEach((wt, i) => {
      const b = document.createElement("button");
      b.type = "button";
      b.className = "opt" + (i === active ? " active" : "");
      b.setAttribute("role", "option");
      b.setAttribute("aria-selected", String(i === active));
      b.innerHTML = '<span class="o-main">' + esc(wt.branch) + " · " + esc(wt.path) + '</span><span class="o-meta">' + esc(wt.lastUsed === "unknown" ? "last used unknown" : "last used " + wt.lastUsed) + " · " + esc(worktreeStatus(wt)) + "</span>";
      b.addEventListener("click", () => { active = i; render(); focusList(); });
      list.appendChild(b);
    });
    renderDetail();
  }
  function focusList() {
    const el = list.children[active];
    if (el) el.focus();
  }
  function reviewRemoval() {
    const wt = currentWt();
    if (!wt) return;
    openWorktreeDryRun(wt, () => { filtered = worktrees.slice(); active = Math.min(active, filtered.length - 1); render(); focusList(); });
  }
  search.addEventListener("input", () => {
    const q = search.value.trim().toLowerCase();
    filtered = worktrees.filter((wt) => (wt.branch + " " + wt.path + " " + worktreeStatus(wt)).toLowerCase().includes(q));
    active = 0;
    render();
  });
  search.addEventListener("keydown", (e) => {
    if (e.key === "ArrowDown") { e.preventDefault(); active = Math.min(active + 1, filtered.length - 1); render(); focusList(); }
    else if (e.key === "ArrowUp") { e.preventDefault(); active = Math.max(active - 1, 0); render(); focusList(); }
    else if (e.key === "Enter") { e.preventDefault(); reviewRemoval(); }
    else if (e.key === "Escape") { e.preventDefault(); closePanel(); }
  });
  const entry = { el: shell.panel, kind: "worktrees", focus: () => { const el = list.children[active]; if (el) el.focus(); else search.focus(); },
    handleKey(e) {
      if (document.activeElement === search && e.key !== "Escape" && e.key !== "Enter") return;
      if (e.key === "ArrowDown") { e.preventDefault(); active = Math.min(active + 1, filtered.length - 1); render(); focusList(); }
      else if (e.key === "ArrowUp") { e.preventDefault(); active = Math.max(active - 1, 0); render(); focusList(); }
      else if (e.key === "Home") { e.preventDefault(); active = 0; render(); focusList(); }
      else if (e.key === "End") { e.preventDefault(); active = Math.max(0, filtered.length - 1); render(); focusList(); }
      else if (e.key === "Enter") { e.preventDefault(); reviewRemoval(); }
      else if (e.key === "Escape") { e.preventDefault(); closePanel(); }
    } };
  panelStack.push(entry);
  render();
  search.focus();
}
function openWorktreeDryRun(wt, onReturn) {
  const before = worktreeEligibility(wt);
  openOverlay();
  const shell = panelShell("Remove worktree", "no force, no branch deletion · local list only");
  const body = shell.body;
  const lines = [
    "scope: " + wt.scope + " worktree",
    "path: " + wt.path,
    "branch: " + wt.branch,
    "status: " + worktreeStatus(wt) + " · last used: " + wt.lastUsed,
    "upstream: " + (wt.upstream || "none known") + " · ahead: " + wt.ahead + " · pushed: " + pushedLabel(wt.pushed),
    "merged into: " + mergedLabel(wt.mergedInto) + " · dirty: " + (wt.dirty ? "yes" : "no") + " · locked: " + (wt.locked ? "yes" : "no"),
    "untracked: " + wt.untracked + " · ignored: " + wt.ignored + " · valuable local files: " + (wt.hasValuableLocalFiles ? "yes" : "no"),
    before.removable ? "eligible: yes" : "blocked: " + before.reasons.join(", ")
  ];
  const view = document.createElement("div");
  view.className = "view";
  view.textContent = lines.join("\n");
  body.appendChild(view);
  const btnRow = document.createElement("div");
  btnRow.className = "btn-row";
  const confirmBtn = document.createElement("button");
  confirmBtn.type = "button"; confirmBtn.className = "abtn"; confirmBtn.textContent = before.removable ? "confirm removal" : "confirm removal (blocked)";
  confirmBtn.disabled = !before.removable;
  const cancelBtn = document.createElement("button");
  cancelBtn.type = "button"; cancelBtn.className = "abtn"; cancelBtn.textContent = "cancel";
  btnRow.append(confirmBtn, cancelBtn);
  body.appendChild(btnRow);
  shell.foot.textContent = "cancel is the default · enter keeps the current selection · esc cancels";
  let focusIndex = 1;
  function focusButton() {
    const buttons = [confirmBtn, cancelBtn];
    buttons[focusIndex].focus();
  }
  function cancel() {
    closePanel();
    if (onReturn) onReturn();
  }
  function confirm() {
    const recheck = worktreeEligibility(wt);
    if (!recheck.removable) {
      view.textContent = lines.join("\n") + "\nrecheck blocked: " + recheck.reasons.join(", ");
      confirmBtn.disabled = true;
      focusIndex = 1;
      focusButton();
      return;
    }
    worktrees = worktrees.filter((x) => x.id !== wt.id);
    lastRemovalNote = "removed worktree " + wt.branch + " locally";
    closePanel();
    updateStatus();
    if (onReturn) onReturn();
  }
  confirmBtn.addEventListener("click", confirm);
  cancelBtn.addEventListener("click", cancel);
  const entry = { el: shell.panel, kind: "worktree-confirm", focus: focusButton,
    handleKey(e) {
      if (e.key === "Tab") { e.preventDefault(); focusIndex = focusIndex === 0 ? 1 : 0; focusButton(); }
      else if (e.key === "ArrowRight") { e.preventDefault(); focusIndex = 1; focusButton(); }
      else if (e.key === "ArrowLeft") { e.preventDefault(); focusIndex = 0; focusButton(); }
      else if (e.key === "Enter") { e.preventDefault(); if (focusIndex === 0) confirm(); else cancel(); }
      else if (e.key === "Escape") { e.preventDefault(); cancel(); }
    } };
  panelStack.push(entry);
  focusButton();
}
/* ---------- Sessions (switch chats) ---------- */
function switchChat(chat) {
  if (!chat || chat.id === state.chatId) { closePanel(); composer.focus(); return; }
  snapshotCurrentChat();
  loadChatIntoState(chat);
  if (liveByChat.has(chat.id)) {
    const info = liveByChat.get(chat.id);
    state.running = chat.running;
    if (info.live && !chat.liveNodes.includes(info.live)) chat.liveNodes.push(info.live);
    if (info.user && !chat.liveUserNodes.includes(info.user)) chat.liveUserNodes.push(info.user);
    state.liveNodes = chat.liveNodes; state.liveUserNodes = chat.liveUserNodes;
    chat.winHi = Math.max(chat.winHi, chat.turn); chat.winLo = Math.max(1, chat.winHi - PAGE_TURNS + 1);
    win.hi = chat.winHi; win.lo = chat.winLo;
  }
  closePanel();
  composer.value = chat.draft || "";
  renderQueue();
  const preserveScroll = chat.scrollTop;
  const atBottom = chat.scrollTop >= transcriptEl.scrollHeight - 200;
  if (chat.winHi && chat.winHi >= chat.total && chat.turn >= chat.total && atBottom) {
    renderWindow({ toBottom: true });
  } else {
    renderWindow({ scrollTop: preserveScroll });
  }
  requestAnimationFrame(() => {
    composer.value = chat.draft || "";
    composer.selectionStart = Math.min(chat.caretStart || 0, composer.value.length);
    composer.selectionEnd = Math.min(chat.caretEnd || composer.selectionStart, composer.value.length);
    if (chat.winHi >= chat.total && chat.scrollTop >= transcriptEl.scrollHeight - 200) transcriptEl.scrollTop = transcriptEl.scrollHeight;
    else transcriptEl.scrollTop = preserveScroll;
    state.following = chat.following;
    updateFollowUI(); updateStatus(); composer.focus();
  });
}
function openSessions() {
  const intro = state.running
    ? ["A turn is running in chat " + currentChat().name + ". You can switch chats. The running turn stays bound to its chat and writes only there."]
    : ["Switch chats. Each chat keeps its transcript, draft, pastes, recall, queue, profile, folded state, paging, and reading position. Sign-in state does not change."];
  openListPanel({
    title: "sessions", sub: "switch chat · current: " + currentChat().name,
    intro,
    foot: "esc returns",
    items: chatsStore().map((c) => ({
      label: c.name, meta: (c.id === state.chatId ? "current · " : "") + configLabel(c.config) + " · turn " + c.turn,
      current: c.id === state.chatId, onSelect: () => switchChat(c)
    })).concat([{ label: "New chat", meta: "empty conversation", onSelect: () => createNewChat() }])
  });
}
function createNewChat() {
  snapshotCurrentChat();
  newChatCounter += 1;
  const id = "new-" + Date.now() + "-" + newChatCounter;
  const cfg = state.config ? JSON.parse(JSON.stringify(state.config)) : defaultConfig("local", "glimmer-1.5");
  const chat = Object.assign({ id, name: "new chat " + newChatCounter, kind: "empty", total: 0, config: cfg, profile: state.profile }, blankChatSnapshot());
  chat.config = cfg; chat.profile = state.profile; chat.profileLabel = state.profileLabel;
  chatsStore().push(chat);
  loadChatIntoState(chat);
  closePanel();
  composer.value = ""; state.liveNodes = []; state.liveUserNodes = [];
  win.lo = 1; win.hi = 0;
  innerEl.innerHTML = "";
  const edge = document.createElement("div"); edge.className = "edge"; edge.textContent = "new chat · empty"; innerEl.appendChild(edge);
  renderQueue(); updateStatus(); composer.focus();
}

/* ---------- Profiles / auth / help ---------- */
function openProfiles() {
  const isUnsaved = state.config && !savedProfiles.some((sp) => JSON.stringify(sp.config) === JSON.stringify(state.config));
  openListPanel({
    title: "switch profile", sub: "saved profiles · applies to future prompts in this chat",
    intro: state.running || state.queue.length ? ["A turn is running or prompts are queued. Switching profile does not change the running or queued prompts; they keep the configuration they started with."] : ["Switching profile changes only future prompts in this chat."],
    foot: isUnsaved ? "current settings are not saved as a profile yet" : "",
    items: savedProfiles.map((sp) => ({
      label: sp.name, meta: configLabel(sp.config) + (JSON.stringify(sp.config) === JSON.stringify(state.config) ? " · current" : ""),
      current: JSON.stringify(sp.config) === JSON.stringify(state.config),
      onSelect: () => chooseSavedProfile(sp)
    })).concat([{ label: "back", meta: "", onSelect: () => closePanel() }])
  });
}
function chooseSavedProfile(sp) {
  const prov = providerById(sp.config.provider);
  if (prov.authKind === "device login" && state.auth[prov.id] !== "signed in") {
    closePanel(); openAuthForProvider(prov.id); return;
  }
  closePanel(); applyConfig(sp.config, sp.name);
}
function openAuth() { openAuthRoot(); }
function openAuthRoot() {
  openListPanel({
    title: "authentication", sub: "sign in and sign out by provider",
    intro: ["Chat shows only state. Sign-in does not change when you switch chats."],
    foot: "sign in happens on the device page, not in chat",
    items: PROVIDERS.map((p) => ({
      label: p.label, meta: state.auth[p.id] || p.authKind,
      onSelect: () => { closePanel(); openAuthForProvider(p.id); }
    })).concat([{ label: "back", meta: "", onSelect: () => closePanel() }])
  });
}
function openAuthForProvider(providerId) {
  const prov = providerById(providerId);
  if (prov.authKind === "none needed") {
    openListPanel({
      title: prov.label, sub: "no sign in needed",
      intro: ["This provider needs no sign in."],
      items: [{ label: "done", meta: "", onSelect: () => closePanel() }]
    });
    return;
  }
  if (state.auth[providerId] === "signed in") {
    openListPanel({
      title: prov.label, sub: "signed in",
      intro: ["The CLI store holds the credential. Chat shows only the state."],
      items: [
        { label: "sign out " + prov.label, meta: "", onSelect: () => { state.auth[providerId] = "signed out"; closePanel(); updateStatus(); } },
        { label: "done", meta: "", onSelect: () => closePanel() }
      ]
    });
    return;
  }
  const code = document.createElement("div");
  code.className = "device-code";
  code.textContent = "XK7Q-4M2P";
  const url = document.createElement("div");
  url.textContent = "https://example.invalid/device · shown locally only";
  openListPanel({
    title: prov.label + " sign in", sub: "device login",
    intro: ["1 open the device page", "2 enter the code", "3 the CLI stores the credential", code, url],
    foot: "no password in chat",
    items: [
      { label: "finished on device page", meta: "", onSelect: () => { state.auth[providerId] = "signed in"; closePanel(); updateStatus(); } },
      { label: "cancel", meta: "", onSelect: () => closePanel() }
    ]
  });
}
function openListModels() {
  openListPanel({
    title: "list models by provider", sub: "pick a provider, then a model to configure",
    items: PROVIDERS.map((p) => ({
      label: p.label, meta: p.models.length + " models · " + (state.auth[p.id] || p.authKind),
      onSelect: () => { closePanel(); openModelsForProvider(p.id); }
    })).concat([{ label: "back", meta: "", onSelect: () => closePanel() }])
  });
}
function openModelsForProvider(providerId) {
  const prov = providerById(providerId);
  openListPanel({
    title: prov.label + " models", sub: "choose one to configure",
    intro: ["Choosing a model opens Configure model prefilled with that provider and model. Nothing changes until you use or save it."],
    items: prov.models.map((m) => ({
      label: m.id, meta: m.desc,
      current: state.config && state.config.provider === providerId && state.config.model === m.id,
      onSelect: () => { closePanel(); openConfigureModel(providerId, m.id); }
    })).concat([{ label: "back", meta: "", onSelect: () => closePanel() }])
  });
}
function openConfigureModel(providerId, modelId) {
  const base = state.config ? JSON.parse(JSON.stringify(state.config)) : defaultConfig("local", "glimmer-1.5");
  const draft = Object.assign({}, base, { provider: providerId || base.provider, model: modelId || base.model });
  openOverlay();
  const shell = panelShell("configure model", "edit settings · ctrl+enter uses in this chat · ctrl+s saves as profile · esc cancels");
  const body = shell.body;
  const fields = [
    { key: "provider", label: "provider", type: "select", options: PROVIDERS.map((p) => p.id) },
    { key: "model", label: "model", type: "text" },
    { key: "temperature", label: "temperature", type: "text" },
    { key: "maxTokens", label: "max tokens", type: "text" },
    { key: "contextWindow", label: "context window", type: "text" },
    { key: "thinking", label: "thinking", type: "select", options: ["off", "low", "medium", "high"] },
    { key: "topP", label: "top p", type: "text" },
    { key: "streaming", label: "streaming", type: "select", options: ["on", "off"] }
  ];
  const inputs = {};
  fields.forEach((f) => {
    const row = document.createElement("div"); row.className = "kv";
    const k = document.createElement("span"); k.className = "k"; k.textContent = f.label; row.appendChild(k);
    let input;
    if (f.type === "select") {
      input = document.createElement("select");
      input.className = "edit";
      input.setAttribute("aria-label", f.label);
      f.options.forEach((opt) => { const o = document.createElement("option"); o.value = opt; o.textContent = opt; input.appendChild(o); });
      input.value = f.key === "streaming" ? (draft.streaming ? "on" : "off") : String(draft[f.key]);
    } else {
      input = document.createElement("input");
      input.type = "text"; input.className = "edit"; input.setAttribute("aria-label", f.label);
      input.value = String(draft[f.key]);
    }
    row.appendChild(input); body.appendChild(row); inputs[f.key] = input;
  });
  const sysLabel = document.createElement("div"); sysLabel.className = "k"; sysLabel.textContent = "system prompt"; body.appendChild(sysLabel);
  const sys = document.createElement("textarea"); sys.className = "edit"; sys.rows = 3; sys.value = draft.systemPrompt || "";
  sys.setAttribute("aria-label", "system prompt"); body.appendChild(sys);
  const error = document.createElement("div"); error.className = "err-line"; error.hidden = true; body.appendChild(error);
  const summary = document.createElement("div"); summary.textContent = "Use applies the edited settings to future prompts in this chat only. Save as profile stores the edited settings and applies them. Running and queued prompts keep their configuration."; body.appendChild(summary);
  const actionRow = document.createElement("div"); actionRow.className = "btn-row";
  const useBtn = document.createElement("button");
  useBtn.type = "button"; useBtn.className = "abtn"; useBtn.textContent = "use in this chat (Ctrl+Enter)";
  useBtn.addEventListener("click", () => { const cfg = readConfigureDraft(); if (cfg) { closePanel(); applyConfig(cfg, state.profile); } });
  const saveBtn = document.createElement("button");
  saveBtn.type = "button"; saveBtn.className = "abtn"; saveBtn.textContent = "save as profile (Ctrl+S)";
  saveBtn.addEventListener("click", () => {
    const cfg = readConfigureDraft();
    if (cfg) beginSaveAsProfile(cfg, { focus: () => inputs.provider.focus(), entry });
  });
  actionRow.appendChild(useBtn); actionRow.appendChild(saveBtn);
  body.appendChild(actionRow);
  shell.foot.textContent = "ctrl+enter uses in this chat · ctrl+s saves as profile · esc cancels";
  const entry = { el: shell.panel, kind: "edit", focus: () => { inputs.provider.focus(); },
    handleKey(e) {
      if (e.key === "Escape") { e.preventDefault(); closePanel(); }
      else if (e.key === "Enter" && e.ctrlKey) {
        e.preventDefault();
        const cfg = readConfigureDraft();
        if (!cfg) return;
        closePanel(); applyConfig(cfg, state.profile);
      }
      else if (e.key.toLowerCase() === "s" && e.ctrlKey) {
        e.preventDefault();
        const cfg = readConfigureDraft();
        if (cfg) beginSaveAsProfile(cfg, { focus: () => inputs.provider.focus(), entry });
      }
    } };
  function readConfigureDraft() {
    const temp = Number(inputs.temperature.value);
    const maxTokens = Number(inputs.maxTokens.value);
    const ctx = Number(inputs.contextWindow.value);
    const topP = Number(inputs.topP.value);
    const model = inputs.model.value.trim();
    const provider = inputs.provider.value;
    let msg = "";
    if (!model) msg = "model is required";
    else if (Number.isNaN(temp) || temp < 0 || temp > 2) msg = "temperature must be between 0 and 2";
    else if (!Number.isInteger(maxTokens) || maxTokens < 1 || maxTokens > 200000) msg = "max tokens must be a whole number from 1 to 200000";
    else if (!Number.isInteger(ctx) || ctx < 1024 || ctx > 1000000) msg = "context window must be a whole number from 1024 to 1000000";
    else if (Number.isNaN(topP) || topP <= 0 || topP > 1) msg = "top p must be above 0 and up to 1";
    else if (maxTokens > ctx) msg = "max tokens must not exceed context window";
    if (msg) { error.textContent = "! " + msg; error.hidden = false; return null; }
    error.hidden = true;
    return { provider, model, temperature: temp, maxTokens, contextWindow: ctx, thinking: inputs.thinking.value, topP, streaming: inputs.streaming.value === "on", systemPrompt: sys.value };
  }
  panelStack.push(entry);
  inputs.provider.focus();
}
function beginSaveAsProfile(cfg, returnTo) {
  const pending = JSON.parse(JSON.stringify(cfg));
  openOverlay();
  const shell = panelShell("save as profile", "enter a profile name · ctrl+enter saves · esc keeps edits");
  const input = document.createElement("input");
  input.type = "text"; input.className = "edit"; input.setAttribute("aria-label", "Profile name"); input.placeholder = "profile name";
  shell.body.appendChild(input);
  const preview = document.createElement("div");
  preview.textContent = "Saving the edited " + configLabel(pending) + ".";
  shell.body.appendChild(preview);
  const error = document.createElement("div"); error.className = "err-line"; error.hidden = true; shell.body.appendChild(error);
  shell.foot.textContent = "ctrl+enter saves · esc returns to edits · existing names ask before replacing";
  const entry = { el: shell.panel, kind: "edit", focus: () => input.focus(),
    handleKey(e) {
      if (e.key === "Escape") { e.preventDefault(); closePanel(); if (returnTo && returnTo.entry) returnTo.entry.focus(); else if (returnTo) returnTo.focus(); }
      else if (e.key === "Enter" && e.ctrlKey) {
        e.preventDefault();
        const name = input.value.trim();
        if (!name) { error.textContent = "! profile name is required"; error.hidden = false; return; }
        const existing = savedProfiles.find((sp) => sp.name === name);
        if (existing && JSON.stringify(existing.config) !== JSON.stringify(pending)) {
          closePanel();
          openListPanel({
            title: "replace " + name + "?", sub: "a profile with this name exists",
            intro: ["Saving replaces the saved settings for " + name + " with the edited " + configLabel(pending) + ". Running and queued prompts keep their configuration."],
            items: [
              { label: "replace " + name, meta: configLabel(pending), onSelect: () => {
                existing.config = JSON.parse(JSON.stringify(pending));
                closeAllPanels();
                applyConfig(pending, name);
              } },
              { label: "keep existing " + name, meta: "", onSelect: () => { closePanel(); if (returnTo && returnTo.entry) returnTo.entry.focus(); else if (returnTo) returnTo.focus(); } },
              { label: "cancel", meta: "", onSelect: () => { closePanel(); if (returnTo && returnTo.entry) returnTo.entry.focus(); else if (returnTo) returnTo.focus(); } }
            ]
          });
          return;
        }
        if (!existing) savedProfiles.push({ name, config: JSON.parse(JSON.stringify(pending)) });
        closeAllPanels();
        applyConfig(pending, name);
      }
    } };
  panelStack.push(entry);
  input.focus();
}
function openHelp() {
  const rows = [
    ["Ctrl+K", "Find an action (filters commands, not transcript)"],
    ["Enter", "send"], ["Shift+Enter", "newline"],
    ["Up (empty)", "recall last prompt"], ["Ctrl+Up", "inspect last prompt"],
    ["Ctrl+Home / Ctrl+End", "transcript top / latest"],
    ["Home / End", "transcript top / latest (transcript focused)"],
    ["PgUp / PgDn", "page transcript"], ["Ctrl+C", "cancel running turn"],
    ["Ctrl+Enter", "use in this chat (Configure model) / use edited text"],
    ["Ctrl+S", "save as profile (Configure model)"],
    ["Esc", "close / back · keeps unsaved Configure model edits"],
    ["Enter on ▸ thinking", "reveal that turn only"],
    ["Ctrl+Q", "toggle queue drawer"], ["Ctrl+P", "inspect pastes (only when paste blocks exist)"],
    ["Ctrl+Alt+Q", "pause or resume queue"], ["Ctrl+T", "thinking display (View)"],
    ["arrows + Enter", "palette and panels"], ["Tab", "composer"],
    ["Space (Configure status bar)", "enable or disable field"],
    ["Ctrl+Up / Ctrl+Down (Configure status bar)", "move field up or down (may be intercepted on macOS)"],
    ["Shift+Up / Shift+Down (Configure status bar)", "move field up or down (macOS-safe alternative)"],
    ["D / R (Configure status bar)", "defaults / reset draft"],
    ["Enter (Worktrees)", "review removal"],
    ["Tab / Left / Right (removal)", "choose cancel or confirm removal"],
    ["Esc (removal)", "cancel removal"]
  ];
  openListPanel({
    title: "keys", sub: "keyboard first",
    intro: rows.map((r) => {
      const d = document.createElement("div"); d.className = "kv";
      d.innerHTML = '<span class="k">' + esc(r[0]) + '</span><span class="v">' + esc(r[1]) + "</span>";
      return d;
    }),
    foot: "mouse works too, on the same rows",
    items: [{ label: "close", meta: "esc", onSelect: () => closePanel() }]
  });
}

/* ---------- Last prompt inspector ---------- */
function openLastPrompt() {
  const lp = state.lastPrompt;
  if (!lp) { openListPanel({ title: "last prompt", sub: "no prompt yet", intro: ["Send a prompt in this chat first."], items: [{ label: "close", meta: "esc", onSelect: () => closePanel() }] }); return; }
  const view = document.createElement("div");
  view.className = "view";
  view.textContent = lp.text;
  const meta = document.createElement("div");
  meta.textContent = "turn " + lp.turn + " · " + lp.profile + " · " + lp.model + " · " + lp.status;
  openListPanel({
    title: "last prompt", sub: "draft untouched",
    intro: [meta, view],
    foot: "recall appends or replaces only on your choice",
    items: [
      { label: "copy", meta: "", onSelect: () => {
          if (navigator.clipboard && navigator.clipboard.writeText) navigator.clipboard.writeText(lp.text).catch(() => {});
          closePanel();
        } },
      { label: "append to draft", meta: "", onSelect: () => {
          composer.value = (composer.value ? composer.value.replace(/\s*$/, "") + "\n\n" : "") + lp.text;
          closePanel(); composer.focus();
        } },
      { label: "replace draft", meta: "", onSelect: () => { composer.value = lp.text; closePanel(); composer.focus(); } },
      { label: "edit recalled copy", meta: "ctrl+enter uses", onSelect: () => { closePanel(); openEditPrompt(lp.text, (v) => { composer.value = v; composer.focus(); }); } }
    ]
  });
}
function openEditPrompt(text, onUse) {
  openOverlay();
  const shell = panelShell("edit prompt", "ctrl+enter uses · esc cancels");
  const ta = document.createElement("textarea");
  ta.className = "edit";
  ta.rows = 8;
  ta.value = text;
  ta.setAttribute("aria-label", "Edit recalled prompt");
  shell.body.appendChild(ta);
  const entry = { el: shell.panel, kind: "edit", focus: () => ta.focus(),
    handleKey(e) {
      if (e.key === "Escape") { e.preventDefault(); closePanel(); }
      else if (e.key === "Enter" && e.ctrlKey) { e.preventDefault(); const v = ta.value; closePanel(); onUse(v); }
    } };
  panelStack.push(entry);
  ta.focus();
}

/* ---------- Inline large pastes (classic format, no drawer) ---------- */
const PASTE_LINE_THRESHOLD = 4;
const PASTE_CHAR_THRESHOLD = 1000;
function formatPasteMarker(lines, chars, id) {
  if (lines > 1) return "[" + lines + " lines pasted #" + id + "]";
  return "[" + chars + (chars === 1 ? " character" : " characters") + " pasted #" + id + "]";
}
function isLargePaste(text) {
  const lines = text.length === 0 ? 0 : text.split("\n").length;
  return lines >= PASTE_LINE_THRESHOLD || text.length >= PASTE_CHAR_THRESHOLD;
}
function prunePastes() {
  for (const marker of Array.from(state.pastes.keys())) {
    if (!composer.value.includes(marker)) state.pastes.delete(marker);
  }
}
function insertPasteAtCaret(text) {
  const sanitized = String(text).replace(/\r\n?/g, "\n");
  if (!sanitized || !sanitized.trim()) return false;
  if (!isLargePaste(sanitized)) {
    const start = composer.selectionStart || 0, end = composer.selectionEnd || start;
    composer.value = composer.value.slice(0, start) + sanitized + composer.value.slice(end);
    composer.selectionStart = composer.selectionEnd = start + sanitized.length;
    composer.focus();
    return true;
  }
  const id = state.nextPasteId++;
  const marker = formatPasteMarker(sanitized.split("\n").length, sanitized.length, id);
  const start = composer.selectionStart || 0, end = composer.selectionEnd || start;
  composer.value = composer.value.slice(0, start) + marker + composer.value.slice(end);
  composer.selectionStart = composer.selectionEnd = start + marker.length;
  state.pastes.set(marker, sanitized);
  composer.focus();
  return true;
}
function expandPastes(text) {
  let result = String(text);
  for (const [marker, body] of state.pastes) {
    if (result.includes(marker)) result = result.split(marker).join(body);
  }
  return result;
}
function pasteStats(marker) {
  const body = state.pastes.get(marker) || "";
  return { marker, lines: body.length ? body.split("\n").length : 0, chars: body.length };
}
function openPasteInspect(marker) {
  const body = state.pastes.get(marker);
  if (body === undefined) return;
  const view = document.createElement("div");
  view.className = "view";
  view.textContent = body;
  const stats = pasteStats(marker);
  openListPanel({
    title: "pasted block " + marker, sub: stats.lines + " lines · " + stats.chars + " chars",
    intro: [view],
    foot: "marker stays inline; expands exactly where it sits on send or queue",
    items: [
      { label: "edit pasted block", meta: "", onSelect: () => { closePanel(); openPasteEdit(marker); } },
      { label: "remove marker", meta: "", onSelect: () => { removePasteMarker(marker); closePanel(); } },
      { label: "close", meta: "esc", onSelect: () => closePanel() }
    ]
  });
}
function openPasteEdit(marker) {
  const body = state.pastes.get(marker);
  if (body === undefined) return;
  openOverlay();
  const shell = panelShell("edit pasted block " + marker, "ctrl+enter saves · esc cancels");
  const ta = document.createElement("textarea");
  ta.className = "edit"; ta.rows = 8; ta.value = body;
  shell.body.appendChild(ta);
  const entry = { el: shell.panel, kind: "edit", focus: () => ta.focus(),
    handleKey(e) {
      if (e.key === "Escape") { e.preventDefault(); closePanel(); }
      else if (e.key === "Enter" && e.ctrlKey) {
        e.preventDefault();
        const next = ta.value.replace(/\r\n?/g, "\n");
        if (next.trim() && isLargePaste(next)) {
          state.pastes.set(marker, next);
        } else {
          state.pastes.delete(marker);
          composer.value = composer.value.split(marker).join(next.trim() ? next : "");
          composer.focus();
        }
        closePanel();
      }
    } };
  panelStack.push(entry);
  ta.focus();
}
function removePasteMarker(marker) {
  if (!state.pastes.has(marker)) return;
  state.pastes.delete(marker);
  composer.value = composer.value.split(marker).join("");
  composer.focus();
}
function openPasteList() {
  prunePastes();
  const markers = Array.from(state.pastes.keys());
  if (!markers.length) {
    openListPanel({
      title: "pastes", sub: "none pending",
      intro: ["No large pastes are pending. A paste of 4 or more lines, or 1000 or more characters, becomes a marker inline in the composer."],
      foot: "small pastes stay raw",
      items: [{ label: "close", meta: "esc", onSelect: () => closePanel() }]
    });
    return;
  }
  openListPanel({
    title: "pastes", sub: markers.length + " pending · inline markers",
    intro: ["Markers expand in place on send or queue. Removing a marker drops its body; nothing is appended elsewhere."],
    foot: "enter inspects · ctrl+enter in editor saves",
    items: markers.map((marker) => {
      const stats = pasteStats(marker);
      return { label: marker, meta: stats.lines + " lines · " + stats.chars + " chars",
        onSelect: () => { closePanel(); openPasteInspect(marker); } };
    }).concat([
      { label: "remove all markers", meta: "", onSelect: () => {
        state.pastes.forEach((_, marker) => { composer.value = composer.value.split(marker).join(""); });
        state.pastes.clear(); closePanel(); composer.focus();
      } },
      { label: "close", meta: "esc", onSelect: () => closePanel() }
    ])
  });
}

/* ---------- Queue ---------- */
function renderQueue() {
  const q = $("#queue");
  const list = $("#queue-list");
  if (!state.queue.length) { q.hidden = true; list.innerHTML = ""; renderQueueHeader(); return; }
  q.hidden = false;
  list.innerHTML = "";
  state.queue.forEach((item, i) => {
    const li = document.createElement("li");
    li.dataset.index = i;
    const pos = document.createElement("span"); pos.className = "qpos"; pos.textContent = "#" + (i + 1);
    const text = document.createElement("span"); text.className = "qtext"; text.textContent = item.text;
    const up = document.createElement("button");
    up.type = "button"; up.className = "qctl-btn"; up.textContent = "up"; up.disabled = i === 0;
    up.setAttribute("aria-label", "move queued item " + (i + 1) + " up");
    up.addEventListener("click", () => moveQueueItem(i, -1));
    const down = document.createElement("button");
    down.type = "button"; down.className = "qctl-btn"; down.textContent = "down"; down.disabled = i === state.queue.length - 1;
    down.setAttribute("aria-label", "move queued item " + (i + 1) + " down");
    down.addEventListener("click", () => moveQueueItem(i, 1));
    const rm = document.createElement("button");
    rm.type = "button"; rm.className = "qctl-btn"; rm.textContent = "rm";
    rm.setAttribute("aria-label", "remove queued item " + (i + 1));
    rm.addEventListener("click", () => { state.queue.splice(i, 1); renderQueue(); updateStatus(); });
    li.appendChild(pos); li.appendChild(text); li.appendChild(up); li.appendChild(down); li.appendChild(rm);
    list.appendChild(li);
  });
  renderQueueHeader();
  updateStatus();
}
function moveQueueItem(i, delta) {
  const j = i + delta;
  if (j < 0 || j >= state.queue.length) return;
  [state.queue[i], state.queue[j]] = [state.queue[j], state.queue[i]];
  renderQueue();
}
function setQueueOpen(open) {
  state.queueOpen = open;
  renderQueueHeader();
}
function toggleQueueOpen() {
  if (!state.queue.length) return;
  setQueueOpen(!state.queueOpen);
}
function enqueue(text, opts) {
  opts = opts || {};
  state.queue.push({ text, profile: opts.profile || state.profile, model: opts.model || state.profileLabel, config: opts.config ? JSON.parse(JSON.stringify(opts.config)) : (state.config ? JSON.parse(JSON.stringify(state.config)) : null) });
  state.queueOpen = true;
  renderQueue();
}
function pauseQueue() {
  if (state.paused) {
    if (!resumeQueueFor(currentChat())) { state.paused = false; }
    updateStatus(); renderQueueHeader(); return;
  }
  state.paused = true;
  currentChat().paused = true;
  updateStatus();
  renderQueueHeader();
}
function drainQueue() {
  if (state.running || state.paused || !state.queue.length) return;
  resumeQueueFor(currentChat());
}
function resumeQueue() {
  if (state.running) return;
  if (!resumeQueueFor(currentChat())) state.paused = false;
  updateStatus();
  renderQueueHeader();
}
function chatById(id) { return chatsStore().find((c) => c.id === id) || null; }
function syncForegroundFromChat(chat) {
  if (chat.id !== state.chatId) return;
  const changed = state.running !== chat.running || state.paused !== chat.paused || state.turn !== chat.turn
    || state.queue !== chat.queue || state.lastPrompt !== chat.lastPrompt;
  state.running = chat.running; state.paused = chat.paused; state.turn = chat.turn;
  state.queue = chat.queue; state.lastPrompt = chat.lastPrompt;
  state.liveNodes = chat.liveNodes; state.liveUserNodes = chat.liveUserNodes || [];
  if (changed) { updateStatus(); renderQueue(); }
}
function finishLiveInPlace(info) {
  if (!info || !info.live) return;
  const live = info.live;
  const body = $(".body", live);
  if (!body) return;
  const liveBadge = $(".live-dot", live);
  const kind = info.kind;
  if (kind === "fail") {
    if (liveBadge) liveBadge.textContent = "failed";
    const e = document.createElement("div");
    e.className = "err-line";
      e.textContent = "! turn failed · provider error. Draft kept, nothing resent.";
    body.appendChild(e);
    return;
  }
  if (liveBadge) liveBadge.remove();
  const p = document.createElement("p");
  p.textContent = kind === "replay"
    ? "This prompt matched a completed turn, so the saved answer replays. No new model call ran."
    : kind === "tools"
      ? "Checked the files in one pass. The calls below stay inline so the evidence sits next to the claim."
      : "Done. Tools fold into one row and expand in place.";
  body.appendChild(p);
  if (kind === "standard" || kind === "tools") {
    const group = renderToolGroup(kind === "tools" ? [
      { name: "read_file", arg: "src/cli.rs", args: '{ "path": "src/cli.rs" }', result: "Profile forms: --profile NAME and --profile-load PATH. No --model flag." },
      { name: "search_file_content", arg: "localoauth", args: '{ "pattern": "localoauth" }', result: "Flag present on every turn using the local store." },
      { name: "read_file", arg: "docs/local-oauth.md", args: '{ "path": "docs/local-oauth.md" }', result: "Device login prints the URL and code on stderr during login only." }
    ] : [
      { name: "read_file", arg: "src/transcript/lookback.rs", args: '{ "path": "src/transcript/lookback.rs" }', result: "Defaults to the active journal. Page by turn today." }
    ], "live-" + info.turnNo);
    body.appendChild(group);
  }
  const s = document.createElement("div");
  s.className = "summary-line";
    s.textContent = kind === "replay" ? "replayed · 0 tool calls · 0.0 s" : (kind === "tools" ? "3 tool calls" : kind === "standard" ? "1 tool call" : "0 tool calls") + " · " + (info.steps / 1000).toFixed(1) + " s";
  body.appendChild(s);
  if (kind === "replay") {
    const head = $(".msg-head", live);
    const b = document.createElement("span"); b.className = "tag"; b.textContent = "replayed"; head.appendChild(b);
  }
}
function startTurnInChat(chat, text, opts) {
  opts = opts || {};
  if (chat.running || chat.paused) return false;
  const turnProfile = opts.profile || chat.profile;
  const turnModel = opts.model || chat.profileLabel || (chat.config ? chat.config.model : "");
  const turnConfig = opts.config ? JSON.parse(JSON.stringify(opts.config)) : (chat.config ? JSON.parse(JSON.stringify(chat.config)) : null);
  const foreground = chat.id === state.chatId;
  chat.turn += 1;
  const turnNo = chat.turn;
  const total = chat.total;
  if (total && turnNo > total) {
    chat.total = turnNo; chat.winHi = turnNo; chat.winLo = Math.max(1, turnNo - PAGE_TURNS + 1);
    if (foreground) { win.hi = turnNo; win.lo = Math.max(1, turnNo - PAGE_TURNS + 1); }
  }
  chat.lastPrompt = { turn: turnNo, profile: turnProfile, model: turnModel, status: "sent", text };
  chat.running = true;
  if (foreground) {
    state.turn = turnNo; state.lastPrompt = chat.lastPrompt; state.running = true;
    state.profile = turnProfile; state.profileLabel = turnModel;
    state.config = turnConfig ? JSON.parse(JSON.stringify(turnConfig)) : state.config;
  }
  const user = foreground
    ? appendMessage({ role: "user", id: "live-user-" + turnNo, meta: "turn " + turnNo + " · " + turnModel, paragraphs: [text] }, "user")
    : null;
  const live = foreground
    ? appendMessage({
        role: "assistant", id: "live-" + turnNo, meta: "turn " + turnNo + " · " + turnModel, live: true,
        thinking: "Reading the request, then checking the relevant files before answering.",
        paragraphs: ["Working. Live events arrive here and fold into rounds as they come in."]
      }, "assistant")
    : null;
  const wasFollowing = foreground ? state.following : true;
  const kind = opts.kind || "standard";
  const steps = kind === "slow" ? 5200 : kind === "fast" ? 1700 : kind === "fail" ? 2600 : 3800;
  liveByChat.set(chat.id, { chatId: chat.id, turnNo, kind, steps, live, user, wasFollowing });
  if (foreground) updateStatus();
  turnTimers.set(chat.id, later(() => completeTurn(liveByChat.get(chat.id)), steps));
  return true;
}
function completeTurn(info) {
  if (!info) return;
  turnTimers.delete(info.chatId);
  liveByChat.delete(info.chatId);
  const chat = chatById(info.chatId);
  if (!chat) return;
  const foreground = chat.id === state.chatId;
  const kind = info.kind;
  const turnNo = info.turnNo;
  if (info.live) {
    finishLiveInPlace(info);
    if (foreground && kind !== "fail") {
      if (!info.wasFollowing) updateNewOutput();
      else scrollToBottom(false);
    }
  }
  chat.running = false;
  if (chat.lastPrompt && chat.lastPrompt.turn === turnNo) chat.lastPrompt.status = kind === "fail" ? "failed" : "completed";
  if (kind === "fail") {
    chat.paused = true;
    if (foreground) syncForegroundFromChat(chat);
    return;
  }
  if (chat.queue.length && !chat.paused) {
    const next = chat.queue.shift();
    startTurnInChat(chat, next.text, { queued: true, profile: next.profile, model: next.model, config: next.config });
    if (foreground) renderQueue();
  } else if (foreground) {
    syncForegroundFromChat(chat);
  }
}
function resumeQueueFor(chat) {
  if (!chat || chat.running || !chat.queue.length) return false;
  chat.paused = false;
  const next = chat.queue.shift();
  if (chat.id === state.chatId) { state.paused = false; renderQueue(); updateStatus(); }
  return startTurnInChat(chat, next.text, { queued: true, profile: next.profile, model: next.model, config: next.config });
}
function runTurn(text, opts) {
  opts = opts || {};
  const chat = currentChat();
  if (chat.running || chat.paused) {
    enqueue(text, opts);
    return;
  }
  startTurnInChat(chat, text, opts);
}
function cancelTurn() {
  const chat = currentChat();
  if (!chat.running || !turnTimers.has(chat.id)) return;
  clearTimeout(turnTimers.get(chat.id));
  turnTimers.delete(chat.id);
  const info = liveByChat.get(chat.id);
  liveByChat.delete(chat.id);
  if (info && info.live) {
    const liveBadge = $(".live-dot", info.live);
    if (liveBadge) {
      liveBadge.textContent = "cancelled";
      const e = document.createElement("div");
      e.className = "err-line";
      e.textContent = "! cancelled · stopped before the reply finished. Queued prompts held, not drained.";
      const body = $(".body", info.live);
      if (body) body.appendChild(e);
    }
  }
  chat.running = false; chat.paused = true;
  state.running = false; state.paused = true;
  if (chat.lastPrompt && chat.lastPrompt.status === "sent") chat.lastPrompt.status = "cancelled";
  if (state.lastPrompt && state.lastPrompt.status === "sent") state.lastPrompt.status = "cancelled";
  updateStatus(); renderQueueHeader();
}
function sendComposer() {
  const raw = composer.value;
  if (!raw.trim()) { composer.focus(); return; }
  const text = expandPastes(raw).trim();
  composer.value = "";
  state.pastes.clear();
  const chat = currentChat();
  if (chat.running || chat.paused) { enqueue(text); return; }
  runTurn(text);
}

/* ---------- Thinking / tools ---------- */
function setThinkingMode(mode) {
  state.thinkingMode = mode;
  const anchor = captureAnchor();
  renderWindow({ anchor });
  if (state.following) state.following = true;
}
function openThinkingMode() {
  const modes = [
    { value: "folded", label: "folded", meta: "collapsed by default, open per turn" },
    { value: "hidden", label: "hidden", meta: "rows not rendered" },
    { value: "expanded", label: "expanded", meta: "every turn open" }
  ];
  openListPanel({
    title: "thinking display", sub: "messages are kept either way",
    foot: "changing display never discards a turn",
    items: modes.map((m) => ({
      label: m.label, meta: m.value === state.thinkingMode ? "current · " + m.meta : m.meta,
      current: m.value === state.thinkingMode,
      onSelect: () => { closePanel(); setThinkingMode(m.value); }
    }))
  });
}
function loadOlderPage() {
  if (win.lo <= 1) return;
  shiftWindow(-PAGE_TURNS);
}
function setAllTools(open) {
  $$(".tool-group", innerEl).forEach((g) => {
    const head = $(".tool-head", g);
    const details = $(".tool-details", g);
    const key = head.closest(".msg")?.dataset.id + ":group";
    if (details.hidden === open) {
      if (key) { if (open) state.expandedTools.add(key); else state.expandedTools.delete(key); }
      details.hidden = !open;
      head.setAttribute("aria-expanded", String(open));
      const caret = $(".caret", head); if (caret) caret.textContent = open ? "▾" : "▸";
    }
  });
}

/* ---------- Input handling ---------- */
composer.addEventListener("keydown", (e) => {
  if (e.key === "Enter" && !e.shiftKey && !e.ctrlKey) { e.preventDefault(); sendComposer(); }
  else if (e.key === "ArrowUp" && !e.ctrlKey && !composer.value && state.lastPrompt) {
    e.preventDefault();
    composer.value = state.lastPrompt.text;
    composer.selectionStart = composer.selectionEnd = composer.value.length;
  }
  else if (e.ctrlKey && e.key.toLowerCase() === "a") {
    e.preventDefault();
    composer.select();
  }
});
composer.addEventListener("paste", (e) => {
  const text = (e.clipboardData || window.clipboardData).getData("text/plain") || "";
  if (!text.trim()) return;
  // Always prevent the default paste so large pastes become inline markers
  // and small pastes go through the same caret/selection path. Never submit.
  e.preventDefault();
  insertPasteAtCaret(text);
});
composer.addEventListener("input", prunePastes);
composer.addEventListener("focus", () => { /* auto-focused on load; keep transcript follow state */ });

document.addEventListener("keydown", (e) => {
  const top = panelStack[panelStack.length - 1];
  if (top && top.handleKey) {
    const inPalInput = document.activeElement && document.activeElement.id === "pal-input";
    const inEdit = top.kind === "edit" && document.activeElement && /^(INPUT|TEXTAREA|SELECT)$/.test(document.activeElement.tagName);
    // The palette input owns its own keydown handler (see openPalette), so
    // Enter/Arrows/Escape are handled there exactly once. The document-level
    // handler must not also run handleKey, or Enter would close the palette
    // and then run the action against a stale panel.
    if (inPalInput) {
      if (e.defaultPrevented) return;
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        closeAllPanels();
      }
      return;
    }
    if (inEdit) { if (!e.defaultPrevented) top.handleKey(e); return; }
    if (e.key === "Escape" && top.kind === "list") { e.preventDefault(); closePanel(); return; }
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k") {
      e.preventDefault();
      closeAllPanels();
      return;
    }
    if (!e.defaultPrevented) top.handleKey(e);
    return;
  }
  const inField = document.activeElement && /^(INPUT|TEXTAREA)$/.test(document.activeElement.tagName);
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k") {
    e.preventDefault();
    openPalette();
    return;
  }
  if (e.key === "Escape" && panelStack.length) { e.preventDefault(); closePanel(); return; }
  if (e.ctrlKey && e.altKey && e.key.toLowerCase() === "q") { e.preventDefault(); pauseQueue(); return; }
  if (e.ctrlKey && e.key.toLowerCase() === "q") { e.preventDefault(); toggleQueueOpen(); return; }
  if (e.ctrlKey && e.key.toLowerCase() === "p") { e.preventDefault(); prunePastes(); if (state.pastes.size) openPasteList(); return; }
  if (e.ctrlKey && e.key.toLowerCase() === "t") { e.preventDefault(); openThinkingMode(); return; }
  if (e.ctrlKey && e.key === "ArrowUp") { e.preventDefault(); openLastPrompt(); return; }
  if (e.ctrlKey && e.key === "Home") { e.preventDefault(); scrollToTop(); return; }
  if (e.ctrlKey && e.key === "End") { e.preventDefault(); scrollToBottom(true); return; }
  if (e.ctrlKey && e.key === "c" && state.running && !inField) { e.preventDefault(); cancelTurn(); return; }
  if (inField) return;
  if (e.key === "Home") { e.preventDefault(); scrollToTop(); }
  else if (e.key === "End") { e.preventDefault(); scrollToBottom(true); }
  else if (e.key === "PageUp") { e.preventDefault(); if (transcriptEl.scrollTop < 200 && win.lo > 1) shiftWindow(-PAGE_TURNS); else transcriptEl.scrollTop -= transcriptEl.clientHeight; }
    else if (e.key === "PageDown") { e.preventDefault(); const max = transcriptEl.scrollHeight - transcriptEl.clientHeight; if (max - transcriptEl.scrollTop < 200 && win.hi < currentTotal()) shiftWindow(PAGE_TURNS); else if (max - transcriptEl.scrollTop < 200) scrollToBottom(true); else transcriptEl.scrollTop += transcriptEl.clientHeight; }
});

/* ---------- Queue drawer chrome ---------- */
const queueToggle = $("#queue-toggle");
if (queueToggle) queueToggle.addEventListener("click", toggleQueueOpen);
const queuePauseBtn = $("#queue-pause-btn");
if (queuePauseBtn) queuePauseBtn.addEventListener("click", pauseQueue);
const queueClearBtn = $("#queue-clear-btn");
if (queueClearBtn) queueClearBtn.addEventListener("click", () => { state.queue = []; renderQueue(); updateStatus(); });

/* ---------- Init ---------- */
setSep();
seedHistory();
renderQueue();
updateStatus();
composer.focus();
