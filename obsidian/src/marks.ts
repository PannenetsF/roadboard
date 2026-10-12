import { MarkName } from "./protocol";

export interface MarkStyle {
  char: string;
  label: string;
  cls: string;
}

// Mirrors src/model.rs bracket chars and the TUI color semantics.
const STYLES: Record<string, MarkStyle> = {
  Open: { char: " ", label: "open", cls: "rb-mark-open" },
  Ready: { char: ">", label: "ready", cls: "rb-mark-ready" },
  Started: { char: "/", label: "started", cls: "rb-mark-started" },
  Blocked: { char: "!", label: "blocked", cls: "rb-mark-blocked" },
  Review: { char: "?", label: "review", cls: "rb-mark-review" },
  Done: { char: "x", label: "done", cls: "rb-mark-done" },
  Cancelled: { char: "-", label: "cancelled", cls: "rb-mark-cancelled" },
};

export function markStyle(m: MarkName | null): MarkStyle {
  if (!m) return { char: "·", label: "group/none", cls: "rb-mark-none" };
  if (typeof m === "object" && "Unknown" in m) {
    return { char: m.Unknown, label: "unknown", cls: "rb-mark-unknown" };
  }
  return STYLES[m] ?? { char: "?", label: "unknown", cls: "rb-mark-unknown" };
}

// Bracket display char for a row, e.g. "[x]".
export function bracket(m: MarkName | null): string {
  return `[${markStyle(m).char}]`;
}
