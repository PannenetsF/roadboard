import test from "node:test";
import assert from "node:assert/strict";
import { createRequire } from "node:module";

const require = createRequire(import.meta.url);
const C = require("../core.js");

function snapshot() {
  return {
    path: "/tmp/roadmap.md",
    tree: {
      title: "Roadmap",
      chains: [
        {
          title: "Active topic", line: 1, children: [
            { id: "r1", kind: "Task", line: 2, text: "Parent", mark: "/", children: [
              { id: "r2", kind: "Task", line: 3, text: "Child", mark: " ", children: [] },
            ] },
            { kind: "Group", line: 4, text: "Unnumbered group", children: [
              { id: "r3", kind: "Task", line: 5, text: "Group task", mark: "!", children: [] },
            ] },
            { id: "r4", kind: "Task", line: 6, text: "Last top-level", mark: ">", children: [] },
          ],
        },
        {
          title: "Finished topic", line: 8, children: [
            { id: "r5", kind: "Task", line: 9, text: "Done", mark: "x", children: [] },
          ],
        },
      ],
    },
    links: { manual: {} },
  };
}

test("indexes recursive chains, rollups and completed topics", () => {
  const tree = C.indexRoadmap(snapshot());
  assert.equal(tree.allTasks.length, 5);
  assert.equal(tree.byId.get("r2").parentTaskId, "r1");
  assert.equal(tree.byId.get("r3").groupTitle, "Unnumbered group");
  assert.equal(tree.openChains.length, 1);
  assert.equal(tree.completedChains.length, 1);
  assert.equal(tree.byId.get("r1").rollup.nonCancelled, 2);
  assert.equal(tree.byId.get("r1").rollup.started, 1);
  assert.equal(tree.byId.get("r1").rollup.open, 1);
});

test("location keys survive missing ids and map to ancestor paths", () => {
  const tree = C.indexRoadmap(snapshot());
  const group = tree.root.children[0].children[1];
  const key = C.locationKey(tree, group);
  assert.equal(typeof key, "string");
  assert.equal(JSON.parse(key).at(-1), "Unnumbered group");
  const locations = new Map([...tree.byKey.values()].map(n => [C.locationKey(tree, n), n]));
  assert.equal(locations.get(key), group);
  assert.equal(C.locationKey(tree, tree.byId.get("r1")), "r1");
});

test("completed view and effective all-filter semantics remain separate", () => {
  const tree = C.indexRoadmap(snapshot());
  assert.equal(C.showsTask("Done", "hide-done"), false);
  assert.equal(C.showsTask("Done", "all"), true);
  assert.equal(C.showsTask("Cancelled", "hide-done"), true);
  assert.equal(C.showsBranch(tree.byId.get("r1"), "hide-done"), true);
  assert.deepEqual(C.LINEAR_STATUS_ORDER.slice(0, 5), ["Blocked", "Review", "Started", "Ready", "Open"]);
});

test("map layout retains first child for right-arrow expansion", () => {
  const tree = C.indexRoadmap(snapshot());
  const collapsed = new Set(["r1"]);
  const layout = C.buildMapLayout(tree.root, collapsed, "all", "");
  const parent = layout.boxes.find(b => b.node.id === "r1");
  assert.equal(parent.isCollapsed, true);
  assert.equal(parent.children.length, 0);
  assert.equal(parent.firstChild.id, "r2");
});

test("map insertion anchors after a task or inside an empty branch", () => {
  const tree = C.indexRoadmap(snapshot());
  const r1 = tree.byId.get("r1");
  const sibling = C.mapInsertion(r1, "task");
  assert.equal(sibling.targetId, "r1");
  assert.equal(sibling.afterKey, "r1");
  const child = C.mapInsertion(r1, "subtask");
  assert.equal(child.mode, "subtask");
  assert.equal(child.targetId, "r1");
  const empty = C.emptyBranch({ kind: "Group", children: [], chainTitle: "C", line: 4, text: "G" });
  assert.deepEqual(empty, { chain: "C", line: 4, expected: "G" });
});

test("session resolution checks identity and merges manual references once", () => {
  const tree = C.indexRoadmap(snapshot());
  const n = tree.byId.get("r1");
  const live = {
    byNodeId: new Map(),
    byAddress: new Map([["mac/t1", { address: "mac/t1", pane: "p1", session: "hc:mac/t1:10", online: true }]]),
    byPane: new Map(),
  };
  const manual = { r1: [
    { session: "hc:mac/t1:10", address: "mac/t1" },
    { session: "hc:mac/t1:10", address: "mac/t1" },
    { session: "hc:mac/t2:20", address: "mac/t2" },
  ] };
  const resolved = C.resolveTaskSessions(n, live, manual, []);
  assert.equal(resolved.length, 2);
  assert.equal(resolved[0].online, true);
  assert.equal(resolved[1].online, false);
  const wrongIdentity = C.resolveTaskSessions(n, live, { r1: [{ session: "hc:mac/t1:99", address: "mac/t1" }] }, []);
  assert.equal(wrongIdentity[0].online, false);
});

test("detailNotes removes only the Description section and respects fences", () => {
  if (typeof C.detailNotes !== "function") return;
  const body = [
    "## Context", "keep context",
    "## Description", "drop description", "```md", "## Not a heading", "```",
    "## Notes", "keep notes",
  ].join("\n");
  assert.equal(C.detailNotes(body), "## Context\nkeep context\n## Notes\nkeep notes");
  assert.equal(C.detailNotes("---\nproject: nix-hm\n---\n## Description\nsecret-ish\n## Notes\nok"), "## Notes\nok");
});

test("lastIdTaskInChain prefers the last direct top-level task", () => {
  if (typeof C.lastIdTaskInChain !== "function") return;
  const tree = C.indexRoadmap(snapshot());
  const chain = tree.root.children[0];
  assert.equal(C.lastIdTaskInChain(chain).id, "r4");
  const onlyNested = {
    children: [{ kind: "Group", children: [{ kind: "Task", id: "r9", children: [] }] }],
  };
  assert.equal(C.lastIdTaskInChain(onlyNested).id, "r9");
});
