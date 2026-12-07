import type { SortMode, TreeNode } from "./types";

/** Name order: ignoring case and accents, with numbers in number order
 *  ("sw2" before "sw10"). */
const collator = new Intl.Collator(undefined, { sensitivity: "base", numeric: true });
export const byName = (a: TreeNode, b: TreeNode) => collator.compare(a.name, b.name) || a.id.localeCompare(b.id);

/** How a folder orders its children; folders saved before sort modes
 *  existed have none, which means by name. */
export const sortOf = (n: TreeNode | null | undefined, rootSort: SortMode): SortMode =>
  n == null ? rootSort : n.type === "folder" ? (n.sort ?? "name") : "name";

/** One level of siblings in display order: folders, then connections, each
 *  by name or kept in the given (custom) order. */
export function sortSiblings(nodes: TreeNode[], mode: SortMode): TreeNode[] {
  const folders = nodes.filter((n) => n.type === "folder");
  const conns = nodes.filter((n) => n.type !== "folder");
  if (mode === "name") {
    folders.sort(byName);
    conns.sort(byName);
  }
  return [...folders, ...conns];
}

/** The whole tree in display order; `nodes` holds the custom order. */
export function sortTree(nodes: TreeNode[], rootSort: SortMode): TreeNode[] {
  return sortSiblings(nodes, rootSort).map((n) =>
    n.type === "folder" ? { ...n, children: sortTree(n.children, n.sort ?? "name") } : n,
  );
}

/**
 * Whether a drop is worth offering. In a name-sorted folder the position
 * means nothing, so rearranging what is already there is refused; moving
 * something in from elsewhere is fine (it lands by name). Connections can't
 * hold anything.
 */
export function canDrop(
  target: TreeNode | null,
  targetSort: SortMode,
  dragged: { parentId: string | null }[],
): boolean {
  if (target?.type === "connection") return false;
  if (targetSort === "custom") return true;
  const targetId = target?.id ?? null;
  return dragged.some((d) => d.parentId !== targetId);
}

/** Move `id` to `index` among `parentId`'s children (null = top level),
 *  counted in display order, in a tree that holds the custom order. A
 *  name-sorted target just gets it at the end. Returns a new tree. */
export function moveNode(
  tree: TreeNode[],
  rootSort: SortMode,
  id: string,
  parentId: string | null,
  index: number,
): TreeNode[] {
  const hit: { node?: TreeNode; from?: string | null } = {};
  const without = (nodes: TreeNode[], parent: string | null): TreeNode[] =>
    nodes.flatMap((n): TreeNode[] => {
      if (n.id === id) {
        hit.node = n;
        hit.from = parent;
        return [];
      }
      return n.type === "folder" ? [{ ...n, children: without(n.children, n.id) }] : [n];
    });
  const rest = without(tree, null);
  const node = hit.node;
  if (!node) return tree;
  const place = (siblings: TreeNode[], mode: SortMode): TreeNode[] => {
    if (mode === "name") return [...siblings, node];
    // The index is in display order and still counts the dragged row when it
    // moves down within its own folder.
    const shown = sortSiblings(siblings, mode);
    const before = hit.from === parentId ? countBefore(tree, id, parentId, mode) : null;
    const at = Math.min(before !== null && before < index ? index - 1 : index, shown.length);
    // Keep folders ahead of connections whatever the index says.
    const nFolders = shown.filter((n) => n.type === "folder").length;
    const clamped = node.type === "folder" ? Math.min(at, nFolders) : Math.max(at, nFolders);
    return [...shown.slice(0, clamped), node, ...shown.slice(clamped)];
  };
  if (parentId === null) return place(rest, rootSort);
  const into = (nodes: TreeNode[]): TreeNode[] =>
    nodes.map((n) =>
      n.type !== "folder" ? n : n.id === parentId ? { ...n, children: place(n.children, n.sort ?? "name") } : { ...n, children: into(n.children) },
    );
  return into(rest);
}

/** Where `id` shows among `parentId`'s children in `tree`. */
function countBefore(tree: TreeNode[], id: string, parentId: string | null, mode: SortMode): number {
  const kids = parentId === null ? tree : findFolder(tree, parentId)?.children ?? [];
  return sortSiblings(kids, mode).findIndex((n) => n.id === id);
}

function findFolder(nodes: TreeNode[], id: string): (TreeNode & { type: "folder" }) | null {
  for (const n of nodes) {
    if (n.type !== "folder") continue;
    if (n.id === id) return n;
    const hit = findFolder(n.children, id);
    if (hit) return hit;
  }
  return null;
}
