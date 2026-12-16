
(async () => {
  try {
    const B64 = "QUJD";
    const O = JSON.parse(new TextDecoder().decode(
      Uint8Array.from(atob(B64), c => c.charCodeAt(0))));
    const fail = (kind, message) => ({ ok: false, kind, message: String(message) });

    const BULLET = /^(\s*- \[)(.)(\] .*)$/s;
    const ANCHOR_OF = id => new RegExp("^\\s*\\^" + id + "\\s*$");
    // Inline id wikilink carried at the end of the bullet itself: [[rN]] or [[rN|..]]
    const INLINE_OF = id => new RegExp("\\[\\[" + id + "(?:\\|[^\\]]*)?\\]\\]");

    // Locate the bullet line for `id`: prefer a bullet whose own text carries
    // the inline [[id]] wikilink; fall back to the legacy standalone ^id line
    // (bullet directly above / nearest ancestor).
    function findBullet(lines, id) {
      const inl = INLINE_OF(id);
      for (let i = 0; i < lines.length; i++) {
        if (BULLET.test(lines[i]) && inl.test(lines[i])) {
          return { b: i, m: lines[i].match(BULLET) };
        }
      }
      const re = ANCHOR_OF(id);
      const idIdx = lines.findIndex(l => re.test(l));
      if (idIdx < 0) return null;
      if (idIdx - 1 >= 0 && BULLET.test(lines[idIdx - 1])) {
        return { b: idIdx - 1, m: lines[idIdx - 1].match(BULLET) };
      }
      for (let i = idIdx - 1; i >= 0; i--) {
        const mm = lines[i].match(BULLET);
        if (mm) return { b: i, m: mm };
      }
      return null;
    }

    // Index of the standalone anchor line for `id`, or -1 (legacy only).
    function anchorIndex(lines, id) {
      const re = ANCHOR_OF(id);
      return lines.findIndex(l => re.test(l));
    }

    // The bullet an anchor line belongs to.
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
          const found = findBullet(lines, op.anchor);
          if (!found) throw { name: "stale", message: "bullet for " + op.anchor };
          if (op.expected && found.m[2] !== op.expected)
            throw { name: "stale", message: "mark mismatch: " + found.m[2] + " != " + op.expected };
          lines[found.b] = found.m[1] + op.mark + found.m[3];
        } else if (op.kind === "attach_id") {
          const i = op.line;
          if (!lines[i] || !BULLET.test(lines[i]))
            throw { name: "stale", message: "attach_id target moved at line " + i };
          if (INLINE_OF(op.id).test(lines[i]))
            throw { name: "stale", message: "id already attached" };
          lines[i] = lines[i].replace(/\s+$/, "") + "  [[" + op.id + "]]";
        } else if (op.kind === "insert_line") {
          const i = op.line;
          if (i < 0 || i > lines.length) throw { name: "stale", message: "insert out of range " + i };
          lines.splice(i, 0, (op.indent || "") + op.text);
        } else if (op.kind === "replace_text") {
          const f = findBullet(lines, op.anchor);
          if (!f) throw { name: "stale", message: "replace_text bullet for " + op.anchor };
          // m[1]=indent+"- [", m[2]=mark, m[3]="] <body incl inline id>".
          // Preserve a trailing inline id wikilink (group 2 = link only, ws outside).
          const idm = f.m[3].match(/^(.*?)\s*(\[\[r\d+(?:\|[^\]]*)?\]\])\s*$/s);
          const tail = idm ? idm[2] : "";
          lines[f.b] = f.m[1] + f.m[2] + "] " + op.text + (tail ? "  " + tail : "");
        } else if (op.kind === "replace_line") {
          if (lines[op.line] !== op.expected)
            throw { name: "stale", message: "title moved or changed; refresh and retry" };
          lines[op.line] = op.text;
        } else if (op.kind === "remove_lines") {
          const want = [...new Set(op.lines || [])].sort((a,b)=>b-a);
          for (const i of want) {
            if (i < 0 || i >= lines.length) throw { name: "stale", message: "remove out of range " + i };
            lines.splice(i, 1);
          }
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
      await app.vault.process(ofile, current => {
        if (current !== ow.expected)
          throw { name: "stale", message: "note changed since opening" };
        return ow.content;
      });
    }
    if (!O.edits?.length) return { ok: true, via: "process" };

    if (!O.path) return fail("bad_op", "missing path");
    const file = app.vault.getAbstractFileByPath(O.path);
    if (!file) return fail("not_found", O.path);

    // Single write path: an atomic read-modify-write through the vault's own
    // queue, against the file's authoritative (saved) content. We deliberately
    // never drive an open CodeMirror editor directly: a background/non-focused
    // tab can lag the file on disk and its line indices are unsafe, while
    // vault.process serializes through Obsidian and re-runs our CAS on current
    // content. Obsidian reloads any open tab after the write. Tradeoff (accepted):
    // an editor with genuinely unsaved keystrokes relies on Obsidian's own
    // conflict handling rather than being merged by us.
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
