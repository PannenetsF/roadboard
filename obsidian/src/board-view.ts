import { ItemView, setIcon, WorkspaceLeaf } from "obsidian";
import type RoadboardPlugin from "../main";
import { renderChains } from "./tree-render";
import { RbNode } from "./protocol";
import { openNode } from "./detail";

export const BOARD_VIEW = "roadboard-board-view";

export class BoardView extends ItemView {
  private dot: HTMLElement | null = null;
  private treeEl: HTMLElement | null = null;
  private metaEl: HTMLElement | null = null;
  private collapsed = new Set<string>();

  constructor(leaf: WorkspaceLeaf, private plugin: RoadboardPlugin) {
    super(leaf);
  }

  getViewType(): string {
    return BOARD_VIEW;
  }
  getDisplayText(): string {
    return "Roadboard";
  }
  getIcon(): string {
    return "roadboard";
  }

  async onOpen(): Promise<void> {
    this.contentEl.empty();
    this.contentEl.addClass("rb-board");

    const bar = this.contentEl.createDiv({ cls: "rb-toolbar" });
    this.dot = bar.createSpan({ cls: "rb-dot rb-dot-off" });
    bar.createSpan({ cls: "rb-toolbar-title", text: "roadboard" });
    const refreshBtn = bar.createSpan({ cls: "rb-icon-btn", attr: { "aria-label": "Refresh" } });
    setIcon(refreshBtn, "refresh-cw");
    refreshBtn.onclick = () => this.plugin.state.refresh();
    bar.createSpan({ cls: "rb-spacer" });
    this.metaEl = bar.createSpan({ cls: "rb-meta" });

    this.treeEl = this.contentEl.createDiv({ cls: "rb-tree" });

    const onTree = () => this.render();
    const onState = () => this.renderStatus();
    this.plugin.state.on("tree", onTree);
    this.plugin.state.on("state", onState);
    this.plugin.state.on("error", () => this.renderStatus());
    this.register(() => {
      this.plugin.state.off("tree", onTree);
      this.plugin.state.off("state", onState);
    });

    this.renderStatus();
    if (this.plugin.state.snapshot) this.render();
    this.plugin.state.refresh();
  }

  private renderStatus() {
    if (!this.dot || !this.metaEl) return;
    const st = this.plugin.client.getState();
    this.dot.removeClass("rb-dot-on", "rb-dot-off", "rb-dot-wait");
    if (st === "connected") {
      this.dot.addClass("rb-dot-on");
      this.dot.setAttr("aria-label", "daemon connected");
    } else if (st === "connecting") {
      this.dot.addClass("rb-dot-wait");
      this.dot.setAttr("aria-label", "connecting…");
    } else {
      this.dot.addClass("rb-dot-off");
      this.dot.setAttr("aria-label", "daemon not running — run `roadboard daemon kick`");
    }
    const snap = this.plugin.state.snapshot;
    this.metaEl.setText(snap ? snap.path.split("/").slice(-2).join("/") : st);
  }

  private render() {
    if (!this.treeEl) return;
    this.renderStatus();
    const snap = this.plugin.state.snapshot;
    if (!snap) {
      this.treeEl.empty();
      this.treeEl.createDiv({ cls: "rb-empty", text: "Waiting for roadboard daemon…" });
      return;
    }
    renderChains(this.treeEl, snap.tree.chains, {
      collapsed: this.collapsed,
      onToggle: (key) => {
        if (this.collapsed.has(key)) this.collapsed.delete(key);
        else this.collapsed.add(key);
        this.render();
      },
      onOpen: (node: RbNode, _chain: string) => {
        openNode(this.app, snap.path, node).catch((e) => console.error("roadboard open", e));
      },
    });
  }
}
