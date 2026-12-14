<!-- "History": the connections opened on one day, newest first, to rebuild the day for a time
     sheet. Arrows move one day back or forward (not past today); a row reopens its connection when
     it still exists. Opened from the sidebar's "More actions" menu. -->
<script lang="ts">
  import { t } from "../i18n/strings";
  import { toIpcError, type HistoryEntry } from "../ipc";
  import { getApp } from "../state/app";
  import Button from "../ui/Button.svelte";
  import Dialog from "../ui/Dialog.svelte";
  import EmptyState from "../ui/EmptyState.svelte";
  import IconButton from "../ui/IconButton.svelte";
  import KindIcon from "../ui/KindIcon.svelte";
  import ListRow from "../ui/ListRow.svelte";

  let { onclose }: { onclose: () => void } = $props();

  const { ipc, doc, tabs } = getApp();

  const startOfDay = (d: Date): Date => new Date(d.getFullYear(), d.getMonth(), d.getDate());
  const addDays = (d: Date, n: number): Date => new Date(d.getFullYear(), d.getMonth(), d.getDate() + n);

  const today = startOfDay(new Date());
  let day = $state(today);
  let entries = $state<HistoryEntry[] | null>(null);
  let failure = $state<string | null>(null);

  const isToday = $derived(day.getTime() === today.getTime());
  const dayLabel = $derived(
    day.toLocaleDateString(undefined, { weekday: "long", day: "numeric", month: "long", year: "numeric" }),
  );

  $effect(() => {
    const from = day;
    let alive = true;
    entries = null;
    failure = null;
    ipc.historyList(from.getTime(), addDays(from, 1).getTime()).then(
      (result) => {
        if (alive) entries = result;
      },
      (e: unknown) => {
        if (alive) failure = toIpcError(e).message;
      },
    );
    return () => {
      alive = false;
    };
  });

  const timeOf = (at: number): string =>
    new Date(at).toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" });
  const exists = (id: string): boolean => doc.node(id)?.type === "connection";

  function reopen(entry: HistoryEntry): void {
    if (!exists(entry.connectionId)) return;
    onclose();
    void tabs.openConnection(entry.connectionId);
  }

  function onRowKey(e: KeyboardEvent, entry: HistoryEntry): void {
    if (e.key !== "Enter" && e.key !== " ") return;
    e.preventDefault();
    reopen(entry);
  }
</script>

<Dialog title={t("history.title")} {onclose} size="lg">
  <div class="day">
    <IconButton icon="arrow-left" label={t("history.previousDay")} onclick={() => (day = addDays(day, -1))} />
    <span class="day-label" aria-live="polite" data-testid="history-day">{dayLabel}</span>
    <IconButton
      icon="arrow-right"
      label={t("history.nextDay")}
      disabled={isToday}
      onclick={() => (day = addDays(day, 1))}
    />
  </div>
  {#if failure !== null}
    <p class="state" role="alert">{t("history.loadFailed")} {failure}</p>
  {:else if entries === null}
    <p class="state" role="status">{t("history.loading")}</p>
  {:else if entries.length === 0}
    <EmptyState icon="clock" title={t("history.empty")} />
  {:else}
    <div class="list" role="list" data-testid="history-list">
      {#each entries as entry, i (i)}
        {@const live = exists(entry.connectionId)}
        <div role="listitem">
          <ListRow
            role="button"
            tabindex={live ? 0 : -1}
            disabled={!live}
            title={live ? t("history.reopen", { name: entry.name }) : t("history.deleted")}
            onclick={() => reopen(entry)}
            onkeydown={(e) => onRowKey(e, entry)}
          >
            {#snippet leading()}<span class="time">{timeOf(entry.at)}</span><KindIcon kind={entry.kind} />{/snippet}
            {entry.name}
            {#snippet secondary()}{[entry.folder, entry.host].filter(Boolean).join(" · ")}{/snippet}
          </ListRow>
        </div>
      {/each}
    </div>
  {/if}
  {#snippet footer()}
    <Button variant="primary" data-autofocus onclick={onclose}>{t("common.close")}</Button>
  {/snippet}
</Dialog>

<style>
  .day {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: var(--space-2);
    margin-bottom: var(--space-2);
  }

  .day-label {
    font-weight: var(--font-weight-semibold);
  }

  .list {
    max-height: 60vh;
    overflow-y: auto;
  }

  .time {
    min-width: 3.5em;
    color: var(--text-secondary);
    font-variant-numeric: tabular-nums;
  }

  .state {
    margin: 0;
    color: var(--text-secondary);
  }
</style>
