import {
  createContext,
  useContext,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type KeyboardEvent,
  type MouseEvent as ReactMouseEvent,
} from "react";
import { createPortal } from "react-dom";
import { Tree, type NodeApi, type NodeRendererProps, type TreeApi } from "react-arborist";
import {
  ArrowDownAZ,
  Check,
  ChevronDown,
  ChevronRight,
  ChevronsDownUp,
  ChevronsUpDown,
  Copy,
  FileInput,
  Folder,
  FolderOpen,
  FolderPlus,
  GripVertical,
  KeyRound,
  ListOrdered,
  Pencil,
  Play,
  Plus,
  Search,
  TextCursorInput,
  Settings2,
  Trash2,
} from "lucide-react";
import type { ChangeKind, ConnectionNode, PendingChange, SortMode, TreeNode } from "../types";
import { canDrop, sortOf } from "../treeSort";
import { ContextMenu, type MenuItem } from "./ContextMenu";
import { ConfirmDialog } from "./Dialog";
import { ChangeGlyph, KindIcon, Undo2, changeLabel } from "./icons";

/** Tree edits; the App owns the connection editor dialog. */
export interface TreeActions {
  newConnection(folderId: string | null): void;
  /** Edit one connection, or several together. */
  editConnection(ids: string[]): void;
  /** Save a password for a connection without logging in first. */
  setPassword(id: string, name: string): void;
  /** Open an SFTP file browser on an SSH connection. */
  openFiles(id: string): void;
  folderSettings(id: string, parentId: string | null): void;
  createFolder(parentId: string | null, name: string): Promise<string>;
  rename(id: string, name: string): Promise<void>;
  remove(id: string): Promise<void>;
  duplicate(id: string): Promise<string>;
  importConnections(): void;
}

interface Props {
  tree: TreeNode[];
  actions: TreeActions;
  onOpen(conn: ConnectionNode): void;
  /** Select and focus this connection (e.g. after saving it). */
  focusRequest?: { id: string; ids?: string[]; n: number } | null;
  onAck(id: string): void;
  onAckAll(): void;
  onRevert(opId: string): void;
  onMove(id: string, parentId: string | null, index: number): void;
  /** How the top level is ordered; folders carry their own `sort`. */
  rootSort: SortMode;
  /** Change how a folder (null = the top level) orders its children. */
  onSort(folderId: string | null, mode: SortMode): void;
  /** Collapsed folders, remembered between runs. */
  closedFolders: string[];
  onClosedFolders(ids: string[]): void;
}

function folderIds(nodes: TreeNode[]): string[] {
  return nodes.flatMap((n) => (n.type === "folder" ? [n.id, ...folderIds(n.children)] : []));
}

/** Folder a node lives in (null = top level). */
const parentIdOf = (n: NodeApi<TreeNode>) => (n.level > 0 && n.parent ? n.parent.id : null);

/** How the folder a node lives in orders its children. */
const parentSortOf = (n: NodeApi<TreeNode>, rootSort: SortMode) =>
  sortOf(n.level > 0 && n.parent ? n.parent.data : null, rootSort);

const otherSort = (mode: SortMode): SortMode => (mode === "custom" ? "name" : "custom");

const sortLabel = (mode: SortMode, where: string) =>
  mode === "custom"
    ? `${where}: custom order (drag to rearrange). Click to sort by name.`
    : `${where}: sorted by name. Click to arrange by hand.`;

/** The icon that shows, and switches, how a folder orders its children. */
function SortButton({ mode, where, onSort }: { mode: SortMode; where: string; onSort(mode: SortMode): void }) {
  const label = sortLabel(mode, where);
  return (
    <button
      type="button"
      className={`tree-sort ${mode === "custom" ? "is-custom" : ""}`}
      title={label}
      aria-label={label}
      aria-pressed={mode === "custom"}
      draggable={false}
      // Keep the click from opening/closing the folder, selecting or dragging the row.
      onMouseDown={(e) => e.stopPropagation()}
      onDoubleClick={(e) => e.stopPropagation()}
      onClick={(e) => {
        e.stopPropagation();
        onSort(otherSort(mode));
      }}
    >
      {mode === "custom" ? <ListOrdered size={14} /> : <ArrowDownAZ size={14} />}
    </button>
  );
}

/** Show the whole address on hover, but only when it's cut off. */
function titleIfClipped(e: ReactMouseEvent<HTMLElement>, text: string) {
  const el = e.currentTarget;
  if (el.scrollWidth > el.clientWidth) el.title = text;
  else el.removeAttribute("title");
}

/** Whether a node's name (or a connection's address) contains the search text. */
function matchesSearch(d: TreeNode, term: string): boolean {
  const t = term.toLowerCase();
  return d.name.toLowerCase().includes(t) || (d.type === "connection" && d.endpoint.toLowerCase().includes(t));
}

function anyMatch(nodes: TreeNode[], term: string): boolean {
  return nodes.some((n) => matchesSearch(n, term) || (n.type === "folder" && anyMatch(n.children, term)));
}

function countBelow(node: TreeNode): number {
  return node.type === "folder" ? node.children.reduce((n, c) => n + 1 + countBelow(c), 0) : 0;
}

/** Count changed nodes below a folder (for the dot on collapsed folders). */
function changedBelow(node: TreeNode): number {
  if (node.type !== "folder") return 0;
  return node.children.reduce((n, c) => n + (c.change ? 1 : 0) + changedBelow(c), 0);
}

/** Keep only changed nodes and the folders that lead to them. */
function onlyChanged(nodes: TreeNode[]): TreeNode[] {
  return nodes.flatMap((n): TreeNode[] => {
    if (n.type === "folder") {
      const kids = onlyChanged(n.children);
      return n.change || kids.length ? [{ ...n, children: kids }] : [];
    }
    return n.change ? [n] : [];
  });
}

function collectChanges(nodes: TreeNode[], out: ChangeKind[] = []): ChangeKind[] {
  for (const n of nodes) {
    if (n.change) out.push(n.change.kind);
    if (n.type === "folder") collectChanges(n.children, out);
  }
  return out;
}

export function relativeTime(ms: number): string {
  const s = Math.round((Date.now() - ms) / 1000);
  if (s < 45) return "just now";
  const m = Math.round(s / 60);
  if (m < 60) return `${m} min ago`;
  const h = Math.round(m / 60);
  if (h < 24) return `${h} h ago`;
  return `${Math.round(h / 24)} days ago`;
}

function useSize<T extends HTMLElement>() {
  const ref = useRef<T>(null);
  const [size, setSize] = useState({ width: 0, height: 0 });
  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    const ro = new ResizeObserver(([e]) => setSize({ width: e.contentRect.width, height: e.contentRect.height }));
    ro.observe(el);
    return () => ro.disconnect();
  }, []);
  return [ref, size] as const;
}

interface HoverState {
  node: TreeNode;
  top: number;
  left: number;
  /** The row's own left edge, for placing the card on its left when the right is full. */
  rowLeft: number;
}

interface RowCtxValue {
  /** While dragging: the folder an item would land in; null = top level. */
  dropParent: string | null | undefined;
  showHover(node: TreeNode, el: HTMLElement): void;
  scheduleHide(): void;
  openMenu(x: number, y: number, node: NodeApi<TreeNode> | null): void;
  onOpen(conn: ConnectionNode): void;
  rootSort: SortMode;
  onSort(folderId: string | null, mode: SortMode): void;
}

const RowCtx = createContext<RowCtxValue>({
  dropParent: undefined,
  showHover: () => {},
  scheduleHide: () => {},
  openMenu: () => {},
  onOpen: () => {},
  rootSort: "name",
  onSort: () => {},
});

function RenameInput({ node }: { node: NodeApi<TreeNode> }) {
  return (
    <input
      className="tree-rename"
      defaultValue={node.data.name}
      aria-label="New name"
      autoFocus
      onFocus={(e) => e.currentTarget.select()}
      onClick={(e) => e.stopPropagation()}
      onDoubleClick={(e) => e.stopPropagation()}
      onBlur={(e) => node.submit(e.currentTarget.value)}
      onKeyDown={(e) => {
        e.stopPropagation();
        if (e.key === "Enter") node.submit(e.currentTarget.value);
        else if (e.key === "Escape") node.reset();
      }}
    />
  );
}

function Row({ node, style, dragHandle }: NodeRendererProps<TreeNode>) {
  const { showHover, scheduleHide, openMenu, onOpen, dropParent, rootSort, onSort } = useContext(RowCtx);
  const d = node.data;
  const change = d.change;
  const below = d.type === "folder" && !node.isOpen ? changedBelow(d) : 0;
  const dropInto = dropParent === d.id && !node.isDragging;
  const movable = parentSortOf(node, rootSort) === "custom";
  return (
    <div
      ref={dragHandle}
      style={d.tabColor ? ({ ...style, "--tab-color": d.tabColor } as CSSProperties) : style}
      className={`tree-row ${d.tabColor ? "has-tab-color" : ""} ${node.isSelected ? "is-selected" : ""} ${change ? `chg chg-${change.kind}` : ""} ${dropInto ? "is-drop-target" : ""}`}
      onMouseEnter={change ? (e) => showHover(d, e.currentTarget) : undefined}
      onMouseLeave={change ? scheduleHide : undefined}
      onClick={() => d.type === "folder" && !node.isEditing && node.toggle()}
      onDoubleClick={() => d.type === "connection" && !node.isEditing && onOpen(d)}
      onContextMenu={(e) => {
        e.preventDefault();
        e.stopPropagation();
        if (!node.isSelected) node.select();
        openMenu(e.clientX, e.clientY, node);
      }}
    >
      {d.type === "folder" ? (
        <>
          <span className="twisty">{node.isOpen ? <ChevronDown size={14} /> : <ChevronRight size={14} />}</span>
          {node.isOpen ? (
            <FolderOpen size={16} className="folder-icon" />
          ) : (
            <Folder size={16} className="folder-icon" />
          )}
        </>
      ) : (
        <>
          <span className="twisty" />
          <KindIcon kind={d.kind} />
        </>
      )}
      {node.isEditing ? <RenameInput node={node} /> : <span className="tree-name">{d.name}</span>}
      {d.type === "connection" && !node.isEditing && (
        <span className="tree-endpoint" onMouseEnter={(e) => titleIfClipped(e, d.endpoint)}>
          {d.endpoint}
        </span>
      )}
      {d.type === "folder" && !node.isEditing && (
        <SortButton mode={sortOf(d, rootSort)} where={d.name} onSort={(mode) => onSort(d.id, mode)} />
      )}
      {change && (
        <span className="chg-glyph" aria-label={changeLabel[change.kind]}>
          <ChangeGlyph kind={change.kind} />
        </span>
      )}
      {below > 0 && (
        <span className="chg-count" title={`${below} changed inside`}>
          {below}
        </span>
      )}
      {movable && !node.isEditing && (
        <span className="tree-grip" title="Drag to rearrange" aria-hidden>
          <GripVertical size={14} />
        </span>
      )}
    </div>
  );
}

export function ConnectionTree({
  tree,
  actions,
  onOpen,
  focusRequest,
  onAck,
  onAckAll,
  onRevert,
  onMove,
  rootSort,
  onSort,
  closedFolders,
  onClosedFolders,
}: Props) {
  /** Read once: the tree keeps its own open state after that. */
  const [initialOpen] = useState(() => Object.fromEntries(closedFolders.map((id) => [id, false])));
  const closed = useRef(new Set(closedFolders));
  const saveClosed = (next: Set<string>) => {
    // Forget folders that no longer exist.
    const live = new Set(folderIds(tree));
    closed.current = new Set([...next].filter((id) => live.has(id)));
    onClosedFolders([...closed.current]);
  };
  const [search, setSearch] = useState("");
  const [reviewing, setReviewing] = useState(false);
  const [hover, setHover] = useState<HoverState | null>(null);
  const [menu, setMenu] = useState<{ x: number; y: number; node: NodeApi<TreeNode> | null } | null>(null);
  const [confirmDelete, setConfirmDelete] = useState<TreeNode | null>(null);
  const [error, setError] = useState<string | null>(null);
  /** A just-created folder to put into rename mode once it appears. */
  const pendingRename = useRef<string | null>(null);
  const treeApi = useRef<TreeApi<TreeNode> | null>(null);
  const hideTimer = useRef<number | undefined>(undefined);
  const [boxRef, size] = useSize<HTMLDivElement>();

  useEffect(() => {
    const id = pendingRename.current;
    const node = id ? treeApi.current?.get(id) : null;
    if (!node) return;
    pendingRename.current = null;
    node.openParents();
    node.select();
    node.edit();
  }, [tree]);

  // Select and focus a connection on request, so Enter opens it.
  const handledFocus = useRef(0);
  useEffect(() => {
    if (!focusRequest || focusRequest.n === handledFocus.current) return;
    const t = treeApi.current;
    const node = t?.get(focusRequest.id);
    if (!t || !node) return; // not in the tree yet: try again when it changes
    handledFocus.current = focusRequest.n;
    node.openParents();
    if (focusRequest.ids && focusRequest.ids.length > 1)
      t.setSelection({ ids: focusRequest.ids, anchor: focusRequest.id, mostRecent: focusRequest.id });
    else t.select(focusRequest.id);
    t.scrollTo(focusRequest.id);
    // The editor dialog hands focus back to what had it when it closes; go after that.
    window.setTimeout(() => {
      t.focus(focusRequest.id);
      boxRef.current?.querySelector<HTMLElement>('[role="tree"]')?.focus({ preventScroll: true });
    }, 60);
  }, [focusRequest, tree, boxRef]);

  /** Connections in the selection, when the row clicked is part of it. */
  const selectedConnections = (n: NodeApi<TreeNode> | null | undefined): ConnectionNode[] => {
    const t = treeApi.current;
    if (!t || !n?.isSelected) return [];
    return t.selectedNodes.flatMap((s) => (s.data.type === "connection" ? [s.data] : []));
  };

  /** Where a dragged item would land, shown on that folder (or the whole
   *  tree for the top level). */
  const [dropParent, setDropParent] = useState<string | null | undefined>(undefined);
  const readDrop = () => {
    const t = treeApi.current;
    if (!t?.dragNode) return setDropParent(undefined);
    const d = t.dragDestinationParent;
    const id = !d || d.isRoot ? null : d.id;
    setDropParent((cur) => (cur === id ? cur : id));
  };
  // The tree works out the drop target in its own handler, which runs after
  // this one (and may finish a moment later), so read it just after.
  const trackDrop = () => {
    window.setTimeout(readDrop, 0);
    window.setTimeout(readDrop, 60);
  };
  useEffect(() => {
    if (dropParent === undefined) return;
    const end = () => setDropParent(undefined);
    window.addEventListener("dragend", end);
    window.addEventListener("drop", end);
    return () => {
      window.removeEventListener("dragend", end);
      window.removeEventListener("drop", end);
    };
  }, [dropParent]);

  const report = (p: Promise<unknown>) =>
    p.catch((e) => {
      setError(String(e));
      window.setTimeout(() => setError(null), 4000);
    });

  const newFolder = (parentId: string | null) =>
    report(
      actions.createFolder(parentId, "New folder").then((id) => {
        pendingRename.current = id;
      }),
    );

  const menuItems = (n: NodeApi<TreeNode> | null): MenuItem[] => {
    const sortItem = (folderId: string | null, mode: SortMode): MenuItem =>
      mode === "custom"
        ? { label: "Sort by name", icon: <ArrowDownAZ size={15} />, onSelect: () => onSort(folderId, "name") }
        : { label: "Arrange by hand", icon: <ListOrdered size={15} />, onSelect: () => onSort(folderId, "custom") };
    const create = (folderId: string | null): MenuItem[] => [
      { label: "New connection…", icon: <Plus size={15} />, onSelect: () => actions.newConnection(folderId) },
      { label: "New folder", icon: <FolderPlus size={15} />, onSelect: () => newFolder(folderId) },
    ];
    if (!n) {
      return [
        ...create(null),
        "separator",
        { label: "Import connections…", icon: <FileInput size={15} />, onSelect: actions.importConnections },
        "separator",
        sortItem(null, rootSort),
        {
          label: "Expand all",
          icon: <ChevronsUpDown size={15} />,
          onSelect: () => {
            treeApi.current?.openAll();
            saveClosed(new Set());
          },
        },
        {
          label: "Collapse all",
          icon: <ChevronsDownUp size={15} />,
          onSelect: () => {
            treeApi.current?.closeAll();
            saveClosed(new Set(folderIds(tree)));
          },
        },
      ];
    }
    const d = n.data;
    const picked = selectedConnections(n);
    if (picked.length > 1)
      return [
        {
          label: `Open ${picked.length} in tabs`,
          icon: <Play size={15} />,
          shortcut: "Enter",
          onSelect: () => picked.forEach(onOpen),
        },
        {
          label: `Edit ${picked.length} connections…`,
          icon: <Pencil size={15} />,
          onSelect: () => actions.editConnection(picked.map((c) => c.id)),
        },
      ];
    const rename: MenuItem = {
      label: "Rename",
      icon: <TextCursorInput size={15} />,
      shortcut: "F2",
      onSelect: () => n.edit(),
    };
    const del: MenuItem = {
      label: "Delete",
      icon: <Trash2 size={15} />,
      shortcut: "Del",
      danger: true,
      onSelect: () => setConfirmDelete(d),
    };
    if (d.type === "folder")
      return [
        ...create(d.id),
        "separator",
        {
          label: "Folder settings…",
          icon: <Settings2 size={15} />,
          onSelect: () => actions.folderSettings(d.id, parentIdOf(n)),
        },
        sortItem(d.id, sortOf(d, rootSort)),
        rename,
        del,
      ];
    return [
      { label: "Connect", icon: <Play size={15} />, shortcut: "Enter", onSelect: () => onOpen(d) },
      { label: "Edit…", icon: <Pencil size={15} />, onSelect: () => actions.editConnection([d.id]) },
      ...(d.kind === "ssh"
        ? [{ label: "Open file browser (SFTP)", icon: <FolderOpen size={15} />, onSelect: () => actions.openFiles(d.id) }]
        : []),
      ...(["ssh", "rdp", "vnc"].includes(d.kind)
        ? [{ label: "Saved password…", icon: <KeyRound size={15} />, onSelect: () => actions.setPassword(d.id, d.name) }]
        : []),
      rename,
      { label: "Duplicate", icon: <Copy size={15} />, onSelect: () => report(actions.duplicate(d.id)) },
      "separator",
      ...create(parentIdOf(n)),
      "separator",
      del,
    ];
  };

  // Enter connects (arborist would rename), F2 renames, Delete asks first.
  const onKeyDownCapture = (e: KeyboardEvent<HTMLElement>) => {
    // Keys that move the focused row (arrows, paging, type-ahead) show its ring.
    const typed = e.key.length === 1 && !e.ctrlKey && !e.metaKey && !e.altKey;
    if (typed || /^(Arrow|Page|Home$|End$)/.test(e.key)) e.currentTarget.dataset.keyNav = "";
    const t = treeApi.current;
    const n = t?.focusedNode;
    if (!t || !n || t.isEditing || (e.target as Element).closest("input")) return;
    if (e.key === "Enter") {
      const picked = selectedConnections(n);
      if (picked.length > 1) picked.forEach(onOpen);
      else if (n.data.type === "connection") onOpen(n.data);
      else n.toggle();
    } else if (e.key === "F2") n.edit();
    else if (e.key === "Delete") setConfirmDelete(n.data);
    else if (e.key === "ContextMenu" || (e.key === "F10" && e.shiftKey)) {
      n.select();
      // Wait a frame for the selection to render, then anchor under that row.
      requestAnimationFrame(() => {
        const r = t.listEl.current?.querySelector(".tree-row.is-selected")?.getBoundingClientRect();
        setMenu({ x: (r?.left ?? 0) + 24, y: r?.bottom ?? 0, node: n });
      });
    } else return;
    e.preventDefault();
    e.stopPropagation();
  };

  const changes = useMemo(() => collectChanges(tree), [tree]);
  const counts = useMemo(() => {
    const c = new Map<ChangeKind, number>();
    changes.forEach((k) => c.set(k, (c.get(k) ?? 0) + 1));
    return c;
  }, [changes]);
  const data = reviewing ? onlyChanged(tree) : tree;

  useEffect(() => {
    if (changes.length === 0) setReviewing(false);
  }, [changes.length]);

  const showHover = (node: TreeNode, el: HTMLElement) => {
    window.clearTimeout(hideTimer.current);
    const r = el.getBoundingClientRect();
    setHover({ node, top: r.top, left: r.right + 8, rowLeft: r.left });
  };
  const scheduleHide = () => {
    window.clearTimeout(hideTimer.current);
    hideTimer.current = window.setTimeout(() => setHover(null), 180);
  };

  const summary = (["added", "edited", "moved", "deleted", "restored", "reverted"] as ChangeKind[])
    .filter((k) => counts.get(k))
    .map((k) => (
      <span key={k} className={`sum sum-${k}`}>
        {counts.get(k)} {changeLabel[k].toLowerCase()}
      </span>
    ));

  return (
    <RowCtx.Provider
      value={{
        dropParent,
        showHover,
        scheduleHide,
        openMenu: (x, y, node) => setMenu({ x, y, node }),
        onOpen,
        rootSort,
        onSort,
      }}
    >
      <section className="tree-pane" aria-label="Connections">
        <div className="tree-search">
          <Search size={14} />
          <input
            value={search}
            onChange={(e) => setSearch(e.target.value)}
            placeholder="Search connections"
            aria-label="Search connections"
          />
          <SortButton mode={rootSort} where="Top level" onSort={(mode) => onSort(null, mode)} />
        </div>

        {changes.length > 0 && (
          <div className="change-bar" role="status">
            <div className="change-summary">{summary}</div>
            <div className="change-actions">
              <button className="btn-quiet" onClick={() => setReviewing((r) => !r)} aria-pressed={reviewing}>
                {reviewing ? "Show all" : "Review"}
              </button>
              <button className="btn-quiet" onClick={onAckAll}>
                <Check size={14} /> Acknowledge all
              </button>
            </div>
          </div>
        )}

        <div
          className={`tree-box ${dropParent === null ? "is-drop-root" : ""}`}
          ref={boxRef}
          onDragOver={trackDrop}
          onDragLeave={(e) => {
            if (!e.currentTarget.contains(e.relatedTarget as Node | null)) setDropParent(undefined);
          }}
          onDrop={() => setDropParent(undefined)}
          onDragEnd={() => setDropParent(undefined)}
          onKeyDownCapture={onKeyDownCapture}
          onMouseDownCapture={(e) => delete e.currentTarget.dataset.keyNav}
          onContextMenu={(e) => {
            // Rows handle their own menu; this is the empty space below them.
            e.preventDefault();
            setMenu({ x: e.clientX, y: e.clientY, node: null });
          }}
        >
          {size.height > 0 && (
            <Tree<TreeNode>
              ref={treeApi}
              data={data}
              width={size.width}
              height={size.height}
              rowHeight={28}
              indent={16}
              openByDefault
              initialOpenState={initialOpen}
              onToggle={(id) => {
                // Searching opens folders to show matches; that isn't a choice to remember.
                if (search) return;
                const next = new Set(closed.current);
                if (next.has(id)) next.delete(id);
                else next.add(id);
                saveClosed(next);
              }}
              searchTerm={search}
              searchMatch={(n: NodeApi<TreeNode>, term: string) => matchesSearch(n.data, term)}
              disableDrop={({ parentNode, dragNodes }) => {
                const target = parentNode.isRoot ? null : parentNode.data;
                return !canDrop(
                  target,
                  sortOf(target, rootSort),
                  dragNodes.map((n) => ({ parentId: parentIdOf(n) })),
                );
              }}
              onRename={({ id, name, node }) => {
                if (name.trim() && name.trim() !== node.data.name) report(actions.rename(id, name));
              }}
              onMove={({ dragIds, parentId, index }) => dragIds.forEach((id, i) => onMove(id, parentId, index + i))}
            >
              {Row}
            </Tree>
          )}
          {search && !anyMatch(data, search) && (
            <p className="tree-empty" role="status">
              No connections match “{search}”.
            </p>
          )}
        </div>

        {error && (
          <div className="tree-error" role="alert">
            {error}
          </div>
        )}

        {menu && (
          <ContextMenu
            x={menu.x}
            y={menu.y}
            label={menu.node ? `${menu.node.data.name} actions` : "Connections"}
            items={menuItems(menu.node)}
            onClose={() => setMenu(null)}
          />
        )}

        {confirmDelete && (
          <ConfirmDialog
            title={confirmDelete.type === "folder" ? "Delete folder" : "Delete connection"}
            message={
              confirmDelete.type === "folder" && countBelow(confirmDelete) > 0 ? (
                <>
                  Delete <b>{confirmDelete.name}</b> and the {countBelow(confirmDelete)} items inside it?
                </>
              ) : (
                <>
                  Delete <b>{confirmDelete.name}</b>?
                </>
              )
            }
            confirmLabel="Delete"
            danger
            onConfirm={() => actions.remove(confirmDelete.id)}
            onClose={() => setConfirmDelete(null)}
          />
        )}

        {hover?.node.change &&
          createPortal(
            <HoverCard
              node={hover.node}
              change={hover.node.change}
              top={hover.top}
              left={hover.left}
              rowLeft={hover.rowLeft}
              onEnter={() => window.clearTimeout(hideTimer.current)}
              onLeave={scheduleHide}
              onAck={() => {
                onAck(hover.node.id);
                setHover(null);
              }}
              onRevert={(opId) => {
                onRevert(opId);
                setHover(null);
              }}
            />,
            document.body,
          )}
      </section>
    </RowCtx.Provider>
  );
}

function HoverCard(props: {
  node: TreeNode;
  change: PendingChange;
  top: number;
  left: number;
  rowLeft: number;
  onEnter(): void;
  onLeave(): void;
  onAck(): void;
  onRevert(opId: string): void;
}) {
  const { node, change } = props;
  const ref = useRef<HTMLDivElement>(null);
  const [at, setAt] = useState({ top: props.top, left: props.left });
  // Keep the card inside the window: beside the row if there is room on the
  // right, else on its left, and slid up when it would run off the bottom.
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const margin = 8;
    const { width, height } = el.getBoundingClientRect();
    let left = props.left;
    if (left + width > window.innerWidth - margin) {
      const beside = props.rowLeft - 8 - width;
      left = beside >= margin ? beside : Math.max(margin, window.innerWidth - margin - width);
    }
    const top = Math.max(margin, Math.min(props.top, window.innerHeight - margin - height));
    setAt((cur) => (cur.top === top && cur.left === left ? cur : { top, left }));
  }, [props.top, props.left, props.rowLeft, change]);
  const revertLabel = (k: ChangeKind) => (k === "deleted" ? "Restore" : k === "reverted" ? "Undo revert" : "Revert");
  return (
    <div
      ref={ref}
      className={`hover-card hc-${change.kind}`}
      style={at}
      onMouseEnter={props.onEnter}
      onMouseLeave={props.onLeave}
      role="dialog"
      aria-label={`${changeLabel[change.kind]}: ${node.name}`}
    >
      <header>
        <span className={`hc-kind chg-${change.kind}`}>
          <ChangeGlyph kind={change.kind} /> {changeLabel[change.kind]}
        </span>
        <strong>{node.name}</strong>
      </header>
      <ol className="hc-entries">
        {change.entries.map((e) => (
          <li key={e.opId}>
            <div className="hc-meta">
              {changeLabel[e.kind]} on <b>{e.device}</b>, {relativeTime(e.at)}
            </div>
            {e.fields.length > 0 && (
              <table className="hc-diff">
                <tbody>
                  {e.fields.map((f) => (
                    <tr key={f.field}>
                      <th>{f.field}</th>
                      <td className="before">{f.before ?? "—"}</td>
                      <td className="after">{f.after ?? "—"}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            )}
            <button className="btn-small" onClick={() => props.onRevert(e.opId)}>
              <Undo2 size={13} /> {revertLabel(e.kind)}
            </button>
          </li>
        ))}
      </ol>
      <footer>
        <button className="btn-small btn-primary" onClick={props.onAck}>
          <Check size={13} /> Acknowledge
        </button>
      </footer>
    </div>
  );
}
