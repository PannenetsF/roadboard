import test from 'node:test';
import assert from 'node:assert/strict';
import path from 'node:path';
import { createRequire } from 'node:module';
import { fileURLToPath, pathToFileURL } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const PLUGIN_DIR = path.resolve(__dirname, '..');
// Test the generated page.ts that Alma loads, not page.html before compilation.
// `npm test` builds it first; run `npm run build` manually if invoking node --test directly.
const { PAGE: PAGE_HTML } = await import(pathToFileURL(path.join(PLUGIN_DIR, 'page.ts')).href);
const req = createRequire(import.meta.url);

function loadJsdom() {
  return req('jsdom');
}

const { JSDOM } = loadJsdom();
const C = req(path.join(PLUGIN_DIR, 'core.js'));

// Synthetic roadmap snapshot matching real roadboard CLI schema (no real board or Feishu excerpts).
function makeSyntheticSnapshot(overrides = {}) {
  const base = {
    path: '/tmp/synthetic-roadmap.md',
    host: null,
    hostId: 'local',
    handoffs: [],
    links: { manual: {}, sessions: {}, sources: [] },
    tree: {
      title: 'Synthetic Roadmap',
      chains: [
        {
          title: 'Alpha Topic',
          line: 1,
          children: [
            {
              kind: 'Group',
              text: 'Backend Group',
              line: 2,
              children: [
                {
                  kind: 'Task',
                  id: 'r1',
                  text: 'Build API handler',
                  mark: 'Started',
                  line: 3,
                  children: [
                    { kind: 'Task', id: 'r4', text: 'Write schema check', mark: 'Open', line: 4, children: [] },
                  ],
                },
                { kind: 'Task', id: 'r2', text: 'Ship metrics', mark: 'Open', line: 5, children: [] },
                { kind: 'Task', id: 'r3', text: 'Old canceled item', mark: 'Cancelled', line: 6, children: [] },
              ],
            },
            {
              kind: 'Group',
              text: 'Empty Group',
              line: 7,
              children: [],
            },
          ],
        },
        {
          title: 'Completed Topic',
          line: 10,
          children: [
            { kind: 'Task', id: 'r10', text: 'Finished migration', mark: 'Done', line: 11, children: [] },
            { kind: 'Task', id: 'r11', text: 'Skipped step', mark: 'Cancelled', line: 12, children: [] },
          ],
        },
        {
          title: 'Empty Topic',
          line: 15,
          children: [],
        },
      ],
    },
  };
  return structuredClone(Object.assign(base, overrides));
}

function deepClone(v) {
  return JSON.parse(JSON.stringify(v));
}

async function flush(ms = 30) {
  await new Promise((resolve) => setTimeout(resolve, ms));
}

function walkChains(chains, fn) {
  for (const chain of chains || []) {
    if (fn(chain, null, -1)) return true;
    const visit = (list) => {
      for (let i = 0; i < (list || []).length; i++) {
        if (fn(list[i], list, i)) return true;
        if (visit(list[i].children)) return true;
      }
      return false;
    };
    if (visit(chain.children)) return true;
  }
  return false;
}

function createHarness(options = {}) {
  const calls = [];
  let listener = null;
  let snapshot = deepClone(options.snapshot || makeSyntheticSnapshot());
  let savedUiState = options.initialUiState ? deepClone(options.initialUiState) : null;
  let manualLinks = options.initialManualLinks ? deepClone(options.initialManualLinks) : {};
  let notes = Object.assign(
    {
      r1: {
        id: 'r1',
        revision: 'rev-1',
        body: '## Description\n\nAPI summary\n\n## Notes\n\nKeep retry idempotent.',
        content: '---\nproject: proj-a\n---\n## Description\n\nAPI summary\n\n## Notes\n\nKeep retry idempotent.',
      },
      r4: { id: 'r4', revision: 'rev-1a', body: '## Description\n\nSchema details', content: '## Description\n\nSchema details' },
      r2: { id: 'r2', revision: 'rev-2', body: '## Description\n\nMetrics body', content: '## Description\n\nMetrics body' },
      r10: { id: 'r10', revision: 'rev-10', body: '## Description\n\nDone migration', content: '## Description\n\nDone migration' },
    },
    options.notes || {},
  );
  let attachmentsById = Object.assign(
    {
      r1: [{ key: 'att-1', name: 'spec.txt', size: 128, image: false }],
      r2: [],
      r10: [],
    },
    options.attachmentsById || {},
  );
  let sourcesById = Object.assign(
    {
      r1: [
        {
          url: 'https://example.com/thread/1',
          chat: 'Eng Sync',
          title: 'API design thread',
          excerpt: 'Synthetic excerpt text',
          targets: ['r1'],
          thread: true,
          watch: false,
          cursor: 'cur-1',
          replies: ['Synthetic new reply 1'],
        },
        {
          url: 'https://example.com/thread/other',
          chat: 'Other Sync',
          title: 'Unrelated thread',
          excerpt: 'Should not appear on r1',
          targets: ['r2'],
          thread: false,
          watch: false,
          cursor: '',
          replies: [],
        },
      ],
    },
    options.sourcesById || {},
  );
  let machines = options.machines || [
    { name: 'remote-a', label: 'remote-a', reachable: true },
    { name: 'offline-b', label: 'offline-b', reachable: false },
  ];
  let projectsByMachine = Object.assign(
    {
      '': { machine: null, projects: [{ slug: 'proj-a' }, { slug: 'proj-b' }], agents: ['claude', 'codex'] },
      'remote-a': { machine: 'remote-a', projects: [{ slug: 'remote-proj' }], agents: ['claude'] },
    },
    options.projectsByMachine || {},
  );
  let sessions = options.sessions || [
    { session: 'hc:t1:1001', address: 't1', desktopAddress: 't1', pane: 'p-1', label: 'Local Session 1', status: 'running', online: true, machine: '', spaceName: 'main' },
    { session: 'hc:remote-a/t2:2002', address: 'remote-a/t2', desktopAddress: 'remote-a/t2', pane: 'p-2', label: 'Remote Session 2', status: 'running', online: true, machine: 'remote-a', spaceName: 'ops' },
    { session: 'hc:t3:3003', address: 't3', desktopAddress: 't3', pane: 'p-off', label: 'Offline Session', status: 'stopped', online: false, machine: '' },
  ];

  const html = PAGE_HTML;
  let resizeObservers = [];

  const dom = new JSDOM(html, {
    runScripts: 'dangerously',
    url: 'http://localhost/',
    beforeParse(win) {
      win.prompt = () => { throw new Error('window.prompt must never be called'); };
      win.confirm = () => { throw new Error('window.confirm must never be called'); };
      win.alert = () => { throw new Error('window.alert must never be called'); };
      win.ResizeObserver = class MockResizeObserver {
        constructor(cb) { this.cb = cb; this.targets = []; resizeObservers.push(this); }
        observe(el) { this.targets.push(el); }
        disconnect() {}
      };
      win.alma = {
        onMessage(cb) { listener = cb; },
        postMessage(msg) {
          calls.push(deepClone(msg));
          const respond = (ok, data, error) => {
            if (!listener) return;
            listener({ requestId: msg.requestId, ok, data, error });
          };
          Promise.resolve().then(async () => {
            try {
              if (options.handler) {
                const custom = await options.handler(msg, {
                  getSnapshot: () => snapshot,
                  setSnapshot: (s) => { snapshot = deepClone(s); },
                  notes, attachmentsById, sourcesById, manualLinks,
                  getSavedUiState: () => savedUiState,
                  setSavedUiState: (v) => { savedUiState = v; },
                });
                if (custom !== undefined) {
                  if (custom && custom.__delay) return;
                  if (custom && custom.__error) { respond(false, null, custom.__error); return; }
                  respond(true, custom);
                  return;
                }
              }
              switch (msg.type) {
                case 'load':
                  respond(true, { snapshot: deepClone(snapshot) });
                  break;
                case 'set-host':
                  snapshot.host = msg.host || null;
                  snapshot.hostId = msg.host || 'local';
                  respond(true, { snapshot: deepClone(snapshot), host: snapshot.host, hostId: snapshot.hostId });
                  break;
                case 'manual-load':
                  respond(true, { links: deepClone(manualLinks) });
                  break;
                case 'manual-save':
                  if (msg.refs) manualLinks[msg.nodeKey] = deepClone(msg.refs);
                  else delete manualLinks[msg.nodeKey];
                  respond(true, { ok: true });
                  break;
                case 'ui-state-load':
                  respond(true, { state: savedUiState ? deepClone(savedUiState) : null });
                  break;
                case 'ui-state-save':
                  savedUiState = deepClone(msg.value);
                  respond(true, { ok: true });
                  break;
                case 'machines':
                  respond(true, { machines: deepClone(machines), targets: deepClone(machines), spaces: [{ id: 'sp-1', name: 'Main Space' }], routes: [] });
                  break;
                case 'projects': {
                  const key = msg.machine || '';
                  const entry = projectsByMachine[key] || { machine: msg.machine || null, projects: [], agents: [] };
                  respond(true, deepClone(entry));
                  break;
                }
                case 'sessions':
                  respond(true, { sessions: deepClone(sessions), error: '' });
                  break;
                case 'node': {
                  const note = notes[msg.id] || { id: msg.id, revision: 'rev-0', body: '', content: '' };
                  const attachments = Object.prototype.hasOwnProperty.call(attachmentsById, msg.id)
                    ? deepClone(attachmentsById[msg.id]) : [];
                  respond(true, {
                    node: {
                      note: deepClone(note),
                      comments: [{ author: 'alice', created_at: '2026-12-29T10:00:00Z', body: 'Initial check' }],
                      runs: [{ id: 'run-1', status: 'ok', created_at: '2026-12-29T09:00:00Z', summary: 'Passed' }],
                      handoffs: [{ id: 7, project: 'proj-a', agent: 'claude', created_at: '2026-12-29T08:00:00Z', machine: '' }],
                      attachments,
                      attachmentsError: '',
                    },
                  });
                  break;
                }
                case 'note-read': {
                  const note = notes[msg.id] || { id: msg.id, revision: 'rev-0', body: '', content: '' };
                  respond(true, { note: deepClone(note) });
                  break;
                }
                case 'note-save': {
                  const cur = notes[msg.id] || { id: msg.id, revision: 'rev-0', body: '', content: '' };
                  if (msg.expected && msg.expected !== cur.revision) {
                    respond(false, null, 'CAS conflict: note changed on disk');
                    return;
                  }
                  const nextRev = cur.revision + '-next';
                  notes[msg.id] = { id: msg.id, revision: nextRev, body: msg.body, content: msg.body };
                  respond(true, { result: deepClone(notes[msg.id]), snapshot: deepClone(snapshot) });
                  break;
                }
                case 'group-note-save': {
                  const newId = 'r99';
                  walkChains(snapshot.tree.chains, (node) => {
                    if (node.kind === 'Group' && node.line === msg.line) { node.id = newId; return true; }
                    return false;
                  });
                  notes[newId] = { id: newId, revision: 'rev-99', body: msg.body, content: msg.body };
                  respond(true, { result: deepClone(notes[newId]), snapshot: deepClone(snapshot) });
                  break;
                }
                case 'mark': {
                  walkChains(snapshot.tree.chains, (node) => {
                    if (node.id === msg.id) { node.mark = msg.state; return true; }
                    return false;
                  });
                  respond(true, { result: { id: msg.id, state: msg.state }, snapshot: deepClone(snapshot) });
                  break;
                }
                case 'rename': {
                  walkChains(snapshot.tree.chains, (node) => {
                    if (node.id === msg.id) { node.text = msg.title; return true; }
                    return false;
                  });
                  respond(true, { result: { id: msg.id, title: msg.title }, snapshot: deepClone(snapshot) });
                  break;
                }
                case 'add': {
                  const newId = 'r50';
                  const newTask = { kind: 'Task', id: newId, text: msg.title, mark: 'Open', line: 50, children: [] };
                  walkChains(snapshot.tree.chains, (node, list, idx) => {
                    if (msg.child && node.id === msg.id) {
                      node.children.push(newTask);
                      return true;
                    }
                    if (!msg.child && list && node.id === msg.id) {
                      list.splice(idx + 1, 0, newTask);
                      return true;
                    }
                    return false;
                  });
                  notes[newId] = { id: newId, revision: 'rev-50', body: '', content: '' };
                  respond(true, { result: { id: newId }, snapshot: deepClone(snapshot) });
                  break;
                }
                case 'add-branch': {
                  const newId = 'r51';
                  const newTask = { kind: 'Task', id: newId, text: msg.title, mark: 'Open', line: 51, children: [] };
                  walkChains(snapshot.tree.chains, (node, list, idx) => {
                    if (node.line === msg.line) {
                      if (msg.after && list) list.splice(idx + 1, 0, newTask);
                      else node.children.push(newTask);
                      return true;
                    }
                    return false;
                  });
                  notes[newId] = { id: newId, revision: 'rev-51', body: '', content: '' };
                  respond(true, { result: { id: newId }, snapshot: deepClone(snapshot) });
                  break;
                }
                case 'add-chain': {
                  const chain = {
                    title: msg.title,
                    line: 60,
                    children: msg.task ? [{ kind: 'Task', id: 'r60', text: msg.task, mark: 'Open', line: 61, children: [] }] : [],
                  };
                  snapshot.tree.chains.push(chain);
                  respond(true, { result: msg.task ? { id: 'r60' } : {}, snapshot: deepClone(snapshot) });
                  break;
                }
                case 'delete': {
                  if (msg.hard) {
                    const prune = (list) => (list || []).filter((ch) => {
                      if (ch.id === msg.id) return false;
                      ch.children = prune(ch.children);
                      return true;
                    });
                    snapshot.tree.chains.forEach((c) => { c.children = prune(c.children); });
                  } else {
                    walkChains(snapshot.tree.chains, (node) => {
                      if (node.id === msg.id) { node.mark = 'Cancelled'; return true; }
                      return false;
                    });
                  }
                  respond(true, { result: { id: msg.id }, snapshot: deepClone(snapshot) });
                  break;
                }
                case 'sources':
                  respond(true, { sources: deepClone(sourcesById[msg.id] || []) });
                  break;
                case 'session-board': {
                  const session = msg.session;
                  const linked = [];
                  walkChains(snapshot.tree.chains, (node) => {
                    const refs = snapshot.links && snapshot.links.sessions && snapshot.links.sessions[node.id];
                    if (Array.isArray(refs) && refs.includes(session)) linked.push(node);
                    return false;
                  });
                  const linkedIds = new Set(linked.map((n) => n.id));
                  const sources = (snapshot.links && snapshot.links.sources || []).filter((s) =>
                    s.targets && s.targets.some((target) => target === session || linkedIds.has(target)));
                  respond(true, {
                    session,
                    tasks: linked.map((n) => ({ id: n.id, mark: n.mark, text: n.text, path: n.text })),
                    sources: deepClone(sources),
                    linkedIds: [...linkedIds],
                  });
                  break;
                }
                case 'links':
                  respond(true, { result: { ok: true }, snapshot: deepClone(snapshot) });
                  break;
                case 'preview':
                  respond(true, { preview: 'PREVIEW::' + msg.note });
                  break;
                case 'handoff':
                  respond(true, {
                    result: {
                      handed_off: true,
                      id: msg.id,
                      project: msg.project,
                      machine: msg.machine || null,
                      agent: msg.agent,
                      pane_id: 'pane-99',
                      attachments: msg.attachments || [],
                      warnings: [],
                    },
                    snapshot: deepClone(snapshot),
                  });
                  break;
                case 'run':
                  respond(true, { result: { spawned: true, id: msg.id }, snapshot: deepClone(snapshot) });
                  break;
                case 'bind-project':
                case 'bind-machine':
                case 'bind-cwd':
                case 'bind-space':
                  respond(true, { result: { id: msg.id }, snapshot: deepClone(snapshot) });
                  break;
                case 'where':
                  respond(true, { text: 'Would run on ' + (msg.machine || 'local') });
                  break;
                case 'machine-action':
                  respond(true, { message: msg.op + ' ok for ' + msg.machine });
                  break;
                case 'focus-session':
                case 'open-external':
                case 'comment':
                case 'attachments':
                  respond(true, { ok: true, snapshot: deepClone(snapshot) });
                  break;
                default:
                  respond(true, {});
              }
            } catch (err) {
              respond(false, null, err.message || String(err));
            }
          });
        },
      };
    },
  });

  return {
    dom,
    window: dom.window,
    document: dom.window.document,
    calls,
    emit(msg) { if (listener) listener(msg); },
    triggerResize(width, height) {
      const mapEl = dom.window.document.getElementById('map');
      Object.defineProperty(mapEl, 'clientWidth', { configurable: true, value: width });
      Object.defineProperty(mapEl, 'clientHeight', { configurable: true, value: height });
      resizeObservers.forEach((ro) => ro.cb([{ target: mapEl }]));
    },
    getSavedUiState: () => savedUiState,
    getManualLinks: () => manualLinks,
    cleanup() { dom.window.close(); },
  };
}

function keydown(target, key, opts = {}) {
  const ev = new target.ownerDocument.defaultView.KeyboardEvent('keydown', Object.assign({ key, bubbles: true, cancelable: true }, opts));
  target.dispatchEvent(ev);
  return ev;
}

// ============================================================================
// 1. core.js unit tests
// ============================================================================

test('core.detailNotes strips frontmatter and ## Description while respecting fenced code blocks', () => {
  const md = [
    '---',
    'project: alpha',
    'machine: box1',
    '---',
    '## Description',
    'This summary should be omitted.',
    '```markdown',
    '## Notes inside fence should NOT end Description',
    '```',
    'Still in description.',
    '## Notes',
    'Keep this section.',
    '~~~',
    '## Description',
    'Keep fenced heading verbatim.',
    '~~~',
  ].join('\n');
  const out = C.detailNotes(md);
  assert.ok(!out.includes('project: alpha'));
  assert.ok(!out.includes('This summary should be omitted.'));
  assert.ok(!out.includes('Still in description.'));
  assert.ok(out.includes('## Notes'));
  assert.ok(out.includes('Keep this section.'));
  assert.ok(out.includes('Keep fenced heading verbatim.'));
});

test('core.lastIdTaskInChain prefers direct top-level Task with id and falls back to nested Task', () => {
  const tree = C.indexRoadmap(makeSyntheticSnapshot());
  const alpha = tree.root.children[0];
  // Alpha only has Groups at top level -> falls back to last nested ID task (r3)
  assert.equal(C.lastIdTaskInChain(alpha).id, 'r3');
  const completed = tree.root.children[1];
  // Completed has direct top-level Tasks r10, r11 -> returns r11
  assert.equal(C.lastIdTaskInChain(completed).id, 'r11');
  const empty = tree.root.children[2];
  assert.equal(C.lastIdTaskInChain(empty), null);
});

test('core.sourcesFor returns only direct-target sources', () => {
  const links = {
    sources: [
      { url: 'https://a', targets: ['r1'] },
      { url: 'https://b', targets: ['r2'] },
      null,
      { url: 'https://c' },
    ],
  };
  const matched = C.sourcesFor(links, 'r1');
  assert.deepEqual(matched.map((s) => s.url), ['https://a']);
});

test('core.resolveTaskSessions tolerates malformed manual entries and deduplicates across session/address/pane', () => {
  const tree = C.indexRoadmap(makeSyntheticSnapshot());
  const task = tree.byId.get('r1');
  const liveSession = { session: 's1', address: 'addr1', pane: 'pane1', label: 'S1', online: true };
  const live = {
    list: [liveSession],
    byAddress: new Map([['addr1', liveSession]]),
    byPane: new Map([['pane1', liveSession]]),
    byNodeId: new Map([['r1', [liveSession]]]),
  };
  const manual = {
    r1: [
      null, 42, {}, { address: 123 }, { address: 'addr1' }, { pane: 'pane1' }, { session: 's1' },
      { address: 'addr1', session: null, online: false, label: 'Stale label' },
    ],
  };
  const res = C.resolveTaskSessions(task, live, manual, []);
  assert.equal(res.length, 1);
  assert.equal(res[0].session, 's1');
  assert.equal(res[0].online, true);
  assert.equal(res[0].label, 'S1');
});

// ============================================================================
// 2. DOM integration tests
// ============================================================================

test('initial render, status error class, and properly closed renderHistory sections', async () => {
  const h = createHarness();
  try {
    await flush(50);
    const { document } = h;
    // Initial selection is Started task r1
    assert.ok(document.querySelector('#detail').textContent.includes('Build API handler'));
    assert.ok(document.querySelectorAll('#list .task-row').length >= 3);

    // Verify Comments, Runs, Coordinator Handoffs are sibling .detail-section elements (no nesting bug)
    const sections = Array.from(document.querySelectorAll('#detail .detail-section'));
    const headings = sections.map((s) => s.querySelector('h3')?.textContent || '');
    assert.ok(headings.some((t) => t.includes('COMMENTS')));
    assert.ok(headings.some((t) => t.includes('RUNS')));
    assert.ok(headings.some((t) => t.includes('COORDINATOR HANDOFFS')));
    for (const s of sections) {
      assert.equal(s.querySelector('.detail-section'), null, 'detail-section must not nest another detail-section');
    }

    // Error status from failed RPC sets class="status error"
    const hErr = createHarness({
      handler: (msg) => (msg.type === 'load' ? { __error: 'Synthetic boom' } : undefined),
    });
    try {
      await flush(40);
      assert.equal(hErr.document.getElementById('status').className, 'status error');
      assert.ok(hErr.document.getElementById('status').textContent.includes('Synthetic boom'));
    } finally {
      hErr.cleanup();
    }
  } finally {
    h.cleanup();
  }
});

test('completed topics view shows Done tasks, blocks H shortcut, and exits completedOnly on reopen', async () => {
  const h = createHarness();
  try {
    await flush(50);
    const { document } = h;
    const completedBtn = document.querySelector('[data-topic="completed"]');
    assert.ok(!completedBtn.disabled);
    completedBtn.click();
    await flush(30);

    // Filter group hidden in Completed view, Done task r10 visible & expanded even though filter was hide-done
    assert.equal(document.getElementById('filter-group').hidden, true);
    assert.ok(document.getElementById('list').textContent.includes('Finished migration'));

    // H shortcut is blocked in completed mode
    keydown(document.body, 'h');
    await flush(15);
    assert.ok(completedBtn.classList.contains('active'));

    // Reopen r10 -> Open: topic is no longer Done, so completedOnly exits automatically
    document.querySelector('[data-set-state="Open"]').click();
    await flush(40);
    assert.ok(document.querySelector('[data-topic="open"]').classList.contains('active'));
    assert.ok(document.getElementById('detail').textContent.includes('Finished migration'));
  } finally {
    h.cleanup();
  }
});

test('note editor: CAS save, CAS conflict recovery, preview while dirty, double-Esc discard, dirty guard, and unnumbered Group save', async () => {
  let failOnce = true;
  const h = createHarness({
    handler: (msg, ctx) => {
      if (msg.type === 'note-save' && failOnce) {
        failOnce = false;
        // Simulate disk revision advancing while editing
        ctx.notes[msg.id] = { id: msg.id, revision: 'rev-disk', body: 'Disk version', content: 'Disk version' };
        return { __error: 'CAS conflict: disk changed' };
      }
      return undefined;
    },
  });
  try {
    await flush(50);
    const { document } = h;

    // Open note editor via 'o'
    keydown(document.body, 'o');
    await flush(30);
    const ta = document.getElementById('full-note');
    assert.ok(ta, 'Note textarea should open');

    // Type unsaved draft
    ta.value = 'Unsaved draft body';
    ta.dispatchEvent(new h.window.Event('input', { bubbles: true }));
    assert.ok(document.querySelector('[data-note-heading]').textContent.includes('•'));

    // Toggle preview while dirty: keeps Save & Cancel active and renders live body
    document.querySelector('[data-note-preview]').click();
    assert.equal(document.getElementById('note-preview-body').textContent, 'Unsaved draft body');
    assert.ok(document.querySelector('[data-note-save]'));
    assert.ok(document.querySelector('[data-note-cancel]'));

    // Attempting to navigate away sets noteBlocked without discarding
    document.querySelector('[data-select="r2"]').click();
    await flush(20);
    assert.ok(document.getElementById('status').textContent.includes('Save or cancel'));
    assert.ok(document.getElementById('note-preview-body'), 'Editor stays open on blocked leave');

    // External refresh must NOT clobber active note editor
    h.emit({ type: 'external-refresh' });
    await flush(20);
    assert.ok(document.getElementById('note-preview-body'));

    // Save triggers CAS conflict -> stays in edit mode with unsaved draft preserved + Reload button
    document.querySelector('[data-note-save]').click();
    await flush(30);
    assert.equal(document.getElementById('full-note').value, 'Unsaved draft body');
    assert.ok(document.querySelector('[data-note-reload]'));

    // First Esc arms discard (changes Cancel -> Discard), second Esc discards & reloads disk note
    keydown(document.body, 'Escape');
    assert.equal(document.querySelector('[data-note-cancel]').textContent, 'Discard');
    keydown(document.body, 'Escape');
    await flush(30);
    assert.equal(document.getElementById('full-note'), null);
    assert.ok(document.querySelector('.note-preview').textContent.includes('Disk version'));

    // Now open again and perform successful CAS save with Cmd+S
    keydown(document.body, 'o');
    await flush(30);
    const ta2 = document.getElementById('full-note');
    ta2.value = 'Clean saved body';
    ta2.dispatchEvent(new h.window.Event('input', { bubbles: true }));
    keydown(ta2, 's', { metaKey: true });
    await flush(40);
    assert.equal(document.getElementById('full-note'), null, 'Editor closes cleanly after CAS save');
    assert.ok(document.querySelector('.note-preview').textContent.includes('Clean saved body'));

    // Switch to Map, select unnumbered Group "Empty Group" (node:0:7:2:1), edit note without note-read, save via group-note-save
    keydown(document.body, 'm');
    await flush(20);
    const noteReadBefore = h.calls.filter((c) => c.type === 'note-read').length;
    document.querySelector('[data-map-select="node:0:7:2:1"]').click();
    await flush(20);
    document.querySelector('[data-group-note-load]').click();
    await flush(20);
    assert.equal(h.calls.filter((c) => c.type === 'note-read').length, noteReadBefore, 'Unnumbered group must not call note-read');
    const gta = document.getElementById('full-note');
    gta.value = 'Group overview note';
    gta.dispatchEvent(new h.window.Event('input', { bubbles: true }));
    document.querySelector('[data-note-save]').click();
    await flush(40);
    const groupSave = h.calls.find((c) => c.type === 'group-note-save');
    assert.ok(groupSave);
    assert.ok(document.getElementById('detail').textContent.includes('^r99'));
    assert.ok(document.querySelector('.note-preview').textContent.includes('Group overview note'));
  } finally {
    h.cleanup();
  }
});

test('inline rename (Enter/Escape) and move workflow (valid move + cycle rejection)', async () => {
  const h = createHarness();
  try {
    await flush(50);
    const { document } = h;

    // Trigger rename via 'e'
    keydown(document.body, 'e');
    const input = document.getElementById('rename-input');
    assert.ok(input);
    input.value = 'Build API handler v2';
    input.dispatchEvent(new h.window.Event('input', { bubbles: true }));
    keydown(input, 'Enter');
    await flush(40);
    const renameCall = h.calls.find((c) => c.type === 'rename');
    assert.deepEqual({ id: renameCall.id, title: renameCall.title }, { id: 'r1', title: 'Build API handler v2' });
    assert.ok(document.getElementById('detail').textContent.includes('Build API handler v2'));

    // Start move mode via Shift+M
    keydown(document.body, 'M', { shiftKey: true });
    assert.ok(document.querySelector('[data-move-inbox]'));
    // Descendant r4 and self r1 must NOT appear as valid move targets
    assert.equal(document.querySelector('[data-move-target="r1"]'), null);
    assert.equal(document.querySelector('[data-move-target="r4"]'), null);
    // Move to Inbox requires an explicit second confirmation.
    const inboxBtn = document.querySelector('[data-move-inbox]');
    inboxBtn.click();
    await flush(10);
    assert.equal(h.calls.filter((c) => c.type === 'links' && c.op === 'move').length, 0);
    assert.ok(document.querySelector('[data-move-inbox]').textContent.includes('Confirm'));
    document.querySelector('[data-move-inbox]').click();
    await flush(40);
    const moveCall = h.calls.find((c) => c.type === 'links' && c.op === 'move');
    assert.deepEqual({ op: moveCall.op, id: moveCall.id, parent: moveCall.parent }, { op: 'move', id: 'r1', parent: null });
  } finally {
    h.cleanup();
  }
});

test('create form supports Task (lastIdTaskInChain), Sub-issue, Topic, and empty topic add-branch', async () => {
  const h = createHarness();
  try {
    await flush(50);
    const { document } = h;

    // Open create bar with 'n'
    keydown(document.body, 'n');
    const title = document.getElementById('create-title');
    assert.ok(title);
    title.value = 'New end-of-topic task';
    title.dispatchEvent(new h.window.Event('input', { bubbles: true }));
    keydown(title, 'Enter');
    await flush(40);
    // Alpha topic's lastIdTaskInChain is r3 -> add after r3, selects returned r50
    const addCall = h.calls.find((c) => c.type === 'add');
    assert.equal(addCall.id, 'r3');
    assert.equal(addCall.title, 'New end-of-topic task');
    assert.ok(document.getElementById('detail').textContent.includes('^r50'));

    // Create a new Topic via #create-mode = 'chain'
    keydown(document.body, 'n');
    const modeSel = document.getElementById('create-mode');
    modeSel.value = 'chain';
    modeSel.dispatchEvent(new h.window.Event('change', { bubbles: true }));
    const topicTitle = document.getElementById('create-title');
    const firstTask = document.getElementById('create-first');
    topicTitle.value = 'Gamma Topic';
    topicTitle.dispatchEvent(new h.window.Event('input', { bubbles: true }));
    firstTask.value = 'Kickoff gamma';
    firstTask.dispatchEvent(new h.window.Event('input', { bubbles: true }));
    keydown(firstTask, 'Enter');
    await flush(40);
    const chainCall = h.calls.find((c) => c.type === 'add-chain');
    assert.equal(chainCall.title, 'Gamma Topic');
    assert.equal(chainCall.task, 'Kickoff gamma');

    // Empty topic uses add-branch when creating task at end of topic
    keydown(document.body, 'n');
    const chainSel = document.getElementById('create-chain');
    chainSel.value = '2'; // Empty Topic
    chainSel.dispatchEvent(new h.window.Event('change', { bubbles: true }));
    const etTitle = document.getElementById('create-title');
    etTitle.value = 'First task in empty topic';
    etTitle.dispatchEvent(new h.window.Event('input', { bubbles: true }));
    keydown(etTitle, 'Enter');
    await flush(40);
    const branchCall = h.calls.find((c) => c.type === 'add-branch');
    assert.equal(branchCall.chain, 'Empty Topic');
    assert.equal(branchCall.after, false);
  } finally {
    h.cleanup();
  }
});

test('numbered Group sibling placement sends add without --child', async () => {
  const snapshot = makeSyntheticSnapshot();
  snapshot.tree.chains[0].children.push({
    kind: 'Group', id: 'r8', text: 'Numbered Group', line: 20, children: [],
  });
  const h = createHarness({ snapshot });
  try {
    await flush(50);
    const { document } = h;
    document.querySelector('[data-view="map"]').click();
    await flush(20);
    document.querySelector('[data-map-select="r8"]').click();
    await flush(40);
    document.querySelector('[data-view="list"]').click();
    await flush(20);

    keydown(document.body, 'n');
    const placement = document.getElementById('create-placement');
    assert.ok(placement, 'create bar offers placement');
    const siblingOption = Array.from(placement.options).find(o => o.value === 'sibling');
    assert.ok(siblingOption, 'numbered group offers sibling placement');
    placement.value = 'sibling';
    placement.dispatchEvent(new h.window.Event('change', { bubbles: true }));
    const title = document.getElementById('create-title');
    title.value = 'After numbered group';
    title.dispatchEvent(new h.window.Event('input', { bubbles: true }));
    keydown(title, 'Enter');
    await flush(40);

    const addCall = h.calls.filter(c => c.type === 'add').at(-1);
    assert.equal(addCall.id, 'r8');
    assert.equal(addCall.child, undefined);
    assert.equal(addCall.title, 'After numbered group');
  } finally {
    h.cleanup();
  }
});

test('dispatch preview confirmation is invalidated by edits and attachment changes', async () => {
  const h = createHarness();
  try {
    await flush(60);
    const { document } = h;
    keydown(document.body, 'a');
    await flush(40);
    document.querySelector('[data-dispatch-preview]').click();
    await flush(30);
    document.querySelector('[data-dispatch-confirm]').click();
    await flush(20);
    assert.ok(document.getElementById('dispatch-confirm-box'));

    const note = document.getElementById('assign-note');
    note.value = 'Changed after arming';
    note.dispatchEvent(new h.window.Event('input', { bubbles: true }));
    assert.equal(document.getElementById('dispatch-confirm-box'), null);
    assert.equal(document.getElementById('dispatch-preview-output'), null);
    assert.match(document.querySelector('[data-dispatch-confirm]').textContent, /Review and confirm/);

    document.querySelector('[data-dispatch-preview]').click();
    await flush(30);
    document.querySelector('[data-dispatch-confirm]').click();
    await flush(20);
    assert.ok(document.getElementById('dispatch-confirm-box'));

    let remove = document.querySelector('[data-remove-attachment="att-1"]');
    remove.click();
    await flush(20);
    remove = document.querySelector('[data-remove-attachment="att-1"]');
    remove.click();
    await flush(50);
    assert.equal(document.getElementById('dispatch-confirm-box'), null);
    assert.equal(document.getElementById('dispatch-preview-output'), null);
  } finally {
    h.cleanup();
  }
});

test('remote machine binding loads its own projects and is not clobbered by local projects', async () => {
  const h = createHarness({
    notes: {
      r1: {
        id: 'r1',
        revision: 'rev-1',
        body: '## Description\n\nRemote-bound work',
        content: '---\nproject: remote-proj\nmachine: remote-a\n---\n## Description\n\nRemote-bound work',
      },
    },
  });
  try {
    await flush(70);
    const { document } = h;
    assert.equal(document.getElementById('bind-machine').value, 'remote-a');
    const options = Array.from(document.getElementById('bind-project').options).map(o => o.value);
    assert.ok(options.includes('remote-proj'));
    assert.ok(!options.includes('proj-a'));
    assert.ok(!h.calls.some(c => c.type === 'projects' && c.machine === null),
      'init must not race a null-machine project request over the bound machine');
  } finally {
    h.cleanup();
  }
});

test('session source save failure preserves the typed URL and chooser refresh reloads sessions', async () => {
  const h = createHarness({
    handler: (msg) => {
      if (msg.type === 'links' && msg.op === 'save' && Array.isArray(msg.sources)) {
        return { __error: 'save failed' };
      }
      return undefined;
    },
  });
  try {
    await flush(50);
    const { document } = h;
    document.querySelector('[data-session-intake]').click();
    await flush(30);
    const sessionsBefore = h.calls.filter(c => c.type === 'sessions').length;
    document.querySelector('[data-session-refresh-board]').click();
    await flush(30);
    assert.ok(h.calls.filter(c => c.type === 'sessions').length > sessionsBefore);

    document.querySelector('[data-session-intake="hc:t1:1001"]').click();
    await flush(40);
    const url = document.getElementById('session-source-url');
    url.value = 'https://example.com/keep-me';
    url.dispatchEvent(new h.window.Event('input', { bubbles: true }));
    document.querySelector('[data-session-save-source]').click();
    await flush(40);
    assert.equal(document.getElementById('session-source-url').value, 'https://example.com/keep-me');
  } finally {
    h.cleanup();
  }
});

test('session-open-issue refreshes a stale snapshot before reporting a missing task', async () => {
  const h = createHarness({
    handler: (msg, ctx) => {
      if (msg.type === 'session-board') {
        return {
          session: msg.session,
          tasks: [{ id: 'r99', mark: 'Open', text: 'Externally created', path: 'Alpha Topic' }],
          sources: [],
          linkedIds: [],
        };
      }
      if (msg.type === 'load') {
        const snapshot = ctx.getSnapshot();
        snapshot.tree.chains[0].children.push({
          kind: 'Task', id: 'r99', text: 'Externally created', mark: 'Open', line: 99, children: [],
        });
      }
      return undefined;
    },
  });
  try {
    await flush(50);
    const { document } = h;
    document.querySelector('[data-session-intake]').click();
    await flush(30);
    document.querySelector('[data-session-intake="hc:t1:1001"]').click();
    await flush(40);
    document.querySelector('[data-session-open-issue="r99"]').click();
    await flush(70);
    assert.ok(h.calls.some(c => c.type === 'load'));
    assert.equal(document.getElementById('session-overlay').hidden, true);
    assert.ok(document.getElementById('detail').textContent.includes('Externally created'));
  } finally {
    h.cleanup();
  }
});

test('two-click dispatch: preserves form, clears stale projects on machine change, identical preview/handoff note, verifies delivery and marks replies read', async () => {
  const h = createHarness();
  try {
    await flush(60);
    const { document } = h;

    // Open assignment via 'a'
    keydown(document.body, 'a');
    await flush(40);

    // Check replies + notes, uncheck sources (verify replies do NOT leak full source excerpt)
    const sourcesBox = document.querySelector('[data-context="sources"]');
    sourcesBox.checked = false;
    sourcesBox.dispatchEvent(new h.window.Event('change', { bubbles: true }));
    const repliesBox = document.querySelector('[data-context="replies"]');
    repliesBox.checked = true;
    repliesBox.dispatchEvent(new h.window.Event('change', { bubbles: true }));
    const notesBox = document.querySelector('[data-context="notes"]');
    notesBox.checked = true;
    notesBox.dispatchEvent(new h.window.Event('change', { bubbles: true }));

    const noteArea = document.getElementById('assign-note');
    noteArea.value = 'Focus on retries';
    noteArea.dispatchEvent(new h.window.Event('input', { bubbles: true }));

    // Preview prompt
    document.querySelector('[data-dispatch-preview]').click();
    await flush(30);
    const previewCall = h.calls.find((c) => c.type === 'preview');
    assert.ok(previewCall.note.includes('Focus on retries'));
    assert.ok(previewCall.note.includes('Keep retry idempotent.'));
    assert.ok(!previewCall.note.includes('API summary'), 'detailNotes must strip ## Description');
    assert.ok(previewCall.note.includes('Synthetic new reply 1'), 'replies should be included');
    assert.ok(!previewCall.note.includes('Synthetic excerpt text'), 'unchecking sources must not leak full excerpt');

    // Switch machine to remote-a: clears stale project 'proj-a', reloads remote projects
    const machineSel = document.getElementById('assign-machine');
    machineSel.value = 'remote-a';
    machineSel.dispatchEvent(new h.window.Event('change', { bubbles: true }));
    await flush(40);
    // Confirm disabled until valid remote project chosen
    assert.equal(document.querySelector('[data-dispatch-confirm]').disabled, true);
    const projSel = document.getElementById('assign-project');
    projSel.value = 'remote-proj';
    projSel.dispatchEvent(new h.window.Event('change', { bubbles: true }));
    assert.equal(document.querySelector('[data-dispatch-confirm]').disabled, false);

    // First click arms confirm, does NOT send handoff
    document.querySelector('[data-dispatch-confirm]').click();
    await flush(15);
    assert.equal(h.calls.filter((c) => c.type === 'handoff').length, 0);
    assert.ok(document.querySelector('[data-dispatch-confirm]').textContent.includes('Click again'));

    // Second click sends handoff with identical note assembly, marks replies read, closes assignment
    document.querySelector('[data-dispatch-confirm]').click();
    await flush(50);
    const handoffCall = h.calls.find((c) => c.type === 'handoff');
    assert.ok(handoffCall);
    assert.equal(handoffCall.note, previewCall.note);
    assert.equal(handoffCall.machine, 'remote-a');
    assert.equal(handoffCall.project, 'remote-proj');
    assert.deepEqual(handoffCall.attachments, ['att-1']);
    assert.deepEqual(handoffCall.readSources, [{
      url: 'https://example.com/thread/1',
      cursor: 'cur-1',
    }]);
    assert.equal(
      h.calls.some((c) => c.type === 'links' && c.op === 'read'),
      false,
      'The backend owns post-delivery source reads; the webview must not race them.',
    );
    assert.equal(document.getElementById('assign-machine'), null, 'Assignment closes after confirmed dispatch');
  } finally {
    h.cleanup();
  }
});

test('view state roundtrip persists and restores filter, view, selected locationKey, folded, zoom/pan, and rejects mismatched path', async () => {
  const initialUiState = {
    path: '/tmp/synthetic-roadmap.md',
    view: 'map',
    filter: 'all',
    selected: 'r2',
    topic: null,
    completedOnly: false,
    inspector: true,
    groupsFormat: 'collapsed',
    openGroups: ['Cancelled'],
    completedGroups: ['Cancelled'],
    foldMode: 'all',
    folded: [],
    zoom: 1.25,
    panX: -40,
    panY: 30,
    mapSize: { width: 800, height: 600 },
  };
  const h = createHarness({ initialUiState });
  try {
    await flush(60);
    const { document } = h;
    assert.ok(document.querySelector('[data-view="map"]').classList.contains('active'));
    assert.ok(document.querySelector('[data-filter="all"]').classList.contains('active'));
    assert.ok(document.getElementById('detail').textContent.includes('Ship metrics'));
    assert.ok(document.getElementById('map-world').style.transform.includes('translate(-40px,30px) scale(1.25)'));

    // Trigger zoom -> persists updated view state
    document.querySelector('[data-map-zoom="+"]').click();
    await flush(200);
    const saved = h.getSavedUiState();
    assert.equal(saved.view, 'map');
    assert.equal(saved.selected, 'r2');
    assert.equal(saved.groupsFormat, 'collapsed');
    assert.ok(saved.zoom > 1.25);
  } finally {
    h.cleanup();
  }

  // Mismatched path restores filter only, ignores map view & selected node
  const hMismatch = createHarness({
    initialUiState: Object.assign({}, initialUiState, { path: '/tmp/other-board.md' }),
  });
  try {
    await flush(50);
    assert.ok(hMismatch.document.querySelector('[data-view="list"]').classList.contains('active'));
    assert.ok(hMismatch.document.querySelector('[data-filter="all"]').classList.contains('active'));
  } finally {
    hMismatch.cleanup();
  }
});

test('map parity: ArrowRight unfolds collapsed firstChild, Draft box at layout coords, Enter on Chain, Tab on group-only Chain, ResizeObserver ignores 0x0', async () => {
  const h = createHarness();
  try {
    await flush(50);
    const { document } = h;

    // Switch to Map view
    keydown(document.body, 'm');
    await flush(30);

    // ResizeObserver ignores 0x0, reveals on real size
    h.triggerResize(0, 0);
    h.triggerResize(900, 600);

    // Select Alpha Topic (chain:0)
    document.querySelector('[data-map-select="chain:0"]').click();
    await flush(20);
    // Fold Alpha Topic via Space
    keydown(document.body, ' ');
    await flush(20);
    assert.equal(document.querySelector('[data-map-node="node:0:2:2:0"]'), null, 'Children hidden while folded');

    // ArrowRight on collapsed Alpha Topic unfolds it via ancestorsOf and selects Backend Group (firstChild)
    keydown(document.body, 'ArrowRight');
    await flush(20);
    assert.ok(document.querySelector('[data-map-node="node:0:2:2:0"].selected'));

    // Navigate back left to Alpha Topic, press Tab on group-only Chain -> steps right into Backend Group with hint
    keydown(document.body, 'ArrowLeft');
    await flush(20);
    keydown(document.body, 'Tab');
    await flush(20);
    assert.ok(document.querySelector('[data-map-node="node:0:2:2:0"].selected'));
    assert.ok(document.getElementById('status').textContent.includes('Choose a group'));

    // Navigate left to Alpha Topic, press Enter -> starts peer 'chain' Draft box at layout coords
    keydown(document.body, 'ArrowLeft');
    await flush(20);
    keydown(document.body, 'Enter');
    await flush(20);
    const draft = document.querySelector('[data-map-draft]');
    assert.ok(draft, 'Draft box rendered');
    assert.ok(draft.style.left.endsWith('px') && draft.style.top.endsWith('px'));
    // .map-fold pills omitted during mapEdit
    assert.equal(document.querySelector('.map-fold'), null);
    const draftInput = document.getElementById('map-create-input');
    draftInput.value = 'Draft Topic';
    draftInput.dispatchEvent(new h.window.Event('input', { bubbles: true }));
    keydown(draftInput, 'Escape');
    await flush(20);
    assert.equal(document.querySelector('[data-map-draft]'), null);

    // Verify Cancelled task carries .Cancelled class and status glyph
    document.querySelector('[data-filter="all"]').click();
    await flush(20);
    document.querySelector('[data-map-fold="all"]').click();
    await flush(20);
    const cancelledNode = document.querySelector('[data-map-node="r3"]');
    assert.ok(cancelledNode.classList.contains('Cancelled'));
    assert.ok(cancelledNode.querySelector('.map-glyph'));
  } finally {
    h.cleanup();
  }
});

test('source actions enforce https:// and send direct op fields for read/unlink/watch', async () => {
  const h = createHarness();
  try {
    await flush(50);
    const { document } = h;

    // Reject non-https URL on save
    const urlInput = document.getElementById('source-url');
    urlInput.value = 'javascript:alert(1)';
    urlInput.dispatchEvent(new h.window.Event('input', { bubbles: true }));
    document.querySelector('[data-save-source]').click();
    await flush(20);
    assert.ok(document.getElementById('status').className.includes('error'));
    assert.equal(h.calls.filter((c) => c.type === 'links' && c.op === 'save').length, 0);

    // Load sources -> only direct r1 source appears (not r2's source)
    document.querySelector('[data-load-sources]').click();
    await flush(30);
    assert.ok(document.getElementById('detail').textContent.includes('API design thread'));
    assert.ok(!document.getElementById('detail').textContent.includes('Unrelated thread'));

    // Watch, Mark replies read, Unlink send direct fields
    document.querySelector('[data-source-watch]').click();
    await flush(30);
    const watchCall = h.calls.find((c) => c.type === 'links' && c.op === 'watch');
    assert.deepEqual({ op: watchCall.op, url: watchCall.url, enabled: watchCall.enabled }, {
      op: 'watch',
      url: 'https://example.com/thread/1',
      enabled: true,
    });

    document.querySelector('[data-source-read]').click();
    await flush(30);
    const readCall = h.calls.find((c) => c.type === 'links' && c.op === 'read');
    assert.deepEqual({ op: readCall.op, url: readCall.url, cursor: readCall.cursor }, {
      op: 'read',
      url: 'https://example.com/thread/1',
      cursor: 'cur-1',
    });

    document.querySelector('[data-source-unlink]').click();
    await flush(30);
    const unlinkCall = h.calls.find((c) => c.type === 'links' && c.op === 'unlink');
    assert.deepEqual({ op: unlinkCall.op, target: unlinkCall.target, url: unlinkCall.url }, {
      op: 'unlink',
      target: 'r1',
      url: 'https://example.com/thread/1',
    });
  } finally {
    h.cleanup();
  }
});

test('sessions picker, focus-session desktopAddress, malformed manualLinks safety, and remote attachment disable', async () => {
  const h = createHarness({
    initialManualLinks: { r1: [null, { address: 't1', session: 'hc:t1:1001', label: 'Local Session 1' }] },
  });
  try {
    await flush(60);
    const { document } = h;

    // Focus linked session passes address, desktopAddress, pane
    document.querySelector('[data-focus-session]').click();
    await flush(20);
    const focusCall = h.calls.find((c) => c.type === 'focus-session');
    assert.deepEqual({ address: focusCall.address, desktopAddress: focusCall.desktopAddress, pane: focusCall.pane }, {
      address: 't1',
      desktopAddress: 't1',
      pane: 'p-1',
    });

    // Open session picker: excludes already-linked s-1 and offline s-off, shows s-2
    document.querySelector('[data-session-picker]').click();
    await flush(30);
    assert.equal(document.querySelector('[data-link-session="hc:t1:1001"]'), null);
    assert.equal(document.querySelector('[data-link-session="hc:t3:3003"]'), null);
    assert.ok(document.querySelector('[data-link-session="hc:remote-a/t2:2002"]'));

    // Filter to __local__ -> excludes remote-a session s-2
    const machSel = document.getElementById('session-machine');
    machSel.value = '__local__';
    machSel.dispatchEvent(new h.window.Event('change', { bubbles: true }));
    assert.equal(document.querySelector('[data-link-session="hc:remote-a/t2:2002"]'), null);

    // Back to __all__ and link s-2 -> closes picker
    document.getElementById('session-machine').value = '__all__';
    document.getElementById('session-machine').dispatchEvent(new h.window.Event('change', { bubbles: true }));
    document.querySelector('[data-link-session="hc:remote-a/t2:2002"]').click();
    await flush(40);
    assert.equal(document.getElementById('session-search'), null, 'Picker closes after shared link');
  } finally {
    h.cleanup();
  }

  // Remote board disables local attach/paste
  const remoteSnap = makeSyntheticSnapshot({ host: 'remote-a', hostId: 'remote-a' });
  const hRemote = createHarness({ snapshot: remoteSnap });
  try {
    await flush(60);
    const attachBtn = hRemote.document.querySelector('[data-attach]');
    const pasteBtn = hRemote.document.querySelector('[data-paste-image]');
    assert.equal(attachBtn.disabled, true);
    assert.equal(pasteBtn.disabled, true);
    assert.ok(attachBtn.textContent.includes('Add on host'));
  } finally {
    hRemote.cleanup();
  }
});

test('bindings, machine status vs two-step provision, and hard delete pruning manualLinks', async () => {
  const h = createHarness({
    initialManualLinks: { r1: [{ session: 'hc:t1:1001' }], r4: [{ session: 'hc:remote-a/t2:2002' }] },
  });
  try {
    await flush(60);
    const { document } = h;

    // Select remote-a in bindings -> enables Check status & Provision
    const bm = document.getElementById('bind-machine');
    bm.value = 'remote-a';
    bm.dispatchEvent(new h.window.Event('change', { bubbles: true }));
    await flush(30);

    // bind-cwd & where send selected machine
    const cwd = document.getElementById('bind-cwd');
    cwd.value = '/srv/app';
    cwd.dispatchEvent(new h.window.Event('input', { bubbles: true }));
    document.querySelector('[data-bind="cwd"]').click();
    await flush(30);
    const bindCwdCall = h.calls.find((c) => c.type === 'bind-cwd');
    assert.equal(bindCwdCall.machine, 'remote-a');
    assert.equal(bindCwdCall.value, '/srv/app');

    document.querySelector('[data-where]').click();
    await flush(30);
    const whereCall = h.calls.find((c) => c.type === 'where');
    assert.equal(whereCall.machine, 'remote-a');

    // Read-only machine status
    document.querySelector('[data-machine-status]').click();
    await flush(30);
    const statusCall = h.calls.find((c) => c.type === 'machine-action' && c.op === 'status');
    assert.equal(statusCall.machine, 'remote-a');

    // Provision requires two-step confirm and passes acknowledged: true
    document.querySelector('[data-machine-provision]').click();
    assert.equal(h.calls.filter((c) => c.type === 'machine-action' && c.op === 'provision').length, 0);
    document.querySelector('[data-machine-confirm]').click();
    await flush(30);
    const provCall = h.calls.find((c) => c.type === 'machine-action' && c.op === 'provision');
    assert.equal(provCall.acknowledged, true);
    assert.equal(provCall.machine, 'remote-a');

    // Hard delete r1 -> prunes r1 AND descendant r4 from manualLinks, selects neighbor
    document.querySelector('[data-delete]').click();
    document.querySelector('[data-delete-hard]').click();
    document.querySelector('[data-delete-hard]').click();
    await flush(50);
    assert.equal(h.getManualLinks().r1, undefined);
    assert.equal(h.getManualLinks().r4, undefined);
    assert.ok(document.getElementById('detail').textContent.includes('Ship metrics'));
  } finally {
    h.cleanup();
  }
});

test('host switching uses atomic set-host snapshot, drops stale responses via hostEpoch, and rolls back on error', async () => {
  let pendingOldNode = null;
  let failHostSwitch = true;
  const h = createHarness({
    handler: (msg, ctx) => {
      if (msg.type === 'node' && msg.id === 'r2') {
        return new Promise((resolve) => {
          pendingOldNode = () => resolve({
            node: { note: { id: 'r2', revision: 'stale', body: 'STALE OLD HOST BODY', content: 'STALE OLD HOST BODY' }, comments: [], runs: [], handoffs: [], attachments: [] },
          });
        });
      }
      if (msg.type === 'set-host' && msg.host === 'offline-b' && failHostSwitch) {
        failHostSwitch = false;
        return { __error: 'Host unreachable' };
      }
      if (msg.type === 'set-host' && msg.host === 'remote-a') {
        const remoteSnap = makeSyntheticSnapshot({
          path: '/remote/roadmap.md',
          host: 'remote-a',
          hostId: 'remote-a',
          tree: {
            title: 'Remote Roadmap',
            chains: [
              { title: 'Remote Topic', line: 1, children: [{ kind: 'Task', id: 'rr1', text: 'Remote task', mark: 'Open', line: 2, children: [] }] },
            ],
          },
        });
        ctx.setSnapshot(remoteSnap);
        return { snapshot: remoteSnap, host: 'remote-a', hostId: 'remote-a' };
      }
      return undefined;
    },
  });
  try {
    await flush(60);
    const { document } = h;
    const hostEl = document.getElementById('host');

    // Attempt switching to offline-b -> fails, rolls back hostEl.value and clears hostSwitching
    hostEl.value = 'offline-b';
    hostEl.dispatchEvent(new h.window.Event('change', { bubbles: true }));
    await flush(40);
    assert.equal(hostEl.value, '');
    assert.equal(document.getElementById('status').className, 'status error');

    // Start slow node request for r2 on old host, then immediately switch host to remote-a
    document.querySelector('[data-select="r2"]').click();
    await flush(15);
    assert.ok(pendingOldNode, 'Old node request in flight');

    hostEl.value = 'remote-a';
    hostEl.dispatchEvent(new h.window.Event('change', { bubbles: true }));
    await flush(50);

    // Resolve stale old-host node response AFTER switching -> must be dropped by hostEpoch
    pendingOldNode();
    await flush(30);
    assert.ok(document.getElementById('detail').textContent.includes('Remote task'));
    assert.ok(!document.getElementById('detail').textContent.includes('STALE OLD HOST BODY'));
  } finally {
    h.cleanup();
  }
});

test('keyboard isolation: ignores Cmd/Ctrl/Alt modifiers, isolates modals, and guards task-only hotkeys', async () => {
  const h = createHarness();
  try {
    await flush(50);
    const { document } = h;

    // Cmd+M / Ctrl+N must NOT toggle map or open create bar
    keydown(document.body, 'm', { metaKey: true });
    keydown(document.body, 'n', { ctrlKey: true });
    await flush(15);
    assert.ok(document.querySelector('[data-view="list"]').classList.contains('active'));
    assert.equal(document.getElementById('create-title'), null);

    // Open Help modal -> 'n' and 'm' must be isolated
    keydown(document.body, '?');
    assert.equal(document.getElementById('help').hidden, false);
    keydown(document.body, 'n');
    keydown(document.body, 'm');
    assert.equal(document.getElementById('create-title'), null);
    assert.ok(document.querySelector('[data-view="list"]').classList.contains('active'));
    // Repeat Escape ignored, non-repeat Escape closes Help
    keydown(document.body, 'Escape', { repeat: true });
    assert.equal(document.getElementById('help').hidden, false);
    keydown(document.body, 'Escape');
    assert.equal(document.getElementById('help').hidden, true);

    // Search Escape clears query and j/k on empty list is a safe no-op
    const search = document.getElementById('search');
    search.focus();
    search.value = 'no-such-task-xyz';
    search.dispatchEvent(new h.window.Event('input', { bubbles: true }));
    search.blur();
    keydown(document.body, 'j');
    keydown(document.body, 'k');
    search.focus();
    keydown(search, 'Escape');
    assert.equal(search.value, '');
  } finally {
    h.cleanup();
  }
});

test('dispatch guards: null attachments disabled, double-launch prevented, delivery mismatch warned, Attachments changed keeps draft', async () => {
  let resolveHandoff = null;
  let handoffCount = 0;
  const h = createHarness({
    attachmentsById: { r1: null },
    handler: (msg) => {
      if (msg.type === 'handoff') {
        handoffCount++;
        if (handoffCount === 1) {
          return new Promise((resolve) => {
            resolveHandoff = () => resolve({
              result: { handed_off: false, id: msg.id, project: msg.project, machine: msg.machine || null, agent: msg.agent },
            });
          });
        }
        return { __error: 'Attachments changed. Please review before resending.' };
      }
      return undefined;
    },
  });
  try {
    await flush(60);
    const { document } = h;

    keydown(document.body, 'a');
    await flush(40);
    // Attachments is null while context.files is checked -> confirm button disabled
    assert.equal(document.querySelector('[data-dispatch-confirm]').disabled, true);
    // Unchecking Files enables confirm button
    const filesBox = document.querySelector('[data-context="files"]');
    filesBox.checked = false;
    filesBox.dispatchEvent(new h.window.Event('change', { bubbles: true }));
    assert.equal(document.querySelector('[data-dispatch-confirm]').disabled, false);

    // First click arms; two rapid clicks on armed button send ONLY ONE handoff
    document.querySelector('[data-dispatch-confirm]').click();
    document.querySelector('[data-dispatch-confirm]').click();
    document.querySelector('[data-dispatch-confirm]').click();
    await flush(20);
    assert.equal(handoffCount, 1);
    resolveHandoff();
    await flush(40);
    // Unverified handed_off:false surfaces error status
    assert.equal(document.getElementById('status').className, 'status error');
    assert.ok(document.getElementById('status').textContent.includes('could not confirm delivery'));

    // Reopen assignment and trigger "Attachments changed." -> keeps draft open with confirm disarmed
    keydown(document.body, 'a');
    await flush(40);
    const filesBox2 = document.querySelector('[data-context="files"]');
    filesBox2.checked = false;
    filesBox2.dispatchEvent(new h.window.Event('change', { bubbles: true }));
    document.querySelector('[data-dispatch-confirm]').click();
    document.querySelector('[data-dispatch-confirm]').click();
    await flush(40);
    assert.ok(document.getElementById('assign-machine'), 'Draft preserved on Attachments changed.');
    assert.ok(!document.querySelector('[data-dispatch-confirm]').textContent.includes('Click again'));
  } finally {
    h.cleanup();
  }
});

test('map double-click rename (Task only), wheel pan/zoom, and Chain/Group Add task', async () => {
  const h = createHarness();
  try {
    await flush(50);
    const { document } = h;
    keydown(document.body, 'm');
    await flush(20);
    document.querySelector('[data-map-fold="all"]').click();
    await flush(20);

    // Double-clicking a Group does NOT open inline rename
    const groupNode = document.querySelector('[data-map-node="node:0:2:2:0"]');
    groupNode.dispatchEvent(new h.window.MouseEvent('dblclick', { bubbles: true }));
    assert.equal(document.querySelector('.map-title-input'), null);

    // Double-clicking numbered Task r2 opens inline rename, Enter submits
    const taskNode = document.querySelector('[data-map-node="r2"]');
    taskNode.dispatchEvent(new h.window.MouseEvent('dblclick', { bubbles: true }));
    const renameInput = document.querySelector('.map-title-input');
    assert.ok(renameInput);
    renameInput.value = 'Ship metrics v2';
    renameInput.dispatchEvent(new h.window.Event('input', { bubbles: true }));
    keydown(renameInput, 'Enter');
    await flush(40);
    assert.ok(h.calls.some((c) => c.type === 'rename' && c.id === 'r2' && c.title === 'Ship metrics v2'));

    // Wheel pans when unmodified, zooms when ctrlKey held
    const mapEl = document.getElementById('map');
    const beforeTransform = document.getElementById('map-world').style.transform;
    mapEl.dispatchEvent(new h.window.WheelEvent('wheel', { deltaX: 20, deltaY: 30, bubbles: true, cancelable: true }));
    const afterPan = document.getElementById('map-world').style.transform;
    assert.notEqual(afterPan, beforeTransform);
    mapEl.dispatchEvent(new h.window.WheelEvent('wheel', { deltaY: -10, ctrlKey: true, bubbles: true, cancelable: true }));
    assert.ok(document.getElementById('map-world').style.transform.includes('scale(1.08)'));

    // Select Empty Group and click Add task -> enters map draft cleanly (no error)
    document.querySelector('[data-map-select="node:0:7:2:1"]').click();
    await flush(20);
    document.querySelector('[data-add-child]').click();
    await flush(20);
    assert.ok(document.querySelector('[data-map-draft]'));
  } finally {
    h.cleanup();
  }
});

test('session reverse intake aggregates sources, links existing issues, creates Inbox issues and copies chat text', async () => {
  const session = 'hc:local/tabc123:1797320601017';
  const snapshot = makeSyntheticSnapshot();
  snapshot.links.sessions = { r1: [session] };
  snapshot.links.sources = [
    { url: 'https://example.com/session-direct', chat: 'Session Chat', title: 'Direct', targets: [session], thread: true, watch: false, cursor: 'cur-direct', replies: [] },
    { url: 'https://example.com/issue-direct', chat: 'Issue Chat', title: 'Issue', targets: ['r1'], thread: true, watch: true, cursor: 'cur-issue', replies: ['Synthetic reply'] },
    { url: 'https://example.com/unrelated', targets: ['r2'], replies: [] },
  ];
  let clipboardText = '';
  const h = createHarness({
    snapshot,
    sessions: [{ session, address: 'local:tabc123', desktopAddress: 'local:tabc123', pane: 'p-1', label: 'Canonical live session', online: true, focused: true, machine: '' }],
    handler: (msg) => {
      if (msg.type === 'links' && msg.op === 'save' && msg.title) {
        const created = deepClone(snapshot);
        walkChains(created.tree.chains, (node, list) => {
          if (node.id === 'r2' && list) {
            list.push({ kind: 'Task', id: 'r77', text: msg.title, mark: 'Open', line: 77, children: [] });
            return true;
          }
          return false;
        });
        return { result: { ok: true, id: 'r77' }, snapshot: created };
      }
      return undefined;
    },
  });
  h.window.navigator.clipboard = { writeText: async (text) => { clipboardText = text; } };
  const { document } = h;
  try {
    await flush(60);
    document.querySelector('[data-session-intake]').click();
    await flush(30);
    const open = document.querySelector('[data-session-intake="' + session + '"]');
    assert.ok(open);
    assert.ok(document.getElementById('session-overlay').textContent.includes('Focused Herdr session'));
    open.click();
    await flush(40);
    const text = document.getElementById('session-overlay').textContent;
    assert.ok(text.includes('Build API handler'));
    assert.ok(text.includes('Direct'));
    assert.ok(text.includes('Issue'));
    assert.ok(!text.includes('Unrelated'));

    // Every source action must resolve its own index, including after a rerender.
    assert.equal(document.querySelectorAll('[data-session-source-unlink]').length, 1);
    assert.equal(document.querySelector('[data-session-source-unlink]').getAttribute('data-source-index'), '0');
    document.querySelector('[data-session-source-open]').click();
    await flush(20);
    assert.ok(h.calls.some((c) => c.type === 'open-external' && c.url === 'https://example.com/session-direct'));

    document.querySelector('[data-session-source-copy]').click();
    await flush(20);
    assert.equal(clipboardText, 'https://example.com/session-direct');

    document.querySelector('[data-session-source-watch]').click();
    await flush(40);
    const watch = h.calls.find((c) => c.type === 'links' && c.op === 'watch');
    assert.equal(watch.url, 'https://example.com/session-direct');
    assert.equal(watch.enabled, true);

    document.querySelector('[data-session-source-read]').click();
    await flush(40);
    const read = h.calls.find((c) => c.type === 'links' && c.op === 'read');
    assert.deepEqual({ url: read.url, cursor: read.cursor }, {
      url: 'https://example.com/issue-direct', cursor: 'cur-issue',
    });

    document.querySelector('[data-session-source-unlink]').click();
    await flush(40);
    const unlink = h.calls.find((c) => c.type === 'links' && c.op === 'unlink');
    assert.deepEqual({ target: unlink.target, url: unlink.url }, {
      target: session, url: 'https://example.com/session-direct',
    });

    document.querySelector('[data-session-chat="draft"]').click();
    await flush(20);
    assert.ok(clipboardText.includes('回复草稿'));

    const title = document.getElementById('session-link-title');
    title.value = 'Created from live session';
    title.dispatchEvent(new h.window.Event('input', { bubbles: true }));
    document.querySelector('[data-session-create-inbox]').click();
    await flush(50);
    const save = h.calls.map((c) => c).filter((c) => c.type === 'links' && c.op === 'save');
    assert.ok(save.some((c) => c.session === session && c.title === 'Created from live session' && c.parent === null && c.inherit === true));
    assert.equal(document.getElementById('session-overlay').hidden, true);
  } finally {
    h.cleanup();
  }
});

test('local manual-save session link closes picker and late loadNode does not overwrite open note editor', async () => {
  let resolveSlowNode = null;
  const snapNoLinks = makeSyntheticSnapshot({ links: null });
  const h = createHarness({
    snapshot: snapNoLinks,
    handler: (msg) => {
      if (msg.type === 'node' && msg.id === 'r2') {
        return new Promise((resolve) => {
          resolveSlowNode = () => resolve({
            node: { note: { id: 'r2', revision: 'rev-2', body: 'Late disk body', content: 'Late disk body' }, comments: [], runs: [], handoffs: [], attachments: [] },
          });
        });
      }
      return undefined;
    },
  });
  try {
    await flush(60);
    const { document } = h;

    // Link session via local manual-save (since snapshot.links is null) -> closes picker
    document.querySelector('[data-session-picker]').click();
    await flush(30);
    document.querySelector('[data-link-session="hc:t1:1001"]').click();
    await flush(40);
    assert.equal(document.getElementById('session-search'), null);
    assert.ok(h.calls.some((c) => c.type === 'manual-save' && c.nodeKey === 'r1'));

    // Select r2 (triggers slow node fetch), immediately open note editor and type before node resolves
    document.querySelector('[data-select="r2"]').click();
    await flush(15);
    assert.ok(resolveSlowNode);
    keydown(document.body, 'o');
    await flush(25);
    const ta = document.getElementById('full-note');
    ta.value = 'User typed before slow node';
    ta.dispatchEvent(new h.window.Event('input', { bubbles: true }));
    resolveSlowNode();
    await flush(30);
    assert.equal(document.getElementById('full-note').value, 'User typed before slow node');
  } finally {
    h.cleanup();
  }
});
