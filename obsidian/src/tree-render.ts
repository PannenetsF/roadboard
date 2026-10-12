import { setIcon } from "obsidian";
import { RbChain, RbNode } from "./protocol";
import { bracket, markStyle } from "./marks";

export interface RenderOpts {
  collapsed: Set<string>;
  onToggle: (key: string) => void;
  onOpen: (node: RbNode, chain: string) => void;
}

export function renderChains(
  container: HTMLElement,
  chains: RbChain[],
  opts: RenderOpts
): void {
  container.empty();
  for (const chain of chains) {
    const head = container.createDiv({ cls: "rb-chain" });
    const headRow = head.createDiv({ cls: "rb-chain-head rb-row" });
    const ckey = `chain:${chain.title}`;
    const caret = headRow.createSpan({ cls: "rb-caret" });
    setIcon(caret, opts.collapsed.has(ckey) ? "chevron-right" : "chevron-down");
    headRow.createSpan({ cls: "rb-chain-title", text: chain.title });
    caret.onclick = headRow.onclick = () => opts.onToggle(ckey);

    if (!opts.collapsed.has(ckey)) {
      const body = head.createDiv({ cls: "rb-chain-body" });
      for (const n of chain.children) renderNode(body, n, chain.title, 0, opts);
    }
  }
}

function renderNode(
  parent: HTMLElement,
  node: RbNode,
  chain: string,
  depth: number,
  opts: RenderOpts
): void {
  const key = node.id ? `node:${node.id}` : `line:${chain}:${node.line}`;
  const wrap = parent.createDiv({ cls: "rb-node" });
  const row = wrap.createDiv({ cls: "rb-row rb-node-row" });
  row.style.paddingLeft = `${depth * 14 + 4}px`;

  // Collapse caret only when there are children.
  const caret = row.createSpan({ cls: "rb-caret" });
  if (node.children.length > 0) {
    setIcon(caret, opts.collapsed.has(key) ? "chevron-right" : "chevron-down");
    caret.onclick = (ev) => {
      ev.stopPropagation();
      opts.onToggle(key);
    };
  } else {
    caret.addClass("rb-caret-spacer");
  }

  // Mark badge.
  const st = markStyle(node.mark);
  const badge = row.createSpan({ cls: `rb-badge ${st.cls}`, text: bracket(node.mark) });
  badge.setAttr("aria-label", st.label);

  // Id chip.
  const idChip = row.createSpan({ cls: "rb-id" });
  if (node.id) {
    idChip.setText(node.id);
  } else {
    idChip.setText("·");
    idChip.addClass("rb-id-none");
  }

  // Text.
  const textEl = row.createSpan({ cls: "rb-text" });
  if (node.kind === "Group") textEl.addClass("rb-group-text");
  if (node.mark && (node.mark === "Done" || node.mark === "Cancelled")) {
    textEl.addClass("rb-text-dim");
  }
  textEl.setText(node.text);

  row.onclick = () => opts.onOpen(node, chain);

  if (node.children.length > 0 && !opts.collapsed.has(key)) {
    const body = wrap.createDiv({ cls: "rb-node-children" });
    for (const c of node.children) renderNode(body, c, chain, depth + 1, opts);
  }
}
