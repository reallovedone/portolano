<!-- "Share info…": who published a shared folder, its fingerprint, revision, last sync and errors,
     and the connections whose host is new or changed and waits for the user's confirmation,
     listed in full (scrollable, never cut to a number of rows). -->
<script lang="ts">
  import { t } from "../i18n/strings";
  import { toIpcError } from "../ipc";
  import { getApp } from "../state/app";
  import Banner from "../ui/Banner.svelte";
  import Button from "../ui/Button.svelte";
  import ConfirmDialog from "../ui/ConfirmDialog.svelte";
  import Dialog from "../ui/Dialog.svelte";
  import { fadeEdges } from "../ui/fadeEdges";
  import Hint from "../ui/Hint.svelte";
  import Icon from "../ui/Icon.svelte";
  import EditorsSection from "./EditorsSection.svelte";
  import { ERROR_MAX, displayText, hostLine } from "./display";
  import { shareIndicator } from "./status";

  let { linkId, onclose }: { linkId: string; onclose: () => void } = $props();

  const { doc, ipc, vault, notices, ui } = getApp();

  const share = $derived(doc.shares.find((s) => s.id === linkId));
  const status = $derived(share ? shareIndicator(share) : null);
  let busy = $state(false);
  let error = $state<string | null>(null);
  let note = $state<string | null>(null);
  let confirmingDiscard = $state(false);

  const dateTime = (iso: string | null): string =>
    iso ? new Date(iso).toLocaleString() : t("share.infoNever");

  async function confirm(): Promise<void> {
    if (!share || busy) return;
    busy = true;
    error = null;
    note = null;
    try {
      // The revision the user is looking at: if the share moved on, the backend says `conflict`.
      await ipc.shareConfirmTargets(linkId, share.revision);
      await doc.reload();
      notices.push("info", t("share.confirmed"));
    } catch (cause) {
      const e = toIpcError(cause);
      if (e.code === "conflict") {
        // Not an error to scare anyone with: show what changed and let them decide again.
        await doc.reload();
        note = t("share.confirmChanged");
      } else {
        error = `${t("share.confirmFailed")}: ${e.message} (${e.code})`;
      }
    } finally {
      busy = false;
    }
  }

  /** Editing was withdrawn with unpublished changes: keep them as a local folder, or drop them. */
  async function resolveRemoved(keep: boolean): Promise<void> {
    if (!share || busy) return;
    busy = true;
    error = null;
    try {
      await (keep ? ipc.shareRemovedSave(linkId) : ipc.shareRemovedDiscard(linkId));
      confirmingDiscard = false;
      await doc.reload();
      if (keep) notices.push("info", t("share.removed.saved"));
    } catch (cause) {
      const e = toIpcError(cause);
      error = `${t("share.removed.failed")}: ${e.message} (${e.code})`;
      confirmingDiscard = false;
    } finally {
      busy = false;
    }
  }

  async function sync(): Promise<void> {
    if (!share || busy) return;
    busy = true;
    error = null;
    note = null;
    const result = await doc.syncShare(linkId);
    busy = false;
    if (!result.ok) {
      error = `${t("share.syncFailed")}: ${result.error.message} (${result.error.code})`;
      return;
    }
    // A failed fetch is not an IPC error: the new state and its reason show in the facts below.
    if (!doc.shares.find((s) => s.id === linkId)?.lastError) {
      notices.push("info", t("share.synced"), t("share.syncedDetail", { name: displayText(share.name) }));
    }
  }

  async function publishNow(): Promise<void> {
    if (!share || busy) return;
    busy = true;
    error = null;
    if (!(await vault.ensureUnlocked(null))) {
      busy = false;
      return;
    }
    const result = await doc.publishNow(linkId);
    busy = false;
    if (!result.ok) {
      error = `${t("share.publishFailed")}: ${result.error.message} (${result.error.code})`;
      return;
    }
    const next = doc.shares.find((s) => s.id === linkId);
    // A publication that did not go through is not an IPC error: its reason is in the facts below.
    if (!next?.dirty) {
      notices.push("info", t("share.published"), t("share.publishedDetail", { name: displayText(next?.name), revision: next?.revision ?? 0 }));
    }
  }

  async function publish(): Promise<void> {
    if (!share || busy) return;
    busy = true;
    error = null;
    // Publishing signs with the identity in the vault; a cancelled unlock is not an error.
    if (!(await vault.ensureUnlocked(null))) {
      busy = false;
      return;
    }
    const result = await doc.republish(linkId);
    busy = false;
    if (!result.ok) {
      error = `${t("share.publishFailed")}: ${result.error.message} (${result.error.code})`;
      return;
    }
    const next = doc.shares.find((s) => s.id === linkId);
    notices.push("info", t("share.published"), t("share.publishedDetail", { name: displayText(next?.name), revision: next?.revision ?? 0 }));
  }
</script>

<Dialog title={t("share.infoTitle", { name: displayText(share?.name) })} {onclose} width={520}>
  {#if !share}
    <Banner variant="warning">{t("share.infoGone")}</Banner>
  {:else}
    {#if note}
      <div class="gap"><Banner variant="info">{note}</Banner></div>
    {/if}
    {#if error}
      <div class="gap"><Banner variant="danger">{error}</Banner></div>
    {/if}

    {#if share.role === "owner"}
      <div class="gap"><Hint>{t("share.infoRoleOwner")}</Hint></div>
    {/if}

    <dl class="facts">
      {#if status}
        <dt>{t("share.infoStatus")}</dt>
        <dd class="status tone-{status.tone}" data-share-status={status.kind}>
          <Icon name={status.icon} size={14} />
          <span>{status.label}</span>
        </dd>
      {/if}
      <dt>{t("share.infoOwner")}</dt>
      <dd class="clip" title={displayText(share.ownerName)}>{displayText(share.ownerName)}</dd>
      <dt>{t("share.infoFingerprint")}</dt>
      <dd class="mono">{share.fingerprint}</dd>
      <dt>{t("share.infoRevision")}</dt>
      <dd>{share.revision}</dd>
      {#if share.signerName || share.publishedAt}
        <dt>{t("share.infoSignedBy")}</dt>
        <dd class="clip" title={displayText(share.signerName)}>
          {t("share.infoSignedAt", { name: displayText(share.signerName), when: dateTime(share.publishedAt) })}
        </dd>
      {/if}
      {#if share.role === "subscriber"}
        <dt>{t("share.infoLastSync")}</dt>
        <dd>{dateTime(share.lastSync)}</dd>
      {:else}
        <dt>{t("share.infoPublishState")}</dt>
        <dd data-share-publication={share.dirty ? "pending" : "published"}>
          {share.dirty ? t("share.infoPending") : t("share.infoUpToDate")}
        </dd>
      {/if}
      {#if share.lastError}
        <dt>{t("share.infoLastError")}</dt>
        <dd class="error" title={displayText(share.lastError, ERROR_MAX)}>{displayText(share.lastError, ERROR_MAX)}</dd>
      {/if}
      {#if share.location}
        <dt>{t("share.infoLocation")}</dt>
        <dd class="clip mono" title={share.location.value}>{share.location.value}</dd>
      {/if}
      {#if share.role === "owner" && share.publishPath}
        <dt>{t("share.infoPublishPath")}</dt>
        <dd class="clip mono" title={share.publishPath}>{share.publishPath}</dd>
      {/if}
    </dl>

    {#if share.pendingTargets > 0}
      <section class="pending" aria-label={t("share.pendingTitle")}>
        <h4>{t("share.pendingTitle")}</h4>
        <p>{t("share.pendingBody", { count: share.pendingTargets })}</p>
        <ul class="hosts" use:fadeEdges>
          {#each share.pendingHosts as host (host.nodeId)}
            <li class="wrap">{hostLine(host)}</li>
          {/each}
        </ul>
        <Button variant="primary" disabled={busy} onclick={confirm}>{t("share.confirm")}</Button>
      </section>
    {/if}

    {#if share.conflicts.length > 0}
      <section class="pending" aria-label={t("share.resolveConflicts")} data-share-conflicts>
        <p>{t("share.status.conflicts")}</p>
        <Button variant="primary" disabled={busy} onclick={() => ui.open({ type: "shareConflicts", linkId })}>
          {t("share.resolveConflicts")}
        </Button>
      </section>
    {/if}

    {#if share.status === "removedWithChanges"}
      <section class="pending" aria-label={t("share.removed.save")} data-share-removed>
        <p>{t("share.removed.body")}</p>
        <div class="actions">
          <Button variant="primary" disabled={busy} onclick={() => resolveRemoved(true)}>{t("share.removed.save")}</Button>
          <Button disabled={busy} onclick={() => (confirmingDiscard = true)}>{t("share.removed.discard")}</Button>
        </div>
      </section>
    {/if}

    {#if share.role === "owner"}
      <EditorsSection {linkId} folderName={share.name} />
    {/if}
  {/if}

  {#snippet footer()}
    {#if share?.role === "owner"}
      <Button disabled={busy} onclick={publish}>{t("share.publishUpdate")}</Button>
    {/if}
    {#if share && share.role !== "subscriber"}
      <Button disabled={busy || share.conflicts.length > 0} onclick={publishNow}>{t("share.publishNow")}</Button>
    {/if}
    {#if share && share.role !== "owner"}
      <Button disabled={busy} onclick={sync}>{t("share.syncNow")}</Button>
    {/if}
    <Button variant="primary" data-autofocus onclick={onclose}>{t("common.close")}</Button>
  {/snippet}
</Dialog>

{#if confirmingDiscard && share}
  <ConfirmDialog
    title={t("share.removed.discardTitle")}
    message={t("share.removed.discardBody", { name: displayText(share.name) })}
    confirmLabel={t("share.removed.discard")}
    {busy}
    onconfirm={() => resolveRemoved(false)}
    oncancel={() => (confirmingDiscard = false)}
  />
{/if}

<style>
  .gap {
    margin-bottom: var(--space-3);
  }
  .facts {
    display: grid;
    grid-template-columns: max-content minmax(0, 1fr);
    gap: var(--space-2) var(--space-4);
  }
  dt {
    color: var(--text-secondary);
  }
  dd {
    min-width: 0;
  }
  .status {
    display: flex;
    align-items: center;
    gap: var(--space-1);
  }
  .status span {
    color: var(--text-primary);
  }
  .tone-quiet {
    color: var(--text-tertiary);
  }
  .tone-muted {
    color: var(--text-secondary);
  }
  .tone-warning {
    color: var(--warning-text);
  }
  .tone-danger {
    color: var(--danger-text);
  }
  .clip {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .mono {
    font-family: var(--font-mono);
  }
  .error {
    color: var(--danger-text);
    overflow-wrap: anywhere;
  }
  .wrap {
    overflow-wrap: anywhere;
  }
  .hosts {
    align-self: stretch;
    max-height: 12rem;
    overflow-y: auto;
    padding-left: var(--space-4);
    font-family: var(--font-mono);
    font-size: var(--font-size-sm);
    list-style: disc;
  }
  .pending {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: var(--space-2);
    margin-top: var(--space-4);
    padding-top: var(--space-4);
    border-top: 1px solid var(--border-hairline);
  }
  .actions {
    display: flex;
    gap: var(--space-2);
  }
  h4 {
    font-size: var(--font-size-md);
    font-weight: var(--font-weight-semibold);
  }
</style>
