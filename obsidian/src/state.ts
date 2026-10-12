import { EventEmitter } from "events";
import { RoadboardClient } from "./socket-client";
import { TreeSnapshot } from "./protocol";

export interface RoadboardSettings {
  socketPath: string; // "" = use default
  autoReconnect: boolean;
}

export const DEFAULT_SETTINGS: RoadboardSettings = {
  socketPath: "",
  autoReconnect: true,
};

/// Default socket location on macOS/Linux (the daemon has no Darwin override).
export function defaultSocketPath(): string {
  const xdg = process.env.XDG_DATA_HOME;
  const base = xdg ? xdg : `${process.env.HOME}/.local/share`;
  return `${base}/roadboard/roadboard.sock`;
}

/// Holds the latest tree snapshot, fetches it, and re-fetches on daemon
/// events with a fingerprint debounce so duplicate events don't re-render.
export class RoadboardState extends EventEmitter {
  snapshot: TreeSnapshot | null = null;
  private fingerprint = "";
  private refreshTimer: NodeJS.Timeout | null = null;

  constructor(public client: RoadboardClient) {
    super();
    client.on("event", (name: string) => {
      if (name === "tree_changed" || name === "run_update") this.scheduleRefresh(120);
    });
    client.on("hello", () => this.scheduleRefresh(0));
    client.on("state", (s: string) => this.emit("state", s));
  }

  async refresh(): Promise<void> {
    try {
      const snap = await this.client.getTree();
      const fp = `${snap.mtime_ms}:${snap.size}:${snap.tree.line_count}`;
      if (fp === this.fingerprint) return;
      this.fingerprint = fp;
      this.snapshot = snap;
      this.emit("tree", snap);
    } catch (e) {
      this.emit("error", e);
    }
  }

  scheduleRefresh(delay: number) {
    if (this.refreshTimer) clearTimeout(this.refreshTimer);
    this.refreshTimer = setTimeout(() => this.refresh(), delay);
  }
}
