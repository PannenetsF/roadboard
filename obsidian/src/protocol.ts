// Wire types for the roadboard daemon NDJSON protocol (src/protocol.rs).
// Only the fields the plugin uses are modeled; unknown fields are ignored.

export const PROTOCOL_VERSION = 1;

// Marks travel inside GetTree as derived enum tags.
export type MarkName =
  | "Open"
  | "Ready"
  | "Started"
  | "Blocked"
  | "Review"
  | "Done"
  | "Cancelled"
  | { Unknown: string };

export type NodeKind = "Task" | "Group";

export interface RbNode {
  id: string | null;
  kind: NodeKind;
  line: number;
  indent: string;
  text: string;
  mark: MarkName | null;
  children: RbNode[];
}

export interface RbChain {
  title: string;
  line: number;
  children: RbNode[];
}

export interface RbTree {
  title: string | null;
  line_count: number;
  chains: RbChain[];
}

export interface TreeSnapshot {
  path: string;
  mtime_ms: number;
  size: number;
  tree: RbTree;
}

export interface RunDto {
  id: number;
  node_id: string;
  stage: string;
  harness: string;
  status: string;
  outcome: string | null;
  pane_id: string | null;
  pane_label: string | null;
  result_summary: string | null;
  started_at: string;
  ended_at: string | null;
}

export interface CommentDto {
  id: number;
  node_id: string;
  author: string;
  body: string;
  created_at: string;
  run_id: number | null;
}

export interface WsItem {
  workspace_id: string;
  cwd: string;
  focused: boolean;
  label: string;
}

export interface BindingInfo {
  id: string;
  cwd: string | null;
  cwd_exists: boolean;
  harness: string | null;
  timeout_minutes: number | null;
  needs_binding: boolean;
  has_description: boolean;
  description: string | null;
  bound_workspace: string | null;
  sources: Record<string, string | null>;
  workspace: { matched: string | null; focused: string | null };
  focused_workspace: string | null;
  open_workspaces: WsItem[];
}

export interface PreviewPrompt {
  id: string;
  prompt: string;
  system: string | null;
}

export interface HelloResult {
  server: string;
  version: string;
  protocol: number;
  socket: string;
  client: string | null;
  client_version: string | null;
}

export interface WireError {
  code: string;
  message: string;
}

export interface Frame<T = unknown> {
  id: number | null;
  ok: boolean;
  result?: T;
  error?: WireError;
  event?: string;
}

// Fixed per-request correlation ids (mirror src/client.rs).
export const REQ_ID: Record<string, number> = {
  ping: 1,
  get_tree: 2,
  set_mark: 3,
  open_detail: 4,
  dispatch: 5,
  comment: 6,
  done: 7,
  list_runs: 8,
  list_comments: 9,
  shutdown: 10,
  get_detail: 11,
  resolve_binding: 12,
  bind_cwd: 13,
  add_task: 14,
  ensure_all_ids: 15,
  rename_task: 16,
  delete_task: 17,
  set_description: 18,
  preview_prompt: 19,
  bind_workspace: 20,
  hello: 21,
};
