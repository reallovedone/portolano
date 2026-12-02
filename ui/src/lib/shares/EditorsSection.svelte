<!-- Owner only: who may edit a shared folder. Adding takes the person's public code, shows the
     name and fingerprint to confirm, then publishes the new signed list; removing asks first. -->
<script lang="ts">
  import { t } from "../i18n/strings";
  import { toIpcError } from "../ipc";
  import type { EditorInfo } from "../ipc/types";
  import { getApp } from "../state/app";
  import Banner from "../ui/Banner.svelte";
  import Button from "../ui/Button.svelte";
  import ConfirmDialog from "../ui/ConfirmDialog.svelte";
  import Hint from "../ui/Hint.svelte";
  import TextField from "../ui/TextField.svelte";
  import { displayText } from "./display";

  let { linkId, folderName }: { linkId: string; folderName: string } = $props();

  const { doc, ipc, vault, notices } = getApp();

  let editors = $state<EditorInfo[]>([]);
  let code = $state("");
  let candidate = $state<EditorInfo | null>(null);
  let removing = $state<EditorInfo | null>(null);
  let busy = $state(false);
  let error = $state<string | null>(null);

  const failure = (title: string, cause: unknown): string => {
    const e = toIpcError(cause);
    return `${title}: ${e.message} (${e.code})`;
  };

  $effect(() => {
    const id = linkId;
    ipc.shareEditors(id).then(
      (list) => (editors = list),
      (cause) => (error = failure(t("share.editorsLoadFailed"), cause)),
    );
  });

  async function check(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    if (busy || code.trim() === "") return;
    busy = true;
    error = null;
    try {
      candidate = await ipc.shareEditorPreview(linkId, code);
    } catch (cause) {
      candidate = null;
      error = failure(t("share.editorAddFailed"), cause);
    } finally {
      busy = false;
    }
  }

  /** Signing the list needs the identity in the vault; a cancelled unlock is not an error. */
  async function change(
    run: () => Promise<EditorInfo[]>,
    failed: string,
    done: () => void,
  ): Promise<void> {
    if (busy) return;
    busy = true;
    error = null;
    try {
      if (!(await vault.ensureUnlocked(null))) return;
      editors = await run();
      done();
      await doc.reload();
    } catch (cause) {
      error = failure(failed, cause);
    } finally {
      busy = false;
    }
  }

  async function add(): Promise<void> {
    const who = candidate;
    if (!who) return;
    await change(() => ipc.shareEditorAdd(linkId, code), t("share.editorAddFailed"), () => {
      code = "";
      candidate = null;
      notices.push("info", t("share.editorAdded"), t("share.editorAddedDetail", { name: displayText(who.name), folder: displayText(folderName) }));
    });
  }

  async function remove(): Promise<void> {
    const who = removing;
    if (!who) return;
    await change(() => ipc.shareEditorRemove(linkId, who.key), t("share.editorRemoveFailed"), () =>
      notices.push("info", t("share.editorRemoved")),
    );
    removing = null;
  }
</script>

<section class="editors" aria-label={t("share.editorsTitle")}>
  <h4>{t("share.editorsTitle")}</h4>
  <Hint>{t("share.editorsHint")}</Hint>
  {#if error}
    <Banner variant="danger">{error}</Banner>
  {/if}

  {#if editors.length === 0}
    <p class="none">{t("share.editorsNone")}</p>
  {:else}
    <ul class="list">
      {#each editors as editor (editor.key)}
        <li>
          <span class="name" title={displayText(editor.name)}>{displayText(editor.name)}</span>
          <span class="mono">{editor.fingerprint}</span>
          <Button
            size="compact"
            variant="plain"
            disabled={busy}
            aria-label={t("share.editorRemoveLabel", { name: displayText(editor.name) })}
            onclick={() => (removing = editor)}>{t("share.editorRemove")}</Button
          >
        </li>
      {/each}
    </ul>
  {/if}

  <form class="add" onsubmit={check}>
    <TextField
      label={t("share.editorCode")}
      placeholder={t("share.editorCodePlaceholder")}
      monospace
      autocomplete="off"
      spellcheck={false}
      bind:value={code}
      oninput={() => (candidate = null)}
    />
    {#if !candidate}
      <Button type="submit" disabled={busy || code.trim() === ""}>{t("share.editorCheck")}</Button>
    {/if}
  </form>
  {#if candidate}
    <div class="candidate" data-editor-candidate>
      <p class="who">
        <strong>{displayText(candidate.name)}</strong>
        <span class="mono">{candidate.fingerprint}</span>
      </p>
      <Hint>{t("share.editorConfirmHint")}</Hint>
      <Button variant="primary" disabled={busy} onclick={add}>{t("share.editorAdd")}</Button>
    </div>
  {/if}
</section>

{#if removing}
  <ConfirmDialog
    title={t("share.editorRemoveTitle")}
    message={t("share.editorRemoveMessage", { name: displayText(removing.name), folder: displayText(folderName) })}
    confirmLabel={t("share.editorRemove")}
    {busy}
    onconfirm={remove}
    oncancel={() => (removing = null)}
  />
{/if}

<style>
  .editors {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: var(--space-2);
    margin-top: var(--space-4);
    padding-top: var(--space-4);
    border-top: 1px solid var(--border-hairline);
  }
  .editors > :global(*) {
    align-self: stretch;
  }
  h4 {
    font-size: var(--font-size-md);
    font-weight: var(--font-weight-semibold);
  }
  .none {
    color: var(--text-secondary);
  }
  .list {
    display: flex;
    flex-direction: column;
    gap: var(--space-1);
  }
  li {
    display: flex;
    align-items: center;
    gap: var(--space-3);
  }
  .name {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .mono {
    font-family: var(--font-mono);
  }
  .add,
  .candidate {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: var(--space-2);
  }
  .who {
    display: flex;
    gap: var(--space-3);
    align-items: baseline;
  }
</style>
