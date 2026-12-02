// Shared folders of the mock IPC: one mounted share (with a connection whose target waits for
// the user's confirmation) and the commands around it. Nothing is read from or written to disk
// and nothing is signed: a path containing "broken" is refused like a damaged share file.

import { IpcError } from "./errors";
import type {
  CredentialRef,
  Document,
  DocumentView,
  EditorInfo,
  IdentitySummary,
  Node,
  RemoteNodeInfo,
  ShareLocation,
  SharePreview,
  ShareChoice,
  ShareStatus,
  ShareSummary,
  Uuid,
} from "./types";

const b64url = (text: string): string =>
  btoa(String.fromCharCode(...new TextEncoder().encode(text)))
    .replaceAll("+", "-")
    .replaceAll("/", "_")
    .replace(/=+$/, "");

/** What the backend does with a public code, minus the cryptography: four parts, a name, a key. */
function parseCode(code: string): EditorInfo {
  const parts = code.trim().split(":");
  const [prefix, version, name, key] = parts;
  let decoded = "";
  try {
    decoded = new TextDecoder().decode(Uint8Array.from(atob((name ?? "").replaceAll("-", "+").replaceAll("_", "/")), (c) => c.charCodeAt(0)));
  } catch {
    // not base64: refused below
  }
  if (parts.length !== 4 || prefix !== "portolano-id" || version !== "1" || decoded.trim() === "" || !key) {
    throw new IpcError("invalid_input", "this is not a valid Portolano identity code");
  }
  // A stand-in for the fingerprint: four groups of four hex digits made from the key text.
  let h = 0;
  for (const c of key) h = (Math.imul(h, 31) + c.charCodeAt(0)) >>> 0;
  const hex = [h, Math.imul(h, 2654435761) >>> 0].map((n) => n.toString(16).padStart(8, "0")).join("").toUpperCase();
  return { name: decoded, fingerprint: hex.match(/.{4}/g)!.join("-"), key };
}

const id = (n: number): Uuid => `00000000-0000-4000-8000-${n.toString(16).padStart(12, "0")}`;

/** Fixed ids of the demo share, so tests can refer to it. */
export const MOCK_SHARE_IDS = {
  link: id(201),
  root: id(202),
  servers: id(203),
  gateway: id(204),
  metrics: id(205),
} as const;

/** Fixed ids of the demo editor shares: one with conflicts, one with unpublished changes. */
export const MOCK_EDITOR_IDS = {
  conflictLink: id(301),
  conflictRoot: id(302),
  conflictHost: id(303),
  conflictGone: id(304),
  dirtyLink: id(311),
  dirtyRoot: id(312),
} as const;

const editorHost = (nodeId: Uuid, name: string, host: string): Node => ({
  type: "connection",
  id: nodeId,
  parentId: MOCK_EDITOR_IDS.conflictRoot,
  name,
  host,
  port: null,
  credential: { type: "inherit" },
  username: null,
  tags: [],
  notes: "",
  options: { type: "ssh", jumpHost: null, keepaliveSecs: null },
});

/** The nodes of the demo editor shares: they live in the local document, like an owner's. */
export function editorSeedNodes(): Node[] {
  const folder = (nodeId: Uuid, name: string): Node => ({
    type: "folder",
    id: nodeId,
    parentId: null,
    name,
    credential: { type: "inherit" },
  });
  return [
    folder(MOCK_EDITOR_IDS.conflictRoot, "Ops notes"),
    editorHost(MOCK_EDITOR_IDS.conflictHost, "Backup server", "backup-mine.team.example"),
    folder(MOCK_EDITOR_IDS.dirtyRoot, "Runbooks"),
  ];
}

interface Link {
  summary: ShareSummary;
  /** Local folder the share is mounted under (null: the top level). */
  parentId: Uuid | null;
  /** The mounted nodes, root first (subscriber links only). */
  nodes: Node[];
  /** Owner links: who may edit. */
  editors: EditorInfo[];
}

export interface MockShares {
  /** The document with the mounted shares, plus what the UI needs to tell them apart. */
  view(doc: Document): DocumentView;
  /** The merged node list (what the sessions of the mock see). */
  nodes(doc: Document): Node[];
  isRemote(nodeId: Uuid): boolean;
  isRoot(nodeId: Uuid): boolean;
  /** Links mounted under a local folder in `folders`. */
  linksUnder(folders: ReadonlySet<Uuid>): Uuid[];
  /** Moves a mount root to another local folder. */
  setParent(rootId: Uuid, parentId: Uuid | null): void;
  /** The share moves to the next revision without telling the UI (a sync it has not seen yet). */
  bumpRevision(linkId: Uuid): void;
  /**
   * A sync outcome without a real source: the share gets a status and an error text, and with
   * `dropCopy` loses its mounted copy (as when the copy on disk was unusable).
   */
  setStatus(linkId: Uuid, status: ShareStatus, lastError: string | null, dropCopy?: boolean): void;
  /** Tells the subscribed UI that the shares changed (a sync would do this). */
  notifyChanged(): void;
  onChanged(handler: () => void): () => void;
  readonly api: {
    identityGet(): Promise<IdentitySummary | null>;
    identityCreate(name: string): Promise<IdentitySummary>;
    identityExport(path: string, password: string): Promise<void>;
    identityImport(path: string, password: string): Promise<IdentitySummary>;
    sharePublish(folderId: Uuid, path: string, doc: Document): Promise<ShareSummary>;
    shareRepublish(linkId: Uuid): Promise<ShareSummary>;
    sharePublishNow(linkId: Uuid): Promise<ShareSummary>;
    shareResolve(linkId: Uuid, choices: Record<Uuid, ShareChoice>): Promise<ShareSummary>;
    sharePreview(location: ShareLocation): Promise<SharePreview>;
    shareSubscribe(previewId: Uuid, parentId: Uuid | null, doc: Document): Promise<ShareSummary>;
    shareSync(linkId: Uuid | null): Promise<ShareSummary[]>;
    shareUnsubscribe(linkId: Uuid): Promise<void>;
    shareRemovedSave(linkId: Uuid): Promise<void>;
    shareRemovedDiscard(linkId: Uuid): Promise<void>;
    shareSetCredential(nodeId: Uuid, credential: CredentialRef): Promise<void>;
    shareConfirmTargets(linkId: Uuid, revision: number): Promise<void>;
    shareEditors(linkId: Uuid): Promise<EditorInfo[]>;
    shareEditorPreview(linkId: Uuid, code: string): Promise<EditorInfo>;
    shareEditorAdd(linkId: Uuid, code: string): Promise<EditorInfo[]>;
    shareEditorRemove(linkId: Uuid, key: string): Promise<EditorInfo[]>;
  };
}

function seedLink(): Link {
  const folder = (nodeId: Uuid, parentId: Uuid | null, name: string): Node => ({
    type: "folder",
    id: nodeId,
    parentId,
    name,
    credential: { type: "inherit" },
  });
  return {
    parentId: null,
    editors: [],
    summary: {
      id: MOCK_SHARE_IDS.link,
      name: "Team lab",
      role: "subscriber",
      rootNodeId: MOCK_SHARE_IDS.root,
      ownerName: "Ada Rossi",
      fingerprint: "7F3A-91C2-0D4E-B6A8",
      revision: 3,
      signerName: "Ada Rossi",
      publishedAt: "2026-11-02T09:30:00Z",
      lastSync: "2026-11-20T08:00:00Z",
      lastError: null,
      status: "ok",
      pendingTargets: 1,
      pendingHosts: [
        {
          nodeId: MOCK_SHARE_IDS.gateway,
          name: "Gateway",
          protocol: "ssh",
          host: "gw.team.example",
          port: null,
          username: null,
        },
      ],
      location: { type: "url", value: "https://shares.example/team-lab.portolano" },
      publishPath: null,
      dirty: false,
      conflicts: [],
    },
    nodes: [
      folder(MOCK_SHARE_IDS.root, null, "Team lab"),
      folder(MOCK_SHARE_IDS.servers, MOCK_SHARE_IDS.root, "Servers"),
      {
        type: "connection",
        id: MOCK_SHARE_IDS.gateway,
        parentId: MOCK_SHARE_IDS.servers,
        name: "Gateway",
        host: "gw.team.example",
        port: null,
        credential: { type: "inherit" },
        username: null,
        tags: ["shared"],
        notes: "",
        options: { type: "ssh", jumpHost: null, keepaliveSecs: null },
      },
      {
        type: "connection",
        id: MOCK_SHARE_IDS.metrics,
        parentId: MOCK_SHARE_IDS.root,
        name: "Metrics",
        host: "metrics.team.example",
        port: null,
        credential: { type: "inherit" },
        username: null,
        tags: [],
        notes: "",
        options: { type: "web", url: "https://metrics.team.example/", isolatedProfile: false },
      },
    ],
  };
}

function seedEditorLinks(): Link[] {
  const base = (linkId: Uuid, rootId: Uuid, name: string): ShareSummary => ({
    id: linkId,
    name,
    role: "editor",
    rootNodeId: rootId,
    ownerName: "Ada Rossi",
    fingerprint: "7F3A-91C2-0D4E-B6A8",
    revision: 5,
    signerName: "Ada Rossi",
    publishedAt: "2026-11-25T10:00:00Z",
    lastSync: "2026-11-25T10:05:00Z",
    lastError: null,
    status: "ok",
    pendingTargets: 0,
    pendingHosts: [],
    location: { type: "path", value: "/Volumes/Team/shared.portolano-share" },
    publishPath: "/Volumes/Team/shared.portolano-share",
    dirty: false,
    conflicts: [],
  });
  const theirs = { ...editorHost(MOCK_EDITOR_IDS.conflictHost, "Backup server", "backup-theirs.team.example"), port: 2222 } as Node;
  const conflicted: Link = {
    parentId: null,
    nodes: [],
    editors: [],
    summary: {
      ...base(MOCK_EDITOR_IDS.conflictLink, MOCK_EDITOR_IDS.conflictRoot, "Ops notes"),
      status: "conflicts",
      dirty: true,
      conflicts: [
        {
          id: MOCK_EDITOR_IDS.conflictHost,
          shownId: MOCK_EDITOR_IDS.conflictHost,
          mine: editorHost(MOCK_EDITOR_IDS.conflictHost, "Backup server", "backup-mine.team.example"),
          theirs,
          base: editorHost(MOCK_EDITOR_IDS.conflictHost, "Backup server", "backup.team.example"),
        },
        {
          id: MOCK_EDITOR_IDS.conflictGone,
          shownId: MOCK_EDITOR_IDS.conflictGone,
          mine: editorHost(MOCK_EDITOR_IDS.conflictGone, "Old router", "10.0.0.2"),
          theirs: null,
          base: editorHost(MOCK_EDITOR_IDS.conflictGone, "Old router", "10.0.0.1"),
        },
      ],
    },
  };
  const dirty: Link = {
    parentId: null,
    nodes: [],
    editors: [],
    summary: { ...base(MOCK_EDITOR_IDS.dirtyLink, MOCK_EDITOR_IDS.dirtyRoot, "Runbooks"), dirty: true },
  };
  return [conflicted, dirty];
}

export function createMockShares(seed: boolean, editor = false): MockShares {
  let links: Link[] = [...(seed ? [seedLink()] : []), ...(editor ? seedEditorLinks() : [])];
  const overrides = new Map<Uuid, CredentialRef>();
  const previews = new Map<Uuid, SharePreview & { location: ShareLocation }>();
  const handlers = new Set<() => void>();
  let identity: IdentitySummary | null = null;

  const clone = <T>(value: T): T => structuredClone(value);
  const resolveRemoved = (linkId: Uuid): void => {
    const link = linkOf(linkId);
    if (link.summary.status !== "removedWithChanges") {
      throw new IpcError("not_found", "This shared folder has no unpublished changes to resolve.");
    }
    link.summary = { ...link.summary, status: "ok" };
  };
  const linkOf = (linkId: Uuid): Link => {
    const link = links.find((l) => l.summary.id === linkId);
    if (!link) throw new IpcError("not_found", "This shared folder is not available.");
    return link;
  };
  const remoteLink = (nodeId: Uuid): Link | undefined =>
    links.find((l) => l.nodes.some((n) => n.id === nodeId));
  const nowIso = (): string => new Date().toISOString();
  const publish = (link: Link): void => {
    link.summary = { ...link.summary, revision: link.summary.revision + 1, publishedAt: nowIso() };
  };
  const ownedLink = (linkId: Uuid): Link => {
    const link = linkOf(linkId);
    if (link.summary.role !== "owner") {
      throw new IpcError("invalid_input", "Only the owner of a shared folder can manage its editors.");
    }
    return link;
  };
  const requireIdentity = (): IdentitySummary => {
    if (!identity) throw new IpcError("not_found", "There is no signing identity yet.");
    return identity;
  };
  const makeIdentity = (name: string): IdentitySummary => ({
    id: crypto.randomUUID(),
    name,
    fingerprint: "A1B2-C3D4-E5F6-0718",
    publicCode: `portolano-id:1:${b64url(name)}:${b64url(`mock-key-${name}`)}`,
  });

  const mountedNodes = (): Node[] =>
    links.flatMap((l) =>
      l.nodes.map((n) => {
        const root = n.id === l.summary.rootNodeId;
        const override = overrides.get(n.id);
        const withParent = root ? { ...n, parentId: l.parentId } : n;
        return clone(override ? { ...withParent, credential: override } : withParent);
      }),
    );

  const api: MockShares["api"] = {
    async identityGet() {
      return identity ? clone(identity) : null;
    },
    async identityCreate(name) {
      if (identity) throw new IpcError("conflict", "This vault already has a signing identity.");
      const clean = name.trim();
      if (clean === "" || clean.length > 100) {
        throw new IpcError("invalid_input", "The name must have between 1 and 100 characters.");
      }
      identity = makeIdentity(clean);
      return clone(identity);
    },
    async identityExport(path, password) {
      requireIdentity();
      if (path.trim() === "" || password === "") {
        throw new IpcError("invalid_input", "A file and a password are needed.");
      }
    },
    async identityImport(path, password) {
      if (identity) throw new IpcError("conflict", "This vault already has a signing identity.");
      if (path.includes("broken")) {
        throw new IpcError("invalid_input", "This is not an identity backup file.");
      }
      if (password === "") throw new IpcError("auth_failed", "Wrong password.");
      identity = makeIdentity("Imported identity");
      return clone(identity);
    },
    async sharePublish(folderId, path, doc) {
      const owner = requireIdentity();
      const folder = doc.nodes.find((n) => n.id === folderId);
      if (!folder || folder.type !== "folder") throw new IpcError("not_found", "Folder not found.");
      if (links.some((l) => l.summary.role === "owner" && l.summary.rootNodeId === folderId)) {
        throw new IpcError("conflict", "This folder is already shared.");
      }
      const link: Link = {
        parentId: null,
        nodes: [],
        editors: [],
        summary: {
          id: crypto.randomUUID(),
          name: folder.name,
          role: "owner",
          rootNodeId: folderId,
          ownerName: owner.name,
          fingerprint: owner.fingerprint,
          revision: 1,
          signerName: owner.name,
          publishedAt: nowIso(),
          lastSync: null,
          lastError: null,
          status: "ok",
          pendingTargets: 0,
          pendingHosts: [],
          location: null,
          publishPath: path,
          dirty: false,
          conflicts: [],
        },
      };
      links = [...links, link];
      return clone(link.summary);
    },
    async shareRepublish(linkId) {
      const link = linkOf(linkId);
      if (link.summary.role !== "owner") {
        throw new IpcError("invalid_input", "Only the owner can publish an update.");
      }
      publish(link);
      return clone(link.summary);
    },
    async sharePublishNow(linkId) {
      const link = linkOf(linkId);
      if (link.summary.role === "subscriber") {
        throw new IpcError("invalid_input", "You cannot publish this share.");
      }
      if (link.summary.conflicts.length > 0) {
        throw new IpcError("conflict", "Resolve the conflicts first.");
      }
      link.summary = { ...link.summary, dirty: false, lastError: null, revision: link.summary.revision + 1, publishedAt: nowIso() };
      return clone(link.summary);
    },
    async shareResolve(linkId, choices) {
      const link = linkOf(linkId);
      const missing = link.summary.conflicts.some((c) => !(c.id in choices));
      if (missing) throw new IpcError("invalid_input", "Every conflict needs a choice.");
      link.summary = { ...link.summary, conflicts: [], status: "ok", dirty: false, revision: link.summary.revision + 1, publishedAt: nowIso() };
      return clone(link.summary);
    },
    async sharePreview(location) {
      if (location.value.includes("broken")) {
        throw new IpcError("invalid_input", "This is not a valid share file.");
      }
      if (location.type === "url" && !location.value.startsWith("https://")) {
        throw new IpcError("invalid_input", "Only https addresses are accepted.");
      }
      const preview: SharePreview & { location: ShareLocation } = {
        previewId: crypto.randomUUID(),
        name: "Imported share",
        ownerName: "Ada Rossi",
        fingerprint: "7F3A-91C2-0D4E-B6A8",
        revision: 1,
        folders: 1,
        connections: 2,
        skipped: [],
        adjusted: ["Desk"],
        hosts: [
          { nodeId: crypto.randomUUID(), name: "Gateway", protocol: "ssh", host: "gw.team.example", port: null, username: "ops" },
          { nodeId: crypto.randomUUID(), name: "Desk", protocol: "rdp", host: "10.0.0.5", port: 3390, username: null },
        ],
        location,
      };
      previews.set(preview.previewId, preview);
      const { location: _location, ...shown } = preview;
      return shown;
    },
    async shareSubscribe(previewId, parentId, doc) {
      const preview = previews.get(previewId);
      if (!preview) throw new IpcError("not_found", "This preview is no longer available.");
      if (parentId !== null) {
        const parent = doc.nodes.find((n) => n.id === parentId);
        if (!parent && remoteLink(parentId)) {
          throw new IpcError("read_only", "This item belongs to a shared folder and cannot be changed here.");
        }
        if (!parent || parent.type !== "folder") {
          throw new IpcError("invalid_input", "The parent is not a folder.");
        }
      }
      previews.delete(previewId);
      const rootId = crypto.randomUUID();
      const linkId = crypto.randomUUID();
      const link: Link = {
        parentId,
        editors: [],
        summary: {
          id: linkId,
          name: preview.name,
          role: "subscriber",
          rootNodeId: rootId,
          ownerName: preview.ownerName,
          fingerprint: preview.fingerprint,
          revision: preview.revision,
          signerName: preview.ownerName,
          publishedAt: nowIso(),
          lastSync: nowIso(),
          lastError: null,
          status: "ok",
          pendingTargets: 0,
          pendingHosts: [],
          location: preview.location,
          publishPath: null,
          dirty: false,
          conflicts: [],
        },
        nodes: [
          { type: "folder", id: rootId, parentId: null, name: preview.name, credential: { type: "inherit" } },
        ],
      };
      links = [...links, link];
      return clone(link.summary);
    },
    async shareSync(linkId) {
      const targets = linkId === null ? links : [linkOf(linkId)];
      for (const link of targets) {
        if (link.summary.role === "subscriber") link.summary = { ...link.summary, lastSync: nowIso() };
      }
      return targets.map((l) => clone(l.summary));
    },
    async shareUnsubscribe(linkId) {
      const link = linkOf(linkId);
      links = links.filter((l) => l !== link);
      for (const node of link.nodes) overrides.delete(node.id);
    },
    // The mock has no working copies: resolving the choice only clears the status.
    async shareRemovedSave(linkId) {
      resolveRemoved(linkId);
    },
    async shareRemovedDiscard(linkId) {
      resolveRemoved(linkId);
    },
    async shareSetCredential(nodeId, credential) {
      if (!remoteLink(nodeId)) {
        throw new IpcError("invalid_input", "This item does not belong to a shared folder.");
      }
      if (credential.type === "inherit") overrides.delete(nodeId);
      else overrides.set(nodeId, clone(credential));
    },
    async shareEditors(linkId) {
      return clone(ownedLink(linkId).editors);
    },
    async shareEditorPreview(linkId, code) {
      const link = ownedLink(linkId);
      const who = parseCode(code);
      if (identity && who.key === identity.publicCode.split(":")[3]) {
        throw new IpcError("invalid_input", "This is your own code: the owner can always edit.");
      }
      if (link.editors.some((e) => e.key === who.key)) {
        throw new IpcError("conflict", "This person is already an editor.");
      }
      return who;
    },
    async shareEditorAdd(linkId, code) {
      const link = ownedLink(linkId);
      const who = await api.shareEditorPreview(linkId, code);
      link.editors = [...link.editors, who];
      publish(link);
      return clone(link.editors);
    },
    async shareEditorRemove(linkId, key) {
      const link = ownedLink(linkId);
      if (!link.editors.some((e) => e.key === key)) {
        throw new IpcError("not_found", "This person is not an editor.");
      }
      link.editors = link.editors.filter((e) => e.key !== key);
      publish(link);
      return clone(link.editors);
    },
    async shareConfirmTargets(linkId, revision) {
      const link = linkOf(linkId);
      if (link.summary.revision !== revision) {
        throw new IpcError(
          "conflict",
          "The shared folder changed since you looked at it: review it again.",
        );
      }
      link.summary = { ...link.summary, pendingTargets: 0, pendingHosts: [] };
    },
  };

  return {
    view(doc) {
      const remoteNodes: Record<Uuid, RemoteNodeInfo> = {};
      for (const link of links) {
        for (const node of link.nodes) {
          remoteNodes[node.id] = { linkId: link.summary.id, isRoot: node.id === link.summary.rootNodeId };
        }
      }
      return {
        ...clone(doc),
        nodes: [...clone(doc.nodes), ...mountedNodes()],
        shares: links.map((l) => clone(l.summary)),
        remoteNodes,
      };
    },
    nodes: (doc) => [...doc.nodes, ...mountedNodes()],
    isRemote: (nodeId) => remoteLink(nodeId) !== undefined,
    isRoot: (nodeId) => links.some((l) => l.summary.rootNodeId === nodeId && l.nodes.length > 0),
    linksUnder: (folders) =>
      links
        .filter((l) => l.summary.role === "subscriber" && l.parentId !== null && folders.has(l.parentId))
        .map((l) => l.summary.id),
    setParent(rootId, parentId) {
      const link = links.find((l) => l.summary.rootNodeId === rootId && l.nodes.length > 0);
      if (link) link.parentId = parentId;
    },
    setStatus(linkId, status, lastError, dropCopy = false) {
      const link = linkOf(linkId);
      link.summary = { ...link.summary, status, lastError };
      if (dropCopy) {
        link.summary = { ...link.summary, rootNodeId: null, pendingTargets: 0, pendingHosts: [] };
        link.nodes = [];
      }
    },
    bumpRevision(linkId) {
      const link = linkOf(linkId);
      link.summary = { ...link.summary, revision: link.summary.revision + 1 };
    },
    notifyChanged() {
      for (const handler of [...handlers]) handler();
    },
    onChanged(handler) {
      handlers.add(handler);
      return () => handlers.delete(handler);
    },
    api,
  };
}
