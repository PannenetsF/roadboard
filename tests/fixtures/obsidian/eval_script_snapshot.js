
(async () => {
  try {
    const B64 = "QUJD";
    const O = JSON.parse(new TextDecoder().decode(
      Uint8Array.from(atob(B64), c => c.charCodeAt(0))));
    const fail = (kind, message) => ({ ok: false, kind, message: String(message) });

    const BULLET = /^(\s*- \[)(.)(\] .*)$/s;
    const ANCHOR_OF = id => new RegExp("^\\s*\\^" + id + "\\s*$");

    // Index of the standalone anchor line for `id`, or -1.
    function anchorIndex(lines, id) {
      const re = ANCHOR_OF(id);
      return lines.findIndex(l => re.test(l));
    }

    // The bullet an anchor line belongs to: the line directly above when it is
    // a checkbox, otherwise scan upward for the nearest shallower/equal bullet.
    function bulletFor(lines, idIdx) {
      let b = idIdx - 1;
      if (b >= 0 && BULLET.test(lines[b])) {
        return { b, m: lines[b].match(BULLET) };
      }
      for (let i = idIdx - 1; i >= 0; i--) {
        const mm = lines[i].match(BULLET);
        if (mm) return { b: i, m: mm };
      }
      return null;
    }

    // Pure transform over a mutable lines array. Throws {name,message} on any
    // CAS failure so a vault.process callback aborts without writing.
    function applyEdits(lines) {
      for (const op of (O.edits || [])) {
        if (op.kind === "set_mark") {
          const idIdx = anchorIndex(lines, op.anchor);
          if (idIdx < 0) throw { name: "stale", message: "anchor missing: " + op.anchor };
          const found = bulletFor(lines, idIdx);
          if (!found) throw { name: "stale", message: "bullet for " + op.anchor };
          if (op.expected && found.m[2] !== op.expected)
            throw { name: "stale", message: "mark mismatch: " + found.m[2] + " != " + op.expected };
          lines[found.b] = found.m[1] + op.mark + found.m[3];
        } else if (op.kind === "add_anchor") {
          const i = op.line;
          const m = lines[i] && lines[i].match(/^(\s*)(- \[.\] .*?)\s*$/);
          if (!m) throw { name: "stale", message: "anchor target moved at line " + i };
          const exists = ANCHOR_OF(op.anchor);
          for (let k = Math.max(0, i - 4); k <= i + 4 && k < lines.length; k++) {
            if (exists.test(lines[k])) throw { name: "stale", message: "anchor exists" };
          }
          lines.splice(i + 1, 0, m[1] + "^" + op.anchor);
        } else {
          throw { name: "bad_op", message: String(op.kind) };
        }
      }
      return lines;
    }

    // Detail files are created first and only when absent.
    for (const cf of (O.create_files || [])) {
      if (app.vault.getAbstractFileByPath(cf.path)) return fail("exists", cf.path);
      await app.vault.create(cf.path, cf.content || "");
    }

    // Overwrite files that already exist (detail note frontmatter edits).
    for (const ow of (O.overwrite_files || [])) {
      const ofile = app.vault.getAbstractFileByPath(ow.path);
      if (!ofile) return fail("not_found", ow.path);
      await app.vault.process(ofile, () => ow.content || "");
    }

    if (!O.path) return fail("bad_op", "missing path");
    const file = app.vault.getAbstractFileByPath(O.path);
    if (!file) return fail("not_found", O.path);

    // Preferred path: a source-mode CodeMirror editor that has this file open.
    const same = l => l.view && l.view.file && l.view.file.path === O.path;
    let view = null;
    const leaves = app.workspace.getLeavesOfType("markdown").filter(same);
    const src = leaves.find(l => l.view.getMode && l.view.getMode() === "source" && l.view.editor);
    if (src) view = src.view;
    const ae = app.workspace.activeEditor;
    if (!view && ae && ae.file && ae.file.path === O.path && ae.editor) view = ae;

    if (view && view.editor) {
      const ed = view.editor;
      const before = Array.from({ length: ed.lineCount }, (_, i) => ed.getLine(i));
      // Build a delta: map of line index -> new full line, plus anchor inserts.
      const inserts = []; // {after, text} applied descending so indices stay valid
      const replace = new Map();
      const probe = before.slice();
      // Run the pure transform on a copy purely to validate CAS (throws → caught).
      applyEdits(probe);
      // Translate ops into editor edits against the ORIGINAL line indices.
      for (const op of (O.edits || [])) {
        if (op.kind === "set_mark") {
          const idIdx = anchorIndex(before, op.anchor);
          const found = bulletFor(before, idIdx);
          const mm = before[found.b].match(BULLET);
          replace.set(found.b, mm[1] + op.mark + mm[3]);
        } else if (op.kind === "add_anchor") {
          const m = before[op.line].match(/^(\s*)(- \[.\] .*?)\s*$/);
          inserts.push({ after: op.line, text: m[1] + "^" + op.anchor });
        }
      }
      // Apply inserts bottom-up, then replacements (replacements target original
      // indices and are single-character-ish, so do them first to be safe).
      ed.transaction({
        changes: [
          ...[...replace.entries()].map(([ln, text]) => ({
            from: { line: ln, ch: 0 }, to: { line: ln, ch: before[ln].length }, text,
          })),
          ...inserts.sort((a, b) => b.after - a.after).map(it => ({
            from: { line: it.after, ch: before[it.after].length },
            to: { line: it.after, ch: before[it.after].length },
            text: "\n" + it.text,
          })),
        ],
      });
      return { ok: true, via: "editor" };
    }

    // Fallback path: atomic read-modify-write through the vault's own queue.
    await app.vault.process(file, text => {
      const nl = text.includes("\r\n") ? "\r\n" : "\n";
      const lines = text.split(/\r?\n/);
      return applyEdits(lines).join(nl);
    });
    return { ok: true, via: "process" };
  } catch (e) {
    return { ok: false, kind: String((e && e.name) || "Error"), message: String((e && e.message) || e) };
  }
})()
