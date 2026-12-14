// The connections opened most recently, newest first, for the Home screen. Read from the
// connection history (`history.jsonl`); deleted connections are skipped when shown.

import type { Ipc } from "../ipc/api";
import { toIpcError } from "../ipc/errors";

export const RECENT_MAX = 6;
/** How far back the Home screen looks for recent connections. */
export const RECENT_DAYS = 30;

const DAY_MS = 24 * 60 * 60 * 1000;

export class RecentConnections {
  ids = $state<string[]>([]);
  readonly #ipc: Ipc;

  constructor(ipc: Ipc) {
    this.#ipc = ipc;
  }

  /** Reloads the list from the history. */
  async refresh(): Promise<void> {
    const now = Date.now();
    try {
      const entries = await this.#ipc.historyList(now - RECENT_DAYS * DAY_MS, now + 1);
      this.ids = [...new Set(entries.map((e) => e.connectionId))].slice(0, RECENT_MAX);
    } catch (e) {
      this.#log("history list", e);
    }
  }

  /** Writes the opening to the history. A failure is logged only: it never stops the connection. */
  record(id: string): void {
    this.ids = [id, ...this.ids.filter((x) => x !== id)].slice(0, RECENT_MAX);
    this.#ipc.historyRecord(id).catch((e: unknown) => this.#log("history record", e));
  }

  #log(what: string, e: unknown): void {
    this.#ipc.uiLog("warn", `${what} failed: ${toIpcError(e).message}`).catch(() => undefined);
  }
}
