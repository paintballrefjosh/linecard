// In-browser stand-in for the Rust backend, used by `npm run dev`.
// It demonstrates every highlight state and simulates a remote change.

import type { Backend, SessionHandle, SftpHandle } from "./api";
import type {
  ConnectionDraft,
  ConnectionNode,
  Device,
  FolderNode,
  LoggingSettings,
  PendingChange,
  RdpShare,
  SerialSettings,
  FolderSettings,
  LogonStep,
  PortForward,
  SyncConfig,
  TreeNode,
  ScriptFile,
  Snippet,
  SftpEntry,
} from "./types";
import { SCROLLBACK_DEFAULT, SCROLLBACK_MAX, SCROLLBACK_MIN } from "./types";
import { defaultRules, type HighlightProfile } from "./highlight";
import { inheritTabColors } from "./tabColor";
import { moveNode as moveInTree, sortTree } from "./treeSort";
import type { SortMode } from "./types";

const min = 60_000;
const now = () => Date.now();

function change(
  kind: PendingChange["kind"],
  device: string,
  agoMin: number,
  fields: PendingChange["entries"][0]["fields"] = [],
): PendingChange {
  return {
    kind,
    entries: [{ opId: `op-${Math.random().toString(36).slice(2, 9)}`, kind, device, at: now() - agoMin * min, fields }],
  };
}

function seed(): TreeNode[] {
  const conn = (
    id: string,
    name: string,
    kind: ConnectionNode["kind"],
    endpoint: string,
    extra: Partial<ConnectionNode> = {},
  ): ConnectionNode => ({
    type: "connection",
    id,
    name,
    kind,
    endpoint,
    ...extra,
  });
  const folder = (id: string, name: string, children: TreeNode[], extra: Partial<FolderNode> = {}): FolderNode => ({
    type: "folder",
    id,
    name,
    children,
    ...extra,
  });
  return [
    folder("dc1", "DC1 Fort Worth", [
      folder("dc1-spine", "Spine", [
        conn("spine01", "spine01", "ssh", "10.10.0.1:22", { tabColor: "#d64545" }),
        conn("spine02", "spine02", "ssh", "10.10.0.2:22", {
          tabColor: "#d64545",
          change: change("edited", "Desktop-Home", 4, [{ field: "host", before: "10.10.0.12", after: "10.10.0.2" }]),
        }),
      ]),
      folder("dc1-leaf", "Leaf", [
        conn("leaf01", "leaf01", "ssh", "10.10.1.1:22"),
        conn("leaf02", "leaf02", "ssh", "10.10.1.2:22"),
        conn("leaf03", "leaf03", "ssh", "10.10.1.3:22", { change: change("added", "Desktop-Home", 2) }),
      ]),
      folder("dc1-oob", "Out-of-band", [
        conn("cs1-p5", "cs1 port 5 · spine01 console", "telnet", "10.10.99.5:2005"),
        conn("cs1-p6", "cs1 port 6 · spine02 console", "telnet", "10.10.99.5:2006"),
        conn("usb-con", "USB console", "serial", "COM3 9600", {
          change: change("deleted", "Laptop-Win11", 11),
        }),
      ]),
    ]),
    folder("lab", "Lab", [
      conn("lab-jump", "jump-win", "rdp", "lab-jump.corp:3389", { tabColor: "#3fa35b" }),
      conn("lab-kvm", "kvm-switch", "vnc", "10.20.0.50:5900", {
        change: change("moved", "Laptop-Win11", 26, [{ field: "folder", before: "/DC1 Fort Worth", after: "/Lab" }]),
      }),
      conn("lab-r1", "r1", "telnet", "10.20.0.11:23", { tabColor: "#3fa35b" }),
    ]),
    conn("home-pi", "home-pi", "ssh", "192.168.1.20:22"),
  ];
}

function walk(nodes: TreeNode[], fn: (n: TreeNode, siblings: TreeNode[]) => boolean | void): boolean {
  for (const n of nodes) {
    if (fn(n, nodes)) return true;
    if (n.type === "folder" && walk(n.children, fn)) return true;
  }
  return false;
}

function find(nodes: TreeNode[], id: string): { node: TreeNode; siblings: TreeNode[] } | null {
  let hit: { node: TreeNode; siblings: TreeNode[] } | null = null;
  walk(nodes, (n, s) => {
    if (n.id === id) {
      hit = { node: n, siblings: s };
      return true;
    }
  });
  return hit;
}

export function mockBackend(): Backend {
  let tree = seed();
  let rootSort: SortMode = "name";
  const shares = new Map<string, RdpShare>();
  const listeners = new Set<() => void>();
  const emit = () => listeners.forEach((l) => l());

  // A remote device adds a connection shortly after launch.
  setTimeout(() => {
    const leaf = find(tree, "dc1-leaf");
    if (leaf?.node.type === "folder") {
      leaf.node.children.push({
        type: "connection",
        id: "leaf04",
        name: "leaf04",
        kind: "ssh",
        endpoint: "10.10.1.4:22",
        change: change("added", "Laptop-Win11", 0),
      });
      emit();
    }
  }, 12_000);

  const hl: { profiles: HighlightProfile[]; defaultId: string } = {
    profiles: [
      { id: "hl-general", name: "General", matchCase: false, rules: defaultRules },
      {
        id: "hl-cisco",
        name: "Cisco",
        matchCase: false,
        rules: [
          { text: "err-disabled", color: "red", regex: false },
          { text: "%[A-Z0-9_]+-[0-3]-[A-Z0-9_]+", color: "red", regex: true },
          { text: "%[A-Z0-9_]+-[4-5]-[A-Z0-9_]+", color: "amber", regex: true },
          { text: "(?:Gi|Te|Fa|Eth)\\d+(?:/\\d+)+", color: "blue", regex: true },
          ...defaultRules.slice(1),
        ],
      },
    ],
    defaultId: "hl-general",
  };
  const folderSettings = new Map<string, FolderSettings>();
  const ownTabColor = (n: TreeNode) => (n.type === "folder" ? folderSettings.get(n.id)?.tabColor : n.tabColor);
  /** The color `folderId` and those above it pass down, as the editors show it. */
  const inheritedTabColor = (folderId: string | null) => {
    type Found = { value: string; from: string } | null;
    const down = (nodes: TreeNode[], path: string, found: Found): Found | undefined => {
      for (const n of nodes) {
        if (n.type !== "folder") continue;
        const here = `${path}/${n.name}`;
        const value = ownTabColor(n);
        const next = value ? { value, from: here } : found;
        const hit = n.id === folderId ? next : down(n.children, here, next);
        if (hit !== undefined) return hit;
      }
      return undefined;
    };
    return down(tree, "", null) ?? null;
  };

  let syncConfig: SyncConfig | null = { transport: "relay", location: "https://relay.example.com" };
  const mockPhrase =
    "abandon ability able about above absent absorb abstract absurd abuse access accident account accuse achieve acid acoustic acquire across act action actor actress actual";
  let syncPhraseWords = mockPhrase;
  const syncListeners = new Set<() => void>();
  let linkHandler = false;
  let passwordSync = false;
  let cliPath = false;

  const devices: Device[] = [
    {
      id: "d1",
      name: "Workstation",
      os: "Windows 11",
      appVersion: "0.1.0",
      protocolVersion: 1,
      lastSeen: now(),
      transport: "relay",
      pendingOps: 0,
      isThisDevice: true,
    },
    {
      id: "d2",
      name: "Desktop-Home",
      os: "Windows 11",
      appVersion: "0.1.0",
      protocolVersion: 1,
      lastSeen: now() - 2 * min,
      transport: "relay",
      pendingOps: 0,
      isThisDevice: false,
    },
    {
      id: "d3",
      name: "Laptop-Win11",
      os: "Windows 11",
      appVersion: "0.0.9",
      protocolVersion: 1,
      lastSeen: now() - 9 * min,
      transport: "relay",
      pendingOps: 3,
      isThisDevice: false,
    },
    {
      id: "d4",
      name: "MacBook",
      os: "macOS 26",
      appVersion: "0.1.0",
      protocolVersion: 1,
      lastSeen: now() - 40 * 24 * 60 * min,
      transport: "git",
      pendingOps: 0,
      isThisDevice: false,
    },
  ];

  const clearChange = (id: string) => {
    const hit = find(tree, id);
    if (hit) delete hit.node.change;
  };

  /** Endpoints whose host key was saved this run (the mock's known_hosts). */
  const trustedHosts = new Set<string>();
  /** Used when the browser denies clipboard access (e.g. automated previews). */
  let memClipboard = "";
  const mockScripts: ScriptFile[] = [
    {
      name: "collect-versions",
      path: String.raw`C:\Users\you\AppData\Roaming\Linecard\scripts\collect-versions.py`,
      modifiedMs: Date.now() - 86_400_000,
    },
    {
      name: "broken-example",
      path: String.raw`C:\Users\you\AppData\Roaming\Linecard\scripts\broken-example.py`,
      modifiedMs: Date.now() - 5 * 86_400_000,
    },
  ];
  let logging: LoggingSettings = { enabled: false, folder: null, timestamps: false };
  let scrollback = SCROLLBACK_DEFAULT;
  /** login label -> saved-at, standing in for the OS keychain. */
  const savedPasswords = new Map<string, number>();
  // Named credentials (the demo's DC1 folders use NetOps admin).
  const credentials = new Map<string, { id: string; name: string; username: string; saved: boolean }>([
    ["cred-netops", { id: "cred-netops", name: "NetOps admin", username: "netadmin", saved: true }],
  ]);
  let snippets: Snippet[] = [
    { id: "s-1", name: "Show version", text: "show version", folder: null, order: 1, enter: true },
    { id: "s-2", name: "Interfaces", text: "show ip interface brief", folder: null, order: 2, enter: true },
  ];

  // Fields the tree nodes don't carry, as the Rust side stores them.
  const extra = new Map<
    string,
    {
      username: string | null;
      notes: string;
      serial: SerialSettings | null;
      jumpHost: string | null;
      log: boolean | null;
      highlight?: string | null;
      credential?: string | null;
      logonActions?: LogonStep[] | null;
      scrollback?: number | null;
      forwards?: PortForward[];
    }
  >();
  const newId = () => `m-${Math.random().toString(36).slice(2, 9)}`;
  const childrenOf = (parentId: string | null): TreeNode[] => {
    const hit = parentId ? find(tree, parentId) : null;
    return hit?.node.type === "folder" ? hit.node.children : tree;
  };
  const parentOf = (id: string): string | null => {
    let parent: string | null = null;
    walk(tree, (n) => {
      if (n.type === "folder" && n.children.some((c) => c.id === id)) {
        parent = n.id;
        return true;
      }
    });
    return parent;
  };
  const endpointOf = (d: ConnectionDraft) =>
    d.kind === "serial" && d.serial ? `${d.serial.port} ${d.serial.baud}` : `${d.host.trim()}:${d.port}`;

  return {
    appVersion: async () => "0.5.4-dev",
    // Connection nodes here hold their own color and folders' are in their
    // settings; what's handed out has the inherited ones filled in.
    // `tree` holds the custom order; what's handed out is sorted for display.
    getTree: async () => structuredClone(inheritTabColors(sortTree(tree, rootSort), ownTabColor)),
    getDevices: async () => devices,
    getSyncState: async () =>
      syncConfig
        ? {
            state: "synced",
            transport: syncConfig.transport === "folder" ? "shared folder" : "relay",
            at: now() - 3000,
          }
        : { state: "off" },
    getSyncConfig: async () => syncConfig,
    async syncSetup(transport, location, phrase) {
      if (!location.trim()) throw "enter a folder or relay address";
      if (phrase !== null && phrase.trim().split(/s+/).length !== 24) throw "that isn't a valid 24-word sync phrase";
      syncConfig = { transport, location };
      syncPhraseWords = phrase ?? mockPhrase;
      syncListeners.forEach((l) => l());
      return syncPhraseWords;
    },
    syncPhrase: async () => (syncConfig ? syncPhraseWords : null),
    syncNow: async () => {},
    async syncRotate() {
      syncPhraseWords = mockPhrase.split(" ").reverse().join(" ");
      syncListeners.forEach((l) => l());
      return syncPhraseWords;
    },
    async syncDisable() {
      syncConfig = null;
      syncListeners.forEach((l) => l());
    },
    getPasswordSync: async () => ({ available: !!syncConfig, enabled: passwordSync, exists: true, count: 2 }),
    async enablePasswordSync(p) {
      if (p.length < 8) throw "use at least 8 characters";
      passwordSync = true;
    },
    async disablePasswordSync() {
      passwordSync = false;
    },
    async openGfxSession(conn, _size, onEvent) {
      // A test pattern stands in for the remote screen.
      const [w, h] = [800, 500];
      setTimeout(() => {
        onEvent({ event: "connected", width: w, height: h, name: conn.name });
        const rgba = new Uint8ClampedArray(w * h * 4);
        for (let y = 0; y < h; y++)
          for (let x = 0; x < w; x++) {
            const o = (y * w + x) * 4;
            rgba.set([(x * 255) / w, (y * 255) / h, 160, 255], o);
          }
        onEvent({ event: "frame", x: 0, y: 0, width: w, height: h, rgba });
      }, 300);
      const noop = () => {};
      return { pointer: noop, wheel: noop, key: noop, text: noop, clipboard: noop, reply: noop, resize: noop, close: noop };
    },
    openUrl: async (url) => void window.open(url, "_blank", "noopener"),
    takeLaunch: async () => null,
    onLaunch: () => () => {},
    linkHandlerStatus: async () => linkHandler,
    async setLinkHandler(on) {
      linkHandler = on;
    },
    cliPathStatus: async () => ({ on: cliPath, manual: null }),
    async setCliPath(on) {
      cliPath = on;
    },
    onSyncChanged(cb) {
      syncListeners.add(cb);
      return () => syncListeners.delete(cb);
    },
    rdpShareSupported: async () => true,
    getRdpShare: async (id: string) => shares.get(id) ?? null,
    setRdpShare: async (id: string, share: RdpShare | null) => {
      if (share && share.path.trim()) shares.set(id, share);
      else shares.delete(id);
    },
    pickFolder: async () => "\\\\nas\\share\\Linecard",
    async ackChange(id) {
      const hit = find(tree, id);
      if (hit?.node.change?.kind === "deleted") hit.siblings.splice(hit.siblings.indexOf(hit.node), 1);
      else clearChange(id);
      emit();
    },
    async ackAll() {
      const doomed: string[] = [];
      walk(tree, (n) => {
        if (n.change?.kind === "deleted") doomed.push(n.id);
        delete n.change;
      });
      doomed.forEach((id) => {
        const hit = find(tree, id);
        hit?.siblings.splice(hit.siblings.indexOf(hit.node), 1);
      });
      emit();
    },
    async revert(opId) {
      walk(tree, (n, siblings) => {
        const entry = n.change?.entries.find((e) => e.opId === opId);
        if (!entry) return;
        if (entry.kind === "added") siblings.splice(siblings.indexOf(n), 1);
        if (entry.kind === "edited" && n.type === "connection") {
          const host = entry.fields.find((f) => f.field === "host");
          if (host?.before) n.endpoint = n.endpoint.replace(host.after ?? "", host.before);
        }
        delete n.change;
        return true;
      });
      emit();
    },
    async moveNode(id, parentId, index) {
      tree = moveInTree(tree, rootSort, id, parentId, index);
      emit();
    },
    async setSort(folderId, mode) {
      if (folderId === null) rootSort = mode;
      else {
        const hit = find(tree, folderId);
        if (hit?.node.type === "folder") hit.node.sort = mode;
      }
      emit();
    },
    getRootSort: async () => rootSort,
    async createFolder(parentId, name) {
      const id = newId();
      childrenOf(parentId).push({ type: "folder", id, name: name.trim(), children: [] });
      emit();
      return id;
    },
    async getConnection(id) {
      const hit = find(tree, id);
      if (hit?.node.type !== "connection") throw new Error("connection not found");
      const n = hit.node;
      const x = extra.get(id);
      const [host, port] =
        n.kind === "serial" ? ["", 0] : [n.endpoint.replace(/:\d+$/, ""), Number(n.endpoint.split(":").pop())];
      const [com, baud] = n.endpoint.split(" ");
      return {
        id,
        folderId: parentOf(id),
        name: n.name,
        kind: n.kind,
        host,
        port,
        serial:
          x?.serial ??
          (n.kind === "serial"
            ? { port: com, baud: Number(baud) || 9600, dataBits: 8, parity: "none", stopBits: 1, flow: "none" }
            : null),
        username: x?.username ?? null,
        tabColor: n.tabColor ?? null,
        jumpHost: x?.jumpHost ?? null,
        log: x?.log ?? null,
        highlight: x?.highlight ?? null,
        credential: x?.credential ?? null,
        logonActions: x?.logonActions ?? null,
        scrollback: x?.scrollback ?? null,
        forwards: x?.forwards ?? [],
        notes: x?.notes ?? "",
      };
    },
    async saveConnection(d) {
      if (!d.name.trim()) throw new Error("Name is required");
      if (d.kind !== "serial" && !d.host.trim()) throw new Error("Host is required");
      const fields = {
        name: d.name.trim(),
        kind: d.kind,
        endpoint: endpointOf(d),
        tabColor: d.tabColor?.trim() || undefined,
      };
      let id = d.id;
      const hit = id ? find(tree, id) : null;
      if (hit?.node.type === "connection") Object.assign(hit.node, fields);
      else {
        id = newId();
        childrenOf(d.folderId).push({ type: "connection", id, ...fields });
      }
      extra.set(id!, {
        username: d.username?.trim() || null,
        notes: d.notes,
        serial: d.serial,
        jumpHost: d.jumpHost,
        log: d.log,
        highlight: d.highlight,
        credential: d.credential,
        logonActions: d.logonActions,
        scrollback: d.scrollback,
        forwards: d.forwards,
      });
      emit();
      return id!;
    },
    async renameNode(id, name) {
      const hit = find(tree, id);
      if (hit && name.trim()) hit.node.name = name.trim();
      emit();
    },
    async deleteNode(id) {
      const hit = find(tree, id);
      if (hit) hit.siblings.splice(hit.siblings.indexOf(hit.node), 1);
      emit();
    },
    async duplicateConnection(id) {
      const hit = find(tree, id);
      if (hit?.node.type !== "connection") throw new Error("connection not found");
      const copy = { ...structuredClone(hit.node), id: newId(), name: `${hit.node.name} (copy)` };
      delete copy.change;
      hit.siblings.splice(hit.siblings.indexOf(hit.node) + 1, 0, copy);
      const x = extra.get(id);
      if (x) extra.set(copy.id, structuredClone(x));
      emit();
      return copy.id;
    },
    async getPreferences() {
      try {
        return JSON.parse(localStorage.getItem("linecard.prefs") ?? "null");
      } catch {
        return null;
      }
    },
    async setPreferences(p) {
      try {
        localStorage.setItem("linecard.prefs", JSON.stringify(p));
      } catch {
        /* storage unavailable: keep in memory only */
      }
    },
    async listSavedPasswords() {
      return [...savedPasswords].map(([label, savedAt]) => ({ key: `ssh:${label}`, label, savedAt }));
    },
    async passwordTarget() {
      return { user: "admin", needsUser: true, saved: false };
    },
    async setConnectionPassword(_id, user, password) {
      if (!password) throw new Error("enter a password");
      savedPasswords.set(`${user || "admin"}@lab`, Date.now());
    },
    async scriptStatus() {
      return { version: "3.12.4", problem: null, folder: String.raw`C:\Users\you\AppData\Roaming\Linecard\scripts` };
    },
    async listScripts() {
      return mockScripts.slice();
    },
    async newScript(name) {
      const path = String.raw`C:\Users\you\AppData\Roaming\Linecard\scripts\${name}.py`;
      if (mockScripts.some((s) => s.path === path)) throw new Error(`there is already a script called ${name}`);
      mockScripts.unshift({ name, path, modifiedMs: Date.now() });
      return path;
    },
    async openScriptsFolder() {},
    // A pretend script: prints, asks for a password, then finishes (or fails if the name says so).
    async runScript(path, onEvent) {
      let stopped = false;
      let pending: number | null = null;
      const say = (text: string, stderr = false) => !stopped && onEvent({ event: "output", stderr, text });
      const steps: (() => void)[] = [
        () => say(`Running ${path.split(/[\/]/).pop()}`),
        () => say("edge1: show version"),
        () => say("edge1: Linecard demo OS, Version 0.1.0"),
        () => {
          pending = 1;
          onEvent({ event: "ask", id: 1, prompt: "Enable password for edge1", secret: true });
        },
      ];
      const finish = (code: number | null) => !stopped && onEvent({ event: "finished", code, stopped: false });
      steps.forEach((s, i) => setTimeout(s, 250 * (i + 1)));
      return {
        stop() {
          if (stopped) return;
          stopped = true;
          onEvent({ event: "finished", code: null, stopped: true });
        },
        answer(_id, value) {
          if (pending === null) return;
          pending = null;
          say(value === null ? "cancelled" : `got ${value.length} characters`);
          if (path.includes("broken")) {
            say("Traceback (most recent call last):", true);
            say("ZeroDivisionError: division by zero", true);
            finish(1);
          } else finish(0);
        },
      };
    },
    async debugLog() {
      return "2025-01-01 12:00:00 [sync] relay unreachable";
    },
    async openDebugLogFolder() {},
    async listSnippets() {
      return [...snippets].sort((a, b) => a.order - b.order);
    },
    async snippetsFor() {
      return snippets.filter((s) => s.folder === null).sort((a, b) => a.order - b.order);
    },
    async saveSnippet(s) {
      if (!s.name.trim()) throw "Name the button";
      if (!s.text) throw "Enter the text to send";
      const id = s.id || newId();
      const old = snippets.find((x) => x.id === id);
      const saved = { ...s, id, name: s.name.trim(), order: old?.order ?? snippets.length + 1 };
      snippets = [...snippets.filter((x) => x.id !== id), saved];
      emit();
      return id;
    },
    async deleteSnippet(id) {
      snippets = snippets.filter((s) => s.id !== id);
      emit();
    },
    async reorderSnippets(ids) {
      snippets = snippets.map((s) => ({ ...s, order: ids.indexOf(s.id) >= 0 ? ids.indexOf(s.id) : s.order }));
      emit();
    },
    logDebug() {},
    async listCredentials() {
      return [...credentials.values()]
        .map((c) => ({
          ...c,
          usedBy: c.id === "cred-netops" ? 4 : [...extra.values()].filter((x) => x.credential === c.id).length,
        }))
        .sort((a, b) => a.name.localeCompare(b.name));
    },
    async saveCredential(d) {
      if (!d.name.trim()) throw "Name the credential";
      const id = d.id || newId();
      const was = credentials.get(id);
      credentials.set(id, { id, name: d.name.trim(), username: d.username.trim(), saved: !!d.password || !!was?.saved });
      emit();
      return id;
    },
    async deleteCredential(id) {
      credentials.delete(id);
      for (const x of extra.values()) if (x.credential === id) x.credential = null;
      emit();
    },
    async forgetSavedPassword(key) {
      savedPasswords.delete(key.replace(/^ssh:/, ""));
    },
    async importSources() {
      return [
        {
          id: "securecrt",
          label: "SecureCRT",
          path: "C:\\Users\\you\\AppData\\Roaming\\VanDyke\\Config\\Sessions",
          found: true,
          hint: "The Config\Sessions folder",
        },
        { id: "putty", label: "PuTTY", path: null, found: false, hint: "Saved sessions are read from the registry" },
        { id: "mremoteng", label: "mRemoteNG", path: null, found: false, hint: "confCons.xml (unencrypted)" },
        {
          id: "ssh_config",
          label: "OpenSSH config",
          path: "C:\\Users\\you\\.ssh\\config",
          found: true,
          hint: "Usually ~/.ssh/config",
        },
      ];
    },
    async importPreview(source) {
      if (source === "putty") throw new Error("no PuTTY sessions found");
      return {
        summary: "3 sessions in 2 folders, 1 warning",
        warnings: ["Skipped 'modem': TAPI sessions are not supported"],
        rows: [
          { folder: "DC2", name: "core1", kind: "ssh", endpoint: "10.30.0.1:22", username: "netadmin" },
          { folder: "DC2 / Edge", name: "edge1", kind: "ssh", endpoint: "10.30.9.1:22", username: null },
          { folder: "", name: "cs2", kind: "telnet", endpoint: "10.30.99.5:2003", username: null },
        ],
      };
    },
    async importApply(source) {
      const id = newId();
      const conn = (name: string, endpoint: string): ConnectionNode => ({
        type: "connection",
        id: newId(),
        name,
        kind: "ssh",
        endpoint,
      });
      tree.push({
        type: "folder",
        id,
        name: source === "ssh_config" ? "Imported from ssh_config" : "Imported from SecureCRT",
        children: [{ type: "folder", id: newId(), name: "DC2", children: [conn("core1", "10.30.0.1:22")] }],
      });
      emit();
      return id;
    },
    async inheritedSettings(folderId) {
      // The demo's DC1 folders log in as netadmin through home-pi.
      const inDc1 = !!folderId && (folderId.startsWith("dc1") || folderId === "dc1");
      return {
        username: inDc1 ? { value: "netadmin", from: "/DC1 Fort Worth" } : null,
        tabColor: inheritedTabColor(folderId),
        jumpHost: inDc1 ? { value: "home-pi", from: "/DC1 Fort Worth" } : null,
        log: { value: logging.enabled ? "on" : "off", from: "Settings" },
        highlight: inDc1
          ? { value: "Cisco", from: "/DC1 Fort Worth" }
          : { value: hl.profiles.find((p) => p.id === hl.defaultId)?.name ?? "", from: "Settings" },
        credential: inDc1 ? { value: "NetOps admin", from: "/DC1 Fort Worth" } : null,
        logonActions: inDc1 ? { value: "terminal length 0", from: "/DC1 Fort Worth" } : null,
        scrollback: { value: String(scrollback), from: "Settings" },
      };
    },
    async getFolderSettings(id) {
      return (
        folderSettings.get(id) ?? {
          username: null,
          tabColor: null,
          jumpHost: null,
          log: null,
          highlight: null,
          credential: null,
          logonActions: null,
          scrollback: null,
        }
      );
    },
    async saveFolderSettings(id, settings) {
      folderSettings.set(id, settings);
      emit();
    },
    getHighlight: async () => ({
      profiles: [...hl.profiles].sort((a, b) => a.name.localeCompare(b.name)),
      defaultId: hl.defaultId,
    }),
    effectiveHighlight: async (connectionId) =>
      (connectionId && extra.get(connectionId)?.highlight) ||
      (connectionId?.startsWith("dc1") ? "hl-cisco" : hl.defaultId),
    async saveHighlightProfile(profile) {
      if (!profile.name.trim()) throw "Name the profile";
      const saved = { ...profile, id: profile.id || newId(), rules: profile.rules.filter((r) => r.text.trim()) };
      hl.profiles = [...hl.profiles.filter((p) => p.id !== saved.id), saved];
      emit();
      return saved.id;
    },
    async deleteHighlightProfile(id) {
      if (hl.profiles.length < 2) throw "Keep at least one profile";
      hl.profiles = hl.profiles.filter((p) => p.id !== id);
      if (hl.defaultId === id) hl.defaultId = hl.profiles[0].id;
      emit();
    },
    async setDefaultHighlight(id) {
      hl.defaultId = id;
      emit();
    },
    securecrtKeywordFiles: async () => [
      { name: "Cisco Words", path: "C:\\Users\\you\\AppData\\Roaming\\VanDyke\\Config\\Keywords\\Cisco Words.ini" },
    ],
    async importHighlight() {
      const id = newId();
      hl.profiles.push({
        id,
        name: "Cisco Words",
        matchCase: false,
        rules: [
          { text: "(?:yes|permit|\\[OK\\]|enabled).?", color: "#72c373", regex: true },
          { text: ".*fail.*|invalid", color: "#ac4142", regex: true },
          { text: "(?:[a-f0-9]{4}\\.){2}[a-f0-9]{4}", color: "#aadbaa", regex: true },
        ],
      });
      emit();
      return id;
    },
    async getLogging() {
      return { ...logging, defaultFolder: "C:\\Users\\you\\Documents\\Linecard Logs" };
    },
    async setLogging(l) {
      logging = { enabled: l.enabled, folder: l.folder, timestamps: l.timestamps };
    },
    getScrollback: async () => scrollback,
    async setScrollback(lines) {
      scrollback = Math.min(SCROLLBACK_MAX, Math.max(SCROLLBACK_MIN, Math.round(lines)));
      emit();
    },
    effectiveScrollback: async (connectionId) =>
      (connectionId ? extra.get(connectionId)?.scrollback : null) ?? scrollback,
    async pickFile(mode) {
      return mode === "open"
        ? String.raw`C:\images\c2960x-universalk9-mz.bin`
        : String.raw`C:\images\config-backup.txt`;
    },
    async listSerialPorts() {
      return [
        { name: "COM3", description: "USB Serial Port" },
        { name: "COM4", description: "Prolific USB-to-Serial" },
      ];
    },
    async clipboardRead() {
      try {
        return await navigator.clipboard.readText();
      } catch {
        return memClipboard;
      }
    },
    async clipboardWrite(text) {
      memClipboard = text;
      await navigator.clipboard.writeText(text).catch(() => {});
    },
    stageBegin: async () => "C:\mock-stage",
    stageMkdir: async () => {},
    stageWrite: async () => {},
    stageEnd: async () => {},
    async pickFiles() {
      return ["C:\temp\firmware.bin"];
    },
    openSftp(_conn, _onEvent) {
      let mockCancel = false;
      const files = new Map<string, SftpEntry[]>([
        ["/", [
          { name: "home", kind: "dir", size: 0, modified: 1_700_000_000, mode: 0o755 },
          { name: "etc", kind: "dir", size: 0, modified: 1_700_000_000, mode: 0o755 },
          { name: "motd", kind: "file", size: 312, modified: 1_700_000_500, mode: 0o644 },
        ]],
        ["/home", [
          { name: "admin", kind: "dir", size: 0, modified: 1_700_000_000, mode: 0o700 },
        ]],
        ["/home/admin", [
          { name: "backups", kind: "dir", size: 0, modified: 1_700_100_000, mode: 0o755 },
          { name: "running-config.txt", kind: "file", size: 48_213, modified: 1_700_200_000, mode: 0o644 },
          { name: "image.bin", kind: "file", size: 52_428_800, modified: 1_700_300_000, mode: 0o755 },
        ]],
        ["/home/admin/backups", []],
        ["/etc", [{ name: "hosts", kind: "file", size: 90, modified: 1_700_000_000, mode: 0o644 }]],
      ]);
      const handle: SftpHandle = {
        async list(path) {
          const l = files.get(path);
          if (!l) throw `${path}: No such file`;
          return l;
        },
        async resolve(path) {
          const out: string[] = [];
          for (const p of path.split("/").filter(Boolean)) p === ".." ? out.pop() : p !== "." && out.push(p);
          return "/" + out.join("/");
        },
        async mkdir(path) {
          const i = path.lastIndexOf("/");
          const dir = path.slice(0, i) || "/";
          files.get(dir)?.push({ name: path.slice(i + 1), kind: "dir", size: 0, modified: Date.now() / 1000, mode: 0o755 });
          files.set(path, []);
        },
        async rename(from, to) {
          const i = from.lastIndexOf("/");
          const dir = from.slice(0, i) || "/";
          const e = files.get(dir)?.find((x) => x.name === from.slice(i + 1));
          if (e) e.name = to.slice(to.lastIndexOf("/") + 1);
        },
        async remove(paths) {
          for (const p of paths) {
            const i = p.lastIndexOf("/");
            const dir = p.slice(0, i) || "/";
            files.set(dir, (files.get(dir) ?? []).filter((x) => x.name !== p.slice(i + 1)));
          }
        },
        // A pretend transfer: slow enough to cancel, and a canceled one fails like the real one.
        async download(_remote, _dest, resume, onProgress) {
          for (let n = resume ? 50 : 0; n <= 100; n += 10) {
            onProgress(n * 1000);
            if (mockCancel) {
              mockCancel = false;
              throw new Error("report.pdf: canceled");
            }
            await new Promise((r) => setTimeout(r, 200));
          }
        },
        async upload(_local, _dir, resume, onProgress) {
          for (let n = resume ? 50 : 0; n <= 100; n += 10) {
            onProgress(n * 1000);
            if (mockCancel) {
              mockCancel = false;
              throw new Error("report.pdf: canceled");
            }
            await new Promise((r) => setTimeout(r, 200));
          }
        },
        cancel() {
          mockCancel = true;
        },
        async chmod(path, mode, recursive) {
          const i = path.lastIndexOf("/");
          const e = files.get(path.slice(0, i) || "/")?.find((x) => x.name === path.slice(i + 1));
          if (e) e.mode = mode;
          void recursive;
        },
        reply() {},
        close() {},
      };
      return { handle, opened: Promise.resolve("/home/admin") };
    },
    async localShells() {
      return [
        { id: "pwsh", name: "PowerShell 7" },
        { id: "powershell", name: "Windows PowerShell" },
        { id: "cmd", name: "Command Prompt" },
        { id: "wsl:Ubuntu", name: "Ubuntu (WSL)" },
        { id: "gitbash", name: "Git Bash" },
      ];
    },
    async openSession(node, _size, onEvent): Promise<SessionHandle> {
      const send = (s: string) => onEvent({ event: "data", data: new TextEncoder().encode(s) });
      const host = node.name;
      const prompt =
        node.kind === "local"
          ? node.endpoint === "cmd"
            ? "C:\\Users\\you>"
            : node.endpoint.startsWith("pwsh") || node.endpoint === "powershell"
              ? "PS C:\\Users\\you> "
              : "you@this-pc:~$ "
          : `${host.split(" ")[0]}# `;
      let line = "";
      const connect = () => {
        onEvent({ event: "connected" });
        send(
          node.kind === "local"
            ? `\x1b[2mDemo shell (browser preview). Real local shells run in the desktop app.\x1b[0m\r\n\r\n`
            : `\x1b[2mDemo session (browser preview). Real ${node.kind.toUpperCase()} sessions run in the desktop app.\x1b[0m\r\n\r\n`,
        );
        send(prompt);
      };
      // SSH walks through the same prompts as the real driver: host key on
      // first contact, then a password ("wrong" is refused).
      const [hostname] = node.endpoint.split(":");
      const login = `admin@${hostname}`;
      const askPassword = () =>
        onEvent({
          event: "auth",
          title: `Password for ${login}`,
          instructions: "",
          fields: [{ label: "Password", echo: false }],
          remember: savedPasswords.has(login),
        });
      // A saved password logs straight in, as the real driver does.
      const authenticate = () => (savedPasswords.has(login) ? connect() : askPassword());
      if (node.kind === "ssh") {
        setTimeout(() => {
          if (trustedHosts.has(node.endpoint)) return authenticate();
          onEvent({
            event: "hostKey",
            host: hostname,
            port: Number(node.endpoint.split(":")[1] ?? 22),
            algorithm: "ssh-ed25519",
            fingerprint: "SHA256:iVxAQiFJZeZYlU9KKfVhxXsCjnnmVyysNOGExA17hCU",
            changed: node.id === "spine02" ? { path: "C:\\Users\\you\\.ssh\\known_hosts", line: 14 } : null,
          });
        }, 300);
      } else setTimeout(connect, 250);
      let closed = false;
      let transferCanceled = false;
      /** The file a demo `sz` is offering; null after `rz`. */
      let zmodemFile: string | null = null;
      return {
        reply(r) {
          if (closed) return;
          if (r.type === "cancel" || (r.type === "hostKey" && r.decision === "reject")) {
            closed = true;
            onEvent({ event: "disconnected", reason: r.type === "cancel" ? "canceled" : "host key not accepted" });
          } else if (r.type === "hostKey") {
            if (r.decision === "acceptAndSave") trustedHosts.add(node.endpoint);
            setTimeout(authenticate, 200);
          } else if (r.values[0] === "wrong" || !r.values[0]) {
            send("\x1b[31mAccess denied\x1b[0m\r\n");
            setTimeout(askPassword, 200);
          } else {
            if (r.remember) savedPasswords.set(login, Date.now());
            setTimeout(connect, 200);
          }
        },
        write(data) {
          for (const ch of data) {
            if (ch === "\r") {
              const cmd = line.trim();
              line = "";
              send("\r\n");
              if (cmd === "exit") {
                onEvent({ event: "disconnected", reason: null });
                return;
              }
              // "title X" sets the tab title, as a shell's OSC 0 would.
              if (cmd.startsWith("title")) {
                send(`\x1b]0;${cmd.slice(5).trim()}\x07`);
                send(prompt);
                return;
              }
              // The demo's sz and rz ask the window, as a real server's would.
              if (cmd === "rz" || cmd.startsWith("sz ")) {
                zmodemFile = cmd === "rz" ? null : cmd.slice(3).trim();
                if (cmd === "rz") send("rz waiting to receive.");
                onEvent({ event: "zmodem", upload: cmd === "rz" });
                return;
              }
              if (cmd === "clear") send("\x1b[2J\x1b[H");
              else if (/^seq \d+$/.test(cmd)) {
                // Numbered lines, to try the scrollback setting.
                const n = Math.min(Number(cmd.slice(4)), 200_000);
                const numbered = (i: number) => `line ${String(i).padStart(6, "0")}`;
                for (let i = 1; i <= n; i += 1000) {
                  const block = Array.from({ length: Math.min(1000, n - i + 1) }, (_, k) => numbered(i + k));
                  send(block.join("\r\n") + "\r\n");
                }
              } else if (cmd === "login") {
                // Like Claude Code's /login: a marked link (OSC 8), a plain URL,
                // and "c to copy" (OSC 52).
                const url = "https://example.com/oauth/authorize?code=true&state=linecard-demo";
                send(`Open \x1b]8;;${url}\x07this sign-in link\x1b]8;;\x07, or visit ${url}\r\n`);
                send(`\x1b]52;c;${btoa(url)}\x07Copied the link.\r\n`);
              } else if (cmd === "show version") send("Linecard demo OS, Version 0.1.0\r\nUptime is 42 days\r\n");
              else if (cmd === "show int status") {
                send(
                  "Port      Status       Vlan\r\nEth1/1    \x1b[32mconnected\x1b[0m    10\r\nEth1/2    \x1b[31mdown\x1b[0m         10\r\nEth1/3    \x1b[33merr-disabled\x1b[0m 20\r\n",
                );
              } else if (cmd) send(`% Invalid input: ${cmd}\r\n`);
              send(prompt);
            } else if (ch === "\x7f") {
              if (line) {
                line = line.slice(0, -1);
                send("\b \b");
              }
            } else if (ch >= " ") {
              line += ch;
              send(ch);
            }
          }
        },
        resize() {},
        async startTransfer(sending, _protocol, path) {
          // Simulate a 1.2 MB image at console speed (sped up).
          const file = path.split(/[\\/]/).pop() ?? path;
          const total = sending ? 1_200_000 : null;
          let done = 0;
          transferCanceled = false;
          const tick = () => {
            if (transferCanceled) {
              onEvent({ event: "transfer", file, sending, done: 0, total, finished: true, error: "canceled" });
              return;
            }
            done = Math.min(total ?? 600_000, done + 60_000);
            const finished = done >= (total ?? 600_000);
            onEvent({ event: "transfer", file, sending, done, total, finished, error: null });
            if (!finished) setTimeout(tick, 120);
          };
          setTimeout(tick, 300);
        },
        id: "mock-session",
        focus() {},
        cancelTransfer() {
          transferCanceled = true;
        },
        async zmodem(path) {
          if (!path) {
            send(`\r\n${prompt}`);
            return;
          }
          const upload = zmodemFile === null;
          const file = upload ? (path.split(/[\\/]/).pop() ?? path) : zmodemFile!;
          const total = 2_400_000;
          let done = 0;
          transferCanceled = false;
          const tick = () => {
            if (transferCanceled) {
              onEvent({ event: "transfer", file, sending: upload, done: 0, total, finished: true, error: "canceled" });
              send(prompt);
              return;
            }
            done = Math.min(total, done + 300_000);
            const finished = done >= total;
            onEvent({ event: "transfer", file, sending: upload, done, total, finished, error: null });
            if (finished) send(prompt);
            else setTimeout(tick, 120);
          };
          setTimeout(tick, 200);
        },
        sendBreak() {
          send("\r\n\x1b[2m[BREAK]\x1b[0m\r\nrommon 1 > ");
        },
        close() {},
      };
    },
    onScreenRequest: () => () => {},
    async screenReply() {},
    onTreeChanged(cb) {
      listeners.add(cb);
      return () => listeners.delete(cb);
    },
  };
}
