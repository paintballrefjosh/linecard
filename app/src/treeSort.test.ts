import assert from "node:assert/strict";
import { test } from "node:test";
import { canDrop, moveNode, sortOf, sortTree } from "./treeSort.ts";
import type { ConnectionNode, FolderNode, SortMode, TreeNode } from "./types.ts";

const conn = (name: string): ConnectionNode => ({
  type: "connection",
  id: name,
  name,
  kind: "ssh",
  endpoint: `${name}:22`,
});
const folder = (name: string, children: TreeNode[], sort?: SortMode): FolderNode => ({
  type: "folder",
  id: name,
  name,
  children,
  ...(sort ? { sort } : {}),
});

/** Names at the top level, or in the folder `id`. */
function names(nodes: TreeNode[], id?: string): string[] {
  if (id === undefined) return nodes.map((n) => n.name);
  for (const n of nodes) {
    if (n.type !== "folder") continue;
    if (n.id === id) return names(n.children);
    const hit = names(n.children, id);
    if (hit.length) return hit;
  }
  return [];
}

// Stored (custom) order is deliberately not alphabetical.
const tree = (sort?: SortMode): TreeNode[] => [
  conn("zulu"),
  folder("lab", [conn("sw10"), conn("Sw2"), folder("old", []), conn("sw1")], sort),
  folder("Core", []),
];

test("folders without a sort mode show by name, folders first", () => {
  const t = sortTree(tree(), "name");
  assert.deepEqual(names(t), ["Core", "lab", "zulu"]);
  assert.deepEqual(names(t, "lab"), ["old", "sw1", "Sw2", "sw10"]);
});

test("a custom folder keeps its own order, still folders first", () => {
  const t = sortTree(tree("custom"), "name");
  assert.deepEqual(names(t, "lab"), ["old", "sw10", "Sw2", "sw1"]);
  assert.deepEqual(names(sortTree(tree(), "custom")), ["lab", "Core", "zulu"]);
});

test("sortOf: missing means name; the top level has its own", () => {
  assert.equal(sortOf(folder("x", []), "custom"), "name");
  assert.equal(sortOf(folder("x", [], "custom"), "name"), "custom");
  assert.equal(sortOf(null, "custom"), "custom");
  assert.equal(sortOf(conn("x"), "custom"), "name");
});

test("rearranging inside a name-sorted folder is refused; moving in is not", () => {
  const lab = folder("lab", []);
  assert.equal(canDrop(lab, "name", [{ parentId: "lab" }]), false);
  assert.equal(canDrop(lab, "name", [{ parentId: null }]), true);
  assert.equal(canDrop(lab, "name", [{ parentId: "lab" }, { parentId: "core" }]), true);
  assert.equal(canDrop(lab, "custom", [{ parentId: "lab" }]), true);
  assert.equal(canDrop(null, "name", [{ parentId: null }]), false);
  assert.equal(canDrop(null, "custom", [{ parentId: null }]), true);
  assert.equal(canDrop(conn("x"), "custom", [{ parentId: null }]), false);
});

test("moving within a custom folder lands at the index shown", () => {
  // Shown: old, sw10, Sw2, sw1. Drag sw10 (row 1) below sw1: index 4
  // still counts the dragged row.
  let t = moveNode(tree("custom"), "name", "sw10", "lab", 4);
  assert.deepEqual(names(sortTree(t, "name"), "lab"), ["old", "Sw2", "sw1", "sw10"]);
  // Back to the top of the connections; a connection can't go above a folder.
  t = moveNode(t, "name", "sw10", "lab", 0);
  assert.deepEqual(names(sortTree(t, "name"), "lab"), ["old", "sw10", "Sw2", "sw1"]);
  // Something from elsewhere lands where it was dropped.
  t = moveNode(t, "name", "zulu", "lab", 2);
  assert.deepEqual(names(sortTree(t, "name"), "lab"), ["old", "sw10", "zulu", "Sw2", "sw1"]);
  assert.deepEqual(names(sortTree(t, "name")), ["Core", "lab"]);
});

test("moving into a name-sorted folder joins the end of its custom order", () => {
  const t = moveNode(tree(), "name", "zulu", "lab", 0);
  assert.deepEqual(names(sortTree(t, "name"), "lab"), ["old", "sw1", "Sw2", "sw10", "zulu"]);
  // The stored (custom) order was left as it was, with zulu at the end.
  assert.deepEqual(names(t, "lab"), ["sw10", "Sw2", "old", "sw1", "zulu"]);
});

test("moving something that isn't there changes nothing", () => {
  const t = tree();
  assert.equal(moveNode(t, "name", "nope", "lab", 0), t);
});
