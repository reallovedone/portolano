<!-- "Resolve conflicts": the items both sides changed in a shared folder, "Mine" and "Theirs" side
     by side with only the fields that differ; one choice per item (or all at once), then the
     choices are sent and the result is published. -->
<script lang="ts">
  import { t } from "../i18n/strings";
  import { toIpcError, type Node, type ShareChoice, type ShareConflict } from "../ipc";
  import { getApp } from "../state/app";
  import Banner from "../ui/Banner.svelte";
  import Button from "../ui/Button.svelte";
  import Dialog from "../ui/Dialog.svelte";
  import RadioGroup from "../ui/RadioGroup.svelte";
  import { ancestorIds } from "../tree/model";
  import { displayText } from "./display";

  let { linkId, onclose }: { linkId: string; onclose: () => void } = $props();

  const { doc, vault, notices } = getApp();

  const share = $derived(doc.shares.find((s) => s.id === linkId));
  const conflicts = $derived(share?.conflicts ?? []);
  let choices = $state<Record<string, ShareChoice | null>>({});
  let busy = $state(false);
  let error = $state<string | null>(null);

  const complete = $derived(conflicts.length > 0 && conflicts.every((c) => choices[c.id]));

  /** The label of a folder by id, from the merged tree; "" when it is not there. */
  const folderName = (id: string | null): string =>
    id === null ? t("share.conflicts.topLevel") : displayText(doc.node(id)?.name ?? "");

  /** Where the item lives, for the heading: folder names from the top down. */
  function pathOf(conflict: ShareConflict): string {
    const node = conflict.mine ?? conflict.theirs ?? conflict.base;
    const names = ancestorIds(doc.nodes, conflict.shownId).map((id) => displayText(doc.node(id)?.name ?? ""));
    return names.length > 0 ? names.join(" / ") : folderName(node?.parentId ?? null);
  }

  type Field = { key: string; label: string; value: (n: Node) => string };
  const FIELDS: Field[] = [
    { key: "name", label: t("share.conflicts.name"), value: (n) => displayText(n.name) },
    { key: "host", label: t("share.conflicts.host"), value: (n) => (n.type === "connection" ? displayText(n.host) : "") },
    { key: "port", label: t("share.conflicts.port"), value: (n) => (n.type === "connection" && n.port !== null ? String(n.port) : "") },
    { key: "user", label: t("share.conflicts.user"), value: (n) => (n.type === "connection" ? displayText(n.username) : "") },
    { key: "folder", label: t("share.conflicts.folder"), value: (n) => folderName(n.parentId) },
  ];

  /** The fields that differ between the sides, or every non-empty one when a side is deleted. */
  function shown(conflict: ShareConflict): Field[] {
    const { mine, theirs } = conflict;
    if (!mine || !theirs) return FIELDS.filter((f) => f.value((mine ?? theirs)!) !== "");
    const diff = FIELDS.filter((f) => f.value(mine) !== f.value(theirs));
    // Both sides changed something this list does not show (options, notes, tags…): say so.
    return diff.length > 0 ? diff : FIELDS.slice(0, 1);
  }

  const options = [
    { value: "mine", label: t("share.conflicts.mine") },
    { value: "theirs", label: t("share.conflicts.theirs") },
  ];

  function pickAll(side: ShareChoice): void {
    choices = Object.fromEntries(conflicts.map((c) => [c.id, side]));
  }

  async function resolve(): Promise<void> {
    if (busy || !complete) return;
    busy = true;
    error = null;
    try {
      // Resolving publishes, which signs with the identity in the vault.
      if (!(await vault.ensureUnlocked(null))) return;
      const picked = Object.fromEntries(conflicts.map((c) => [c.id, choices[c.id]!]));
      const result = await doc.resolveConflicts(linkId, picked);
      if (!result.ok) {
        error = `${t("share.conflicts.failed")}: ${result.error.message} (${result.error.code})`;
        return;
      }
      notices.push("info", t("share.conflicts.done"), t("share.publishedDetail", {
        name: displayText(share?.name),
        revision: doc.shares.find((s) => s.id === linkId)?.revision ?? 0,
      }));
      onclose();
    } catch (cause) {
      const e = toIpcError(cause);
      error = `${t("share.conflicts.failed")}: ${e.message} (${e.code})`;
    } finally {
      busy = false;
    }
  }
</script>

<Dialog title={t("share.conflicts.title", { name: displayText(share?.name) })} {onclose} size="lg">
  {#if !share || conflicts.length === 0}
    <Banner variant="info">{t("share.conflicts.none")}</Banner>
  {:else}
    <p class="intro">{t("share.conflicts.intro")}</p>
    {#if error}
      <div class="gap"><Banner variant="danger">{error}</Banner></div>
    {/if}
    <div class="all">
      <Button size="compact" disabled={busy} onclick={() => pickAll("mine")}>{t("share.conflicts.allMine")}</Button>
      <Button size="compact" disabled={busy} onclick={() => pickAll("theirs")}>{t("share.conflicts.allTheirs")}</Button>
    </div>
    <ul class="list">
      {#each conflicts as conflict (conflict.id)}
        {@const node = conflict.mine ?? conflict.theirs ?? conflict.base}
        <li data-conflict={conflict.id}>
          <h4 class="title">
            <span class="name">{displayText(node?.name)}</span>
            <span class="path">{pathOf(conflict)}</span>
          </h4>
          <div class="sides">
            {#each [{ label: t("share.conflicts.mine"), node: conflict.mine }, { label: t("share.conflicts.theirs"), node: conflict.theirs }] as side (side.label)}
              <div class="side">
                <strong>{side.label}</strong>
                {#if side.node}
                  <dl>
                    {#each shown(conflict) as field (field.key)}
                      <dt>{field.label}</dt>
                      <dd>{field.value(side.node) || "–"}</dd>
                    {/each}
                  </dl>
                {:else}
                  <p class="deleted">{t("share.conflicts.deleted")}</p>
                {/if}
              </div>
            {/each}
          </div>
          <RadioGroup
            label={t("share.conflicts.choose", { name: displayText(node?.name) })}
            idPrefix="conflict-{conflict.id}"
            {options}
            disabled={busy}
            bind:value={() => choices[conflict.id] ?? null, (v) => (choices[conflict.id] = v as ShareChoice | null)}
          />
        </li>
      {/each}
    </ul>
  {/if}

  {#snippet footer()}
    <Button disabled={busy} onclick={onclose}>{t("common.cancel")}</Button>
    <Button variant="primary" disabled={busy || !complete} onclick={resolve}>{t("share.conflicts.resolve")}</Button>
  {/snippet}
</Dialog>

<style>
  .intro {
    margin-bottom: var(--space-3);
    color: var(--text-secondary);
  }
  .gap {
    margin-bottom: var(--space-3);
  }
  .all {
    display: flex;
    gap: var(--space-2);
    margin-bottom: var(--space-3);
  }
  .list {
    display: flex;
    flex-direction: column;
    gap: var(--space-4);
  }
  li {
    display: flex;
    flex-direction: column;
    gap: var(--space-2);
    padding-top: var(--space-3);
    border-top: 1px solid var(--border-hairline);
  }
  .title {
    display: flex;
    gap: var(--space-2);
    align-items: baseline;
    min-width: 0;
    font-size: var(--font-size-md);
    font-weight: var(--font-weight-semibold);
  }
  .name {
    overflow-wrap: anywhere;
  }
  .path {
    color: var(--text-secondary);
    font-weight: var(--font-weight-regular);
    overflow-wrap: anywhere;
  }
  .sides {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: var(--space-3);
  }
  .side {
    padding: var(--space-2) var(--space-3);
    border: 1px solid var(--border-hairline);
    border-radius: var(--radius-control);
  }
  dl {
    display: grid;
    grid-template-columns: max-content minmax(0, 1fr);
    gap: var(--space-1) var(--space-3);
  }
  dt {
    color: var(--text-secondary);
  }
  dd {
    overflow-wrap: anywhere;
  }
  .deleted {
    color: var(--danger-text);
  }
</style>
