/* Pure Roadboard indexing, ordering, filtering, map layout and session resolution.
   Behaviour mirrors the Herdr GPUI mod; no DOM or Alma APIs in this file. */
(function (root, factory) {
  const api = factory();
  if (typeof module === 'object' && module.exports) module.exports = api;
  else root.RoadboardCore = api;
})(typeof globalThis !== 'undefined' ? globalThis : this, function () {
  'use strict';

  const STATES = [
    { key: 'Open', char: ' ', glyph: '○', hotkey: '0' },
    { key: 'Ready', char: '>', glyph: '▷', hotkey: '1' },
    { key: 'Started', char: '/', glyph: '◐', hotkey: '2' },
    { key: 'Review', char: '?', glyph: '◈', hotkey: '3' },
    { key: 'Blocked', char: '!', glyph: '!', hotkey: '4' },
    { key: 'Done', char: 'x', glyph: '✓', hotkey: '5' },
    { key: 'Cancelled', char: '-', glyph: '×', hotkey: '6' },
  ];
  const STATE_BY_KEY = Object.fromEntries(STATES.map(s => [s.key, s]));
  const LINEAR_STATUS_ORDER = ['Blocked', 'Review', 'Started', 'Ready', 'Open', 'Done', 'Cancelled'];
  const ACTIVE_MARKS = new Set(['Open', 'Ready', 'Started', 'Review', 'Blocked']);
  const DRAFT_KEY = 'map-draft';

  function normalizeMark(mark) {
    if (typeof mark === 'string') {
      if (mark === ' ') return 'Open';
      const found = STATES.find(s => s.key.toLowerCase() === mark.toLowerCase() || s.char === mark);
      return found ? found.key : 'Open';
    }
    if (mark && typeof mark === 'object') {
      const key = Object.keys(mark)[0];
      return normalizeMark(key);
    }
    return 'Open';
  }
  function detailNotes(body) {
    var text = String(body == null ? '' : body);
    // Strip leading YAML frontmatter if full note content was passed.
    text = text.replace(/^---\r?\n(?:[A-Za-z0-9_-]+:[^\n]*\r?\n)+\s*---(?:\r?\n|$)/, '');
    var description = false;
    var fence = null;
    return text.split(/\r?\n/).filter(function (line) {
      var m = line.match(/^\s*(```+|~~~+)/);
      if (m) {
        var ch = m[1][0];
        if (!fence) fence = ch;
        else if (fence === ch) fence = null;
      }
      if (!fence && /^\s*#{1,6}[ \t]/.test(line)) {
        description = /^\s*## +description\s*#*\s*$/i.test(line);
      }
      return !description;
    }).join('\n').trim();
  }
  function lastIdTaskInChain(chainNode) {
    if (!chainNode || !Array.isArray(chainNode.children)) return null;
    for (var i = chainNode.children.length - 1; i >= 0; i--) {
      var ch = chainNode.children[i];
      if (ch && ch.kind === 'Task' && ch.id) return ch;
    }
    var last = null;
    (function walk(n) {
      for (var j = 0; j < n.children.length; j++) {
        var child = n.children[j];
        if (child.kind === 'Task' && child.id) last = child;
        walk(child);
      }
    })(chainNode);
    return last;
  }
  function clamp(v, lo, hi) { return Math.max(lo, Math.min(hi, v)); }
  function ancestorsOf(tree, node) {
    const out = [];
    let cur = node;
    while (cur && cur.parentKey) {
      const p = tree.byKey.get(cur.parentKey);
      if (!p) break;
      out.push(p); cur = p;
    }
    return out;
  }
  function descendantsOf(node) {
    const out = [];
    (function walk(n) { for (const ch of n.children) { out.push(ch); walk(ch); } })(node);
    return out;
  }
  function locationKey(tree, node) {
    if (!node) return null;
    if (node.id) return node.id;
    return JSON.stringify([node, ...ancestorsOf(tree, node)].reverse().map(item => item.text));
  }
  function showsTask(mark, filter) {
    return filter === 'all' || (filter === 'active' ? ACTIVE_MARKS.has(mark) : mark !== 'Done');
  }
  function showsBranch(node, filter) {
    if (filter === 'all') return true;
    if (node.kind === 'Group') return !node.children.length || node.children.some(child => showsBranch(child, filter));
    return node.kind !== 'Task' || showsTask(node.mark, filter) || node.rollup.nonCancelled > node.rollup.done;
  }
  function countAllDescendants(node, filter = 'all') {
    let n = 0;
    (function walk(cur) {
      for (const ch of cur.children) {
        if (!showsBranch(ch, filter)) continue;
        n++; walk(ch);
      }
    })(node);
    return n;
  }
  function subtreeActivityTier(node) {
    const r = node && node.rollup;
    if (!r) return 3;
    if (r.blocked + r.review + r.started > 0) return 0;
    if (r.ready > 0) return 1;
    if (r.done > 0) return 2;
    return 3;
  }
  function pendingSubtaskCount(task) {
    const selfNonCancelled = task.mark === 'Cancelled' ? 0 : 1;
    const selfDone = task.mark === 'Done' ? 1 : 0;
    return Math.max(0, task.rollup.nonCancelled - selfNonCancelled - (task.rollup.done - selfDone));
  }
  function buildLinearRank(root) {
    const rankByKey = new Map();
    let dfsPostSeq = 0;
    function visit(node, topicTier) {
      const ordered = node.children.map((child, idx) => ({ child, idx, tier: subtreeActivityTier(child) }))
        .sort((a, b) => a.tier - b.tier || a.idx - b.idx);
      for (const item of ordered) visit(item.child, topicTier);
      if (node.kind === 'Task') rankByKey.set(node.key, {
        topicTier, pendingSubtasks: pendingSubtaskCount(node), dfsPostSeq: dfsPostSeq++,
      });
    }
    const chains = root.children.map((chain, idx) => ({ chain, idx, tier: subtreeActivityTier(chain) }))
      .sort((a, b) => a.tier - b.tier || a.idx - b.idx);
    for (const item of chains) visit(item.chain, item.tier);
    return rankByKey;
  }
  function compareLinearTasks(rankByKey, statusKey, a, b) {
    const ra = rankByKey.get(a.key), rb = rankByKey.get(b.key);
    if (!ra || !rb) return 0;
    if (ra.topicTier !== rb.topicTier) return ra.topicTier - rb.topicTier;
    if (ACTIVE_MARKS.has(statusKey)) {
      const ah = ra.pendingSubtasks > 0 ? 1 : 0, bh = rb.pendingSubtasks > 0 ? 1 : 0;
      if (ah !== bh) return ah - bh;
    }
    return ra.dfsPostSeq - rb.dfsPostSeq;
  }

  function indexRoadmap(data) {
    const pathStr = (data && data.path) || 'roadmap.md';
    const filename = pathStr.split('/').pop() || 'roadmap.md';
    const root = {
      key: 'root', kind: 'Root', id: null, mark: null,
      text: (data && data.tree && data.tree.title) || filename.replace(/\.md$/i, ''),
      line: 0, chainIdx: -1, chainTitle: '', groupTitle: null,
      parentTaskId: null, parentTaskKey: null, parentTaskText: null,
      parentKey: null, depth: 0, children: [],
    };
    const byKey = new Map(), byId = new Map(), allTasks = [];
    byKey.set(root.key, root);
    const manual = (data && data.links && data.links.manual) || {};
    const rawChains = ((data && data.tree && data.tree.chains) || [])
      .filter(chain => chain.title !== 'Inbox' || (chain.children && chain.children.length));
    rawChains.forEach((chain, ci) => {
      const chainKey = `chain:${ci}`;
      const cNode = {
        key: chainKey, kind: 'Chain', id: chain.detail_id || null, mark: null,
        text: chain.title || `Chain ${ci + 1}`, line: chain.line || 0,
        chainIdx: ci, chainTitle: chain.title || `Chain ${ci + 1}`, groupTitle: null,
        parentTaskId: null, parentTaskKey: null, parentTaskText: null,
        parentKey: root.key, depth: 1, children: [],
      };
      byKey.set(chainKey, cNode);
      if (cNode.id) byId.set(cNode.id, cNode);
      root.children.push(cNode);
      function walk(list, parent, depth, curGroup, curParentTask) {
        let groupIndex = 0;
        (list || []).forEach((raw, idx) => {
          const key = raw.id || `node:${ci}:${raw.line == null ? idx : raw.line}:${depth}:${idx}`;
          const kind = raw.kind === 'Group' ? 'Group' : 'Task';
          const node = {
            key,
            foldKey: kind === 'Group' && !raw.id ? `${parent.foldKey || parent.key}/group:${groupIndex++}` : key,
            kind, id: raw.id || null, manual: manual[raw.id],
            mark: kind === 'Task' ? normalizeMark(raw.mark) : null,
            text: raw.text || '', line: raw.line || 0, chainIdx: ci, chainTitle: cNode.text,
            groupTitle: curGroup, parentTaskId: (curParentTask && curParentTask.id) || null,
            parentTaskKey: (curParentTask && curParentTask.key) || null,
            parentTaskText: (curParentTask && curParentTask.text) || null,
            parentKey: parent.key, depth, children: [],
          };
          byKey.set(key, node);
          if (node.id) byId.set(node.id, node);
          parent.children.push(node);
          if (kind === 'Task') allTasks.push(node);
          const nextGroup = kind === 'Group' ? node.text : curGroup;
          const nextParent = kind === 'Task' ? node : curParentTask;
          walk(raw.children, node, depth + 1, nextGroup, nextParent);
        });
      }
      walk(chain.children, cNode, 2, null, null);
    });
    function computeRollup(node) {
      const r = { total: 0, nonCancelled: 0, done: 0, cancelled: 0, started: 0, ready: 0, review: 0, blocked: 0, open: 0 };
      if (node.kind === 'Task') {
        r.total = 1;
        if (node.mark === 'Cancelled') r.cancelled = 1;
        else {
          r.nonCancelled = 1;
          if (node.mark === 'Done') r.done = 1;
          else if (node.mark === 'Started') r.started = 1;
          else if (node.mark === 'Ready') r.ready = 1;
          else if (node.mark === 'Review') r.review = 1;
          else if (node.mark === 'Blocked') r.blocked = 1;
          else r.open = 1;
        }
      }
      for (const ch of node.children) {
        const cr = computeRollup(ch);
        for (const k of Object.keys(r)) r[k] += cr[k];
      }
      node.rollup = r;
      return r;
    }
    const stats = computeRollup(root);
    const openChains = [], completedChains = [];
    for (const chain of root.children) {
      const r = chain.rollup;
      if (r.done > 0 && r.done === r.nonCancelled) { chain.mark = 'Done'; completedChains.push(chain); }
      else openChains.push(chain);
    }
    return { root, byKey, byId, allTasks, openChains, completedChains, linearRank: buildLinearRank(root), stats, path: pathStr };
  }

  function computeSmartCollapsed(tree, selectedKey) {
    const next = new Set(), keepOpen = new Set();
    const sel = selectedKey ? tree.byKey.get(selectedKey) : null;
    if (sel) for (const anc of ancestorsOf(tree, sel)) keepOpen.add(anc.key);
    for (const chain of tree.root.children) {
      const hasGroups = chain.children.some(c => c.kind === 'Group');
      if (!hasGroups && chain.children.length > 0 && !keepOpen.has(chain.key)) { next.add(chain.key); continue; }
      for (const child of chain.children) {
        if (child.kind === 'Group' && child.children.length > 0 && !keepOpen.has(child.key)) next.add(child.foldKey);
        else if (child.kind === 'Task' && child.children.length > 0 && child.mark === 'Done' && !keepOpen.has(child.key)) next.add(child.key);
      }
    }
    return next;
  }

  function emptyBranch(node) {
    if (!node || node.children.length || (node.kind !== 'Chain' && node.kind !== 'Group')) return null;
    return { chain: node.chainTitle, line: node.line, expected: node.text };
  }
  function mapInsertion(node, mode) {
    if (!node || node.kind === 'Root' || mode === 'chain') return { parentKey: 'root', mode: 'chain' };
    if (node.kind === 'Group' && !node.id && mode === 'task') return {
      mode: 'task', parentKey: node.parentKey, afterKey: node.key,
      branch: { chain: node.chainTitle, line: node.line, expected: node.text },
    };
    if (node.kind === 'Task' || (node.kind === 'Group' && node.id)) {
      if (!node.id) return null;
      const child = mode === 'subtask';
      return { mode: child ? 'subtask' : 'task', targetId: node.id,
        parentKey: child ? node.key : node.parentKey, afterKey: child ? null : node.key };
    }
    const branch = emptyBranch(node);
    if (branch) return { mode: 'task', branch, parentKey: node.key, afterKey: null };
    const anchor = node.children.slice().reverse().find(child => child.id);
    if (!anchor) return null;
    return { mode: 'task', targetId: anchor.id, parentKey: node.key, afterKey: anchor.key };
  }
  function approxTextPx(text, charPx) {
    let w = 0;
    for (const ch of String(text || '')) w += ch.charCodeAt(0) > 255 ? charPx * 1.75 : charPx;
    return Math.ceil(w);
  }
  function buildMapLayout(root, collapsed, filter, query, edit = null, zoom = 1) {
    const COL_GAP = 46, ROW_GAP = 10, CHAIN_GAP = 18;
    const q = (query || '').trim().toLowerCase();
    function matchesNode(node) {
      if (node.kind === 'Draft' || node.key === (edit && edit.parentKey) || node.key === (edit && edit.renameKey)) return true;
      if (!showsBranch(node, filter)) return false;
      if (!q) return true;
      const textOk = node.text.toLowerCase().includes(q) || (node.id || '').toLowerCase().includes(q)
        || (node.chainTitle || '').toLowerCase().includes(q);
      if (node.kind === 'Task' && textOk && showsTask(node.mark, filter)) return true;
      return node.children.some(ch => matchesNode(ch));
    }
    function makeBox(node, depth) {
      let rawKids = node.children;
      const inserting = node.key === (edit && edit.parentKey);
      if (inserting) {
        const afterIdx = edit.afterKey ? rawKids.findIndex(child => child.key === edit.afterKey) : -1;
        const index = edit.mode === 'chain' ? rawKids.length
          : afterIdx >= 0 ? afterIdx + 1 : 0;
        rawKids = rawKids.slice();
        rawKids.splice(index, 0, { key: DRAFT_KEY, kind: 'Draft', parentKey: node.key, children: [] });
      }
      const filteredKids = q || filter !== 'all' ? rawKids.filter(matchesNode) : rawKids;
      const hasKids = filteredKids.length > 0;
      const isCollapsed = !inserting && !q && hasKids && collapsed.has(node.foldKey || node.key);
      const hiddenCount = isCollapsed ? countAllDescendants(node, filter) : 0;
      let w = 150, h = 32;
      const editing = node.kind === 'Draft' || node.key === (edit && edit.renameKey);
      if (editing) {
        w = clamp(approxTextPx(node.text, 7) + 94, 274, 370) / zoom;
        h = (edit && edit.mode === 'chain' ? 72 : 36) / zoom;
      } else if (node.kind === 'Root') {
        w = clamp(approxTextPx(node.text, 7.6) + 68, 130, 190); h = 38;
      } else if (node.kind === 'Chain') {
        w = clamp(approxTextPx(node.text, 7.4) + (node.mark === 'Done' ? 92 : 74), 150, 250); h = 34;
      } else if (node.kind === 'Group') {
        w = clamp(approxTextPx(node.text, 6.8) + 56, 120, 240); h = 28;
      } else {
        const idW = node.id ? approxTextPx(node.id, 6.4) + 18 : 0;
        const countW = node.children.length > 0 ? 36 : 0;
        w = clamp(approxTextPx(node.text, 7.1) + 56 + idW + countW, 180, 320); h = 32;
      }
      const childBoxes = isCollapsed ? [] : filteredKids.map(ch => makeBox(ch, depth + 1));
      const gap = node.kind === 'Root' ? CHAIN_GAP : ROW_GAP;
      let subH = h;
      if (childBoxes.length) {
        let sum = 0;
        for (let i = 0; i < childBoxes.length; i++) { sum += childBoxes[i].subH; if (i > 0) sum += gap; }
        subH = Math.max(h, sum);
      }
      return { node, depth, w, h, hasKids, isCollapsed, hiddenCount, firstChild: filteredKids[0],
        editing, children: childBoxes, subH, x: 0, y: 0, cy: 0 };
    }
    const rootBox = makeBox(root, 0), boxes = [], edges = [];
    function place(box, x, topY) {
      box.x = x;
      const pillW = box.hasKids ? (box.isCollapsed ? 32 : 18) : 0;
      if (!box.children.length) {
        box.y = topY + (box.subH - box.h) / 2;
        box.cy = box.y + box.h / 2; boxes.push(box); return;
      }
      const gap = box.node.kind === 'Root' ? CHAIN_GAP : ROW_GAP;
      let total = 0;
      for (let i = 0; i < box.children.length; i++) { total += box.children[i].subH; if (i > 0) total += gap; }
      let curY = topY + (box.subH - total) / 2;
      const childX = x + box.w + pillW + COL_GAP;
      for (const ch of box.children) { place(ch, childX, curY); curY += ch.subH + gap; }
      const first = box.children[0].cy, last = box.children[box.children.length - 1].cy;
      box.cy = (first + last) / 2; box.y = box.cy - box.h / 2; boxes.push(box);
      for (const ch of box.children) edges.push({ from: box, to: ch,
        fromX: box.x + box.w, fromY: box.cy, toX: ch.x, toY: ch.cy });
    }
    place(rootBox, 28, 28);
    return { rootBox, boxes, edges };
  }

  function sessionRefParts(ref) {
    if (typeof ref === 'string') {
      const trimmed = ref.trim();
      if (!trimmed) return null;
      const parts = trimmed.split(':');
      return { session: trimmed, address: parts[1] || null };
    }
    if (!ref || typeof ref !== 'object' || Array.isArray(ref)) return null;
    const stringFields = [
      'session', 'address', 'pane', 'label', 'spaceName', 'machine', 'machineTag',
      'projectSlug', 'desktopAddress', 'desktopSession', 'boardAddress', 'boardPane',
    ];
    const out = {};
    for (const field of stringFields) {
      if (typeof ref[field] === 'string') {
        const value = ref[field].trim();
        if (value) out[field] = value;
      } else if (ref[field] === null && (field === 'session' || field === 'pane')) {
        out[field] = null;
      }
    }
    if (!out.session && !out.address && !out.pane) return null;
    return out;
  }
  function resolveTaskSessions(node, live, manualLinks, handoffs) {
    if (!node || !live) return [];
    const results = [], seen = new Set();
    function pushUnique(entry, source) {
      if (!entry || typeof entry !== 'object') return;
      const keys = [entry.session, entry.address, entry.pane].filter(Boolean);
      const fallback = `${entry.label || ''}:${entry.spaceName || ''}`;
      if (keys.length ? keys.some(k => seen.has(k)) : (!fallback || seen.has(fallback))) return;
      if (keys.length) keys.forEach(k => seen.add(k));
      else seen.add(fallback);
      results.push({ ...entry, source });
    }
    if (node.id && live.byNodeId && live.byNodeId.has(node.id)) {
      for (const s of live.byNodeId.get(node.id)) pushUnique(s, 'auto');
    }
    if (node.id && Array.isArray(handoffs)) {
      for (const h of handoffs) {
        if (!h || h.node_id !== node.id) continue;
        const address = h.machine && !(h.pane_id || '').includes('/') ? `${h.machine}/${h.pane_id}` : h.pane_id;
        const hit = (live.byPane && live.byPane.get(address)) || (live.byAddress && live.byAddress.get(address));
        if (hit && (!h.session_id || !String(h.session_id).startsWith('hc:') || hit.session === h.session_id)) pushUnique(hit, 'handoff');
      }
    }
    const key = node.id || node.key;
    const saved = (Array.isArray(manualLinks && manualLinks[key]) ? manualLinks[key] : [])
      .map(sessionRefParts)
      .filter(Boolean)
      .map(ref => ({ ...ref, sharedLink: false }));
    const refs = (Array.isArray(node.manual) ? node.manual : [])
      .map(sessionRefParts)
      .filter(Boolean)
      .map(ref => ({ ...ref, sharedLink: true }));
    for (const ref of [...refs, ...saved]) {
      if (!ref || typeof ref !== 'object') continue;
      const sharedLink = ref.sharedLink === true;
      const address = ref.address || (ref.session ? String(ref.session).split(':')[1] : null);
      const hit = (address && live.byAddress && live.byAddress.get(address)) || (ref.pane && live.byPane && live.byPane.get(ref.pane)) || null;
      if (hit && (!ref.session || hit.session === ref.session)) pushUnique({ ...ref, ...hit, sharedLink }, 'manual');
      else pushUnique({
        address: address || null, session: ref.session || null, pane: ref.pane || null, tab: null,
        label: ref.label || address || 'Closed session', spaceName: ref.spaceName || '',
        machine: ref.machine || (address && address.includes('/') ? address.split('/')[0] : null),
        machineTag: ref.machineTag || ref.machine || 'local', projectSlug: ref.projectSlug || '',
        kind: ref.kind || 'session', isCoord: Boolean(ref.isCoord), status: null,
        programName: null, online: false, sharedLink,
      }, 'manual');
    }
    return results;
  }

  function sourcesFor(links, target) {
    if (!links || !target) return [];
    const sources = Array.isArray(links.sources) ? links.sources : [];
    return sources.filter(source => source && Array.isArray(source.targets) && source.targets.includes(target));
  }

  return {
    STATES, STATE_BY_KEY, LINEAR_STATUS_ORDER, ACTIVE_MARKS, DRAFT_KEY,
    normalizeMark, detailNotes, lastIdTaskInChain, clamp, indexRoadmap, ancestorsOf, descendantsOf, locationKey,
    showsTask, showsBranch, countAllDescendants, computeSmartCollapsed,
    buildLinearRank, compareLinearTasks, emptyBranch, mapInsertion, buildMapLayout,
    resolveTaskSessions, sourcesFor,
  };
});
