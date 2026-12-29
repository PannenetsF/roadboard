import { execFile } from "node:child_process";
import { existsSync } from "node:fs";
import { chmod, mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { homedir, tmpdir } from "node:os";
import { basename, delimiter, join } from "node:path";
import { promisify } from "node:util";
import { PAGE } from "./page";

const execFileAsync = promisify(execFile);

export const STATES: Record<string, string> = {
  Open: " ",
  Ready: ">",
  Started: "/",
  Review: "?",
  Blocked: "!",
  Done: "x",
  Cancelled: "-",
};
export const AGENTS = new Set(["claude", "codex", "agy", "traex"]);
const TASK_ID_RE = /^r[0-9]+$/;
const MACHINE_RE = /^[A-Za-z0-9][A-Za-z0-9._-]{0,80}$/;
const PROJECT_RE = /^[A-Za-z0-9][A-Za-z0-9._/-]{0,159}$/;
const STAGE_RE = /^[A-Za-z0-9][A-Za-z0-9._-]{0,99}$/;
const ATTACH_KEY_RE = /^[A-Za-z0-9][A-Za-z0-9._-]{0,199}$/;
const HOST_ID_RE = /^[A-Za-z0-9._:-]{4,128}$/;
const FOCUS_TOKEN_RE = /^[A-Za-z0-9][A-Za-z0-9._/-]{0,299}$/;
const SESSION_REF_RE = /^hc:(?:[A-Za-z0-9_.-]+\/)?t[a-z0-9]+:[1-9][0-9]*$/;
const CWD_RE = /^(?:~\/|\/|[A-Za-z]:[\\/])/;
const BARE_SHELLS = new Set([
  "",
  "sh",
  "bash",
  "zsh",
  "fish",
  "dash",
  "ash",
  "ksh",
  "csh",
  "tcsh",
  "nu",
  "nushell",
]);

export const MAX_TEXT = 200_000;
export const MAX_ATTACH_BYTES = 20 * 1024 * 1024;
export const MAX_ATTACH_FILES = 20;
const MAX_BASE64_CHARS = Math.ceil(MAX_ATTACH_BYTES / 3) * 4;
const CLI_JSON_PREFIX_RE = /^(?:added|renamed|deleted|bound|provisioned|reaped):\s*/;

const REMOTE_BOARD = `for bin in "$HOME/.local/share/roadboard/bin/roadboard" "$HOME/.local/bin/roadboard" /opt/homebrew/bin/roadboard /usr/local/bin/roadboard /run/current-system/sw/bin/roadboard "$(command -v roadboard)"; do
  if [ -x "$bin" ]; then exec "$bin" "$@"; fi
done
echo "Roadboard CLI not installed on this host" >&2
exit 127`;

const REMOTE_HC = `for bin in "$HOME/.local/bin/hc" /opt/homebrew/bin/hc /usr/local/bin/hc /run/current-system/sw/bin/hc "$(command -v hc)"; do
  if [ -x "$bin" ]; then exec "$bin" "$@"; fi
done
echo "Herdr CLI not installed on this host" >&2
exit 127`;

type Ctx = any;

export interface ExecResult {
  stdout: string;
  stderr: string;
  code: number;
}

export interface BackendDeps {
  execFile?: (
    file: string,
    argv: string[],
    options: { timeout: number; maxBuffer: number; env: Record<string, string | undefined> },
  ) => Promise<{ stdout: string | Buffer; stderr: string | Buffer }>;
  existsSync?: (path: string) => boolean;
  homedir?: () => string;
  tmpdir?: () => string;
  env?: Record<string, string | undefined>;
}

export function parseJson(text: string): any {
  const trimmed = String(text ?? "").trim();
  if (!trimmed) return null;
  if (trimmed[0] === "{" || trimmed[0] === "[") {
    return JSON.parse(trimmed);
  }
  const stripped = trimmed.replace(CLI_JSON_PREFIX_RE, "");
  if (stripped !== trimmed && (stripped[0] === "{" || stripped[0] === "[")) {
    return JSON.parse(stripped);
  }
  throw new Error(`expected JSON, got: ${trimmed.slice(0, 160)}`);
}

function clean(value: any, max = 4000): string {
  return String(value == null ? "" : value).slice(0, max);
}

function hasControlChars(text: string): boolean {
  return /[\x00-\x1f\x7f]/.test(text);
}

function requiredText(value: any, label: string, max = MAX_TEXT): string {
  if (typeof value !== "string") throw new Error(`${label}不能为空或过长`);
  const text = value.trim();
  if (!text || text.length > max) throw new Error(`${label}不能为空或过长`);
  return text;
}

function singleLineText(value: any, label: string, max = 1000): string {
  const text = requiredText(value, label, max);
  if (/[\r\n\x00-\x08\x0b\x0c\x0e-\x1f\x7f]/.test(text)) {
    throw new Error(`${label}不能包含换行或控制字符`);
  }
  return text;
}

export function taskId(value: any): string {
  if (typeof value !== "string" || !TASK_ID_RE.test(value)) {
    throw new Error("需要有效的 Roadboard ^rN 节点 ID");
  }
  return value;
}

export function machine(value: any): string | null {
  if (value === null || value === undefined) return null;
  if (typeof value !== "string") throw new Error("无效主机名");
  const name = value.trim();
  if (!name) return null;
  if (name.length > 100 || !MACHINE_RE.test(name)) throw new Error("无效主机名");
  return name;
}

export function project(value: any): string {
  if (value === null || value === undefined) return "";
  if (typeof value !== "string") throw new Error("无效 project slug");
  const slug = value.trim();
  if (!slug) return "";
  if (slug.length > 160 || !PROJECT_RE.test(slug)) throw new Error("无效 project slug");
  return slug;
}

export function sessionRef(value: any): string {
  if (typeof value !== "string") throw new Error("无效 session 引用");
  const ref = value.trim();
  if (!ref || ref.length > 256 || !SESSION_REF_RE.test(ref)) {
    throw new Error("无效 session 引用");
  }
  return ref;
}

export function httpsUrl(value: any): string {
  if (typeof value !== "string") throw new Error("只允许 https 来源链接");
  const url = value.trim();
  if (!url.startsWith("https://") || url.length > 4096 || hasControlChars(url) || /\s/.test(url)) {
    throw new Error("只允许 https 来源链接");
  }
  return url;
}

function nonNegativeInt(value: any, label: string): number {
  if (typeof value !== "number" || !Number.isInteger(value) || value < 0) {
    throw new Error(`无效${label}`);
  }
  return value;
}

function positiveInt(value: any, label: string): number {
  if (typeof value !== "number" || !Number.isInteger(value) || value <= 0) {
    throw new Error(`无效${label}`);
  }
  return value;
}

function validateCwd(value: any, allowEmpty: boolean): string {
  if (value === null || value === undefined) {
    if (allowEmpty) return "";
    throw new Error("cwd 必须是绝对路径或 ~/ 路径");
  }
  if (typeof value !== "string") throw new Error("cwd 必须是绝对路径或 ~/ 路径");
  const cwd = value.trim();
  if (!cwd) {
    if (allowEmpty) return "";
    throw new Error("cwd 必须是绝对路径或 ~/ 路径");
  }
  if (cwd.length > 4000 || hasControlChars(cwd) || !CWD_RE.test(cwd)) {
    throw new Error("cwd 必须是绝对路径或 ~/ 路径");
  }
  return cwd;
}

export function parseStoredBoardHost(raw: any): { host: string | null; hostId: string | null } {
  if (raw === null || raw === undefined || raw === "") {
    return { host: null, hostId: null };
  }
  try {
    if (typeof raw === "string") {
      const name = machine(raw);
      return { host: name, hostId: null };
    }
    if (raw && typeof raw === "object" && !Array.isArray(raw)) {
      if (raw.name === null || raw.name === undefined || raw.name === "") {
        return { host: null, hostId: null };
      }
      const name = machine(raw.name);
      if (!name) return { host: null, hostId: null };
      const id =
        typeof raw.id === "string" && HOST_ID_RE.test(raw.id.trim()) ? raw.id.trim() : null;
      return { host: name, hostId: id };
    }
  } catch {
    return { host: null, hostId: null };
  }
  return { host: null, hostId: null };
}

function redactCliLine(line: string): string {
  let out = line.replace(/\x1b\[[0-9;]*[A-Za-z]/g, "").trim();
  if (!out) return "";
  if (/^Command failed:/i.test(out)) return "";
  if (out.includes('for bin in "$HOME/.local/share/roadboard/bin/roadboard"')) return "";
  if (out.includes('for bin in "$HOME/.local/bin/hc"')) return "";
  out = out.replace(/(--(?:body|note|expected|task|title|description)=)\S[\s\S]*/g, "$1<redacted>");
  out = out.replace(/(\blinks\s+--\s+)[\s\S]*/g, "$1<redacted>");
  out = out.replace(/(\bsh\s+-c\s+)[\s\S]*/g, "$1<redacted>");
  return out;
}

export function sanitizeCliError(
  error: any,
  meta: { subcommand: string; host: string | null; timeout?: number },
): Error {
  const rawStderr = typeof error?.stderr === "string" ? error.stderr : Buffer.isBuffer(error?.stderr) ? error.stderr.toString("utf8") : "";
  const rawStdout = typeof error?.stdout === "string" ? error.stdout : Buffer.isBuffer(error?.stdout) ? error.stdout.toString("utf8") : "";
  const source = rawStderr.trim() ? rawStderr : rawStdout;
  const lines = source
    .split(/\r?\n/)
    .map(redactCliLine)
    .filter(Boolean)
    .slice(0, 4);
  const sub = meta.subcommand || "roadboard";
  const hostLabel = meta.host || "local";

  let message: string;
  if (lines.length > 0) {
    message = lines.join("\n").slice(0, 600);
  } else if (
    error?.killed ||
    error?.code === "ETIMEDOUT" ||
    error?.signal === "SIGTERM" ||
    error?.signal === "SIGKILL"
  ) {
    const secs = meta.timeout ? Math.round(meta.timeout / 1000) : null;
    message = `${sub} timed out on ${hostLabel}${secs ? ` (${secs}s)` : ""}`;
  } else {
    const exitInfo =
      typeof error?.code === "string" || typeof error?.code === "number"
        ? `exit ${error.code}`
        : error?.signal
          ? `signal ${error.signal}`
          : "failed";
    message = `${sub} failed on ${hostLabel} (${exitInfo})`;
  }

  const err: any = new Error(message);
  err.code =
    typeof error?.code === "number" || typeof error?.code === "string" ? error.code : 1;
  return err;
}

export interface MachineCatalogEntry {
  name: string;
  label: string;
  target: string;
  remote_base: string | null;
  reachable: boolean | null;
  enabled: boolean;
  id: string | null;
}

export function parseMachineListOutput(stdout: string): MachineCatalogEntry[] {
  const trimmed = String(stdout ?? "").trim();
  if (!trimmed) return [];
  if (trimmed[0] === "{" || trimmed[0] === "[") {
    try {
      const parsed = JSON.parse(trimmed);
      const arr = Array.isArray(parsed)
        ? parsed
        : Array.isArray(parsed?.machines)
          ? parsed.machines
          : null;
      if (arr) {
        return arr
          .filter((m: any) => m && typeof (m.label || m.name) === "string")
          .map((m: any) => {
            const name = String(m.label || m.name).trim();
            return {
              name,
              label: name,
              target: typeof m.target === "string" ? m.target.trim() : "",
              remote_base:
                typeof m.remote_base === "string" && m.remote_base && m.remote_base !== "(not provisioned)"
                  ? m.remote_base
                  : null,
              reachable: typeof m.reachable === "boolean" ? m.reachable : null,
              enabled: m.enabled !== false,
              id: typeof m.id === "string" && m.id ? m.id : null,
            };
          });
      }
    } catch {
      // Fall through to human-readable table parsing.
    }
  }

  const entries: MachineCatalogEntry[] = [];
  for (const rawLine of trimmed.split(/\r?\n/)) {
    let line = rawLine.trim();
    if (!line) continue;
    let enabled = true;
    if (/\[disabled\]\s*$/i.test(line)) {
      enabled = false;
      line = line.replace(/\s*\[disabled\]\s*$/i, "").trim();
    }
    const match = line.match(/^(reachable|OFFLINE|unknown)\s+(\S+)(?:\s+(.*?))?\s+base=(.+)$/i);
    if (!match) continue;
    const statusToken = match[1].toLowerCase();
    const label = match[2].trim();
    const target = (match[3] || "").trim();
    const rawBase = match[4].trim();
    const reachable =
      statusToken === "reachable" ? true : statusToken === "offline" ? false : null;
    entries.push({
      name: label,
      label,
      target,
      remote_base: rawBase === "(not provisioned)" || !rawBase ? null : rawBase,
      reachable,
      enabled,
      id: null,
    });
  }
  return entries;
}

export interface BoardRouteEntry {
  desktop: string | null;
  name: string | null;
  label: string;
  boardName: string;
  reachable: boolean;
  desktopReachable: boolean;
  target: string;
  remote_base: string | null;
  enabled: boolean;
  id: string | null;
}

export function computeBoardRoutes(input: {
  host: string | null;
  hostId: string | null;
  localId: string | null;
  desktopPeers: any[];
  remotePeers: any[];
  boardCatalog?: MachineCatalogEntry[];
}): BoardRouteEntry[] | null {
  const { host, hostId, localId } = input;
  if (!host) return null;
  const desktopPeers = Array.isArray(input.desktopPeers) ? input.desktopPeers : [];
  const remotePeers = Array.isArray(input.remotePeers) ? input.remotePeers : [];
  const boardCatalog = Array.isArray(input.boardCatalog) ? input.boardCatalog : [];

  const desktopById = new Map<string, any>();
  const desktopByName = new Map<string, any>();
  for (const m of desktopPeers) {
    if (m?.id) desktopById.set(m.id, m);
    if (m?.name) desktopByName.set(m.name, m);
  }
  const remoteByName = new Map<string, any>();
  for (const m of remotePeers) {
    if (m?.name) remoteByName.set(m.name, m);
  }
  const catalogByName = new Map<string, MachineCatalogEntry>();
  for (const c of boardCatalog) {
    if (c?.name) catalogByName.set(c.name, c);
  }

  const routeMap = new Map<string | null, string | null>([[host, null]]);
  for (const peer of remotePeers) {
    if (!peer?.name || !peer?.id || peer.state !== "connected") continue;
    if (hostId && peer.id === hostId) continue;
    if (localId && peer.id === localId) {
      routeMap.set(null, peer.name);
    } else {
      const desktop = desktopById.get(peer.id);
      if (desktop?.name) routeMap.set(desktop.name, peer.name);
    }
  }

  return Array.from(routeMap, ([desktop, targetName]) => {
    const remotePeer = targetName ? remoteByName.get(targetName) : null;
    const cat = targetName ? catalogByName.get(targetName) : null;
    const desktopPeer = desktop ? desktopByName.get(desktop) : null;
    const desktopReachable = desktop === null ? true : desktopPeer?.state === "connected";
    const reachable = targetName
      ? Boolean(remotePeer?.state === "connected")
      : desktopReachable;
    return {
      desktop,
      name: targetName,
      label: targetName || host,
      boardName: targetName || host,
      reachable,
      desktopReachable,
      target: cat?.target || remotePeer?.target || "",
      remote_base: cat?.remote_base ?? null,
      enabled: cat ? cat.enabled : true,
      id: remotePeer?.id || (targetName === null ? hostId : null),
    };
  });
}

export function sessionBoardFromSnapshot(data: any, rawSession: any) {
  const target = sessionRef(rawSession);
  const rawLinkedIds = new Set<string>();
  const sessionMap = data?.links?.sessions;
  if (sessionMap && typeof sessionMap === "object" && !Array.isArray(sessionMap)) {
    for (const [id, refs] of Object.entries(sessionMap)) {
      if (TASK_ID_RE.test(id) && Array.isArray(refs) && refs.includes(target)) rawLinkedIds.add(id);
    }
  }

  const tasks: any[] = [];
  const linkedIds = new Set<string>();
  const visit = (nodes: any[], chain: string, ancestors: any[]) => {
    if (!Array.isArray(nodes) || tasks.length >= 500) return;
    for (const node of nodes) {
      if (!node || typeof node !== "object") continue;
      const title = typeof node.text === "string" ? node.text : typeof node.title === "string" ? node.title : "";
      const nextChain = chain || (node.kind === "Chain" || Array.isArray(node.children) ? title : "");
      if (typeof node.id === "string" && rawLinkedIds.has(node.id)) {
        linkedIds.add(node.id);
        tasks.push({
          id: node.id,
          kind: node.kind || "Task",
          mark: typeof node.mark === "string" ? node.mark : "Open",
          text: title,
          line: Number.isInteger(node.line) ? node.line : null,
          chain: nextChain,
          path: [...ancestors.map((part) => String(part?.text || part?.title || "").trim()), title]
            .filter(Boolean)
            .join(" › "),
        });
      }
      visit(Array.isArray(node.children) ? node.children : [], nextChain, [...ancestors, node]);
    }
  };
  visit(data?.tree?.chains || [], "", []);

  const sources = (Array.isArray(data?.links?.sources) ? data.links.sources : []).filter(
    (source: any) =>
      source &&
      typeof source === "object" &&
      Array.isArray(source.targets) &&
      source.targets.some(
        (key: any) => key === target || (typeof key === "string" && linkedIds.has(key)),
      ),
  );
  return { session: target, tasks, sources, linkedIds: [...linkedIds] };
}

export function isBareShell(name: string): boolean {
  const base = basename(String(name || "")).replace(/^-+/, "").toLowerCase();
  return BARE_SHELLS.has(base);
}

export function hcStatusState(term: any): string | null {
  const status = term?.status;
  let raw = "";
  if (typeof status === "string") {
    raw = status;
  } else if (status && typeof status === "object" && typeof status.state === "string") {
    raw = status.state;
  }
  if (!raw) return null;
  if (raw === "needs_input" || raw === "waiting") return "blocked";
  return raw;
}

export function hcAgentName(term: any): string | null {
  const statusApp =
    term?.status && typeof term.status === "object" && typeof term.status.app === "string"
      ? term.status.app.trim()
      : "";
  if (statusApp) return statusApp;
  const rawAgent =
    (typeof term?.agent === "string" && term.agent.trim()) ||
    (typeof term?.foreground?.name === "string" && term.foreground.name.trim()) ||
    "";
  if (hcStatusState(term)) {
    return rawAgent || "agent";
  }
  if (isBareShell(rawAgent)) return null;
  return rawAgent || null;
}

export function isCoordinator(term: any): boolean {
  const labels = term?.labels && typeof term.labels === "object" ? term.labels : {};
  return labels.hp_role === "coordinator" || /^hpc-/.test(String(term?.name || ""));
}

export function projectSlugFrom(term: any, space?: any): string {
  const labels = term?.labels && typeof term.labels === "object" ? term.labels : {};
  const explicit = labels.project || labels.hp_project;
  if (typeof explicit === "string" && explicit.trim()) return explicit.trim();
  const cwdMatch = String(term?.cwd || "").match(/(?:^|\/)\.herdr-projects\/([^/]+)/);
  if (cwdMatch) return cwdMatch[1];
  const folderMatch = String(space?.folder || "").match(/(?:^|\/)\.herdr-projects\/([^/]+)/);
  if (folderMatch) return folderMatch[1];
  const spaceName = String(space?.name || "").trim();
  if (spaceName) return spaceName.toLowerCase().replace(/\s+/g, "-");
  return "";
}

function mergeTerminalRecord(base: any, incoming: any, authoritative = false): any {
  if (!base) return { ...incoming };
  if (!incoming) return { ...base };
  const out: any = { ...base };
  for (const [key, value] of Object.entries(incoming)) {
    if (value === null || value === undefined || value === "") continue;
    const current = out[key];
    if (authoritative || current === null || current === undefined || current === "") {
      out[key] = value;
    }
  }
  if (base.labels || incoming.labels) {
    out.labels = { ...(base.labels || {}), ...(incoming.labels || {}) };
  }
  return out;
}

export function classifySessions(input: {
  terminals: any[];
  appSpaces?: any[];
  routes?: BoardRouteEntry[] | null;
  isRemoteBoard?: boolean;
}): any[] {
  const termMap = new Map<string, any>();
  for (const t of input.terminals || []) {
    if (t && typeof t.address === "string" && t.address) {
      const existing = termMap.get(t.address);
      termMap.set(t.address, existing ? mergeTerminalRecord(existing, t) : t);
    }
  }

  const panes = new Map<string, any>();
  for (const space of input.appSpaces || []) {
    for (const tab of space?.tabs || []) {
      for (const term of tab?.terminals || []) {
        if (!term) continue;
        if (term.terminal) panes.set(term.terminal, { ...term, tab, space });
        if (term.pane) panes.set(term.pane, { ...term, tab, space, address: term.terminal });
      }
    }
  }

  const list: any[] = [];
  const seenAddr = new Set<string>();
  for (const t of termMap.values()) {
    if (t.state && t.state !== "live") continue;
    const ui = panes.get(t.address) || {};
    const tab = ui.tab || {};
    const space = ui.space || {};
    const address = String(t.address);
    const machineName = address.includes("/") ? address.split("/")[0] : (space.machine || null);
    const status = hcStatusState(t);
    const programName = hcAgentName(t);
    const coord = isCoordinator(t);
    const kind = coord ? "coord" : programName ? "session" : "terminal";
    const session = t.created_ms ? `hc:${address}:${t.created_ms}` : null;
    const roadboardNodeId =
      !input.isRemoteBoard && typeof t.labels?.roadboard_node_id === "string"
        ? t.labels.roadboard_node_id
        : null;

    list.push({
      address,
      desktopAddress: address,
      desktopSession: session,
      desktopMachine: machineName,
      boardAddress: address,
      boardPane: ui.pane || null,
      pane: ui.pane || null,
      tab: tab.id || null,
      space: space.id || null,
      label: t.name || t.title || tab.name || programName || address,
      spaceName: space.name || "",
      machine: machineName,
      machineTag: machineName ?? "local",
      projectSlug: projectSlugFrom(t, space),
      kind,
      isCoord: coord,
      status,
      programName,
      session,
      roadboardNodeId,
      cwd: t.cwd || "",
      online: true,
    });
    seenAddr.add(address);
  }

  for (const [key, ui] of panes) {
    if (ui.mod || !ui.terminal || !key.startsWith("p") || seenAddr.has(ui.terminal)) continue;
    const address = String(ui.terminal);
    const machineName = address.includes("/") ? address.split("/")[0] : (ui.space?.machine || null);
    const status = hcStatusState(ui);
    const programName =
      (typeof ui.app === "string" && ui.app.trim()) ||
      (typeof ui.program?.name === "string" && ui.program.name.trim()) ||
      null;
    list.push({
      address,
      desktopAddress: address,
      desktopSession: null,
      desktopMachine: machineName,
      boardAddress: address,
      boardPane: ui.pane || key,
      pane: ui.pane || key,
      tab: ui.tab?.id || null,
      space: ui.space?.id || null,
      label: ui.name || ui.tab?.name || programName || address,
      spaceName: ui.space?.name || "",
      machine: machineName,
      machineTag: machineName ?? "local",
      projectSlug: projectSlugFrom(ui, ui.space),
      kind: programName ? "session" : "terminal",
      isCoord: false,
      status,
      programName,
      session: null,
      roadboardNodeId: null,
      cwd: "",
      online: true,
    });
    seenAddr.add(address);
  }

  if (!input.isRemoteBoard) {
    return list;
  }

  const routes = Array.isArray(input.routes) ? input.routes : [];
  const routed: any[] = [];
  for (const s of list) {
    const route = routes.find((r) => (r.desktop ?? null) === (s.desktopMachine ?? null));
    if (!route) continue;
    const terminalPart = String(s.desktopAddress || s.address || "").split("/").pop() || "";
    const boardAddress = route.name ? `${route.name}/${terminalPart}` : terminalPart;
    const boardSession =
      s.desktopSession && s.desktopAddress
        ? s.desktopSession.replace(`hc:${s.desktopAddress}:`, `hc:${boardAddress}:`)
        : null;
    routed.push({
      ...s,
      desktopAddress: s.desktopAddress || s.address,
      desktopSession: s.desktopSession ?? s.session,
      desktopMachine: s.desktopMachine ?? s.machine,
      address: boardAddress,
      session: boardSession,
      machine: route.name,
      machineTag: route.name ?? "local",
      boardAddress,
      boardPane: s.pane,
      roadboardNodeId: null,
    });
  }
  return routed;
}

export function focusedTerminalFromStatus(status: any, appSpaces: any): { address: string; pane: string | null } | null {
  if (!status || typeof status !== "object" || !Array.isArray(appSpaces)) return null;
  const spaces = appSpaces.filter((space: any) => space && typeof space === "object");
  const explicitSpace = typeof status.space === "string" && status.space ? status.space : null;
  const space = explicitSpace
    ? spaces.find((s: any) => s.id === explicitSpace)
    : spaces.find((s: any) => s.active === true);
  if (!space || !Array.isArray(space.tabs)) return null;
  const tabs = space.tabs.filter((tab: any) => tab && typeof tab === "object");
  const explicitTab = typeof status.tab === "string" && status.tab ? status.tab : null;
  const tab = explicitTab
    ? tabs.find((t: any) => t.id === explicitTab)
    : tabs.find((t: any) => t.active === true);
  if (!tab || !Array.isArray(tab.terminals)) return null;
  const terminals = tab.terminals.filter((t: any) => t && typeof t.terminal === "string" && t.terminal);
  const wantedPane = typeof status.focused_pane === "string" ? status.focused_pane : null;
  const match = wantedPane ? terminals.find((t: any) => t.pane === wantedPane) : null;
  // A layout/agent block can make focused_pane null. Only infer the terminal
  // when the active tab has exactly one; never guess among split panes.
  const selected = match || (!wantedPane && terminals.length === 1 ? terminals[0] : null);
  return selected ? { address: selected.terminal, pane: selected.pane || null } : null;
}

export function findHerdrAppCandidates(
  env: Record<string, string | undefined> = process.env,
  home: string = homedir(),
): string[] {
  const candidates: string[] = [];
  const seen = new Set<string>();
  const add = (value: string | undefined) => {
    const item = (value || "").trim();
    if (!item || seen.has(item)) return;
    seen.add(item);
    candidates.push(item);
  };
  add(env.HERDR_APP_BIN);
  add(join(home, ".local/bin/herdr-app"));
  add(join(home, "Applications/HerdrApp.app/Contents/MacOS/Herdr"));
  add("/Applications/HerdrApp.app/Contents/MacOS/Herdr");
  add("/Applications/Herdr.app/Contents/MacOS/Herdr");
  add("herdr-app");
  return candidates;
}

export function buildFocusCommandPlan(
  message: any,
  opts: { host: string | null },
): {
  primary: string[];
  keepAndRetry?: { keep: string[]; retry: string[] };
  terminalFallback?: { focus: string[]; keep: string[]; retry: string[] };
} {
  const pane = typeof message?.pane === "string" ? message.pane.trim() : "";
  const desktopAddress =
    typeof message?.desktopAddress === "string" ? message.desktopAddress.trim() : "";
  const rawAddress = typeof message?.address === "string" ? message.address.trim() : "";

  if (opts.host && !desktopAddress) {
    throw new Error("远程看板会话缺少本机 desktopAddress，无法在本机 Herdr 中聚焦。");
  }

  const terminal = opts.host ? desktopAddress : desktopAddress || rawAddress;
  if (!pane && !terminal) {
    throw new Error("没有可跳转的在线会话");
  }
  if (pane && !FOCUS_TOKEN_RE.test(pane)) {
    throw new Error("无效会话 pane 地址");
  }
  if (terminal && !FOCUS_TOKEN_RE.test(terminal)) {
    throw new Error("无效会话地址");
  }

  if (pane) {
    const primary = ["do", "pane.focus", "--pane", pane];
    if (terminal) {
      return {
        primary,
        terminalFallback: {
          focus: ["do", "pane.focus", "--terminal", terminal],
          keep: ["do", "terminal.keep", "--terminal", terminal, "--place", "tab"],
          retry: ["do", "pane.focus", "--terminal", terminal],
        },
      };
    }
    return { primary };
  }

  return {
    primary: ["do", "pane.focus", "--terminal", terminal],
    keepAndRetry: {
      keep: ["do", "terminal.keep", "--terminal", terminal, "--place", "tab"],
      retry: ["do", "pane.focus", "--terminal", terminal],
    },
  };
}

export function sanitizeAttachmentName(rawName: any): string {
  if (typeof rawName !== "string") throw new Error("附件缺少有效文件名");
  const trimmed = rawName.trim();
  if (!trimmed || /[\x00-\x1f\x7f]/.test(trimmed)) {
    throw new Error("附件文件名无效");
  }
  const base = basename(trimmed.replace(/\\/g, "/")).trim();
  if (!base || base === "." || base === ".." || base.length > 240 || /[/\\]/.test(base)) {
    throw new Error("附件文件名无效");
  }
  return base;
}

export function decodeStrictBase64(raw: any, maxBytes = MAX_ATTACH_BYTES): Buffer {
  if (typeof raw !== "string") throw new Error("附件内容必须是 base64 字符串");
  const maxChars = Math.ceil(maxBytes / 3) * 4;
  // Reject huge strings before allocating stripped copy.
  if (raw.length > maxChars + Math.ceil(maxChars / 16) + 1024) {
    throw new Error("单个附件不能超过 20 MB");
  }
  const b64 = raw.replace(/[\r\n\t ]+/g, "");
  if (!b64) throw new Error("附件内容不能为空");
  if (b64.length > maxChars) {
    throw new Error("单个附件不能超过 20 MB");
  }
  if (
    b64.length % 4 !== 0 ||
    !/^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$/.test(b64)
  ) {
    throw new Error("附件 base64 编码无效");
  }
  const buf = Buffer.from(b64, "base64");
  if (buf.length === 0) throw new Error("附件内容不能为空");
  if (buf.length > maxBytes) throw new Error("单个附件不能超过 20 MB");
  return buf;
}

export function verifyAttachmentsResult(value: any, expectedId: string): any {
  if (
    !value ||
    typeof value !== "object" ||
    value.id !== expectedId ||
    !Array.isArray(value.files) ||
    value.files.some(
      (f: any) =>
        !f ||
        typeof f !== "object" ||
        typeof f.key !== "string" ||
        !f.key ||
        typeof f.name !== "string" ||
        !f.name ||
        typeof f.size !== "number" ||
        !Number.isFinite(f.size) ||
        f.size < 0,
    )
  ) {
    throw new Error("无法验证附件列表结果，请刷新看板。");
  }
  return value;
}

function sanitizeSourceItem(raw: any): Record<string, string> {
  const url = httpsUrl(raw?.url);
  const thread = raw?.thread == null ? "" : String(raw.thread).trim();
  if (thread.length > 128 || !/^[A-Za-z0-9_]*$/.test(thread)) {
    throw new Error("无效来源 thread ID");
  }
  const item: Record<string, string> = { url };
  if (raw?.title != null) item.title = clean(raw.title, 768);
  if (raw?.chat != null) item.chat = clean(raw.chat, 512);
  if (raw?.sender != null) item.sender = clean(raw.sender, 256);
  if (thread) item.thread = thread;
  if (raw?.excerpt != null) item.excerpt = clean(raw.excerpt, 4096);
  return item;
}

function sanitizeDestination(parent: any): Record<string, any> | null {
  if (parent === null || parent === undefined) return null;
  if (typeof parent !== "object" || Array.isArray(parent)) {
    throw new Error("无效目标位置");
  }
  const line = nonNegativeInt(parent.line, "目标行号");
  const title = singleLineText(parent.title, "目标标题", 1000);
  const chain = singleLineText(parent.chain, "目标 chain", 500);
  const dest: Record<string, any> = {
    line,
    title,
    chain,
    id: parent.id ? taskId(parent.id) : null,
  };
  return dest;
}

export function buildLinkPayload(action: any): Record<string, any> {
  const op = typeof action?.op === "string" ? action.op.trim() : "";
  switch (op) {
    case "save": {
      const id = action.id != null && action.id !== "" ? taskId(action.id) : null;
      const session =
        action.session != null && action.session !== "" ? sessionRef(action.session) : null;
      const title =
        action.title != null && action.title !== ""
          ? singleLineText(action.title, "标题", 512)
          : null;
      const description =
        action.description != null && action.description !== ""
          ? clean(action.description, 32_768)
          : null;
      const parent = action.parent !== undefined ? sanitizeDestination(action.parent) : undefined;
      const receipt =
        action.receipt != null && action.receipt !== ""
          ? singleLineText(action.receipt, "receipt", 256)
          : null;

      let sources: Record<string, string>[] = [];
      if (action.sources !== undefined) {
        if (!Array.isArray(action.sources) || action.sources.length > 32) {
          throw new Error("无效来源列表");
        }
        sources = action.sources.map(sanitizeSourceItem);
      } else if (action.url !== undefined) {
        sources = [
          sanitizeSourceItem({
            url: action.url,
            title: action.sourceTitle,
            chat: action.chat,
            sender: action.sender,
            thread: action.thread,
            excerpt: action.excerpt,
          }),
        ];
      }

      const validTarget =
        (id && !title) || (!id && Boolean(title)) || (!id && !title && Boolean(session) && sources.length > 0);
      if (!validTarget) {
        throw new Error("save 需要有效的任务 id、新建 title，或 session + sources");
      }

      const payload: Record<string, any> = {
        op: "save",
        id,
        session,
        title,
        description,
        sources,
        inherit: Boolean(action.inherit),
        started: Boolean(action.started),
      };
      if (parent !== undefined) payload.parent = parent;
      if (receipt !== null) payload.receipt = receipt;
      return payload;
    }
    case "detach": {
      return {
        op: "detach",
        id: taskId(action.id),
        session: sessionRef(action.session),
      };
    }
    case "move": {
      return {
        op: "move",
        id: taskId(action.id),
        parent: sanitizeDestination(action.parent ?? null),
      };
    }
    case "read": {
      const url = httpsUrl(action.url);
      if (action.cursor !== undefined && typeof action.cursor !== "string") {
        throw new Error("无效 cursor");
      }
      const cursor = action.cursor === undefined ? "" : action.cursor;
      if (cursor.length > 200 || hasControlChars(cursor)) {
        throw new Error("无效 cursor");
      }
      return { op: "read", url, cursor };
    }
    case "unlink": {
      const rawTarget = typeof action.target === "string" ? action.target.trim() : "";
      const target = TASK_ID_RE.test(rawTarget) ? rawTarget : sessionRef(rawTarget);
      return {
        op: "unlink",
        target,
        url: httpsUrl(action.url),
      };
    }
    case "watch": {
      if (typeof action.enabled !== "boolean") {
        throw new Error("watch 需要布尔值 enabled");
      }
      return {
        op: "watch",
        url: httpsUrl(action.url),
        enabled: action.enabled,
      };
    }
    default:
      throw new Error("无效链接操作");
  }
}

export function sanitizeManualRef(item: any): any {
  if (typeof item === "string") {
    const trimmed = item.trim();
    if (!trimmed || trimmed.length > 500 || hasControlChars(trimmed)) {
      throw new Error("无效 session 链接项");
    }
    return trimmed;
  }
  if (!item || typeof item !== "object" || Array.isArray(item)) {
    throw new Error("无效 session 链接项");
  }
  const out: Record<string, any> = {};
  const strFields: [string, number][] = [
    ["address", 300],
    ["pane", 300],
    ["session", 500],
    ["label", 300],
    ["spaceName", 300],
    ["projectSlug", 180],
    ["desktopAddress", 300],
    ["desktopSession", 500],
    ["boardAddress", 300],
    ["boardPane", 300],
  ];
  for (const [key, max] of strFields) {
    if (item[key] === null || item[key] === undefined) {
      if (key === "pane" || key === "session") out[key] = null;
      continue;
    }
    if (typeof item[key] !== "string") throw new Error("无效 session 链接项");
    const v = item[key].slice(0, max);
    if (hasControlChars(v)) throw new Error("无效 session 链接项");
    out[key] = v;
  }
  for (const mKey of ["machine", "desktopMachine"]) {
    if (item[mKey] === undefined) continue;
    if (item[mKey] === null || item[mKey] === "") out[mKey] = null;
    else out[mKey] = machine(item[mKey]);
  }
  if (item.kind !== undefined && item.kind !== null) {
    if (!["coord", "session", "terminal"].includes(String(item.kind))) {
      throw new Error("无效 session 链接项");
    }
    out.kind = String(item.kind);
  }
  if (item.isCoord !== undefined) out.isCoord = Boolean(item.isCoord);
  if (!out.session && !out.address && !out.pane) {
    throw new Error("session 链接缺少 address/pane/session");
  }
  return out;
}

export function sanitizeManualLinksMap(raw: any): Record<string, any[]> {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return {};
  const out: Record<string, any[]> = {};
  for (const [k, v] of Object.entries(raw)) {
    if (!Array.isArray(v)) continue;
    const valid: any[] = [];
    for (const item of v.slice(0, 200)) {
      try {
        valid.push(sanitizeManualRef(item));
      } catch {
        // Drop malformed legacy item safely on read.
      }
    }
    if (valid.length > 0) out[k] = valid;
  }
  return out;
}

export function buildNoteSaveArgs(message: any): { id: string; args: string[] } {
  const id = taskId(message?.id);
  const expected = singleLineText(message?.expected, "note revision", 300);
  if (typeof message?.body !== "string") throw new Error("note body 无效");
  if (message.body.length > MAX_TEXT) throw new Error("note body 过长");
  return {
    id,
    args: ["note", `--expected=${expected}`, `--body=${message.body}`, "--", id],
  };
}

export function buildGroupNoteSaveArgs(message: any): { args: string[] } {
  const chain = singleLineText(message?.chain, "chain", 500);
  const line = nonNegativeInt(message?.line, "行号");
  const expected = singleLineText(message?.expected, "group title", 1000);
  const body = message?.body;
  if (typeof body !== "string" || !body.trim() || body.length > MAX_TEXT) {
    throw new Error("note body 不能为空或过长");
  }
  return {
    args: [
      "note",
      `--chain=${chain}`,
      `--line=${line}`,
      `--expected=${expected}`,
      `--body=${body}`,
    ],
  };
}

export function buildMutationArgs(type: string, message: any): { args: string[]; meta?: any } {
  switch (type) {
    case "mark": {
      const id = taskId(message?.id);
      if (typeof message?.state !== "string" || !Object.prototype.hasOwnProperty.call(STATES, message.state)) {
        throw new Error(`未知状态 ${String(message?.state ?? "")}`);
      }
      const mark = STATES[message.state];
      const args = ["set"];
      if (message?.expected !== undefined && message?.expected !== null && message?.expected !== "") {
        if (
          typeof message.expected !== "string" ||
          !Object.prototype.hasOwnProperty.call(STATES, message.expected)
        ) {
          throw new Error(`未知 expected 状态 ${String(message.expected)}`);
        }
        args.push(`--expected=${STATES[message.expected]}`);
      }
      args.push("--", id, mark);
      return { args, meta: { id, mark } };
    }
    case "rename": {
      const id = taskId(message?.id);
      const title = singleLineText(message?.title, "标题", 1000);
      return { args: ["rename", "--", id, title], meta: { id } };
    }
    case "description": {
      const id = taskId(message?.id);
      const body = requiredText(message?.body, "描述", MAX_TEXT);
      return { args: ["desc", "--", id, body], meta: { id } };
    }
    case "add": {
      const id = taskId(message?.id);
      const title = singleLineText(message?.title, "新任务标题", 1000);
      return {
        args: ["add", ...(message?.child ? ["--child"] : []), "--", id, title],
        meta: { id },
      };
    }
    case "add-chain": {
      const title = singleLineText(message?.title, "chain 标题", 1000);
      const args = ["add-chain"];
      if (message?.task !== undefined && message?.task !== null && message?.task !== "") {
        args.push(`--task=${singleLineText(message.task, "首个任务标题", 1000)}`);
      }
      args.push("--", title);
      return { args };
    }
    case "add-branch": {
      const title = singleLineText(message?.title, "任务标题", 1000);
      const chain = singleLineText(message?.chain, "chain", 500);
      const line = nonNegativeInt(message?.line, "行号");
      const expected = singleLineText(message?.expected, "branch", 1000);
      const command = message?.after ? "add-after" : "add-under";
      return {
        args: [
          command,
          `--chain=${chain}`,
          `--line=${line}`,
          `--expected=${expected}`,
          "--",
          title,
        ],
      };
    }
    case "delete": {
      const id = taskId(message?.id);
      return {
        args: ["delete", ...(message?.hard ? ["--hard"] : []), "--", id],
        meta: { id, hard: Boolean(message?.hard) },
      };
    }
    case "comment": {
      const id = taskId(message?.id);
      const body = requiredText(message?.body, "评论", 20_000);
      return { args: ["comment", `--node=${id}`, "--", body], meta: { id } };
    }
    case "bind-project": {
      const id = taskId(message?.id);
      const slug = project(message?.value);
      return { args: ["bind-project", "--", id, slug], meta: { id } };
    }
    case "bind-machine": {
      const id = taskId(message?.id);
      const targetMachine = machine(message?.value);
      return { args: ["bind-machine", "--", id, targetMachine || ""], meta: { id } };
    }
    case "bind-space": {
      const id = taskId(message?.id);
      const raw = typeof message?.value === "string" ? message.value.trim() : "";
      if (!raw) {
        // Verified against src/daemon.rs:885-918 (Request::BindWorkspace):
        // daemon currently has no clear_binding branch for empty workspace strings.
        throw new Error(
          "当前 Roadboard daemon 的 bind-space 尚不支持通过 CLI 清空 workspace 绑定；请在详情笔记 frontmatter 中手动移除 workspace 字段或绑定新的 workspace id。",
        );
      }
      const workspace = singleLineText(raw, "workspace id", 300);
      return { args: ["bind-space", "--", id, workspace], meta: { id } };
    }
    case "bind-cwd": {
      const id = taskId(message?.id);
      const cwd = validateCwd(message?.value, true);
      const targetMachine = machine(message?.machine);
      const args = ["bind"];
      if (targetMachine) args.push(`--machine=${targetMachine}`);
      args.push("--", id, cwd);
      return { args, meta: { id } };
    }
    case "where": {
      const id = taskId(message?.id);
      const args = ["where"];
      // Empty string is an explicit local override; null/undefined means inherit
      // the node's binding and must omit --machine entirely.
      if (message?.machine === "") {
        args.push("--machine=");
      } else {
        const targetMachine = machine(message?.machine);
        if (targetMachine) args.push(`--machine=${targetMachine}`);
      }
      args.push("--", id);
      return { args, meta: { id } };
    }
    default:
      throw new Error(`未知操作 ${type}`);
  }
}

export function buildDispatchArgs(
  action: any,
  mode: "handoff" | "run" | "preview",
): {
  args: string[];
  id: string;
  agent: string;
  projectSlug: string;
  selectedMachine: string | null;
  attachments: string[];
  withoutFiles: boolean;
  readSources: { url: string; cursor: string }[];
} {
  const id = taskId(action?.id);
  const selectedMachine = machine(action?.machine);
  const rawNote = action?.note == null ? "" : String(action.note);
  if (rawNote.length > 30_000) throw new Error("派发备注过长");
  const note = rawNote;

  let agent = "claude";
  if (action?.agent !== undefined && action?.agent !== null && action?.agent !== "") {
    if (typeof action.agent !== "string" || !AGENTS.has(action.agent)) {
      throw new Error(`不支持的 agent：${clean(action.agent, 60)}`);
    }
    agent = action.agent;
  }

  let readSources: { url: string; cursor: string }[] = [];
  if (action?.readSources !== undefined && action?.readSources !== null) {
    if (!Array.isArray(action.readSources) || action.readSources.length > 50) {
      throw new Error("无效 readSources 列表");
    }
    readSources = action.readSources.map((entry: any) => {
      const url = httpsUrl(entry?.url);
      if (entry?.cursor !== undefined && typeof entry.cursor !== "string") {
        throw new Error("无效 readSources cursor");
      }
      const cursor = entry?.cursor === undefined ? "" : entry.cursor;
      if (cursor.length > 200 || hasControlChars(cursor)) {
        throw new Error("无效 readSources cursor");
      }
      return { url, cursor };
    });
  }

  if (mode === "preview") {
    const args = ["preview"];
    if (action?.coordinator) args.push("--coordinator");
    if (note) args.push(`--note=${note}`);
    args.push("--", id);
    return {
      args,
      id,
      agent,
      projectSlug: "",
      selectedMachine,
      attachments: [],
      withoutFiles: false,
      readSources,
    };
  }

  if (mode === "handoff") {
    const slug = project(action?.project);
    const withoutFiles = Boolean(action?.withoutFiles);
    let attachments: string[] = [];
    if (action?.attachments !== undefined && action?.attachments !== null) {
      if (!Array.isArray(action.attachments) || action.attachments.length > 100) {
        throw new Error("无效附件列表");
      }
      attachments = action.attachments.map((key: any) => {
        if (typeof key !== "string" || !ATTACH_KEY_RE.test(key)) {
          throw new Error("无效附件 key");
        }
        return key;
      });
    }
    if (withoutFiles && attachments.length > 0) {
      throw new Error("withoutFiles 与 attachments 冲突，不能同时指定。");
    }
    const args = ["handoff", `--agent=${agent}`];
    if (slug) args.push(`--project=${slug}`);
    if (selectedMachine) args.push(`--machine=${selectedMachine}`);
    if (note) args.push(`--note=${note}`);
    if (action?.withoutDescription) args.push("--without-description");
    if (withoutFiles) args.push("--without-files");
    for (const key of attachments) args.push(`--attachment=${key}`);
    args.push("--", id);
    return {
      args,
      id,
      agent,
      projectSlug: slug,
      selectedMachine,
      attachments,
      withoutFiles,
      readSources,
    };
  }

  // mode === "run"
  const args = ["run"];
  if (selectedMachine) args.push(`--machine=${selectedMachine}`);
  if (note) args.push(`--note=${note}`);
  if (action?.stage !== undefined && action?.stage !== null && action?.stage !== "") {
    if (typeof action.stage !== "string" || !STAGE_RE.test(action.stage.trim())) {
      throw new Error("无效 stage 名称");
    }
    args.push(`--stage=${action.stage.trim()}`);
  }
  if (action?.cwd !== undefined && action?.cwd !== null && action?.cwd !== "") {
    const cwd = validateCwd(action.cwd, false);
    args.push(`--cwd=${cwd}`);
  }
  if (action?.resume) args.push("--resume");
  args.push("--", id);
  return {
    args,
    id,
    agent,
    projectSlug: "",
    selectedMachine,
    attachments: [],
    withoutFiles: false,
    readSources,
  };
}

export function verifyNoteResult(value: any, expectedId: string | null): any {
  if (
    !value ||
    typeof value !== "object" ||
    typeof value.id !== "string" ||
    !TASK_ID_RE.test(value.id) ||
    (expectedId && value.id !== expectedId) ||
    typeof value.revision !== "string" ||
    !value.revision ||
    typeof value.body !== "string"
  ) {
    throw new Error("无法验证笔记保存结果，请刷新看板。");
  }
  return value;
}

export function verifyMarkResult(value: any, expectedId: string, expectedMark: string): any {
  if (
    !value ||
    typeof value !== "object" ||
    value.id !== expectedId ||
    value.mark !== expectedMark
  ) {
    throw new Error("无法验证状态变更结果，请刷新看板。");
  }
  return value;
}

export function verifyHandoffResult(
  value: any,
  req: {
    id: string;
    projectSlug: string;
    selectedMachine: string | null;
    agent: string;
    attachments: string[];
    withoutFiles: boolean;
  },
): any {
  if (
    !value ||
    typeof value !== "object" ||
    value.handed_off !== true ||
    typeof value.pane_id !== "string" ||
    !value.pane_id ||
    value.id !== req.id ||
    (value.machine ?? null) !== (req.selectedMachine ?? null) ||
    value.agent !== req.agent
  ) {
    throw new Error("无法确认交接目标（id/machine/agent/pane_id 不匹配），请先检查看板状态。");
  }
  if (req.projectSlug) {
    if (value.project !== req.projectSlug) {
      throw new Error("无法确认交接目标 project，请先检查看板状态。");
    }
  } else if (typeof value.project !== "string" || !value.project) {
    throw new Error("交接响应缺少 project 字段，请先检查看板状态。");
  }
  if (req.attachments.length > 0) {
    if (
      !Array.isArray(value.attachments) ||
      value.attachments.length !== req.attachments.length ||
      req.attachments.some((key, index) => value.attachments[index] !== key)
    ) {
      throw new Error("无法确认已发送的附件列表，请先检查看板状态。");
    }
  } else if (req.withoutFiles && Array.isArray(value.attachments) && value.attachments.length > 0) {
    throw new Error("交接响应包含未请求的附件，请先检查看板状态。");
  }
  return value;
}

export function verifyRunResult(
  value: any,
  req: { id: string; selectedMachine: string | null },
): any {
  if (!value || typeof value !== "object" || value.spawned !== true || value.id !== req.id) {
    throw new Error("无法确认 direct run 派发结果，请先检查看板状态。");
  }
  if (value.machine !== undefined && (value.machine ?? null) !== (req.selectedMachine ?? null)) {
    throw new Error("direct run 响应中的 machine 与请求不匹配。");
  }
  return value;
}

function collectLiveTaskIds(tree: any): Set<string> {
  const ids = new Set<string>();
  const walk = (nodes: any[]) => {
    for (const n of nodes || []) {
      if (typeof n?.id === "string" && n.id) ids.add(n.id);
      if (Array.isArray(n?.children)) walk(n.children);
    }
  };
  for (const chain of tree?.chains || []) {
    if (typeof chain?.detail_id === "string" && chain.detail_id) ids.add(chain.detail_id);
    if (Array.isArray(chain?.nodes)) walk(chain.nodes);
    if (Array.isArray(chain?.children)) walk(chain.children);
  }
  return ids;
}

export function createRoadboardBackend(context: Ctx, deps: BackendDeps = {}) {
  const runExec = deps.execFile ?? execFileAsync;
  const checkExists = deps.existsSync ?? existsSync;
  const getHome = deps.homedir ?? homedir;
  const getTmpdir = deps.tmpdir ?? tmpdir;
  const getEnv = () => deps.env ?? process.env;
  const logger = context?.logger;

  let executable = "";
  let host: string | null = null;
  let hostId: string | null = null;
  let hostPeers: any[] = [];
  let hostEpoch = 0;
  let switchGen = 0;
  let mutationQueue: Promise<any> = Promise.resolve();

  function enqueueMutation<T>(fn: () => Promise<T>): Promise<T> {
    const next = mutationQueue.then(fn, fn);
    mutationQueue = next.then(
      () => undefined,
      () => undefined,
    );
    return next;
  }

  function storageScope(forHost = host, forHostId = hostId): string {
    if (!forHost) return "board:local";
    if (forHostId) return `board:${forHostId}`;
    return `board:unverified:${forHost}`;
  }

  async function persistHostValue(value: { name: string; id: string | null } | null): Promise<void> {
    await context.storage?.local?.set?.("boardHost", value);
  }

  async function persistHost(): Promise<void> {
    await persistHostValue(host ? { name: host, id: hostId } : null);
  }

  function manualRefIdentities(ref: any): string[] {
    if (ref && typeof ref === "object") {
      return [ref.session, ref.address, ref.pane]
        .filter((value): value is string => typeof value === "string" && value.length > 0);
    }
    return typeof ref === "string" && ref.trim() ? [ref.trim()] : [];
  }

  function mergeManualLinkMaps(existingRaw: any, legacyRaw: any): Record<string, any[]> {
    const merged = sanitizeManualLinksMap(existingRaw);
    const legacy = sanitizeManualLinksMap(legacyRaw);
    for (const [key, refs] of Object.entries(legacy)) {
      const current = Array.isArray(merged[key]) ? merged[key] : [];
      const seen = new Set(current.flatMap(manualRefIdentities));
      for (const ref of refs) {
        const identities = manualRefIdentities(ref);
        if (identities.some((identity) => seen.has(identity))) continue;
        identities.forEach((identity) => seen.add(identity));
        current.push(ref);
      }
      merged[key] = current;
    }
    return merged;
  }

  async function migrateUnverifiedHostScope(oldScope: string, newScope: string): Promise<void> {
    if (!oldScope || !newScope || oldScope === newScope) return;
    const stores: Array<[string, "links" | "view"]> = [
      ["sessionLinks", "links"],
      ["viewStates", "view"],
    ];
    for (const [storageKey, kind] of stores) {
      const all = (await context.storage?.local?.get?.(storageKey, {})) || {};
      const legacy = all[oldScope];
      if (legacy === null || legacy === undefined) continue;
      const existing = all[newScope];
      if (kind === "links") {
        if (legacy && typeof legacy === "object" && !Array.isArray(legacy)) {
          all[newScope] = mergeManualLinkMaps(existing, legacy);
        } else if (existing === null || existing === undefined) {
          all[newScope] = legacy;
        }
      } else if (legacy && typeof legacy === "object" && !Array.isArray(legacy)) {
        const base = existing && typeof existing === "object" && !Array.isArray(existing) ? existing : {};
        all[newScope] = { ...legacy, ...base };
      } else if (existing === null || existing === undefined) {
        all[newScope] = legacy;
      }
      delete all[oldScope];
      await context.storage?.local?.set?.(storageKey, all);
    }
  }

  function pinUnverifiedHost(
    remote: string,
    peerId: string,
    peers: any[],
    epoch: number,
  ): Promise<void> {
    return enqueueMutation(async () => {
      if (epoch !== hostEpoch || host !== remote) {
        throw new Error("看板主机已切换，请重试。");
      }
      if (hostId && hostId !== peerId) {
        throw new Error("看板主机的 Herdr identity 已变化。请重新选择该主机，避免读写另一块看板。");
      }
      if (hostId === peerId) return;
      const oldScope = storageScope(remote, null);
      const newScope = storageScope(remote, peerId);
      await migrateUnverifiedHostScope(oldScope, newScope);
      if (epoch !== hostEpoch || host !== remote) {
        throw new Error("看板主机已切换，请重试。");
      }
      await persistHostValue({ name: remote, id: peerId });
      if (epoch !== hostEpoch || host !== remote) {
        throw new Error("看板主机已切换，请重试。");
      }
      hostId = peerId;
      hostPeers = peers;
    });
  }

  async function initHost(): Promise<void> {
    try {
      const saved = await context.storage?.local?.get?.("boardHost", null);
      const parsed = parseStoredBoardHost(saved);
      host = parsed.host;
      hostId = parsed.hostId;
      hostPeers = [];
      if (saved != null && saved !== "" && parsed.host === null) {
        logger?.warn?.("Ignoring invalid stored Roadboard boardHost; resetting to local");
      }
    } catch {
      host = null;
      hostId = null;
      hostPeers = [];
    }
  }

  async function roadboardPath(): Promise<string> {
    const configuredDirect = await context.settings?.get?.("roadboardPath");
    const configuredLegacy = await context.settings?.get?.("roadboard.roadboardPath");
    const configuredRaw =
      typeof configuredDirect === "string" && configuredDirect.trim()
        ? configuredDirect
        : (typeof configuredLegacy === "string" ? configuredLegacy : "");
    const configured = configuredRaw.trim();
    const home = getHome();
    const env = getEnv();
    const candidates = [
      configured,
      env.ROADBOARD_BIN,
      join(home, ".local/bin/roadboard"),
      join(home, ".local/share/roadboard/bin/roadboard"),
      join(home, "Documents/workspace/roadboard/target/release/roadboard"),
      "/opt/homebrew/bin/roadboard",
      "/usr/local/bin/roadboard",
      "/run/current-system/sw/bin/roadboard",
    ]
      .map((p) => (typeof p === "string" ? p.trim() : ""))
      .filter((p) => p.length > 0);
    const found = candidates.find((p) => checkExists(p));
    if (!found) {
      throw new Error(
        "找不到 roadboard；请在 Settings → Plugins → Roadboard 中设置 roadboardPath",
      );
    }
    return found;
  }

  async function verifyBoardHost(
    remote: string,
    args: string[],
    opts: { candidate?: boolean; expectedEpoch?: number } = {},
  ): Promise<{ id: string; peers: any[] }> {
    const epoch = opts.expectedEpoch ?? hostEpoch;
    const peerResult = await run("hc", ["machine", "ls", "--json"], {
      timeout: 20_000,
      machine: null,
    });
    if (epoch !== hostEpoch) {
      throw new Error("看板主机已切换，请重试。");
    }
    const parsed = parseJson(peerResult.stdout);
    const peers = Array.isArray(parsed?.machines) ? parsed.machines : [];
    const peer = peers.find((item: any) => item?.name === remote && item?.state === "connected");
    if (!peer?.id || typeof peer.id !== "string") {
      throw new Error(`看板主机 ${remote} 不在线或无法识别。`);
    }
    if (opts.candidate) {
      return { id: peer.id, peers };
    }
    if (host !== remote || epoch !== hostEpoch) {
      throw new Error("看板主机已切换，请重试。");
    }
    if (hostId && hostId !== peer.id) {
      throw new Error(
        "看板主机的 Herdr identity 已变化。请重新选择该主机，避免读写另一块看板。",
      );
    }
    if (!hostId) {
      if (args[0] !== "show") {
        throw new Error("请先刷新并确认看板主机 identity，再执行写入。");
      }
      await pinUnverifiedHost(remote, peer.id, peers, epoch);
      if (epoch !== hostEpoch || host !== remote) {
        throw new Error("看板主机已切换，请重试。");
      }
      return { id: peer.id, peers };
    }
    if (args[0] === "show") {
      hostPeers = peers;
    }
    return { id: peer.id, peers };
  }

  async function run(
    bin: string,
    args: string[],
    opts: {
      timeout?: number;
      machine?: string | null;
      roadboard?: boolean;
      rawRemote?: boolean;
      skipVerify?: boolean;
      expectedEpoch?: number;
    } = {},
  ): Promise<ExecResult> {
    const timeout = opts.timeout ?? 60_000;
    const remote = opts.machine === undefined ? host : machine(opts.machine);
    if (remote && opts.roadboard && !opts.skipVerify) {
      await verifyBoardHost(remote, args, { expectedEpoch: opts.expectedEpoch });
    }
    const home = getHome();
    const env = getEnv();
    const pathEnv = [
      join(home, ".local/bin"),
      join(home, "Applications/HerdrApp.app/Contents/MacOS"),
      "/Applications/HerdrApp.app/Contents/MacOS",
      "/Applications/Herdr.app/Contents/MacOS",
      "/opt/homebrew/bin",
      "/run/current-system/sw/bin",
      "/usr/local/bin",
      env.PATH || "",
    ].join(delimiter);

    let file: string;
    let argv: string[];
    if (remote) {
      const localHc = join(home, ".local/bin/hc");
      file = checkExists(localHc) ? localHc : "hc";
      const execTimeout = String(Math.max(2, Math.min(600, Math.ceil(timeout / 1000) + 5)));
      const execArgs = ["exec", "--on", remote, "--timeout", execTimeout];
      if (opts.rawRemote) {
        argv = [...execArgs, "sh", "-c", REMOTE_HC, "sh", ...args];
      } else {
        argv = [...execArgs, "sh", "-c", REMOTE_BOARD, "sh", ...args];
      }
    } else if (opts.roadboard) {
      file = executable || (await roadboardPath());
      if (opts.expectedEpoch !== undefined && opts.expectedEpoch !== hostEpoch) {
        throw new Error("看板主机已切换，请重试。");
      }
      executable = file;
      argv = args;
    } else {
      file = bin;
      argv = args;
    }

    const subcommand = opts.roadboard ? `roadboard ${args[0] || ""}`.trim() : `${bin} ${args[0] || ""}`.trim();
    try {
      const result = await runExec(file, argv, {
        timeout: timeout + 10_000,
        maxBuffer: 64 * 1024 * 1024,
        env: { ...env, PATH: pathEnv, HOME: env.HOME || home },
      });
      return {
        stdout: String(result.stdout || ""),
        stderr: String(result.stderr || ""),
        code: 0,
      };
    } catch (error: any) {
      throw sanitizeCliError(error, { subcommand, host: remote, timeout });
    }
  }

  async function rb(
    args: string[],
    timeout?: number,
    remote?: string | null,
    extra: { skipVerify?: boolean; expectedEpoch?: number } = {},
  ): Promise<ExecResult> {
    return run("roadboard", args, {
      timeout,
      machine: remote,
      roadboard: true,
      skipVerify: extra.skipVerify,
      expectedEpoch: extra.expectedEpoch,
    });
  }

  async function json(
    args: string[],
    timeout?: number,
    remote?: string | null,
    extra: { skipVerify?: boolean; expectedEpoch?: number } = {},
  ): Promise<any> {
    const result = await rb(args, timeout, remote, extra);
    return parseJson(result.stdout);
  }

  function filteredLinks(data: any): any {
    if (!data?.links || typeof data.links !== "object") return null;
    // Sources contain Feishu chat text and excerpts; list/session payloads omit them.
    return { manual: data.links.manual || {}, sessions: data.links.sessions || {} };
  }

  async function snapshotFor(opts: {
    targetHost: string | null;
    targetHostId: string | null;
    skipVerify?: boolean;
    expectedEpoch?: number;
  }): Promise<any> {
    const data = await json(["show"], 15_000, opts.targetHost, {
      skipVerify: opts.skipVerify,
      expectedEpoch: opts.expectedEpoch,
    });
    if (!Array.isArray(data?.tree?.chains)) {
      throw new Error("Roadboard 返回了无效快照");
    }
    return {
      path: data.path,
      tree: data.tree,
      handoffs: data.coordinator_handoffs || [],
      links: filteredLinks(data),
      attachments: data.attachments || {},
      meta: { machines: data.machines || [], projects: data.projects || [] },
      host: opts.targetHost,
      hostId: opts.targetHost ? opts.targetHostId : null,
    };
  }

  async function snapshot(expectedEpoch = hostEpoch): Promise<any> {
    const snap = await snapshotFor({
      targetHost: host,
      targetHostId: hostId,
      expectedEpoch,
    });
    if (expectedEpoch !== hostEpoch) {
      throw new Error("看板主机已切换，请重试。");
    }
    snap.hostId = host ? hostId : null;
    return snap;
  }

  async function noteFor(idValue: string): Promise<any> {
    const id = taskId(idValue);
    const reqEpoch = hostEpoch;
    const data = await json(["note", "--", id], 20_000, undefined, { expectedEpoch: reqEpoch });
    if (reqEpoch !== hostEpoch) throw new Error("看板主机已切换，请重试。");
    if (!data || typeof data.body !== "string") throw new Error("无法读取完整笔记");
    return data;
  }

  async function node(idValue: any): Promise<any> {
    const id = taskId(idValue);
    const reqEpoch = hostEpoch;
    const [note, comments, handoffs, runs, attachments, where] = await Promise.all([
      json(["note", "--", id], 20_000, undefined, { expectedEpoch: reqEpoch }).catch((e) => ({
        error: e.message,
        body: "",
        content: "",
        revision: null,
      })),
      json(["comments", "--", id], 20_000, undefined, { expectedEpoch: reqEpoch }).catch(() => []),
      json(["handoffs", "--", id], 20_000, undefined, { expectedEpoch: reqEpoch }).catch(() => []),
      json(["runs", "--", id], 20_000, undefined, { expectedEpoch: reqEpoch }).catch(() => []),
      json(["attachments", "--", id], 30_000, undefined, { expectedEpoch: reqEpoch })
        .then((data) => verifyAttachmentsResult(data, id))
        .catch((e) => ({ id, files: null, error: e.message })),
      rb(["where", "--", id], 25_000, undefined, { expectedEpoch: reqEpoch })
        .then((r) => r.stdout)
        .catch((e) => `无法读取派发位置：${e.message}`),
    ]);
    if (reqEpoch !== hostEpoch) {
      throw new Error("看板主机已切换，请重试。");
    }
    return {
      note,
      comments: Array.isArray(comments) ? comments : [],
      handoffs: Array.isArray(handoffs) ? handoffs : [],
      runs: Array.isArray(runs) ? runs : runs?.runs || [],
      attachments: Array.isArray(attachments?.files) ? attachments.files : null,
      attachmentsError: attachments?.error || null,
      where,
    };
  }

  async function projects(remote: string | null): Promise<any> {
    const reqEpoch = hostEpoch;
    const args = ["projects"];
    if (remote) args.push(`--machine=${remote}`);
    const data = await json(args, 90_000, undefined, { expectedEpoch: reqEpoch });
    if (reqEpoch !== hostEpoch) {
      throw new Error("看板主机已切换，请重试。");
    }
    if (!data || !Array.isArray(data.projects) || !Array.isArray(data.agents)) {
      throw new Error("无法验证 project/agent 列表；请先升级并重启 Roadboard。");
    }
    if ((data.machine ?? null) !== remote) {
      throw new Error("project 列表与所选 machine 不一致，请刷新后重试。");
    }
    const agents = data.agents.filter(
      (item: any): item is string => typeof item === "string" && AGENTS.has(item),
    );
    if (agents.length === 0) {
      throw new Error("当前主机没有受支持的 agent；请先升级或检查 Roadboard 配置。");
    }
    const validProjects = data.projects.filter(
      (p: any) => p && typeof p === "object" && typeof p.slug === "string" && p.slug.length > 0,
    );
    return { projects: validProjects, agents, machine: data.machine ?? null };
  }

  async function boardRoutes(
    hcMachines: any,
    boardCatalog?: MachineCatalogEntry[],
    expectedEpoch: number = hostEpoch,
    targetHost: string | null = host,
    targetHostId: string | null = hostId,
  ): Promise<BoardRouteEntry[] | null> {
    if (!targetHost) return null;
    const reqHost = targetHost;
    const reqHostId = targetHostId;
    const [localStatus, remotePeers] = await Promise.all([
      run("hc", ["server", "status", "--json"], {
        timeout: 20_000,
        machine: null,
        expectedEpoch,
      })
        .then((r) => parseJson(r.stdout))
        .catch(() => null),
      run("hc", ["machine", "ls", "--json"], {
        timeout: 25_000,
        machine: reqHost,
        rawRemote: true,
        expectedEpoch,
      })
        .then((r) => parseJson(r.stdout))
        .catch(() => null),
    ]);
    if (expectedEpoch !== hostEpoch) {
      throw new Error("看板主机已切换，请重试。");
    }
    return computeBoardRoutes({
      host: reqHost,
      hostId: reqHostId,
      localId: localStatus?.core?.id || null,
      desktopPeers: Array.isArray(hcMachines?.machines) ? hcMachines.machines : [],
      remotePeers: Array.isArray(remotePeers?.machines) ? remotePeers.machines : [],
      boardCatalog,
    });
  }

  async function herdr(args: string[], timeout = 20_000): Promise<any> {
    const candidates = findHerdrAppCandidates(getEnv(), getHome());
    const existing = candidates.filter((c) => c !== "herdr-app" && checkExists(c));
    const toTry = existing.length > 0 ? [...existing, "herdr-app"] : ["herdr-app"];
    let last: any;
    for (const file of toTry) {
      try {
        const r = await run(file, args, { timeout, machine: null });
        const trimmed = r.stdout.trim();
        if (trimmed && (trimmed[0] === "{" || trimmed[0] === "[")) {
          return parseJson(trimmed);
        }
        return { ok: true, message: (r.stdout || r.stderr).trim() };
      } catch (e: any) {
        last = e;
        if (e?.code !== "ENOENT" && e?.code !== "EACCES") break;
      }
    }
    throw last || new Error("Herdr app 不可用");
  }

  async function machines(): Promise<any> {
    const reqEpoch = hostEpoch;
    const [catalogResult, hcMachines, appSpaces] = await Promise.all([
      rb(["machine", "list"], 30_000, undefined, { expectedEpoch: reqEpoch })
        .then((r) => ({ entries: parseMachineListOutput(r.stdout), error: null as string | null }))
        .catch((e) => ({ entries: [] as MachineCatalogEntry[], error: e.message as string })),
      run("hc", ["machine", "ls", "--json"], { timeout: 20_000, machine: null })
        .then((r) => parseJson(r.stdout))
        .catch(() => ({ machines: [] })),
      herdr(["ls"]).catch(() => ({ spaces: [] })),
    ]);
    if (reqEpoch !== hostEpoch) {
      throw new Error("看板主机已切换，请重试。");
    }

    const hcList = Array.isArray(hcMachines?.machines) ? hcMachines.machines : [];
    const liveByName = new Map<string, any>(hcList.map((m: any) => [m.name, m]));

    // Desktop hc peers (for #host board host selector).
    const desktopPeers = hcList.map((h: any) => ({
      name: h.name,
      label: h.name,
      reachable: h.state === "connected",
      state: h.state || "unknown",
      target: typeof h.target === "string" ? h.target : "",
      id: typeof h.id === "string" ? h.id : null,
    }));

    // Board-relative machines from active board's Roadboard catalog.
    const boardCatalogItems = catalogResult.entries.map((entry) => {
      const h = !host ? liveByName.get(entry.name) : null;
      return {
        ...entry,
        reachable: h ? h.state === "connected" : entry.reachable,
        id: h?.id || entry.id || null,
      };
    });

    if (!host) {
      // Local board: desktop hc peers and local board targets share the local namespace,
      // but keep catalog metadata (target, remote_base, enabled) preserved.
      const mergedLocal = [...boardCatalogItems];
      for (const h of desktopPeers) {
        if (!mergedLocal.some((m) => m.name === h.name)) {
          mergedLocal.push({
            name: h.name,
            label: h.name,
            target: h.target,
            remote_base: null,
            reachable: h.reachable,
            enabled: true,
            id: h.id,
          });
        }
      }
      return {
        machines: mergedLocal,
        peers: desktopPeers,
        targets: mergedLocal,
        routes: null,
        spaces: Array.isArray(appSpaces?.spaces) ? appSpaces.spaces : [],
        error: catalogResult.error,
      };
    }

    // Remote board: separate desktop peers (#host) from board-relative routes/targets (#assign-machine/#bind-machine).
    const routes = await boardRoutes(hcMachines, catalogResult.entries, reqEpoch);
    if (reqEpoch !== hostEpoch) {
      throw new Error("看板主机已切换，请重试。");
    }
    const targets: any[] = routes ? [...routes] : [];
    for (const cat of boardCatalogItems) {
      if (!targets.some((t) => t.name === cat.name)) {
        targets.push({
          desktop: null,
          name: cat.name,
          label: cat.label,
          boardName: cat.name,
          reachable: cat.reachable !== false,
          desktopReachable: false,
          target: cat.target,
          remote_base: cat.remote_base,
          enabled: cat.enabled,
          id: cat.id,
        });
      }
    }
    return {
      machines: desktopPeers,
      peers: desktopPeers,
      targets,
      routes,
      spaces: Array.isArray(appSpaces?.spaces) ? appSpaces.spaces : [],
      error: catalogResult.error,
    };
  }

  async function fullTerminalRecords(
    summaries: any[],
    expectedEpoch: number,
    priorityAddresses: string[] = [],
  ): Promise<any[]> {
    const mergedByAddress = new Map<string, any>();
    for (const summary of summaries) {
      const address = summary?.address;
      if (!summary || typeof address !== "string" || !address || summary.state === "finished") continue;
      const existing = mergedByAddress.get(address);
      mergedByAddress.set(
        address,
        existing ? mergeTerminalRecord(existing, summary) : { ...summary },
      );
    }
    const priority = new Set(priorityAddresses.filter((a) => typeof a === "string"));
    const addresses = [...mergedByAddress.keys()]
      .sort((a, b) => Number(priority.has(b)) - Number(priority.has(a)))
      .slice(0, 250);
    const details = new Map<string, any>();
    let next = 0;
    const worker = async () => {
      while (next < addresses.length) {
        if (expectedEpoch !== hostEpoch) return;
        const address = addresses[next++];
        try {
          const result = await run("hc", ["get", address, "--json"], {
            timeout: 12_000,
            machine: null,
            expectedEpoch,
          });
          if (expectedEpoch !== hostEpoch) return;
          const parsed = parseJson(result.stdout);
          const terminal = parsed?.terminal && typeof parsed.terminal === "object" ? parsed.terminal : parsed;
          if (terminal && typeof terminal === "object" && terminal.address === address) {
            details.set(address, terminal);
          }
        } catch {
          if (expectedEpoch !== hostEpoch) return;
          // The summary remains usable when one terminal disappeared or is unreadable.
        }
      }
    };
    await Promise.all(Array.from({ length: Math.min(6, addresses.length) }, () => worker()));
    if (expectedEpoch !== hostEpoch) throw new Error("看板主机已切换，请重试。");
    return [...mergedByAddress.values()].map((summary) => {
      const detail = details.get(summary.address);
      return detail ? mergeTerminalRecord(summary, detail, true) : summary;
    });
  }

  async function sessions(nodeId?: string): Promise<any> {
    const reqEpoch = hostEpoch;
    const isRemote = Boolean(host);
    const validNodeId = !isRemote && nodeId && TASK_ID_RE.test(nodeId) ? nodeId : null;
    const labelArgs = validNodeId ? ["--label", `roadboard_node_id=${validNodeId}`] : [];
    const [hcData, labelledData, appData, appStatus, hcMachines] = await Promise.all([
      run("hc", ["ls", "--json"], { timeout: 25_000, machine: null })
        .then((r) => parseJson(r.stdout))
        .catch((e) => ({ terminals: [], error: e.message })),
      validNodeId
        ? run("hc", ["ls", "--json", ...labelArgs], { timeout: 20_000, machine: null })
            .then((r) => parseJson(r.stdout))
            .catch(() => ({ terminals: [] }))
        : Promise.resolve({ terminals: [] }),
      herdr(["ls"]).catch((e) => ({ spaces: [], error: e.message })),
      herdr(["status"]).catch(() => null),
      run("hc", ["machine", "ls", "--json"], { timeout: 20_000, machine: null })
        .then((r) => parseJson(r.stdout))
        .catch(() => ({ machines: [] })),
    ]);
    if (reqEpoch !== hostEpoch) {
      throw new Error("看板主机已切换，请重试。");
    }
    const labelledTerminals = Array.isArray(labelledData?.terminals) ? labelledData.terminals : [];
    const summaryTerminals = [
      ...(Array.isArray(hcData?.terminals) ? hcData.terminals : []),
      ...labelledTerminals,
    ];
    const labelledAddresses = labelledTerminals
      .map((t: any) => (t && typeof t.address === "string" ? t.address : null))
      .filter((address: string | null): address is string => Boolean(address));
    const allTerminals = await fullTerminalRecords(summaryTerminals, reqEpoch, labelledAddresses);
    const routes = isRemote
      ? await boardRoutes(hcMachines, undefined, reqEpoch, host, hostId)
      : null;
    if (reqEpoch !== hostEpoch) {
      throw new Error("看板主机已切换，请重试。");
    }
    const classified = classifySessions({
      terminals: allTerminals,
      appSpaces: Array.isArray(appData?.spaces) ? appData.spaces : [],
      routes,
      isRemoteBoard: isRemote,
    });
    const focused = focusedTerminalFromStatus(
      appStatus,
      Array.isArray(appData?.spaces) ? appData.spaces : [],
    );
    for (const item of classified) {
      item.focused = Boolean(focused && item.desktopAddress === focused.address);
    }
    const focusedSession = classified.find((s: any) => s.focused && s.session)?.session || null;
    return {
      sessions: classified,
      focusedSession,
      routes,
      spaces: Array.isArray(appData?.spaces) ? appData.spaces : [],
      error: hcData?.error || appData?.error || null,
    };
  }

  async function focusSession(message: any, expectedEpoch: number = hostEpoch): Promise<any> {
    const plan = buildFocusCommandPlan(message, { host });
    const checkEpoch = () => {
      if (expectedEpoch !== hostEpoch) throw new Error("看板主机已切换，请重试。");
    };
    const runDo = async (args: string[]) => {
      checkEpoch();
      const result = await herdr(args);
      checkEpoch();
      if (result && result.error) {
        throw new Error(
          typeof result.error === "string" ? result.error : JSON.stringify(result.error),
        );
      }
      return result;
    };

    try {
      const result = await runDo(plan.primary);
      return { ok: true, result };
    } catch (primaryErr: any) {
      checkEpoch();
      if (plan.keepAndRetry) {
        await runDo(plan.keepAndRetry.keep).catch(() => {});
        checkEpoch();
        const retryResult = await runDo(plan.keepAndRetry.retry);
        return { ok: true, result: retryResult };
      }
      if (plan.terminalFallback) {
        try {
          const result = await runDo(plan.terminalFallback.focus);
          return { ok: true, result };
        } catch {
          checkEpoch();
          await runDo(plan.terminalFallback.keep).catch(() => {});
          checkEpoch();
          const retryResult = await runDo(plan.terminalFallback.retry);
          return { ok: true, result: retryResult };
        }
      }
      throw primaryErr;
    }
  }

  async function focusHandoff(idValue: any, handoffIdValue: any): Promise<any> {
    const reqEpoch = hostEpoch;
    const reqHost = host;
    const reqHostId = hostId;
    const id = taskId(idValue);
    let handoffId: number | null = null;
    if (handoffIdValue !== undefined && handoffIdValue !== null && handoffIdValue !== "") {
      handoffId = positiveInt(handoffIdValue, "handoffId");
    }

    if (!reqHost) {
      const args = ["focus"];
      if (handoffId !== null) args.push(`--handoff=${handoffId}`);
      args.push("--", id);
      const result = await rb(args, 60_000, undefined, { expectedEpoch: reqEpoch });
      if (reqEpoch !== hostEpoch) throw new Error("看板主机已切换，请重试。");
      return { message: (result.stdout || result.stderr || "已定位到会话").trim() };
    }

    // Remote board: NEVER run `roadboard focus` on a headless remote host.
    // Instead, look up the handoff row, verify live session_id/created_ms against
    // a safe desktop route, and focus locally via herdr-app.
    const handoffs = await json(["handoffs", "--", id], 20_000, undefined, {
      expectedEpoch: reqEpoch,
    });
    if (reqEpoch !== hostEpoch) throw new Error("看板主机已切换，请重试。");
    if (!Array.isArray(handoffs) || handoffs.length === 0) {
      throw new Error(`未找到 ^${id} 的历史 coordinator 交接记录（任务未重发）。`);
    }
    const handoff =
      handoffId !== null
        ? handoffs.find((h: any) => h && h.id === handoffId)
        : handoffs[0];
    if (!handoff) {
      throw new Error(`未找到 ^${id} 的 handoff #${handoffId}（任务未重发）。`);
    }
    const sessionId = typeof handoff.session_id === "string" ? handoff.session_id.trim() : "";
    const paneId = typeof handoff.pane_id === "string" ? handoff.pane_id.trim() : "";
    const handoffMachine =
      typeof handoff.machine === "string" && handoff.machine.trim() ? handoff.machine.trim() : null;
    if (!sessionId || !sessionId.startsWith("hc:") || !paneId) {
      throw new Error(
        `远程看板交接 #${handoff.id} 缺少 hc session 标识，无法安全验证并聚焦；请手动在 Herdr 中定位（任务未重发）。`,
      );
    }

    const hcMachines = await run("hc", ["machine", "ls", "--json"], {
      timeout: 20_000,
      machine: null,
      expectedEpoch: reqEpoch,
    })
      .then((r) => parseJson(r.stdout))
      .catch(() => ({ machines: [] }));
    if (reqEpoch !== hostEpoch) throw new Error("看板主机已切换，请重试。");
    const routes = await boardRoutes(hcMachines, undefined, reqEpoch, reqHost, reqHostId);
    if (reqEpoch !== hostEpoch) throw new Error("看板主机已切换，请重试。");
    const route = routes?.find((r) => (r.name ?? null) === handoffMachine);
    if (!route || !route.desktopReachable) {
      throw new Error(
        `远程看板交接会话 (${handoffMachine || reqHost}/${paneId}) 没有可用的本机 Herdr 路由，无法在无头远程主机执行聚焦（任务未重发）。`,
      );
    }
    const desktopAddress = route.desktop ? `${route.desktop}/${paneId}` : paneId;

    const infoResult = await run("hc", ["get", desktopAddress, "--json"], {
      timeout: 15_000,
      machine: null,
      expectedEpoch: reqEpoch,
    }).catch(() => {
      throw new Error(
        `coordinator pane ${paneId} @${handoffMachine || reqHost} 已关闭或不可达（任务未重发）。`,
      );
    });
    if (reqEpoch !== hostEpoch) throw new Error("看板主机已切换，请重试。");
    const info = parseJson(infoResult.stdout);
    if (!info || info.state !== "live") {
      throw new Error(
        `coordinator pane ${paneId} @${handoffMachine || reqHost} 已关闭（任务未重发）。`,
      );
    }
    const expectedBoardAddr = handoffMachine ? `${handoffMachine}/${paneId}` : paneId;
    const actualSessionId = `hc:${expectedBoardAddr}:${info.created_ms ?? 0}`;
    if (sessionId !== actualSessionId) {
      throw new Error(
        `pane ${paneId} 已不再包含原 coordinator 会话，拒绝聚焦（任务未重发）。`,
      );
    }
    if (reqEpoch !== hostEpoch) throw new Error("看板主机已切换，请重试。");

    await focusSession({ desktopAddress }, reqEpoch);
    return {
      ok: true,
      desktopAddress,
      message: `已在本机 Herdr 聚焦 ${desktopAddress}`,
    };
  }

  async function mutate(
    args: string[],
    timeout = 120_000,
    opts: { verify?: (value: any) => any } = {},
  ): Promise<any> {
    const reqEpoch = hostEpoch;
    const result = await rb(args, timeout, undefined, { expectedEpoch: reqEpoch });
    let value: any;
    try {
      value = parseJson(result.stdout);
    } catch {
      throw new Error("Roadboard 返回了无效响应，请刷新看板。");
    }
    if (value === null) {
      throw new Error("Roadboard 返回了空响应，请刷新看板。");
    }
    if (opts.verify) {
      value = opts.verify(value);
    }
    return { result: value, snapshot: await snapshot(reqEpoch) };
  }

  async function writeLink(action: any): Promise<any> {
    const payload = buildLinkPayload(action);
    const reqEpoch = hostEpoch;
    const data = await json(["links", "--", JSON.stringify(payload)], 25_000, undefined, {
      expectedEpoch: reqEpoch,
    });
    if (!data?.ok) throw new Error("链接修改未获确认");
    return { result: data, snapshot: await snapshot(reqEpoch) };
  }

  async function attachment(action: any): Promise<any> {
    const id = taskId(action?.id);
    if (action?.remove !== undefined && action?.remove !== null && action?.remove !== "") {
      if (typeof action.remove !== "string" || !ATTACH_KEY_RE.test(action.remove)) {
        throw new Error("无效附件 key");
      }
      return mutate(["attachments", id, `--remove=${action.remove}`], 130_000, {
        verify: (value) => verifyAttachmentsResult(value, id),
      });
    }
    if (host) {
      if (action?.paste) {
        throw new Error("远程看板不能使用本机剪贴板图片；请在看板主机粘贴或添加文件。");
      }
      throw new Error(
        "远程看板的文件必须先在看板主机加入；本地文件不会自动传到该主机。可在主机的 Roadboard 中添加后刷新。",
      );
    }
    if (action?.paste) {
      return mutate(["attachments", id, "--paste-image"], 130_000, {
        verify: (value) => verifyAttachmentsResult(value, id),
      });
    }
    if (!Array.isArray(action?.files) || action.files.length === 0) {
      throw new Error("没有附件");
    }
    if (action.files.length > MAX_ATTACH_FILES) {
      throw new Error(`单次最多上传 ${MAX_ATTACH_FILES} 个附件`);
    }

    const decoded: { name: string; buf: Buffer }[] = [];
    const seenNames = new Set<string>();
    for (const file of action.files) {
      const name = sanitizeAttachmentName(file?.name);
      const lower = name.toLowerCase();
      if (seenNames.has(lower)) {
        throw new Error(`附件文件名重复：${name}`);
      }
      seenNames.add(lower);
      const buf = decodeStrictBase64(file?.data, MAX_ATTACH_BYTES);
      decoded.push({ name, buf });
    }

    const baseRoot = context.storagePath || context.globalStoragePath || getTmpdir();
    await mkdir(baseRoot, { recursive: true, mode: 0o700 });
    const stageDir = await mkdtemp(join(baseRoot, "roadboard-upload-"));
    try {
      await chmod(stageDir, 0o700).catch(() => {});
      const paths: string[] = [];
      for (const item of decoded) {
        const target = join(stageDir, item.name);
        await writeFile(target, item.buf, { mode: 0o600, flag: "wx" });
        paths.push(target);
      }
      return await mutate(["attachments", id, "--add", ...paths], 240_000, {
        verify: (value) => verifyAttachmentsResult(value, id),
      });
    } finally {
      await rm(stageDir, { recursive: true, force: true }).catch(() => {});
    }
  }

  async function dispatch(action: any, mode: "handoff" | "run" | "preview"): Promise<any> {
    const built = buildDispatchArgs(action, mode);
    const reqEpoch = hostEpoch;
    if (mode === "preview") {
      const result = await rb(built.args, 90_000, undefined, { expectedEpoch: reqEpoch });
      if (reqEpoch !== hostEpoch) throw new Error("看板主机已切换，请重试。");
      return { preview: result.stdout || result.stderr };
    }

    const verify =
      mode === "handoff"
        ? (value: any) => verifyHandoffResult(value, built)
        : (value: any) => verifyRunResult(value, built);

    const result = await rb(built.args, 370_000, undefined, { expectedEpoch: reqEpoch });
    let value: any;
    try {
      value = parseJson(result.stdout);
    } catch {
      throw new Error("Roadboard 返回了无效派发响应，请先检查看板状态。");
    }
    value = verify(value);

    // Only coordinator handoff is synchronously confirmed. `roadboard run`
    // returns as soon as a detached worker is spawned, so source replies must
    // remain unread until a later handoff/delivery is confirmed.
    if (mode === "handoff" && built.readSources.length > 0) {
      for (const { url, cursor } of built.readSources) {
        const readPayload = buildLinkPayload({ op: "read", url, cursor });
        await json(["links", "--", JSON.stringify(readPayload)], 25_000, undefined, {
          expectedEpoch: reqEpoch,
        }).catch(() => {});
      }
    }

    return { result: value, snapshot: await snapshot(reqEpoch) };
  }

  async function machineAction(message: any): Promise<any> {
    const op = typeof message?.op === "string" ? message.op.trim() : "";
    const target = machine(message?.machine);

    if (op === "status") {
      const reqEpoch = hostEpoch;
      if (!target) {
        const [docRes, listRes, hcStatus] = await Promise.all([
          rb(["doctor"], 20_000, undefined, { expectedEpoch: reqEpoch })
            .then((r) => (r.stdout || r.stderr).trim())
            .catch((e) => `doctor error: ${e.message}`),
          rb(["machine", "list"], 30_000, undefined, { expectedEpoch: reqEpoch })
            .then((r) => parseMachineListOutput(r.stdout))
            .catch(() => []),
          run("hc", ["server", "status", "--json"], {
            timeout: 20_000,
            machine: host,
            rawRemote: Boolean(host),
          })
            .then((r) => parseJson(r.stdout))
            .catch(() => null),
        ]);
        if (reqEpoch !== hostEpoch) throw new Error("看板主机已切换，请重试。");
        const coreId = hcStatus?.core?.id || null;
        const lines = [
          `board: ${host || "local"}${coreId ? ` (core ${coreId})` : ""}`,
          docRes,
          `machines: ${listRes.length}`,
        ].filter(Boolean);
        return {
          ok: true,
          op: "status",
          machine: null,
          machines: listRes,
          coreId,
          message: lines.join("\n"),
        };
      }

      const [listEntries, hcPeers] = await Promise.all([
        rb(["machine", "list"], 30_000, undefined, { expectedEpoch: reqEpoch })
          .then((r) => parseMachineListOutput(r.stdout))
          .catch(() => []),
        run("hc", ["machine", "ls", "--json"], {
          timeout: 20_000,
          machine: host,
          rawRemote: Boolean(host),
        })
          .then((r) => parseJson(r.stdout)?.machines || [])
          .catch(() => []),
      ]);
      if (reqEpoch !== hostEpoch) throw new Error("看板主机已切换，请重试。");
      const cat = listEntries.find((m) => m.name === target) || null;
      const peer = hcPeers.find((m: any) => m?.name === target) || null;
      if (!cat && !peer) {
        throw new Error(`未找到机器 ${target} 的配置或连接状态`);
      }
      const reachable = peer ? peer.state === "connected" : cat?.reachable ?? null;
      const lines = [
        `machine: ${target}`,
        `state:   ${reachable === true ? "reachable" : reachable === false ? "OFFLINE" : "unknown"}${peer?.state ? ` (hc: ${peer.state})` : ""}`,
        `target:  ${cat?.target || peer?.target || "-"}`,
        `base:    ${cat?.remote_base || "(not provisioned)"}`,
        `enabled: ${cat ? String(cat.enabled) : "true"}`,
      ];
      return {
        ok: true,
        op: "status",
        machine: target,
        status: {
          name: target,
          reachable,
          hcState: peer?.state || null,
          id: peer?.id || cat?.id || null,
          target: cat?.target || peer?.target || "",
          remote_base: cat?.remote_base ?? null,
          enabled: cat ? cat.enabled : true,
        },
        message: lines.join("\n"),
      };
    }

    if (op === "doctor") {
      if (message?.acknowledged !== true) {
        throw new Error(
          "roadboard machine doctor 会执行远端 provision 变更而非只读检查。请使用 op: 'status' 查看状态，或使用 op: 'provision'（或 acknowledged: true）显式确认执行。",
        );
      }
    } else if (op !== "provision") {
      throw new Error("无效 machine 操作");
    }

    if (!target) {
      throw new Error(
        "请选择一台已配置的远端 machine；看板主机自身需要完整 Roadboard CLI，不能用报告 shim 代替。",
      );
    }
    const result = await rb(["machine", "provision", "--", target], 370_000);
    return {
      ok: true,
      op: "provision",
      machine: target,
      message: (result.stdout || result.stderr).trim(),
    };
  }

  async function setHostAtomic(rawHost: any): Promise<any> {
    const candidateHost = machine(rawHost);
    const mySwitch = ++switchGen;
    const prevEpoch = hostEpoch;

    if (candidateHost) {
      const probed = await verifyBoardHost(candidateHost, ["show"], {
        candidate: true,
        expectedEpoch: prevEpoch,
      });
      const candidateSnapshot = await snapshotFor({
        targetHost: candidateHost,
        targetHostId: probed.id,
        skipVerify: true,
        expectedEpoch: prevEpoch,
      });
      if (mySwitch !== switchGen || prevEpoch !== hostEpoch) {
        throw new Error("看板主机已切换，请重试。");
      }
      await migrateUnverifiedHostScope(
        storageScope(candidateHost, null),
        storageScope(candidateHost, probed.id),
      );
      if (mySwitch !== switchGen || prevEpoch !== hostEpoch) {
        throw new Error("看板主机已切换，请重试。");
      }
      // Persist before changing in-memory state. If storage rejects, the backend
      // stays on the previous host and the webview can safely revert its selector.
      await persistHostValue({ name: candidateHost, id: probed.id });
      if (mySwitch !== switchGen || prevEpoch !== hostEpoch) {
        throw new Error("看板主机已切换，请重试。");
      }
      hostEpoch += 1;
      host = candidateHost;
      hostId = probed.id;
      hostPeers = probed.peers;
      executable = "";
      return { snapshot: candidateSnapshot, host, hostId, epoch: hostEpoch };
    }

    const candidateSnapshot = await snapshotFor({
      targetHost: null,
      targetHostId: null,
      expectedEpoch: prevEpoch,
    });
    if (mySwitch !== switchGen || prevEpoch !== hostEpoch) {
      throw new Error("看板主机已切换，请重试。");
    }
    await persistHostValue(null);
    if (mySwitch !== switchGen || prevEpoch !== hostEpoch) {
      throw new Error("看板主机已切换，请重试。");
    }
    hostEpoch += 1;
    host = null;
    hostId = null;
    hostPeers = [];
    return { snapshot: candidateSnapshot, host: null, hostId: null, epoch: hostEpoch };
  }

  async function pruneManualLinks(
    liveIds: Set<string>,
    explicitPruneKeys: string[] = [],
  ): Promise<Record<string, any[]>> {
    const all = (await context.storage?.local?.get?.("sessionLinks", {})) || {};
    const scope = storageScope();
    const current = sanitizeManualLinksMap(all[scope]);
    let changed = false;
    for (const key of explicitPruneKeys) {
      if (typeof key === "string" && Object.prototype.hasOwnProperty.call(current, key)) {
        delete current[key];
        changed = true;
      }
    }
    for (const key of Object.keys(current)) {
      if (TASK_ID_RE.test(key) && !liveIds.has(key)) {
        delete current[key];
        changed = true;
      }
    }
    if (changed) {
      all[scope] = current;
      await context.storage?.local?.set?.("sessionLinks", all);
    }
    return current;
  }

  async function handle(message: any): Promise<any> {
    const type = message?.type;
    const id = typeof message?.id === "string" ? message.id : "";
    switch (type) {
      case "load":
        return { snapshot: await snapshot(hostEpoch) };

      case "set-host":
        return enqueueMutation(() => setHostAtomic(message?.host));

      case "node":
        return { node: await node(id) };

      case "sources": {
        const reqEpoch = hostEpoch;
        const wanted = taskId(id);
        const data = await json(["show"], 15_000, undefined, { expectedEpoch: reqEpoch });
        if (reqEpoch !== hostEpoch) throw new Error("看板主机已切换，请重试。");
        const links = data?.links || {};
        // Issue sources are direct only. Session intake additionally includes
        // sources attached to issues linked to that session (session-board).
        const sources = (Array.isArray(links.sources) ? links.sources : []).filter(
          (source: any) => Array.isArray(source?.targets) && source.targets.includes(wanted),
        );
        return { sources };
      }

      case "session-board": {
        const reqEpoch = hostEpoch;
        const target = sessionRef(message?.session);
        const data = await json(["show"], 15_000, undefined, { expectedEpoch: reqEpoch });
        if (reqEpoch !== hostEpoch) throw new Error("看板主机已切换，请重试。");
        return sessionBoardFromSnapshot(data, target);
      }

      case "manual-load": {
        const all = (await context.storage?.local?.get?.("sessionLinks", {})) || {};
        const scope = storageScope();
        return { links: sanitizeManualLinksMap(all[scope]) };
      }

      case "manual-save":
        return enqueueMutation(async () => {
          const all = (await context.storage?.local?.get?.("sessionLinks", {})) || {};
          const scope = storageScope();
          const current = sanitizeManualLinksMap(all[scope]);
          if (message?.pruneKeys !== undefined) {
            if (!Array.isArray(message.pruneKeys) || message.pruneKeys.length > 500) {
              throw new Error("无效 pruneKeys 列表");
            }
            for (const key of message.pruneKeys) {
              if (typeof key !== "string" || key.length > 1200) {
                throw new Error("无效 pruneKeys 项");
              }
              delete current[key];
            }
          }
          if (message?.nodeKey !== undefined && message?.nodeKey !== null && message?.nodeKey !== "") {
            if (typeof message.nodeKey !== "string" || message.nodeKey.length > 1200) {
              throw new Error("无效链接节点");
            }
            if (message.refs === null) {
              delete current[message.nodeKey];
            } else {
              if (!Array.isArray(message.refs) || message.refs.length > 200) {
                throw new Error("无效 session 链接列表");
              }
              const sanitized = message.refs.map(sanitizeManualRef);
              if (sanitized.length === 0) delete current[message.nodeKey];
              else current[message.nodeKey] = sanitized;
            }
          }
          all[scope] = current;
          await context.storage?.local?.set?.("sessionLinks", all);
          return { links: current };
        });

      case "ui-state-load": {
        const all = (await context.storage?.local?.get?.("viewStates", {})) || {};
        return { state: all[storageScope()] || {} };
      }

      case "ui-state-save":
        return enqueueMutation(async () => {
          const all = (await context.storage?.local?.get?.("viewStates", {})) || {};
          const value =
            message?.value && typeof message.value === "object" && !Array.isArray(message.value)
              ? message.value
              : {};
          if (JSON.stringify(value).length > 100_000) throw new Error("视图状态过大");
          all[storageScope()] = value;
          await context.storage?.local?.set?.("viewStates", all);
          return { ok: true };
        });

      case "note-read": {
        if (!id && message?.chain !== undefined && message?.line !== undefined) {
          // Unnumbered group: return an empty draft without invoking invalid CLI.
          singleLineText(message.chain, "chain", 500);
          nonNegativeInt(message.line, "行号");
          if (message.expected !== undefined && message.expected !== null) {
            singleLineText(message.expected, "group title", 1000);
          }
          return {
            note: {
              id: null,
              body: "",
              content: "",
              revision: null,
              exists: false,
              isNewGroup: true,
            },
          };
        }
        return { note: await noteFor(id) };
      }

      case "note-save":
        return enqueueMutation(async () => {
          const built = buildNoteSaveArgs(message);
          return await mutate(built.args, 40_000, {
            verify: (value) => verifyNoteResult(value, built.id),
          });
        });

      case "group-note-save":
        return enqueueMutation(async () => {
          const built = buildGroupNoteSaveArgs(message);
          return await mutate(built.args, 40_000, {
            verify: (value) => verifyNoteResult(value, null),
          });
        });

      case "projects":
        return await projects(machine(message?.machine));

      case "machines":
        return await machines();

      case "machine-action":
        return message?.op === "status"
          ? await machineAction(message)
          : enqueueMutation(() => machineAction(message));

      case "sessions":
        return await sessions(id ? taskId(id) : undefined);

      case "focus-session":
        return await focusSession(message);

      case "mark":
        return enqueueMutation(async () => {
          const built = buildMutationArgs("mark", message);
          return await mutate(built.args, 120_000, {
            verify: (value) => verifyMarkResult(value, built.meta.id, built.meta.mark),
          });
        });

      case "rename":
      case "description":
      case "add":
      case "add-chain":
      case "add-branch":
      case "comment":
      case "bind-project":
      case "bind-machine":
      case "bind-space":
      case "bind-cwd":
        return enqueueMutation(async () => {
          const built = buildMutationArgs(type, message);
          return await mutate(built.args);
        });

      case "delete":
        return enqueueMutation(async () => {
          const built = buildMutationArgs("delete", message);
          const res = await mutate(built.args);
          if (built.meta.hard) {
            const explicitPrune = Array.isArray(message?.pruneKeys)
              ? message.pruneKeys.filter((k: any) => typeof k === "string" && k.length <= 1200)
              : [];
            const liveIds = collectLiveTaskIds(res.snapshot?.tree);
            const links = await pruneManualLinks(liveIds, [built.meta.id, ...explicitPrune]);
            return { ...res, links };
          }
          return res;
        });

      case "where": {
        const built = buildMutationArgs("where", message);
        const reqEpoch = hostEpoch;
        const r = await rb(built.args, 30_000, undefined, { expectedEpoch: reqEpoch });
        if (reqEpoch !== hostEpoch) throw new Error("看板主机已切换，请重试。");
        return { text: r.stdout || r.stderr };
      }

      case "attachments":
        return enqueueMutation(() => attachment(message));

      case "links":
        return enqueueMutation(() => writeLink(message?.action || message));

      case "preview":
        return await dispatch(message, "preview");

      case "handoff":
        return enqueueMutation(() => dispatch(message, "handoff"));

      case "run":
        return enqueueMutation(() => dispatch(message, "run"));

      case "focus":
        return await focusHandoff(id, message?.handoffId);

      case "open-external": {
        const url = httpsUrl(message?.url);
        await context.ui.openExternal(url);
        return { ok: true };
      }

      default:
        throw new Error(`未知面板请求 ${type}`);
    }
  }

  return {
    handle,
    initHost,
    getState: () => ({ host, hostId, hostPeers, hostEpoch, scope: storageScope() }),
  };
}

export async function activate(context: Ctx) {
  const logger = context.logger;
  const backend = createRoadboardBackend(context);
  await backend.initHost();

  const icon =
    '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M9 6h11M9 12h11M9 18h11"/><path d="M4 6h.01M4 12h.01M4 18h.01"/></svg>';
  const panel = context.ui.createPanel({ id: "roadboard", title: "Roadboard", icon, html: PAGE });
  const subscription = panel.onMessage(async (message: any) => {
    const requestId = message?.requestId;
    try {
      const data = await backend.handle(message);
      panel.postMessage({ requestId, ok: true, data });
    } catch (error: any) {
      const safeMsg = String(error?.message || error).slice(0, 600);
      logger.warn?.("Roadboard panel request failed", {
        type: typeof message?.type === "string" ? message.type : "unknown",
        host: backend.getState().host || "local",
        error: safeMsg,
      });
      panel.postMessage({ requestId, ok: false, error: safeMsg });
    }
  });
  const button = context.ui.createToolbarButton({
    id: "roadboard",
    icon,
    tooltip: "Roadboard",
    onClick: () => panel.toggle(),
  });
  const openCommand = context.commands.register("open", {
    title: "Roadboard: Open roadmap",
    handler: () => panel.show(),
  });
  const refreshCommand = context.commands.register("refresh", {
    title: "Roadboard: Refresh",
    handler: () => panel.postMessage({ type: "external-refresh" }),
  });
  logger.info("Roadboard Alma panel activated");

  return {
    dispose() {
      subscription.dispose();
      button.dispose();
      openCommand.dispose();
      refreshCommand.dispose();
      panel.dispose();
    },
  };
}
