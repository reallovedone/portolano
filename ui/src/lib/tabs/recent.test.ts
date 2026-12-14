import { describe, expect, it } from "vitest";

import { createMockIpc, MOCK_IDS } from "../ipc/mock";
import { RECENT_MAX, RecentConnections } from "./recent.svelte";

describe("recent connections", () => {
  it("keeps the newest first, without duplicates, up to the limit, and reloads from the history", async () => {
    const ipc = createMockIpc();
    const recent = new RecentConnections(ipc);
    const ids = Object.values(MOCK_IDS);
    for (const id of ids) recent.record(id);
    recent.record(MOCK_IDS.localZsh);
    expect(recent.ids[0]).toBe(MOCK_IDS.localZsh);
    expect(recent.ids).toHaveLength(RECENT_MAX);
    expect(new Set(recent.ids).size).toBe(RECENT_MAX);

    // The history only keeps connections (folders and credentials are ignored by the backend).
    const reloaded = new RecentConnections(ipc);
    await reloaded.refresh();
    expect(reloaded.ids[0]).toBe(MOCK_IDS.localZsh);
    expect(new Set(reloaded.ids).size).toBe(reloaded.ids.length);
  });
});
