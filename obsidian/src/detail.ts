import { App, MarkdownView, TFile } from "obsidian";
import { RbNode } from "./protocol";

/// Open a node's detail note when it has an id; otherwise jump to the node's
/// source line in roadmap.md. Read-only.
export async function openNode(
  app: App,
  roadmapPath: string,
  node: RbNode
): Promise<void> {
  if (node.id) {
    // Vault-relative detail note: siblings of roadmap under a roadmap-details dir.
    const rel = detailRelFromRoadmap(roadmapPath, node.id);
    let file = app.metadataCache.getFirstLinkpathDest(rel, "") ?? app.vault.getAbstractFileByPath(rel);
    if (file instanceof TFile) {
      await app.workspace.getLeaf(true).openFile(file);
      return;
    }
  }
  await gotoRoadmapLine(app, roadmapPath, node.line);
}

function detailRelFromRoadmap(roadmapPath: string, id: string): string {
  const parts = roadmapPath.split("/");
  const file = parts.pop() ?? "roadmap.md";
  const workDir = parts.pop() ?? "work";
  void file;
  return `${workDir}/roadmap-details/${id}.md`;
}

async function gotoRoadmapLine(app: App, path: string, line0: number): Promise<void> {
  const rel = vaultRelative(app, path);
  const file = app.vault.getAbstractFileByPath(rel);
  if (!(file instanceof TFile)) return;
  const leaf = app.workspace.getLeaf(true);
  await leaf.openFile(file);
  const view = leaf.view;
  if (view instanceof MarkdownView) {
    const editor = view.editor;
    const line = Math.min(line0, editor.lineCount() - 1);
    editor.setCursor({ line, ch: 0 });
    editor.scrollIntoView({ from: { line, ch: 0 }, to: { line, ch: 0 } }, true);
  }
}

function vaultRelative(app: App, abs: string): string {
  const root = (app.vault.adapter as { getBasePath?: () => string }).getBasePath?.()
    ?? (app.vault.adapter as unknown as { basePath?: string }).basePath
    ?? "";
  const clean = String(root).replace(/\/$/, "");
  return clean && abs.startsWith(clean + "/") ? abs.slice(clean.length + 1) : abs;
}
