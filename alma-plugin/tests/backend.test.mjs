import assert from "node:assert/strict";
import { existsSync, statSync } from "node:fs";
import { mkdtemp, rm } from "node:fs/promises";
import { registerHooks } from "node:module";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { describe, it } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const pluginRoot = resolve(here, "..");

registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === "./page" && context.parentURL?.endsWith("/main.ts")) {
      return {
        url: pathToFileURL(join(pluginRoot, "page.ts")).href,
        shortCircuit: true,
      };
    }
    return nextResolve(specifier, context);
  },
});

const mod = await import(pathToFileURL(join(pluginRoot, "main.ts")).href);
const {
  buildDispatchArgs,
  buildFocusCommandPlan,
  buildGroupNoteSaveArgs,
  buildLinkPayload,
  buildMutationArgs,
  buildNoteSaveArgs,
  classifySessions,
  computeBoardRoutes,
  createRoadboardBackend,
  decodeStrictBase64,
  findHerdrAppCandidates,
  focusedTerminalFromStatus,
  hcAgentName,
  hcStatusState,
  isBareShell,
  isCoordinator,
  MAX_ATTACH_BYTES,
  parseJson,
  parseMachineListOutput,
  parseStoredBoardHost,
  projectSlugFrom,
  sanitizeAttachmentName,
  sanitizeCliError,
  sanitizeManualRef,
  sessionBoardFromSnapshot,
  verifyAttachmentsResult,
  verifyHandoffResult,
  verifyMarkResult,
  verifyNoteResult,
  verifyRunResult,
} = mod;

function createMockContext(initialStorage = {}, extra = {}) {
  const store = new Map(Object.entries(structuredClone(initialStorage)));
  const warnings = [];
  return {
    store,
    warnings,
    storagePath: extra.storagePath,
    globalStoragePath: extra.globalStoragePath,
    storage: {
      local: {
        async get(key, fallback) {
          return store.has(key) ? structuredClone(store.get(key)) : fallback;
        },
        async set(key, value) {
          store.set(key, structuredClone(value));
        },
      },
    },
    settings: extra.settings || {
      async get() {
        return "";
      },
    },
    logger: {
      info() {},
      warn(msg, meta) {
        warnings.push({ msg, meta });
      },
    },
    ui: {
      async openExternal() {},
    },
  };
}

function makeShowJson(overrides = {}) {
  return JSON.stringify({
    path: "/tmp/ROADMAP.md",
    tree: {
      title: "Roadmap",
      chains: [
        {
          title: "Chain A",
          line: 1,
          children: [
            {
              kind: "Group",
              text: "Group 1",
              line: 2,
              children: [
                {
                  kind: "Task",
                  id: "r1",
                  text: "Task 1",
                  mark: "Open",
                  line: 3,
                  children: [{ kind: "Task", id: "r2", text: "Child 2", mark: "Open", line: 4, children: [] }],
                },
              ],
            },
          ],
        },
      ],
    },
    coordinator_handoffs: [],
    links: { manual: {}, sessions: {}, sources: [] },
    attachments: {},
    machines: [],
    projects: [],
    ...overrides,
  });
}

describe("CLI error sanitization", () => {
  it("redacts Node Command failed line, wrapper script, and sensitive flags", () => {
    const err = {
      message:
        'Command failed: hc exec --on boe sh -c "for bin in ..." roadboard note --body=SECRET_NOTE_TEXT r1',
      stderr: [
        "Command failed: roadboard note --body=SECRET_NOTE_TEXT r1",
        'for bin in "$HOME/.local/share/roadboard/bin/roadboard"; do',
        'for bin in "$HOME/.local/bin/hc" /opt/homebrew/bin/hc; do',
        "error: note revision mismatch --body=TOP_SECRET_VALUE",
        "second line of stderr",
      ].join("\n"),
      stdout: "",
      code: 1,
    };
    const sanitized = sanitizeCliError(err, { subcommand: "roadboard note", host: "boe" });
    assert.ok(!sanitized.message.includes("SECRET_NOTE_TEXT"));
    assert.ok(!sanitized.message.includes("TOP_SECRET_VALUE"));
    assert.ok(!sanitized.message.includes("Command failed:"));
    assert.ok(!sanitized.message.includes('for bin in "$HOME'));
    assert.ok(!sanitized.message.includes("/opt/homebrew/bin/hc"));
    assert.match(sanitized.message, /note revision mismatch --body=<redacted>/);
    assert.match(sanitized.message, /second line of stderr/);
  });

  it("falls back to generic subcommand/host/exit or timeout message when stderr/stdout are empty", () => {
    const e1 = sanitizeCliError(
      { message: "Command failed: roadboard comment --node=r1 -- MY_PRIVATE_TEXT", code: 2, stderr: "", stdout: "" },
      { subcommand: "roadboard comment", host: null },
    );
    assert.equal(e1.message, "roadboard comment failed on local (exit 2)");
    assert.ok(!e1.message.includes("MY_PRIVATE_TEXT"));

    const e2 = sanitizeCliError(
      { message: "Command failed: ...", killed: true, signal: "SIGTERM", stderr: "", stdout: "" },
      { subcommand: "roadboard show", host: "boe-fyq" },
    );
    assert.equal(e2.message, "roadboard show timed out on boe-fyq");
  });
});

describe("Machine list human table parsing & peer/route separation", () => {
  it("parses roadboard machine list human table including disabled, OFFLINE, unknown, and empty output", () => {
    const table = [
      "reachable  boe-fyq          n36-002-128.boe              base=/home/fyq/.local/share/roadboard",
      "OFFLINE    ec2-fyq          ec2-user@2001:db8::1         base=(not provisioned) [disabled]",
      "unknown    mac-mini         mac.local                    base=/Users/me/.roadboard",
    ].join("\n");

    const parsed = parseMachineListOutput(table);
    assert.equal(parsed.length, 3);
    assert.deepEqual(parsed[0], {
      name: "boe-fyq",
      label: "boe-fyq",
      target: "n36-002-128.boe",
      remote_base: "/home/fyq/.local/share/roadboard",
      reachable: true,
      enabled: true,
      id: null,
    });
    assert.deepEqual(parsed[1], {
      name: "ec2-fyq",
      label: "ec2-fyq",
      target: "ec2-user@2001:db8::1",
      remote_base: null,
      reachable: false,
      enabled: false,
      id: null,
    });
    assert.equal(parsed[2].reachable, null);
    assert.equal(parsed[2].remote_base, "/Users/me/.roadboard");
    assert.deepEqual(parseMachineListOutput(""), []);
    assert.deepEqual(parseMachineListOutput("   \n  "), []);
  });

  it("computeBoardRoutes marks local desktop (desktop === null) as desktopReachable: true and enriches catalog fields", () => {
    const routes = computeBoardRoutes({
      host: "boe-fyq",
      hostId: "core-boe",
      localId: "core-mac",
      desktopPeers: [
        { name: "boe-fyq", id: "core-boe", state: "connected", target: "boe.internal" },
        { name: "ec2-local", id: "core-ec2", state: "connected", target: "ec2.internal" },
      ],
      remotePeers: [
        { name: "mac-from-boe", id: "core-mac", state: "connected" },
        { name: "ec2-from-boe", id: "core-ec2", state: "connected" },
      ],
      boardCatalog: [
        {
          name: "mac-from-boe",
          label: "mac-from-boe",
          target: "mac.tail",
          remote_base: "/Users/fyq/.rb",
          reachable: true,
          enabled: true,
          id: null,
        },
        {
          name: "ec2-from-boe",
          label: "ec2-from-boe",
          target: "ec2.tail",
          remote_base: "/home/ec2/.rb",
          reachable: true,
          enabled: false,
          id: null,
        },
      ],
    });

    assert.equal(routes.length, 3);
    const boardSelf = routes.find((r) => r.name === null);
    assert.equal(boardSelf.desktop, "boe-fyq");
    assert.equal(boardSelf.reachable, true);
    assert.equal(boardSelf.desktopReachable, true);

    const desktopRoute = routes.find((r) => r.name === "mac-from-boe");
    assert.equal(desktopRoute.desktop, null);
    assert.equal(desktopRoute.desktopReachable, true);
    assert.equal(desktopRoute.target, "mac.tail");
    assert.equal(desktopRoute.remote_base, "/Users/fyq/.rb");

    const thirdRoute = routes.find((r) => r.name === "ec2-from-boe");
    assert.equal(thirdRoute.desktop, "ec2-local");
    assert.equal(thirdRoute.enabled, false);
  });

  it("machines() separates desktop hc peers (#host) from board-relative routes/targets on a remote board", async () => {
    const ctx = createMockContext({ boardHost: { name: "boe-fyq", id: "core-boe" } });
    const backend = createRoadboardBackend(ctx, {
      existsSync: () => true,
      async execFile(file, argv) {
        const joined = argv.join(" ");
        if (file === "hc" && joined === "machine ls --json") {
          return {
            stdout: JSON.stringify({
              machines: [
                { name: "boe-fyq", id: "core-boe", state: "connected", target: "boe.lan" },
                { name: "ec2-desk", id: "core-ec2", state: "connected", target: "ec2.lan" },
              ],
            }),
            stderr: "",
          };
        }
        if (file === "hc" && joined === "server status --json") {
          return { stdout: JSON.stringify({ core: { id: "core-mac" } }), stderr: "" };
        }
        if (argv.includes("--on") && argv.includes("machine") && argv.includes("ls")) {
          return {
            stdout: JSON.stringify({
              machines: [
                { name: "mac-peer", id: "core-mac", state: "connected" },
                { name: "ec2-board", id: "core-ec2", state: "connected" },
              ],
            }),
            stderr: "",
          };
        }
        if (argv.includes("machine") && argv.includes("list")) {
          return {
            stdout: "reachable  ec2-board        ec2.remote                   base=/srv/rb\n",
            stderr: "",
          };
        }
        if (argv[0] === "ls") {
          return { stdout: JSON.stringify({ spaces: [] }), stderr: "" };
        }
        throw new Error(`unexpected exec: ${file} ${joined}`);
      },
    });
    await backend.initHost();
    const res = await backend.handle({ type: "machines" });

    assert.deepEqual(
      res.machines.map((m) => m.name),
      ["boe-fyq", "ec2-desk"],
    );
    assert.deepEqual(
      res.peers.map((m) => m.name),
      ["boe-fyq", "ec2-desk"],
    );
    assert.ok(res.targets.some((t) => t.name === null && t.boardName === "boe-fyq"));
    assert.ok(res.targets.some((t) => t.name === "mac-peer" && t.desktop === null && t.desktopReachable));
    assert.ok(res.targets.some((t) => t.name === "ec2-board" && t.remote_base === "/srv/rb"));
    assert.equal(res.error, null);
  });
});

describe("Remote host storage, atomic switching, identity pinning, and epoch safety", () => {
  it("parseStoredBoardHost safely handles legacy strings, objects, and corrupt values without throwing", () => {
    assert.deepEqual(parseStoredBoardHost(null), { host: null, hostId: null });
    assert.deepEqual(parseStoredBoardHost(""), { host: null, hostId: null });
    assert.deepEqual(parseStoredBoardHost("boe-fyq"), { host: "boe-fyq", hostId: null });
    assert.deepEqual(parseStoredBoardHost({ name: "boe-fyq", id: "core-1234" }), {
      host: "boe-fyq",
      hostId: "core-1234",
    });
    assert.deepEqual(parseStoredBoardHost({ name: "-evil", id: "core-1" }), {
      host: null,
      hostId: null,
    });
    assert.deepEqual(parseStoredBoardHost(42), { host: null, hostId: null });
    assert.deepEqual(parseStoredBoardHost(["bad"]), { host: null, hostId: null });
  });

  it("rolls back host state atomically when candidate probe or show fails", async () => {
    const ctx = createMockContext({ boardHost: { name: "boe-fyq", id: "core-boe" } });
    let failRemoteShow = true;
    const backend = createRoadboardBackend(ctx, {
      existsSync: () => true,
      async execFile(file, argv) {
        if (file === "hc" && argv.join(" ") === "machine ls --json") {
          return {
            stdout: JSON.stringify({
              machines: [
                { name: "boe-fyq", id: "core-boe", state: "connected" },
                { name: "ec2-fyq", id: "core-ec2", state: "connected" },
              ],
            }),
            stderr: "",
          };
        }
        if (argv.includes("show")) {
          if (failRemoteShow) {
            throw Object.assign(new Error("boom"), { stderr: "daemon unreachable", code: 1 });
          }
          return { stdout: makeShowJson(), stderr: "" };
        }
        throw new Error(`unexpected: ${file} ${argv.join(" ")}`);
      },
    });
    await backend.initHost();

    await assert.rejects(() => backend.handle({ type: "set-host", host: "ec2-fyq" }), /daemon unreachable/);
    assert.equal(backend.getState().host, "boe-fyq");
    assert.equal(backend.getState().hostId, "core-boe");
    assert.deepEqual(ctx.store.get("boardHost"), { name: "boe-fyq", id: "core-boe" });

    // Local switch failure also preserves previous remote host
    await assert.rejects(() => backend.handle({ type: "set-host", host: null }), /daemon unreachable/);
    assert.equal(backend.getState().host, "boe-fyq");
    assert.equal(backend.getState().hostId, "core-boe");

    // Successful switch commits and returns snapshot + host + hostId
    failRemoteShow = false;
    const switched = await backend.handle({ type: "set-host", host: "ec2-fyq" });
    assert.equal(switched.host, "ec2-fyq");
    assert.equal(switched.hostId, "core-ec2");
    assert.equal(switched.snapshot.host, "ec2-fyq");
    assert.equal(switched.snapshot.hostId, "core-ec2");
    assert.deepEqual(ctx.store.get("boardHost"), { name: "ec2-fyq", id: "core-ec2" });
  });

  it("pins legacy string host on show, refuses writes before pinning, and rejects identity mismatch", async () => {
    const ctx = createMockContext({ boardHost: "boe-fyq" });
    let peerId = "core-boe-v1";
    const backend = createRoadboardBackend(ctx, {
      existsSync: () => true,
      async execFile(file, argv) {
        if (file === "hc" && argv.join(" ") === "machine ls --json") {
          return {
            stdout: JSON.stringify({
              machines: [{ name: "boe-fyq", id: peerId, state: "connected" }],
            }),
            stderr: "",
          };
        }
        if (argv.includes("show")) return { stdout: makeShowJson(), stderr: "" };
        if (argv.includes("rename")) return { stdout: 'renamed: {"id":"r1","renamed":"ok"}', stderr: "" };
        throw new Error(`unexpected: ${file} ${argv.join(" ")}`);
      },
    });
    await backend.initHost();
    assert.equal(backend.getState().scope, "board:unverified:boe-fyq");

    // Write before show is rejected
    await assert.rejects(
      () => backend.handle({ type: "rename", id: "r1", title: "New" }),
      /请先刷新并确认看板主机 identity/,
    );

    // Show pins hostId and persists
    await backend.handle({ type: "load" });
    assert.equal(backend.getState().hostId, "core-boe-v1");
    assert.equal(backend.getState().scope, "board:core-boe-v1");
    assert.deepEqual(ctx.store.get("boardHost"), { name: "boe-fyq", id: "core-boe-v1" });

    // Write now succeeds
    await backend.handle({ type: "rename", id: "r1", title: "New" });

    // Peer identity changes -> rejected!
    peerId = "core-boe-HIJACKED";
    await assert.rejects(
      () => backend.handle({ type: "rename", id: "r1", title: "Bad" }),
      /identity 已变化/,
    );
  });

  it("does not mutate host globals when boardHost persistence fails", async () => {
    const ctx = createMockContext({ boardHost: { name: "boe-fyq", id: "core-boe" } });
    ctx.storage.local.set = async () => {
      throw new Error("storage unavailable");
    };
    const backend = createRoadboardBackend(ctx, {
      existsSync: () => true,
      async execFile(_file, argv) {
        const joined = argv.join(" ");
        if (joined === "machine ls --json") {
          return {
            stdout: JSON.stringify({
              machines: [
                { name: "boe-fyq", id: "core-boe", state: "connected" },
                { name: "ec2-fyq", id: "core-ec2", state: "connected" },
              ],
            }),
            stderr: "",
          };
        }
        if (argv.includes("show")) return { stdout: makeShowJson(), stderr: "" };
        throw new Error(`unexpected: ${joined}`);
      },
    });
    await backend.initHost();

    await assert.rejects(() => backend.handle({ type: "set-host", host: "ec2-fyq" }), /storage unavailable/);
    assert.equal(backend.getState().host, "boe-fyq");
    assert.equal(backend.getState().hostId, "core-boe");
    assert.deepEqual(ctx.store.get("boardHost"), { name: "boe-fyq", id: "core-boe" });
  });

  it("migrates unverified host-scoped links and view state when identity is pinned", async () => {
    const ctx = createMockContext({
      boardHost: "boe-fyq",
      sessionLinks: {
        "board:unverified:boe-fyq": { r1: [{ address: "t1" }] },
      },
      viewStates: {
        "board:unverified:boe-fyq": { filter: "all", selected: "r1" },
      },
    });
    const backend = createRoadboardBackend(ctx, {
      existsSync: () => true,
      async execFile(_file, argv) {
        if (argv.join(" ") === "machine ls --json") {
          return {
            stdout: JSON.stringify({
              machines: [{ name: "boe-fyq", id: "core-boe", state: "connected" }],
            }),
            stderr: "",
          };
        }
        if (argv.includes("show")) return { stdout: makeShowJson(), stderr: "" };
        throw new Error(`unexpected: ${argv.join(" ")}`);
      },
    });
    await backend.initHost();
    await backend.handle({ type: "load" });

    const links = await backend.handle({ type: "manual-load" });
    const ui = await backend.handle({ type: "ui-state-load" });
    assert.equal(links.links.r1[0].address, "t1");
    assert.equal(ui.state.filter, "all");
    assert.equal(ctx.store.get("sessionLinks")["board:unverified:boe-fyq"], undefined);
    assert.equal(ctx.store.get("viewStates")["board:unverified:boe-fyq"], undefined);
    assert.ok(ctx.store.get("sessionLinks")["board:core-boe"]);
    assert.ok(ctx.store.get("viewStates")["board:core-boe"]);
  });

  it("merges overlapping legacy links/views and serializes manual writes before pinning", async () => {
    const ctx = createMockContext({
      boardHost: "boe-fyq",
      sessionLinks: {
        "board:unverified:boe-fyq": {
          r1: [{ address: "t1", session: "hc:t1:10" }, { address: "t2" }],
        },
        "board:core-boe": {
          r1: [{ address: "t1" }],
          r3: [{ address: "t3" }],
        },
      },
      viewStates: {
        "board:unverified:boe-fyq": { filter: "all", selected: "legacy" },
        "board:core-boe": { selected: "r9" },
      },
    });
    const backend = createRoadboardBackend(ctx, {
      existsSync: () => true,
      async execFile(_file, argv) {
        if (argv.join(" ") === "machine ls --json") {
          return {
            stdout: JSON.stringify({
              machines: [{ name: "boe-fyq", id: "core-boe", state: "connected" }],
            }),
            stderr: "",
          };
        }
        if (argv.includes("show")) return { stdout: makeShowJson(), stderr: "" };
        throw new Error(`unexpected: ${argv.join(" ")}`);
      },
    });
    await backend.initHost();

    const manualSave = backend.handle({
      type: "manual-save",
      nodeKey: "r4",
      refs: [{ address: "t9" }],
    });
    const load = backend.handle({ type: "load" });
    await Promise.all([manualSave, load]);

    const links = await backend.handle({ type: "manual-load" });
    const ui = await backend.handle({ type: "ui-state-load" });
    assert.deepEqual(links.links.r1.map((ref) => ref.address), ["t1", "t2"]);
    assert.deepEqual(links.links.r3.map((ref) => ref.address), ["t3"]);
    assert.deepEqual(links.links.r4.map((ref) => ref.address), ["t9"]);
    assert.equal(ui.state.selected, "r9");
    assert.equal(ui.state.filter, "all");
    assert.equal(ctx.store.get("sessionLinks")["board:unverified:boe-fyq"], undefined);
    assert.equal(ctx.store.get("viewStates")["board:unverified:boe-fyq"], undefined);
  });

  it("migrates an unverified host scope when that host is selected directly", async () => {
    const ctx = createMockContext({
      sessionLinks: { "board:unverified:boe-fyq": { r1: [{ address: "t1" }] } },
      viewStates: { "board:unverified:boe-fyq": { selected: "r1" } },
    });
    const backend = createRoadboardBackend(ctx, {
      existsSync: () => true,
      async execFile(_file, argv) {
        if (argv.join(" ") === "machine ls --json") {
          return {
            stdout: JSON.stringify({
              machines: [{ name: "boe-fyq", id: "core-boe", state: "connected" }],
            }),
            stderr: "",
          };
        }
        if (argv.includes("show")) return { stdout: makeShowJson(), stderr: "" };
        throw new Error(`unexpected: ${argv.join(" ")}`);
      },
    });
    await backend.initHost();
    await backend.handle({ type: "set-host", host: "boe-fyq" });
    assert.ok(ctx.store.get("sessionLinks")["board:core-boe"]);
    assert.ok(ctx.store.get("viewStates")["board:core-boe"]);
    assert.equal(ctx.store.get("sessionLinks")["board:unverified:boe-fyq"], undefined);
  });

  it("trims configured roadboard path and rejects a local launch after a host switch during path discovery", async () => {
    const configuredPath = "/tmp/roadboard-bin";
    const ctx = createMockContext({}, {
      settings: {
        async get(key) {
          return key === "roadboardPath" ? `  ${configuredPath}  ` : "";
        },
      },
    });
    let roadboardExecuted = false;
    const backend = createRoadboardBackend(ctx, {
      existsSync: (path) => path === configuredPath,
      async execFile(file, argv) {
        if (file === configuredPath) {
          roadboardExecuted = true;
          return { stdout: makeShowJson(), stderr: "" };
        }
        if (file === "hc" && argv.join(" ") === "machine ls --json") {
          return {
            stdout: JSON.stringify({
              machines: [{ name: "boe-fyq", id: "core-boe", state: "connected" }],
            }),
            stderr: "",
          };
        }
        if (argv.includes("show")) return { stdout: makeShowJson(), stderr: "" };
        throw new Error(`unexpected: ${file} ${argv.join(" ")}`);
      },
    });
    await backend.initHost();
    await backend.handle({ type: "load" });
    assert.equal(roadboardExecuted, true);
  });

  it("checks host epoch immediately before local roadboard focus execution", async () => {
    let resolvePath;
    const ctx = createMockContext({}, {
      settings: {
        get(key) {
          if (key === "roadboardPath") {
            return new Promise((resolve) => {
              resolvePath = resolve;
            });
          }
          return Promise.resolve("");
        },
      },
    });
    const focusCalls = [];
    const backend = createRoadboardBackend(ctx, {
      existsSync: () => true,
      async execFile(file, argv) {
        focusCalls.push([file, argv.join(" ")]);
        if (file === "hc" && argv.join(" ") === "machine ls --json") {
          return {
            stdout: JSON.stringify({
              machines: [{ name: "boe-fyq", id: "core-boe", state: "connected" }],
            }),
            stderr: "",
          };
        }
        if (argv.includes("show")) return { stdout: makeShowJson(), stderr: "" };
        throw new Error(`unexpected: ${file} ${argv.join(" ")}`);
      },
    });
    await backend.initHost();

    const focus = backend.handle({ type: "focus", id: "r1" });
    await new Promise((resolve) => setImmediate(resolve));
    const switched = backend.handle({ type: "set-host", host: "boe-fyq" });
    await switched;
    resolvePath("  /tmp/roadboard-bin  ");
    await assert.rejects(focus, /看板主机已切换/);
    assert.ok(!focusCalls.some(([, command]) => command.includes("focus")));
  });

  it("runs remote hc peer commands through a PATH-resolving shell wrapper", async () => {
    const calls = [];
    const backend = createRoadboardBackend(
      createMockContext({ boardHost: { name: "boe", id: "core-boe" } }),
      {
        existsSync: () => true,
        async execFile(file, argv) {
          calls.push([file, argv]);
          const joined = argv.join(" ");
          if (argv.includes("--on") && argv.includes("machine") && argv.includes("list")) {
            return { stdout: "", stderr: "" };
          }
          if (joined === "machine ls --json") {
            return {
              stdout: JSON.stringify({ machines: [{ name: "boe", id: "core-boe", state: "connected" }] }),
              stderr: "",
            };
          }
          if (argv.includes("--on") && argv.includes("machine") && argv.includes("ls")) {
            assert.ok(argv.includes("sh"), "remote hc must use a shell");
            assert.ok(joined.includes("$HOME/.local/bin/hc"), "remote hc wrapper searches user bin");
            return {
              stdout: JSON.stringify({
                machines: [{ name: "remote-a", id: "core-remote", state: "connected" }],
              }),
              stderr: "",
            };
          }
          if (argv[0] === "show") return { stdout: makeShowJson(), stderr: "" };
          throw new Error(`unexpected: ${file} ${joined}`);
        },
      },
    );
    await backend.initHost();
    await backend.handle({ type: "machine-action", op: "status", machine: "remote-a" });
    assert.ok(calls.some(([, argv]) => argv.includes("--on") && argv.includes("machine")));
  });

  it("rejects stale load responses when host switches mid-flight", async () => {
    const ctx = createMockContext();
    let releaseFirstShow;
    let showCalls = 0;
    const backend = createRoadboardBackend(ctx, {
      existsSync: () => true,
      async execFile(file, argv) {
        if (file === "hc" && argv.join(" ") === "machine ls --json") {
          return {
            stdout: JSON.stringify({
              machines: [{ name: "boe-fyq", id: "core-boe", state: "connected" }],
            }),
            stderr: "",
          };
        }
        if (argv.includes("show")) {
          showCalls += 1;
          if (showCalls === 1) {
            await new Promise((r) => {
              releaseFirstShow = r;
            });
          }
          return { stdout: makeShowJson(), stderr: "" };
        }
        throw new Error(`unexpected: ${file} ${argv.join(" ")}`);
      },
    });
    await backend.initHost();
    const slowLoad = backend.handle({ type: "load" });
    const switched = await backend.handle({ type: "set-host", host: "boe-fyq" });
    assert.equal(switched.host, "boe-fyq");
    releaseFirstShow();
    await assert.rejects(() => slowLoad, /看板主机已切换/);
  });
});

describe("Session classification parity & Herdr CLI focus", () => {
  it("handles null status, normalizes needs_input/waiting, detects coordinators, filters bare shells, and prioritizes labels", () => {
    assert.equal(isBareShell("/bin/zsh"), true);
    assert.equal(isBareShell("-bash"), true);
    assert.equal(isBareShell("nushell"), true);
    assert.equal(isBareShell("claude"), false);

    assert.equal(hcStatusState({ status: null }), null);
    assert.equal(hcStatusState({ status: "needs_input" }), "blocked");
    assert.equal(hcStatusState({ status: { state: "waiting", app: "codex" } }), "blocked");
    assert.equal(hcAgentName({ status: { state: "running", app: "claude" }, foreground: { name: "zsh" } }), "claude");
    assert.equal(hcAgentName({ status: null, foreground: { name: "zsh" } }), null);
    assert.equal(hcAgentName({ status: "running", foreground: { name: "" } }), "agent");
    assert.equal(isCoordinator({ labels: { hp_role: "coordinator" }, name: "main" }), true);
    assert.equal(isCoordinator({ labels: {}, name: "hpc-nix-hm" }), true);
    assert.equal(
      projectSlugFrom({ labels: { hp_project: "roadboard" }, cwd: "/tmp/.herdr-projects/other" }, { name: "Space X" }),
      "roadboard",
    );
    assert.equal(
      projectSlugFrom({ labels: {}, cwd: "" }, { folder: "/root/.herdr-projects/nix-hm", name: "Ignore" }),
      "nix-hm",
    );
    assert.equal(projectSlugFrom({ labels: {}, cwd: "" }, { name: "My Cool Space" }), "my-cool-space");

    const classified = classifySessions({
      terminals: [
        {
          address: "t1",
          name: "hpc-nix",
          state: "live",
          status: { state: "needs_input", app: "claude" },
          labels: { hp_role: "coordinator", hp_project: "nix-hm", roadboard_node_id: "r1" },
          created_ms: 1001,
        },
        {
          address: "t2",
          name: "shell",
          state: "live",
          status: null,
          foreground: { name: "-zsh" },
          labels: {},
          created_ms: 1002,
        },
        {
          address: "boe/t3",
          name: "worker",
          state: "live",
          status: "waiting",
          agent: "codex",
          labels: { project: "roadboard" },
          created_ms: 1003,
        },
      ],
      appSpaces: [
        {
          id: "s1",
          name: "Work",
          tabs: [
            {
              id: "tab1",
              terminals: [
                { pane: "p1", terminal: "t1" },
                { pane: "p9", terminal: "t9", mod: "roadboard" },
              ],
            },
          ],
        },
      ],
      isRemoteBoard: false,
    });

    assert.equal(classified.length, 3);
    assert.ok(!classified.some((s) => s.address === "t9")); // ui.mod skipped
    const c1 = classified.find((s) => s.address === "t1");
    assert.equal(c1.kind, "coord");
    assert.equal(c1.status, "blocked");
    assert.equal(c1.projectSlug, "nix-hm");
    assert.equal(c1.roadboardNodeId, "r1");
    const c2 = classified.find((s) => s.address === "t2");
    assert.equal(c2.kind, "terminal");
    assert.equal(c2.programName, null);
  });

  it("on remote board translates routes, suppresses roadboardNodeId, drops unroutable sessions, and retains desktop/board addresses", () => {
    const routes = [
      { desktop: "boe", name: null, reachable: true, desktopReachable: true },
      { desktop: null, name: "mac", reachable: true, desktopReachable: true },
    ];
    const routed = classifySessions({
      terminals: [
        {
          address: "boe/t7",
          name: "remote-coord",
          state: "live",
          status: { state: "running", app: "claude" },
          labels: { roadboard_node_id: "r1" },
          created_ms: 555,
        },
        {
          address: "t2",
          name: "local-term",
          state: "live",
          status: null,
          labels: { roadboard_node_id: "r2" },
          created_ms: 666,
        },
        {
          address: "unrouted/t9",
          name: "orphan",
          state: "live",
          status: null,
          labels: {},
          created_ms: 777,
        },
      ],
      routes,
      isRemoteBoard: true,
    });

    assert.equal(routed.length, 2);
    const s1 = routed.find((s) => s.desktopAddress === "boe/t7");
    assert.equal(s1.address, "t7");
    assert.equal(s1.boardAddress, "t7");
    assert.equal(s1.session, "hc:t7:555");
    assert.equal(s1.desktopSession, "hc:boe/t7:555");
    assert.equal(s1.desktopMachine, "boe");
    assert.equal(s1.machine, null);
    assert.equal(s1.roadboardNodeId, null);

    const s2 = routed.find((s) => s.desktopAddress === "t2");
    assert.equal(s2.address, "mac/t2");
    assert.equal(s2.session, "hc:mac/t2:666");
    assert.equal(s2.roadboardNodeId, null);
  });

  it("discovers Herdr app binaries in exact order without legacy ~/.local/bin/herdr", () => {
    const candidates = findHerdrAppCandidates(
      { HERDR_APP_BIN: "/custom/herdr-app" },
      "/Users/alice",
    );
    assert.deepEqual(candidates, [
      "/custom/herdr-app",
      "/Users/alice/.local/bin/herdr-app",
      "/Users/alice/Applications/HerdrApp.app/Contents/MacOS/Herdr",
      "/Applications/HerdrApp.app/Contents/MacOS/Herdr",
      "/Applications/Herdr.app/Contents/MacOS/Herdr",
      "herdr-app",
    ]);
    assert.ok(!candidates.includes("/Users/alice/.local/bin/herdr"));
  });

  it("resolves focused Herdr status without guessing among split panes", () => {
    const spaces = [{
      id: "sp1", active: true, tabs: [
        { id: "tab1", active: true, terminals: [
          { pane: "p1", terminal: "t1" },
          { pane: "p2", terminal: "t2" },
        ] },
        { id: "tab2", active: false, terminals: [{ pane: "p3", terminal: "t3" }] },
      ],
    }];
    assert.deepEqual(focusedTerminalFromStatus(
      { space: "sp1", tab: "tab1", focused_pane: "p2" }, spaces,
    ), { address: "t2", pane: "p2" });
    assert.equal(focusedTerminalFromStatus(
      { space: "sp1", tab: "tab1", focused_pane: null }, spaces,
    ), null);
    assert.deepEqual(focusedTerminalFromStatus(
      { space: "sp1", tab: "tab2", focused_pane: null }, spaces,
    ), { address: "t3", pane: "p3" });
    assert.equal(focusedTerminalFromStatus(
      { space: "missing", tab: "tab1", focused_pane: "p2" }, spaces,
    ), null, "do not fall back to a different active space when explicit status is stale");
    assert.equal(focusedTerminalFromStatus(null, spaces), null);
  });

  it("builds real Herdr CLI focus args (no JSON positional) and rejects remote focus without desktopAddress", () => {
    const panePlan = buildFocusCommandPlan({ pane: "p12", address: "t7" }, { host: null });
    assert.deepEqual(panePlan.primary, ["do", "pane.focus", "--pane", "p12"]);
    assert.deepEqual(panePlan.terminalFallback.keep, [
      "do",
      "terminal.keep",
      "--terminal",
      "t7",
      "--place",
      "tab",
    ]);

    const termPlan = buildFocusCommandPlan({ address: "boe/t7" }, { host: null });
    assert.deepEqual(termPlan.primary, ["do", "pane.focus", "--terminal", "boe/t7"]);
    assert.deepEqual(termPlan.keepAndRetry.retry, ["do", "pane.focus", "--terminal", "boe/t7"]);

    assert.throws(
      () => buildFocusCommandPlan({ address: "t7", pane: "p1" }, { host: "boe-fyq" }),
      /desktopAddress/,
    );
    const remotePlan = buildFocusCommandPlan(
      { address: "t7", desktopAddress: "boe-fyq/t7" },
      { host: "boe-fyq" },
    );
    assert.deepEqual(remotePlan.primary, ["do", "pane.focus", "--terminal", "boe-fyq/t7"]);
  });

  it("historical focus validates positive integer handoffId and never runs roadboard focus on headless remote host", async () => {
    const calls = [];
    const ctx = createMockContext({ boardHost: { name: "boe-fyq", id: "core-boe" } });
    const backend = createRoadboardBackend(ctx, {
      existsSync: () => true,
      async execFile(file, argv) {
        calls.push([file, argv]);
        const joined = argv.join(" ");
        if (file === "hc" && joined === "machine ls --json") {
          return {
            stdout: JSON.stringify({
              machines: [{ name: "boe-fyq", id: "core-boe", state: "connected" }],
            }),
            stderr: "",
          };
        }
        if (file === "hc" && joined === "server status --json") {
          return { stdout: JSON.stringify({ core: { id: "core-mac" } }), stderr: "" };
        }
        if (argv.includes("--on") && argv.includes("machine") && argv.includes("ls")) {
          return { stdout: JSON.stringify({ machines: [] }), stderr: "" };
        }
        if (argv.includes("handoffs")) {
          return {
            stdout: JSON.stringify([
              { id: 5, pane_id: "t7", machine: null, session_id: "hc:t7:999" },
              { id: 6, pane_id: "t8", machine: "unrouted-box", session_id: "hc:unrouted-box/t8:111" },
            ]),
            stderr: "",
          };
        }
        if (file === "hc" && joined === "get boe-fyq/t7 --json") {
          return { stdout: JSON.stringify({ state: "live", created_ms: 999 }), stderr: "" };
        }
        if (argv[0] === "do" && argv[1] === "pane.focus") {
          return { stdout: '{"ok":true}', stderr: "" };
        }
        throw new Error(`unexpected: ${file} ${joined}`);
      },
    });
    await backend.initHost();

    await assert.rejects(() => backend.handle({ type: "focus", id: "r1", handoffId: 0 }), /handoffId/);
    await assert.rejects(() => backend.handle({ type: "focus", id: "r1", handoffId: -2 }), /handoffId/);
    await assert.rejects(() => backend.handle({ type: "focus", id: "r1", handoffId: 1.5 }), /handoffId/);

    // Routable remote handoff focuses locally after verifying created_ms
    const ok = await backend.handle({ type: "focus", id: "r1", handoffId: 5 });
    assert.equal(ok.desktopAddress, "boe-fyq/t7");
    assert.ok(!calls.some(([, a]) => a.includes("focus") && a.includes("--on")));

    // Unroutable remote handoff fails clearly without running remote focus
    await assert.rejects(
      () => backend.handle({ type: "focus", id: "r1", handoffId: 6 }),
      /没有可用的本机 Herdr 路由/,
    );
  });

  it("focus-session falls back to terminal.keep + pane.focus retry and sessions skips local --label on remote boards", async () => {
    const focusCalls = [];
    let focusAttempts = 0;
    const localBackend = createRoadboardBackend(createMockContext(), {
      existsSync: (p) => p.endsWith("/herdr-app"),
      async execFile(_file, argv) {
        focusCalls.push(argv);
        if (argv[0] === "do" && argv[1] === "pane.focus") {
          focusAttempts += 1;
          if (focusAttempts === 1) {
            throw Object.assign(new Error("missing tab"), { stderr: "terminal not in tab", code: 1 });
          }
          return { stdout: '{"ok":true}', stderr: "" };
        }
        if (argv[0] === "do" && argv[1] === "terminal.keep") {
          return { stdout: '{"ok":true}', stderr: "" };
        }
        throw new Error(`unexpected: ${argv.join(" ")}`);
      },
    });
    const res = await localBackend.handle({ type: "focus-session", address: "t7" });
    assert.equal(res.ok, true);
    assert.deepEqual(focusCalls, [
      ["do", "pane.focus", "--terminal", "t7"],
      ["do", "terminal.keep", "--terminal", "t7", "--place", "tab"],
      ["do", "pane.focus", "--terminal", "t7"],
    ]);

    const sessionCalls = [];
    const remoteCtx = createMockContext({ boardHost: { name: "boe", id: "core-boe" } });
    const remoteBackend = createRoadboardBackend(remoteCtx, {
      existsSync: () => true,
      async execFile(file, argv) {
        sessionCalls.push([file, argv]);
        const joined = argv.join(" ");
        if (file === "hc" && joined === "ls --json") {
          return {
            stdout: JSON.stringify({
              terminals: [
                { address: "boe/t1", state: "live", labels: { roadboard_node_id: "r1" }, created_ms: 10 },
              ],
            }),
            stderr: "",
          };
        }
        if (file === "hc" && joined === "get boe/t1 --json") {
          return {
            stdout: JSON.stringify({
              address: "boe/t1",
              created_ms: 222,
              labels: { roadboard_node_id: "r1" },
              name: "full-name",
            }),
            stderr: "",
          };
        }
        if (file === "hc" && joined === "machine ls --json") {
          return {
            stdout: JSON.stringify({ machines: [{ name: "boe", id: "core-boe", state: "connected" }] }),
            stderr: "",
          };
        }
        if (file === "hc" && joined === "server status --json") {
          return { stdout: JSON.stringify({ core: { id: "core-mac" } }), stderr: "" };
        }
        if (argv.includes("--on")) {
          return { stdout: JSON.stringify({ machines: [] }), stderr: "" };
        }
        if (argv[0] === "ls") return { stdout: JSON.stringify({ spaces: [] }), stderr: "" };
        throw new Error(`unexpected: ${file} ${joined}`);
      },
    });
    await remoteBackend.initHost();

    // Empty id "" does not throw; remote id "r1" does NOT query --label roadboard_node_id=r1
    const sEmpty = await remoteBackend.handle({ type: "sessions", id: "" });
    assert.equal(sEmpty.sessions.length, 1);
    assert.equal(sEmpty.sessions[0].session, "hc:t1:222");
    assert.equal(sEmpty.sessions[0].desktopSession, "hc:boe/t1:222");
    assert.ok(sessionCalls.some(([, argv]) => argv.join(" ") === "get boe/t1 --json"));
    const sWithId = await remoteBackend.handle({ type: "sessions", id: "r1" });
    assert.equal(sWithId.sessions[0].roadboardNodeId, null);
    assert.equal(sWithId.sessions[0].session, "hc:t1:222");
    assert.ok(!sessionCalls.some(([, a]) => a.includes("--label")));
  });
  it("enriches hc ls summaries with hc get metadata before classifying sessions", async () => {
    const calls = [];
    const backend = createRoadboardBackend(createMockContext(), {
      existsSync: () => false,
      async execFile(file, argv) {
        const joined = argv.join(" ");
        calls.push([file, joined]);
        if (file === "hc" && joined === "ls --json") {
          return {
            stdout: JSON.stringify({
              terminals: [{ address: "t1", state: "live", agent: "claude", name: "summary-name" }],
            }),
            stderr: "",
          };
        }
        if (file === "hc" && joined === "get t1 --json") {
          return {
            stdout: JSON.stringify({
              address: "t1",
              created_ms: 123456,
              labels: { roadboard_node_id: "r1", hp_role: "coordinator" },
              title: "full-title",
            }),
            stderr: "",
          };
        }
        if (file === "hc" && joined === "machine ls --json") {
          return { stdout: JSON.stringify({ machines: [] }), stderr: "" };
        }
        if (file === "herdr-app" && argv[0] === "ls") {
          return { stdout: JSON.stringify({ spaces: [] }), stderr: "" };
        }
        if (file === "herdr-app" && argv[0] === "status") {
          return { stdout: JSON.stringify({}), stderr: "" };
        }
        throw new Error(`unexpected: ${file} ${joined}`);
      },
    });

    const res = await backend.handle({ type: "sessions", id: "" });
    assert.equal(res.sessions.length, 1);
    assert.equal(res.sessions[0].session, "hc:t1:123456");
    assert.equal(res.sessions[0].desktopSession, "hc:t1:123456");
    assert.equal(res.sessions[0].roadboardNodeId, "r1");
    assert.equal(res.sessions[0].isCoord, true);
    assert.ok(calls.some(([, joined]) => joined === "get t1 --json"));
  });

  it("merges duplicate hc summaries and labels instead of letting sparse rows overwrite metadata", () => {
    const classified = classifySessions({
      terminals: [
        {
          address: "t1", state: "live", agent: "claude", name: "full-name",
          cwd: "/repo", labels: { hp_role: "coordinator", project: "p1" },
        },
        { address: "t1", state: "live", labels: { roadboard_node_id: "r7" } },
      ],
    });
    assert.equal(classified.length, 1);
    assert.equal(classified[0].session, null);
    assert.equal(classified[0].programName, "claude");
    assert.equal(classified[0].label, "full-name");
    assert.equal(classified[0].cwd, "/repo");
    assert.equal(classified[0].roadboardNodeId, "r7");
    assert.equal(classified[0].isCoord, true);
  });
});

describe("Attachments validation, private staging, and cleanup", () => {
  it("validates base64 strictly before truncation and enforces 20MB limit and safe basenames", () => {
    assert.equal(sanitizeAttachmentName("folder/sub/report.png"), "report.png");
    assert.throws(() => sanitizeAttachmentName(".."), /无效/);
    assert.throws(() => sanitizeAttachmentName("bad\x00name.png"), /无效/);

    const ok = decodeStrictBase64(Buffer.from("hello").toString("base64"));
    assert.equal(ok.toString("utf8"), "hello");
    assert.throws(() => decodeStrictBase64("not!valid!base64"), /base64 编码无效/);
    assert.throws(() => decodeStrictBase64("abc"), /base64 编码无效/);
    // Oversized raw string rejected before decoding
    const tooBig = "A".repeat(Math.ceil((MAX_ATTACH_BYTES + 3) / 3) * 4);
    assert.throws(() => decodeStrictBase64(tooBig), /20 MB/);

    assert.throws(() => verifyAttachmentsResult({ id: "r2", files: [] }, "r1"), /无法验证附件/);
    assert.throws(
      () => verifyAttachmentsResult({ id: "r1", files: [{ key: "k1", name: "a.png", size: -1 }] }, "r1"),
      /无法验证附件/,
    );
  });

  it("stages files in 0700 private dir with original filename, cleans up on both success and failure, and rejects remote uploads", async () => {
    const tempBase = await mkdtemp(join(tmpdir(), "rb-test-stage-"));
    try {
      let stagedDirSeen = null;
      let stagedPathSeen = null;
      let stagedDirMode = null;
      let failAdd = false;

      const ctx = createMockContext({}, { storagePath: tempBase });
      const backend = createRoadboardBackend(ctx, {
        existsSync: () => true,
        async execFile(file, argv) {
          if (argv[0] === "attachments" && argv.includes("--add")) {
            const p = argv[argv.indexOf("--add") + 1];
            stagedPathSeen = p;
            stagedDirSeen = dirname(p);
            stagedDirMode = statSync(stagedDirSeen).mode & 0o777;
            if (failAdd) {
              throw Object.assign(new Error("fail"), { stderr: "disk full", code: 1 });
            }
            return {
              stdout: JSON.stringify({ id: "r1", files: [{ key: "k1", name: "spec.png", size: 5 }] }),
              stderr: "",
            };
          }
          if (argv[0] === "show") return { stdout: makeShowJson(), stderr: "" };
          throw new Error(`unexpected: ${file} ${argv.join(" ")}`);
        },
      });
      await backend.initHost();

      // >20 files rejected
      const tooMany = Array.from({ length: 21 }, (_, i) => ({
        name: `f${i}.txt`,
        data: Buffer.from("x").toString("base64"),
      }));
      await assert.rejects(
        () => backend.handle({ type: "attachments", id: "r1", files: tooMany }),
        /最多上传 20 个附件/,
      );

      // Success upload preserves original basename and cleans up stageDir
      const res = await backend.handle({
        type: "attachments",
        id: "r1",
        files: [{ name: "spec.png", data: Buffer.from("hello").toString("base64") }],
      });
      assert.equal(res.result.files[0].name, "spec.png");
      assert.ok(stagedPathSeen.endsWith("/spec.png"));
      assert.ok(stagedDirSeen.startsWith(tempBase));
      assert.equal(stagedDirMode, 0o700);
      assert.equal(existsSync(stagedDirSeen), false);

      // Failure upload ALSO cleans up stageDir
      failAdd = true;
      stagedDirSeen = null;
      await assert.rejects(
        () =>
          backend.handle({
            type: "attachments",
            id: "r1",
            files: [{ name: "fail.png", data: Buffer.from("hello").toString("base64") }],
          }),
        /disk full/,
      );
      assert.ok(stagedDirSeen);
      assert.equal(existsSync(stagedDirSeen), false);

      // Remote board rejects local files and paste
      const remoteCtx = createMockContext({ boardHost: { name: "boe", id: "core-boe" } });
      const remoteBackend = createRoadboardBackend(remoteCtx, { existsSync: () => true });
      await remoteBackend.initHost();
      await assert.rejects(
        () =>
          remoteBackend.handle({
            type: "attachments",
            id: "r1",
            files: [{ name: "a.png", data: Buffer.from("x").toString("base64") }],
          }),
        /远程看板的文件必须先在看板主机加入/,
      );
      await assert.rejects(
        () => remoteBackend.handle({ type: "attachments", id: "r1", paste: true }),
        /远程看板不能使用本机剪贴板图片/,
      );
    } finally {
      await rm(tempBase, { recursive: true, force: true });
    }
  });
});

describe("Links serde Action shapes & direct sources scoping", () => {
  it("builds exact links.rs Action payloads for save, detach, move, read, unlink, and watch", () => {
    const read = buildLinkPayload({
      op: "read",
      url: "https://bytedance.larkoffice.com/docx/abc",
      cursor: "om_123",
    });
    assert.deepEqual(read, {
      op: "read",
      url: "https://bytedance.larkoffice.com/docx/abc",
      cursor: "om_123",
    });

    const moveInbox = buildLinkPayload({ op: "move", id: "r5", parent: null });
    assert.deepEqual(moveInbox, { op: "move", id: "r5", parent: null });

    const moveDest = buildLinkPayload({
      op: "move",
      id: "r5",
      parent: { line: 12, title: "Group", chain: "Chain A", id: "r1" },
    });
    assert.deepEqual(moveDest, {
      op: "move",
      id: "r5",
      parent: { line: 12, title: "Group", chain: "Chain A", id: "r1" },
    });

    const detach = buildLinkPayload({ op: "detach", id: "r2", session: "hc:boe/t7:12345" });
    assert.deepEqual(detach, { op: "detach", id: "r2", session: "hc:boe/t7:12345" });

    const unlinkTask = buildLinkPayload({
      op: "unlink",
      target: "r2",
      url: "https://feishu.cn/docx/xyz",
    });
    assert.deepEqual(unlinkTask, { op: "unlink", target: "r2", url: "https://feishu.cn/docx/xyz" });

    const unlinkSession = buildLinkPayload({
      op: "unlink",
      target: "hc:t1:99",
      url: "https://feishu.cn/docx/xyz",
    });
    assert.equal(unlinkSession.target, "hc:t1:99");

    const watch = buildLinkPayload({
      op: "watch",
      url: "https://feishu.cn/docx/xyz",
      enabled: false,
    });
    assert.deepEqual(watch, { op: "watch", url: "https://feishu.cn/docx/xyz", enabled: false });

    const save = buildLinkPayload({
      op: "save",
      id: "r1",
      session: "hc:t3:900",
      sources: [{ url: "https://feishu.cn/docx/1", title: "Doc" }],
      inherit: true,
    });
    assert.equal(save.op, "save");
    assert.equal(save.id, "r1");
    assert.equal(save.sources.length, 1);
    assert.equal(save.inherit, true);

    assert.throws(() => buildLinkPayload({ op: "read", url: "http://insecure.example/x" }), /https/);
    assert.throws(() => buildLinkPayload({ op: "watch", url: "https://feishu.cn/x", enabled: "yes" }), /布尔值/);
    assert.throws(() => buildLinkPayload({ op: "bogus" }), /无效链接操作/);
  });

  it("scopes sources strictly to direct targets of requested node", async () => {
    const ctx = createMockContext();
    const backend = createRoadboardBackend(ctx, {
      existsSync: () => true,
      async execFile() {
        return {
          stdout: makeShowJson({
            links: {
              manual: {},
              sessions: { r1: ["hc:t1:10"], r2: ["hc:t1:11"] },
              sources: [
                { url: "https://feishu.cn/a", targets: ["r1"] },
                { url: "https://feishu.cn/b", targets: ["r2"] },
                { url: "https://feishu.cn/c", targets: ["hc:t1:10"] },
              ],
            },
          }),
          stderr: "",
        };
      },
    });
    const res = await backend.handle({ type: "sources", id: "r1" });
    assert.deepEqual(
      res.sources.map((s) => s.url),
      ["https://feishu.cn/a"],
    );
  });
});

describe("CLI argument safety (--flag=value and --) & validation", () => {
  it("handles leading hyphens safely across mutations, notes, and dispatch", () => {
    assert.deepEqual(
      buildMutationArgs("mark", { id: "r1", state: "Cancelled", expected: "Cancelled" }).args,
      ["set", "--expected=-", "--", "r1", "-"],
    );
    assert.deepEqual(
      buildMutationArgs("rename", { id: "r1", title: "--weird -title" }).args,
      ["rename", "--", "r1", "--weird -title"],
    );
    assert.deepEqual(
      buildMutationArgs("description", { id: "r1", body: "- bullet desc" }).args,
      ["desc", "--", "r1", "- bullet desc"],
    );
    assert.deepEqual(
      buildMutationArgs("comment", { id: "r1", body: "- comment line" }).args,
      ["comment", "--node=r1", "--", "- comment line"],
    );
    assert.deepEqual(
      buildMutationArgs("add", { id: "r1", title: "- child task", child: true }).args,
      ["add", "--child", "--", "r1", "- child task"],
    );
    assert.deepEqual(
      buildMutationArgs("add-chain", { title: "- chain", task: "- first" }).args,
      ["add-chain", "--task=- first", "--", "- chain"],
    );
    assert.deepEqual(
      buildMutationArgs("add-branch", {
        chain: "- chain",
        line: 0,
        expected: "- heading",
        title: "- branch task",
        after: true,
      }).args,
      ["add-after", "--chain=- chain", "--line=0", "--expected=- heading", "--", "- branch task"],
    );
    assert.deepEqual(
      buildNoteSaveArgs({ id: "r1", expected: "-rev", body: "---\n- bullet" }).args,
      ["note", "--expected=-rev", "--body=---\n- bullet", "--", "r1"],
    );
    assert.deepEqual(
      buildGroupNoteSaveArgs({
        chain: "- chain",
        line: 3,
        expected: "- group",
        body: "\n- first line\n\n",
      }).args,
      ["note", "--chain=- chain", "--line=3", "--expected=- group", "--body=\n- first line\n\n"],
      "group Markdown whitespace must not be trimmed",
    );
    assert.throws(
      () => buildGroupNoteSaveArgs({ chain: "c", line: 3, expected: "g", body: " \n\t " }),
      /note body 不能为空/,
    );
  });

  it("rejects invalid inputs (leading-hyphen project, bad mark expected, empty description, invalid line)", () => {
    assert.throws(() => buildMutationArgs("bind-project", { id: "r1", value: "-bad" }), /project slug/);
    assert.throws(() => buildMutationArgs("mark", { id: "r1", state: "Done", expected: "NotAState" }), /expected/);
    assert.throws(() => buildMutationArgs("description", { id: "r1", body: "   " }), /描述/);
    assert.throws(() => buildMutationArgs("comment", { id: "r1", body: "" }), /评论/);
    assert.throws(
      () => buildMutationArgs("add-branch", { chain: "c", line: -1, expected: "h", title: "t" }),
      /行号/,
    );
    assert.throws(
      () => buildMutationArgs("add-branch", { chain: "c", line: "3", expected: "h", title: "t" }),
      /行号/,
    );
  });

  it("handles whitespace machine in bind-cwd/where and returns clear error on empty bind-space", () => {
    assert.deepEqual(
      buildMutationArgs("bind-cwd", { id: "r1", value: "/tmp/repo", machine: "   " }).args,
      ["bind", "--", "r1", "/tmp/repo"],
    );
    assert.deepEqual(
      buildMutationArgs("where", { id: "r1", machine: "   " }).args,
      ["where", "--", "r1"],
    );
    assert.deepEqual(
      buildMutationArgs("where", { id: "r1", machine: "boe-fyq" }).args,
      ["where", "--machine=boe-fyq", "--", "r1"],
    );
    assert.deepEqual(
      buildMutationArgs("where", { id: "r1", machine: "" }).args,
      ["where", "--machine=", "--", "r1"],
    );
    assert.deepEqual(
      buildMutationArgs("where", { id: "r1", machine: null }).args,
      ["where", "--", "r1"],
    );
    assert.deepEqual(
      buildMutationArgs("where", { id: "r1" }).args,
      ["where", "--", "r1"],
    );
    assert.throws(
      () => buildMutationArgs("bind-space", { id: "r1", value: "   " }),
      /bind-space 尚不支持通过 CLI 清空 workspace 绑定/,
    );
    assert.deepEqual(
      buildMutationArgs("bind-space", { id: "r1", value: "ws-1" }).args,
      ["bind-space", "--", "r1", "ws-1"],
    );
  });
});

describe("note-read, note-save, group-note-save, and strict mutate() verification", () => {
  it("returns empty draft for unnumbered group note-read without invoking CLI", async () => {
    let called = 0;
    const backend = createRoadboardBackend(createMockContext(), {
      existsSync: () => true,
      async execFile() {
        called += 1;
        return { stdout: "", stderr: "" };
      },
    });
    const res = await backend.handle({
      type: "note-read",
      chain: "Chain A",
      line: 4,
      expected: "Group Heading",
    });
    assert.equal(called, 0);
    assert.deepEqual(res.note, {
      id: null,
      body: "",
      content: "",
      revision: null,
      exists: false,
      isNewGroup: true,
    });
  });

  it("verifies note/set responses strictly and rejects non-JSON mutation stdout", async () => {
    assert.throws(() => verifyNoteResult({ id: "r2", revision: "rev1", body: "hi" }, "r1"));
    assert.throws(() => verifyMarkResult({ id: "r1", mark: " " }, "r1", "x"));

    const backend = createRoadboardBackend(createMockContext(), {
      existsSync: () => true,
      async execFile(_file, argv) {
        if (argv[0] === "rename") return { stdout: "plain non-json text", stderr: "" };
        if (argv[0] === "note") {
          return { stdout: JSON.stringify({ id: "r9", revision: "rev-9", body: "saved" }), stderr: "" };
        }
        if (argv[0] === "show") return { stdout: makeShowJson(), stderr: "" };
        throw new Error(`unexpected ${argv.join(" ")}`);
      },
    });

    await assert.rejects(
      () => backend.handle({ type: "rename", id: "r1", title: "Hello" }),
      /无效响应/,
    );

    const saved = await backend.handle({
      type: "group-note-save",
      chain: "Chain A",
      line: 2,
      expected: "Group",
      body: "saved",
    });
    assert.equal(saved.result.id, "r9");
    assert.equal(saved.result.revision, "rev-9");
  });
});

describe("projects, dispatch verification, and post-delivery readSources", () => {
  it("projects enforces array schemas, machine equality, and filters unsupported agents", async () => {
    let payload = { projects: [{ slug: "nix-hm" }], agents: ["claude", "bogus"], machine: "boe" };
    const backend = createRoadboardBackend(createMockContext(), {
      existsSync: () => true,
      async execFile() {
        return { stdout: JSON.stringify(payload), stderr: "" };
      },
    });

    const ok = await backend.handle({ type: "projects", machine: "boe" });
    assert.deepEqual(ok.agents, ["claude"]);
    assert.equal(ok.machine, "boe");

    payload = { projects: [{ slug: "nix-hm" }], agents: ["claude"], machine: "other" };
    await assert.rejects(() => backend.handle({ type: "projects", machine: "boe" }), /不一致/);

    payload = { projects: [{ slug: "nix-hm" }], agents: ["unsupported"], machine: "boe" };
    await assert.rejects(() => backend.handle({ type: "projects", machine: "boe" }), /没有受支持的 agent/);
  });

  it("validates dispatch readSources URLs, cursors, and list size", () => {
    const base = { id: "r1" };
    assert.throws(
      () => buildDispatchArgs({ ...base, readSources: [{ url: "http://example.com" }] }, "handoff"),
      /https/,
    );
    assert.throws(
      () => buildDispatchArgs({ ...base, readSources: [{ url: "https://example.com", cursor: 42 }] }, "handoff"),
      /cursor/,
    );
    assert.throws(
      () => buildDispatchArgs({ ...base, readSources: [{ url: "https://example.com", cursor: "x".repeat(201) }] }, "handoff"),
      /cursor/,
    );
    assert.throws(
      () => buildDispatchArgs({ ...base, readSources: Array.from({ length: 51 }, () => ({ url: "https://example.com" })) }, "handoff"),
      /readSources/,
    );
    const built = buildDispatchArgs({
      ...base,
      readSources: [{ url: "https://example.com/a", cursor: "cursor-1" }],
    }, "handoff");
    assert.deepEqual(built.readSources, [{ url: "https://example.com/a", cursor: "cursor-1" }]);
  });

  it("dispatch rejects unsupported explicit agent, withoutFiles+attachments conflict, and marks readSources ONLY after confirmed delivery", async () => {
    assert.throws(
      () => buildDispatchArgs({ id: "r1", agent: "nonexistent" }, "handoff"),
      /不支持的 agent/,
    );
    assert.throws(
      () => buildDispatchArgs({ id: "r1", withoutFiles: true, attachments: ["k1"] }, "handoff"),
      /withoutFiles 与 attachments 冲突/,
    );

    // Exact same note text passed to preview and handoff
    const noteText = "- keep hyphen\nline 2";
    const p = buildDispatchArgs({ id: "r1", coordinator: true, note: noteText }, "preview");
    const h = buildDispatchArgs({ id: "r1", note: noteText, agent: "codex" }, "handoff");
    assert.ok(p.args.includes(`--note=${noteText}`));
    assert.ok(h.args.includes(`--note=${noteText}`));

    assert.throws(
      () =>
        verifyHandoffResult(
          { id: "r1", project: "other", machine: null, handed_off: true, pane_id: "t1", agent: "claude" },
          { id: "r1", projectSlug: "nix-hm", selectedMachine: null, agent: "claude", attachments: [], withoutFiles: false },
        ),
      /project/,
    );
    assert.throws(
      () => verifyRunResult({ spawned: false, id: "r1" }, { id: "r1", selectedMachine: null }),
      /direct run/,
    );

    const sequence = [];
    let failHandoff = true;
    const backend = createRoadboardBackend(createMockContext(), {
      existsSync: () => true,
      async execFile(_file, argv) {
        sequence.push(argv[0]);
        if (argv[0] === "handoff") {
          if (failHandoff) {
            return { stdout: JSON.stringify({ id: "r1", handed_off: false }), stderr: "" };
          }
          return {
            stdout: JSON.stringify({
              id: "r1",
              project: "nix-hm",
              machine: null,
              handed_off: true,
              pane_id: "t7",
              agent: "claude",
              attachments: ["k1"],
            }),
            stderr: "",
          };
        }
        if (argv[0] === "links") {
          const sent = JSON.parse(argv[2]);
          assert.equal(sent.op, "read");
          assert.equal(sent.url, "https://feishu.cn/docx/1");
          assert.equal(sent.cursor, "cur_1");
          return { stdout: JSON.stringify({ ok: true }), stderr: "" };
        }
        if (argv[0] === "show") return { stdout: makeShowJson(), stderr: "" };
        throw new Error(`unexpected: ${argv.join(" ")}`);
      },
    });

    // When handoff verification fails, readSources MUST NOT be called!
    await assert.rejects(
      () =>
        backend.handle({
          type: "handoff",
          id: "r1",
          project: "nix-hm",
          agent: "claude",
          attachments: ["k1"],
          readSources: [{ url: "https://feishu.cn/docx/1", cursor: "cur_1" }],
        }),
      /无法确认交接目标/,
    );
    assert.deepEqual(sequence, ["handoff"]);

    // When handoff succeeds, readSources IS called after handoff
    sequence.length = 0;
    failHandoff = false;
    const ok = await backend.handle({
      type: "handoff",
      id: "r1",
      project: "nix-hm",
      agent: "claude",
      attachments: ["k1"],
      readSources: [{ url: "https://feishu.cn/docx/1", cursor: "cur_1" }],
    });
    assert.equal(ok.result.pane_id, "t7");
    assert.deepEqual(sequence, ["handoff", "links", "show"]);
  });

  it("does not mark source replies read for an async direct run spawn", async () => {
    const sequence = [];
    const backend = createRoadboardBackend(createMockContext(), {
      existsSync: () => true,
      async execFile(_file, argv) {
        sequence.push(argv[0]);
        if (argv[0] === "run") {
          return { stdout: JSON.stringify({ spawned: true, id: "r1" }), stderr: "" };
        }
        if (argv[0] === "show") return { stdout: makeShowJson(), stderr: "" };
        if (argv[0] === "links") throw new Error("run must not confirm source reads");
        throw new Error(`unexpected: ${argv.join(" ")}`);
      },
    });

    const ok = await backend.handle({
      type: "run",
      id: "r1",
      machine: null,
      readSources: [{ url: "https://feishu.cn/docx/1", cursor: "cur_1" }],
    });
    assert.equal(ok.result.spawned, true);
    assert.deepEqual(sequence, ["run", "show"]);
  });
});

describe("machine-action status (read-only) vs provision vs legacy doctor", () => {
  it("runs read-only status without invoking machine doctor/provision, gates doctor on acknowledged:true", async () => {
    const seen = [];
    const backend = createRoadboardBackend(createMockContext(), {
      existsSync: () => true,
      async execFile(file, argv) {
        seen.push([file, argv]);
        if (argv[0] === "machine" && argv[1] === "list") {
          return { stdout: "reachable  boe-fyq  n36.boe  base=/home/fyq/.rb\n", stderr: "" };
        }
        if (file === "hc" && argv.join(" ") === "machine ls --json") {
          return {
            stdout: JSON.stringify({ machines: [{ name: "boe-fyq", id: "core-boe", state: "connected" }] }),
            stderr: "",
          };
        }
        if (argv[0] === "machine" && argv[1] === "provision") {
          return { stdout: 'provisioned: {"machine":"boe-fyq"}', stderr: "" };
        }
        throw new Error(`unexpected: ${file} ${argv.join(" ")}`);
      },
    });

    const st = await backend.handle({ type: "machine-action", op: "status", machine: "boe-fyq" });
    assert.equal(st.ok, true);
    assert.equal(st.op, "status");
    assert.equal(st.status.reachable, true);
    assert.ok(!seen.some(([, a]) => a[0] === "machine" && (a[1] === "doctor" || a[1] === "provision")));

    await assert.rejects(
      () => backend.handle({ type: "machine-action", op: "doctor", machine: "boe-fyq" }),
      /acknowledged: true/,
    );

    const legacyOk = await backend.handle({
      type: "machine-action",
      op: "doctor",
      machine: "boe-fyq",
      acknowledged: true,
    });
    assert.equal(legacyOk.op, "provision");

    const prov = await backend.handle({
      type: "machine-action",
      op: "provision",
      machine: "boe-fyq",
    });
    assert.equal(prov.op, "provision");
  });
});

describe("manual-load scoping, manual-save validation, and hard-delete pruning", () => {
  it("scopes manual-load to active board only, validates manual-save refs, and prunes orphaned links on hard delete", async () => {
    const ctx = createMockContext({
      sessionLinks: {
        "board:local": {
          r1: [{ address: "t1", label: "one" }],
          r2: [{ address: "t2", label: "child" }],
          r99: [{ address: "t99", label: "stale" }],
        },
        "board:core-other": {
          r1: [{ address: "other/t1", label: "other-board" }],
        },
      },
    });
    const backend = createRoadboardBackend(ctx, {
      existsSync: () => true,
      async execFile(_file, argv) {
        if (argv[0] === "delete") {
          return { stdout: 'deleted: {"id":"r1","hard":true}', stderr: "" };
        }
        if (argv[0] === "show") {
          // After hard deleting r1 (and its child r2), only r3 remains
          return {
            stdout: makeShowJson({
              tree: {
                title: "Roadmap",
                chains: [{ title: "Chain A", line: 1, children: [{ kind: "Task", id: "r3", text: "Survivor", mark: "Open", line: 2, children: [] }] }],
              },
            }),
            stderr: "",
          };
        }
        throw new Error(`unexpected ${argv.join(" ")}`);
      },
    });
    await backend.initHost();

    // manual-load returns ONLY board:local, NOT the outer multi-board map
    const loaded = await backend.handle({ type: "manual-load" });
    assert.ok(loaded.links.r1);
    assert.equal(loaded.links["board:local"], undefined);
    assert.equal(loaded.links["board:core-other"], undefined);

    // manual-save validates refs
    assert.throws(() => sanitizeManualRef(null));
    assert.throws(() => sanitizeManualRef({ label: "missing address/pane/session" }));
    await assert.rejects(
      () => backend.handle({ type: "manual-save", nodeKey: "r3", refs: "not-an-array" }),
      /无效 session 链接列表/,
    );

    const saved = await backend.handle({
      type: "manual-save",
      nodeKey: "r3",
      refs: [{ address: "t3", label: "keep", machine: null }],
    });
    assert.equal(saved.links.r3.length, 1);

    // Hard delete prunes deleted r1, child r2, and missing r99 while keeping r3 and other board untouched!
    const deleted = await backend.handle({ type: "delete", id: "r1", hard: true });
    assert.deepEqual(Object.keys(deleted.links), ["r3"]);
    assert.ok(ctx.store.get("sessionLinks")["board:core-other"].r1);
  });

  it("parseJson parses prefixed CLI JSON and rejects plain text", () => {
    assert.deepEqual(parseJson('bound: {"id":"r1","cwd":"/tmp"}'), { id: "r1", cwd: "/tmp" });
    assert.throws(() => parseJson("OFFLINE ec2 target base=(not provisioned) [disabled]"), /expected JSON/);
  });
});

describe("session reverse intake", () => {
  it("aggregates linked issues and both session-direct and issue-direct sources without leaking unrelated sources", () => {
    const session = "hc:boe/tabc123:1797320601017";
    const other = "hc:boe/tother:1797320601018";
    const data = {
      tree: {
        chains: [{
          kind: "Chain", title: "Inbox", line: 0, children: [
            { id: "r10", kind: "Task", line: 1, text: "First issue", mark: "Started", children: [
              { id: "r11", kind: "Task", line: 2, text: "Child issue", mark: "Open", children: [] },
            ] },
          ],
        }],
      },
      links: {
        sessions: { r10: [session], r99: [session], r11: [other] },
        sources: [
          { url: "https://example.com/session", targets: [session] },
          { url: "https://example.com/issue", targets: ["r10"] },
          { url: "https://example.com/both", targets: ["r10", "r11"] },
          { url: "https://example.com/unrelated", targets: ["r11", other] },
        ],
      },
    };
    const board = sessionBoardFromSnapshot(data, session);
    assert.deepEqual(board.linkedIds, ["r10"]);
    assert.equal(board.tasks.length, 1);
    assert.deepEqual(board.tasks[0], {
      id: "r10", kind: "Task", mark: "Started", text: "First issue", line: 1,
      chain: "Inbox", path: "Inbox › First issue",
    });
    assert.deepEqual(board.sources.map((s) => s.url), [
      "https://example.com/session",
      "https://example.com/issue",
      "https://example.com/both",
    ]);
    assert.throws(() => sessionBoardFromSnapshot(data, "not-a-session"), /无效 session/);
  });
});
