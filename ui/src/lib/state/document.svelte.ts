import {
  toIpcError,
  type CredentialRef,
  type Ipc,
  type IpcError,
  type Node,
  type RemoteNodeInfo,
  type ShareChoice,
  type ShareSummary,
  type Uuid,
} from "../ipc";
import { isStringArray, loadJson, saveJson } from "./storage";

export type Result<T> = { ok: true; value: T } | { ok: false; error: IpcError };

const EXPANDED_KEY = "portolano.tree.expanded";

async function attempt<T>(run: () => Promise<T>): Promise<Result<T>> {
  try {
    return { ok: true, value: await run() };
  } catch (e) {
    return { ok: false, error: toIpcError(e) };
  }
}

/** The connection document (flat node list) plus the tree expansion state. */
export class DocumentStore {
  nodes = $state<Node[]>([]);
  /** The shared folders (subscribed and owned), from the last load. */
  shares = $state<ShareSummary[]>([]);
  /** Nodes that belong to a shared folder (read-only), by id. */
  remoteNodes = $state<Record<Uuid, RemoteNodeInfo>>({});
  status = $state<"loading" | "ready" | "error">("loading");
  loadError = $state<IpcError | null>(null);
  expanded = $state<Set<Uuid>>(new Set(loadJson(EXPANDED_KEY, [], isStringArray)));
  readonly #ipc: Ipc;

  constructor(ipc: Ipc) {
    this.#ipc = ipc;
  }

  node(id: Uuid): Node | undefined {
    return this.nodes.find((n) => n.id === id);
  }

  async load(): Promise<boolean> {
    this.status = "loading";
    return this.#refresh();
  }

  /** Re-reads the document without the loading state: the backend changed it on its own. */
  async reload(): Promise<boolean> {
    return this.#refresh();
  }

  async #refresh(): Promise<boolean> {
    const result = await attempt(() => this.#ipc.docGet());
    if (result.ok) {
      this.nodes = result.value.nodes;
      this.shares = result.value.shares;
      this.remoteNodes = result.value.remoteNodes;
      this.loadError = null;
      this.status = "ready";
      return true;
    }
    this.loadError = result.error;
    this.status = "error";
    return false;
  }

  /** Persists a node and refreshes the local copy from the backend's answer. */
  async upsert(node: Node): Promise<Result<Node>> {
    // Snapshot: IPC payloads must be plain data, not reactive proxies.
    const result = await attempt(() => this.#ipc.docUpsertNode($state.snapshot(node) as Node));
    if (result.ok) {
      const stored = result.value;
      const exists = this.nodes.some((n) => n.id === stored.id);
      this.nodes = exists
        ? this.nodes.map((n) => (n.id === stored.id ? stored : n))
        : [...this.nodes, stored];
    }
    return result;
  }

  /** Deletes a node and its subtree (the backend does the cascade; we reload to stay exact). */
  async remove(id: Uuid): Promise<Result<void>> {
    const result = await attempt(() => this.#ipc.docDeleteNode(id));
    if (result.ok) await this.#refresh();
    return result;
  }

  async move(id: Uuid, newParentId: Uuid | null): Promise<Result<void>> {
    const result = await attempt(() => this.#ipc.docMoveNode(id, newParentId));
    if (result.ok) {
      this.nodes = this.nodes.map((n) => (n.id === id ? { ...n, parentId: newParentId } : n));
      if (newParentId !== null) this.expand(newParentId);
    }
    return result;
  }

  /**
   * Moves a node under `newParentId`, before the sibling `before` (null = end of its group),
   * and refreshes from the backend, which renumbers the group. `visibleOrder` is the order the
   * UI shows the target group in; the backend needs it to keep the first reorder from
   * reshuffling the other nodes.
   */
  async reorder(
    id: Uuid,
    newParentId: Uuid | null,
    before: Uuid | null,
    visibleOrder: readonly Uuid[],
  ): Promise<Result<void>> {
    const result = await attempt(() =>
      this.#ipc.nodeReorder(id, newParentId, before, [...visibleOrder]),
    );
    if (result.ok) {
      await this.#refresh();
      if (newParentId !== null) this.expand(newParentId);
    }
    return result;
  }

  /** Drops the custom order of a folder's children (null = top level): alphabetical again. */
  async sortByName(parentId: Uuid | null): Promise<Result<void>> {
    const result = await attempt(() => this.#ipc.nodeSortByName(parentId));
    if (result.ok) await this.#refresh();
    return result;
  }

  /** Syncs one share now and reloads. */
  async syncShare(linkId: Uuid): Promise<Result<void>> {
    const result = await attempt(() => this.#ipc.shareSync(linkId));
    await this.#refresh();
    return result.ok ? { ok: true, value: undefined } : result;
  }

  /**
   * Removes the mounted copy of a share (the share file stays) and reloads. A share that is
   * already gone ("not found") reloads too, so it does not stay in the tree.
   */
  async unsubscribe(linkId: Uuid): Promise<Result<void>> {
    const result = await attempt(() => this.#ipc.shareUnsubscribe(linkId));
    if (result.ok || result.error.code === "not_found") await this.#refresh();
    return result;
  }

  /** Writes a new revision of an owned share and reloads. */
  async republish(linkId: Uuid): Promise<Result<void>> {
    const result = await attempt(() => this.#ipc.shareRepublish(linkId));
    if (result.ok) await this.#refresh();
    return result.ok ? { ok: true, value: undefined } : result;
  }

  /** Publishes the working copy of an owned or edited share now and reloads. */
  async publishNow(linkId: Uuid): Promise<Result<void>> {
    const result = await attempt(() => this.#ipc.sharePublishNow(linkId));
    await this.#refresh();
    return result.ok ? { ok: true, value: undefined } : result;
  }

  /** Settles the conflicts of a share (`id` of each conflict -> side), publishes and reloads. */
  async resolveConflicts(linkId: Uuid, choices: Record<Uuid, ShareChoice>): Promise<Result<void>> {
    const result = await attempt(() => this.#ipc.shareResolve(linkId, choices));
    await this.#refresh();
    return result.ok ? { ok: true, value: undefined } : result;
  }

  /** Sets the credential of a node of a shared folder (kept on this machine) and reloads. */
  async setRemoteCredential(nodeId: Uuid, credential: CredentialRef): Promise<Result<void>> {
    const result = await attempt(() => this.#ipc.shareSetCredential(nodeId, credential));
    if (result.ok) await this.#refresh();
    return result;
  }

  isExpanded(id: Uuid): boolean {
    return this.expanded.has(id);
  }

  setExpanded(id: Uuid, value: boolean): void {
    const next = new Set(this.expanded);
    if (value) next.add(id);
    else next.delete(id);
    this.expanded = next;
    saveJson(EXPANDED_KEY, [...next]);
  }

  expand(id: Uuid): void {
    if (!this.expanded.has(id)) this.setExpanded(id, true);
  }

  collapseAll(): void {
    this.expanded = new Set();
    saveJson(EXPANDED_KEY, []);
  }

  expandAll(): void {
    const folderIds = this.nodes.filter((n) => n.type === "folder").map((n) => n.id);
    this.expanded = new Set(folderIds);
    saveJson(EXPANDED_KEY, folderIds);
  }
}
