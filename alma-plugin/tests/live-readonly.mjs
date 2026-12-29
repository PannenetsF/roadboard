#!/usr/bin/env node
/*
 * Read-only Alma RPC smoke test. This never calls a mutation request and does
 * not print note bodies, source excerpts, URLs, comments or other private text.
 *
 * Usage:
 *   node tests/live-readonly.mjs
 *   ALMA_WS=ws://127.0.0.1:23001/ws/plugins node tests/live-readonly.mjs
 *   ROADBOARD_TEST_NODE=r123 node tests/live-readonly.mjs
 */
const wsUrl = process.env.ALMA_WS || "ws://127.0.0.1:23001/ws/plugins";
const requestedNode = process.env.ROADBOARD_TEST_NODE || "";
const WebSocketImpl = globalThis.WebSocket;
if (!WebSocketImpl) {
  console.error("Node 22+ or Bun is required (global WebSocket).");
  process.exit(2);
}

const ws = new WebSocketImpl(wsUrl);
const pending = new Map();
let seq = 0;
let panelId = "";
let finished = false;
const failures = [];
const timeout = setTimeout(() => finish(new Error(`Timed out waiting for ${[...pending.values()].map(x => x.type).join(", ") || "panel"}`)), 120_000);

function check(condition, label) {
  if (!condition) failures.push(label);
}
function shapeNode(node) {
  check(node && typeof node === "object", "node response");
  check(node?.note && typeof node.note === "object", "note response");
  check(Array.isArray(node?.comments), "comments array");
  check(Array.isArray(node?.handoffs), "handoffs array");
  check(Array.isArray(node?.runs), "runs array");
  check(node?.attachments === null || Array.isArray(node?.attachments), "attachments shape");
  check(typeof node?.where === "string", "where text");
}
function request(type, payload = {}) {
  const requestId = `rb-readonly-${++seq}`;
  return new Promise((resolve, reject) => {
    pending.set(requestId, { resolve, reject, type });
    ws.send(JSON.stringify({ type: "plugin_panel_message", data: { id: panelId, message: { requestId, type, ...payload } } }));
  });
}
async function run() {
  const load = await request("load");
  const chains = load?.snapshot?.tree?.chains;
  check(Array.isArray(chains), "show.tree.chains");
  check(load?.snapshot?.links && typeof load.snapshot.links === "object", "filtered links");
  check(
    load?.snapshot?.links?.sources === undefined,
    "show snapshot must omit source excerpts from the full tree response",
  );
  let selected = requestedNode;
  if (!selected) {
    outer: for (const chain of chains || []) {
      for (const raw of chain.children || []) {
        const stack = [raw];
        while (stack.length) {
          const item = stack.pop();
          if (/^r\d+$/.test(item.id || "") && (item.mark === "Started" || item.mark === "/")) { selected = item.id; break outer; }
          stack.push(...(item.children || []));
        }
      }
    }
  }
  if (!selected) {
    outer2: for (const chain of chains || []) {
      const stack = [...(chain.children || [])];
      while (stack.length) {
        const item = stack.pop();
        if (/^r\d+$/.test(item.id || "")) { selected = item.id; break outer2; }
        stack.push(...(item.children || []));
      }
    }
  }
  check(/^r\d+$/.test(selected), "a numbered task for detail checks");
  if (!selected) throw new Error("No numbered task available for read-only detail checks");

  const [node, sessions, projects, machines, sources, ui, manual, preview] = await Promise.all([
    request("node", { id: selected }),
    request("sessions", { id: selected }),
    request("projects", { machine: null }),
    request("machines"),
    request("sources", { id: selected }),
    request("ui-state-load"),
    request("manual-load"),
    request("preview", { id: selected, coordinator: true, note: "Read-only RPC smoke test" }),
  ]);
  shapeNode(node?.node);
  check(Array.isArray(sessions?.sessions), "sessions array");
  const canonicalSessionRe = /^hc:(?:[A-Za-z0-9_.-]+\/)?t[a-z0-9]+:[1-9][0-9]*$/;
  const liveSessions = Array.isArray(sessions?.sessions) ? sessions.sessions : [];
  const canonicalSessions = liveSessions.filter(
    s => typeof s?.session === "string" && canonicalSessionRe.test(s.session),
  ).length;
  const labeledSessions = liveSessions.filter(
    s => typeof s?.roadboardNodeId === "string" && /^r\d+$/.test(s.roadboardNodeId),
  ).length;
  check(liveSessions.length === 0 || canonicalSessions > 0, "at least one live session is enriched with a canonical ID");
  check(
    liveSessions.every(s => !s?.session || canonicalSessionRe.test(s.session)),
    "every session identity has canonical hc:<address>:<created_ms> format",
  );
  if (sessions?.focusedSession !== null && sessions?.focusedSession !== undefined) {
    check(canonicalSessionRe.test(sessions.focusedSession), "focused session has canonical hc identity");
  }
  check(Array.isArray(projects?.projects) && Array.isArray(projects?.agents), "projects/agents arrays");
  check(projects?.machine === null, "local project machine identity");
  check(Array.isArray(machines?.machines) && Array.isArray(machines?.targets), "machine catalog/targets");
  check(Array.isArray(machines?.spaces), "Herdr spaces");
  check(Array.isArray(sources?.sources), "directly scoped sources array");
  check(ui?.state && typeof ui.state === "object" && !Array.isArray(ui.state), "scoped UI state object");
  check(manual?.links && typeof manual.links === "object" && !Array.isArray(manual.links), "scoped manual links object");
  check(typeof preview?.preview === "string" && preview.preview.length > 0, "preview text");

  const linkedSession = Object.entries(load?.snapshot?.links?.sessions || {})
    .flatMap(([id, refs]) => Array.isArray(refs) ? refs.map(session => ({ id, session })) : [])
    .find(entry => /^hc:(?:[A-Za-z0-9_.-]+\/)?t[a-z0-9]+:[1-9][0-9]*$/.test(entry.session || ""));
  let sessionBoard = null;
  if (linkedSession) {
    sessionBoard = await request("session-board", { session: linkedSession.session });
    check(sessionBoard?.session === linkedSession.session, "session reverse identity");
    check(Array.isArray(sessionBoard?.tasks) && Array.isArray(sessionBoard?.sources), "session tasks/sources arrays");
    check(sessionBoard.tasks.some(task => task.id === linkedSession.id), "linked issue appears in session board");
    const linkedIds = new Set(sessionBoard.linkedIds || []);
    check(sessionBoard.sources.every(source => Array.isArray(source.targets) && source.targets.some(target => target === linkedSession.session || linkedIds.has(target))), "session sources are session/linked-issue scoped");
  }

  console.log(JSON.stringify({
    ok: failures.length === 0,
    host: load.snapshot.host || "local",
    chains: chains?.length || 0,
    selected,
    noteRevisionPresent: Boolean(node.node.note.revision),
    comments: node.node.comments?.length || 0,
    handoffs: node.node.handoffs?.length || 0,
    runs: node.node.runs?.length || 0,
    attachments: node.node.attachments === null ? null : node.node.attachments?.length || 0,
    sessions: sessions.sessions?.length || 0,
    canonicalSessions,
    labeledSessions,
    projects: projects.projects?.length || 0,
    agents: projects.agents || [],
    machines: machines.machines?.length || 0,
    targets: machines.targets?.length || 0,
    routes: machines.routes?.length || 0,
    directSources: sources.sources?.length || 0,
    sessionBoard: sessionBoard ? { tasks: sessionBoard.tasks?.length || 0, sources: sessionBoard.sources?.length || 0 } : null,
    previewChars: preview.preview?.length || 0,
    failures,
  }, null, 2));
  finish(failures.length ? new Error(failures.join("; ")) : null);
}
function finish(error) {
  if (finished) return;
  finished = true;
  clearTimeout(timeout);
  try { ws.close(); } catch {}
  if (error) { console.error(error.message); process.exitCode = 1; }
  setTimeout(() => process.exit(error ? 1 : 0), 50).unref();
}
ws.addEventListener("open", () => console.error("Alma plugin WebSocket connected; waiting for Roadboard panel…"));
ws.addEventListener("error", () => finish(new Error(`Cannot connect to ${wsUrl}`)));
ws.addEventListener("message", event => {
  let msg;
  try { msg = JSON.parse(String(event.data)); } catch { return; }
  if (msg.type === "plugin_panels_update") {
    const panel = (msg.data?.panels || []).find(p => p.id === "roadboard:roadboard");
    if (panel && panel.id !== panelId && !finished) {
      panelId = panel.id;
      run().catch(finish);
    }
    return;
  }
  if (msg.type !== "plugin_panel_message") return;
  const reply = msg.data?.message;
  const entry = reply?.requestId && pending.get(reply.requestId);
  if (!entry) return;
  pending.delete(reply.requestId);
  if (reply.ok) entry.resolve(reply.data);
  else entry.reject(new Error(`${entry.type}: ${reply.error || "RPC failed"}`));
});
