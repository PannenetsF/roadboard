// Promise-mapped NDJSON client over the roadboard unix socket.
//
// The Rust daemon is synchronous (one outstanding request per connection),
// so requests are serialized through a promise chain. Event lines (with an
// `event` field) are fanned to listeners and never resolve a request.
import { EventEmitter } from "events";
import * as net from "net";
import * as readline from "readline";
import { Frame, HelloResult, PROTOCOL_VERSION, REQ_ID, TreeSnapshot, RunDto, CommentDto, BindingInfo } from "./protocol";

export type ConnectionState = "idle" | "connecting" | "connected" | "error";

interface Pending {
  id: number;
  resolve: (v: any) => void;
  reject: (e: Error) => void;
}

export class RoadboardClient extends EventEmitter {
  private sock: net.Socket | null = null;
  private state: ConnectionState = "idle";
  private pending: Pending | null = null; // at most one in flight
  private waiters: (() => void)[] = [];
  private hello: HelloResult | null = null;
  private reconnectDelay = 250;
  private stopped = false;

  constructor(private socketPath: string, private autoReconnect = true) {
    super();
  }

  getState(): ConnectionState {
    return this.state;
  }
  getHello(): HelloResult | null {
    return this.hello;
  }
  isConnected(): boolean {
    return this.state === "connected";
  }

  start() {
    this.stopped = false;
    this.connect();
  }

  stop() {
    this.stopped = true;
    this.sock?.destroy();
    this.sock = null;
    this.setState("idle");
  }

  /// Tear down and reconnect, optionally to a different socket, keeping all
  /// listeners and the same object identity (views hold a reference).
  restart(socketPath?: string) {
    if (socketPath) this.socketPath = socketPath;
    this.sock?.destroy();
    this.sock = null;
    this.pending = null;
    this.waiters = [];
    this.hello = null;
    this.reconnectDelay = 250;
    this.stopped = false;
    this.connect();
  }

  private setState(s: ConnectionState) {
    if (this.state !== s) {
      this.state = s;
      this.emit("state", s);
    }
  }

  private connect() {
    this.setState("connecting");
    const sock = net.createConnection({ path: this.socketPath });
    this.sock = sock;
    const rl = readline.createInterface({ input: sock });

    sock.on("connect", () => {
      this.reconnectDelay = 250;
      this.setState("connected");
      this.drain();
      this.send<HelloResult>({ type: "hello", client: "obsidian", client_version: "0.1.0" })
        .then((h) => {
          if (h.protocol !== PROTOCOL_VERSION) {
            this.emit(
              "error",
              new Error(`protocol mismatch: plugin v${PROTOCOL_VERSION}, daemon v${h.protocol}`)
            );
          }
          this.hello = h;
          this.emit("hello", h);
        })
        .catch((e) => this.emit("error", e));
    });

    rl.on("line", (line: string) => this.onLine(line));

    sock.on("error", (e: NodeJS.ErrnoException) => {
      if (e.code !== "ECONNREFUSED" && e.code !== "ENOENT") this.emit("error", e);
      this.setState("error");
    });

    sock.on("close", () => {
      this.setState("error");
      this.hello = null;
      if (!this.stopped && this.autoReconnect) {
        const d = this.reconnectDelay;
        this.reconnectDelay = Math.min(this.reconnectDelay * 2, 5000);
        setTimeout(() => !this.stopped && this.connect(), d);
      }
    });
  }

  private onLine(line: string) {
    if (!line.trim()) return;
    let frame: Frame;
    try {
      frame = JSON.parse(line);
    } catch {
      return;
    }
    if (frame.event) {
      this.emit("event", frame.event);
      return;
    }
    const job = this.pending;
    if (!job || frame.id !== job.id) return;
    this.pending = null;
    if (frame.ok) job.resolve(frame.result ?? null);
    else job.reject(new Error(frame.error?.message || "unknown daemon error"));
    this.drain();
  }

  private drain() {
    const next = this.waiters.shift();
    if (next) next();
  }

  /// Serialized request/response.
  send<T = any>(req: Record<string, unknown>): Promise<T> {
    const id = REQ_ID[String(req.type)];
    if (!id) return Promise.reject(new Error(`unknown request type ${String(req.type)}`));
    return new Promise<T>((resolve, reject) => {
      const run = () => {
        if (this.state !== "connected" || !this.sock) {
          reject(new Error("roadboard daemon not connected"));
          this.drain();
          return;
        }
        this.pending = { id, resolve: resolve as (v: any) => void, reject };
        this.sock.write(JSON.stringify(req) + "\n", (err) => {
          if (err) {
            this.pending = null;
            reject(err);
            this.drain();
          }
        });
      };
      // Chain behind any in-flight job.
      if (this.pending) {
        const prev = () => run();
        this.waiters.push(prev);
      } else {
        run();
      }
    });
  }

  // Typed calls -------------------------------------------------------------

  getTree(): Promise<TreeSnapshot> {
    return this.send({ type: "get_tree" });
  }
  listRuns(id: string): Promise<RunDto[]> {
    return this.send({ type: "list_runs", id });
  }
  listComments(id: string): Promise<CommentDto[]> {
    return this.send({ type: "list_comments", id });
  }
  resolveBinding(id: string): Promise<BindingInfo> {
    return this.send({ type: "resolve_binding", id });
  }
  setMark(id: string, mark: string, expected?: string | null) {
    return this.send({
      type: "set_mark",
      target: { id },
      mark,
      expected: expected ?? null,
      run_id: null,
    });
  }
}
