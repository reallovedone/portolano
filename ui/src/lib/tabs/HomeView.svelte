<!-- The welcome content: hero, one tile per connection kind, recent connections, shortcut hints. Shown when no tab is
     open and inside the Home tab, so the two cannot diverge. -->
<script lang="ts">
  import { onMount } from "svelte";

  import { t } from "../i18n/strings";
  import { detectMac, shortcutLabel } from "../shortcuts";
  import { getApp } from "../state/app";
  import { defaultParentFor, isConnection, nodeKind } from "../tree/model";
  import ChartBackdrop from "../ui/ChartBackdrop.svelte";
  import Kbd from "../ui/Kbd.svelte";
  import KindTile from "../ui/KindTile.svelte";
  import ListRow from "../ui/ListRow.svelte";
  import Logo from "../ui/Logo.svelte";
  import NodeDot from "../ui/NodeDot.svelte";
  import NodeIcon from "../ui/NodeIcon.svelte";
  import { TILE_LABEL, WELCOME_TILES, splitShortcut, type TileKind } from "./welcome";

  let { testid = "welcome" }: { testid?: string } = $props();

  const { ui, doc, tabs } = getApp();
  const isMac = detectMac();

  const newKeys = splitShortcut(shortcutLabel("newConnection", isMac));
  const searchKeys = splitShortcut(shortcutLabel("search", isMac));

  // A tile opens the regular "new connection" flow on its kind, in the folder that is selected
  // in the tree.
  function startConnection(kind: TileKind): void {
    ui.open({
      type: "connection",
      id: null,
      parentId: defaultParentFor(doc.nodes, ui.selectedId, doc.remoteNodes),
      kind,
    });
  }

  onMount(() => void tabs.recent.refresh());

  // Deleted connections are skipped.
  const recent = $derived(
    tabs.recent.ids.flatMap((id) => {
      const node = doc.node(id);
      return node && isConnection(node) ? [node] : [];
    }),
  );

  function onRowKey(e: KeyboardEvent, id: string): void {
    if (e.key !== "Enter" && e.key !== " ") return;
    e.preventDefault();
    void tabs.openConnection(id);
  }
</script>

<div class="welcome" data-testid={testid}>
  <ChartBackdrop />
  <div class="hero">
    <span class="hero-logo"><Logo size={44} /></span>
    <h1 class="hero-title">{t("welcome.title")}</h1>
    <p class="hero-text">{t("welcome.text")}</p>
    <div class="hero-tiles" role="group" aria-label={t("welcome.tiles")}>
      {#each WELCOME_TILES as tile (tile.kind)}
        <KindTile
          kind={tile.kind}
          label={t(TILE_LABEL[tile.kind])}
          hint={tile.port === null ? t("welcome.localHint") : String(tile.port)}
          data-kind={tile.kind}
          onclick={() => startConnection(tile.kind)}
        />
      {/each}
    </div>
    {#if recent.length > 0}
      <section class="recent" aria-labelledby="{testid}-recent">
        <h2 class="recent-title" id="{testid}-recent">{t("welcome.recent")}</h2>
        <div role="list">
          {#each recent as node (node.id)}
            <div role="listitem">
              <ListRow
                role="button"
                tabindex={0}
                density="comfortable"
                title={t("welcome.recentOpen", { name: node.name })}
                onclick={() => void tabs.openConnection(node.id)}
                onkeydown={(e) => onRowKey(e, node.id)}
              >
                {#snippet leading()}<NodeIcon kind={nodeKind(node)} icon={node.icon} size={20} />{/snippet}
                <span class="recent-name">{node.name}<NodeDot color={node.color} /></span>
                {#snippet secondary()}{node.host}{/snippet}
              </ListRow>
            </div>
          {/each}
        </div>
      </section>
    {/if}
    <p class="hero-keys">
      {#each newKeys as key, i (i)}<Kbd>{key}</Kbd>{/each}
      <span>{t("welcome.newConnection")}</span>
      <span class="hero-sep" aria-hidden="true">·</span>
      {#each searchKeys as key, i (i)}<Kbd>{key}</Kbd>{/each}
      <span>{t("welcome.search")}</span>
    </p>
  </div>
</div>

<style>
  .welcome {
    position: absolute;
    inset: 0;
    display: flex;
    align-items: center;
    justify-content: center;
    overflow: auto;
  }

  .hero {
    position: relative;
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: var(--space-2);
    padding: var(--space-6);
    text-align: center;
  }

  .hero-logo {
    display: inline-flex;
    color: var(--text-primary);
  }

  .hero-title {
    font-size: var(--font-size-hero);
    font-weight: var(--font-weight-semibold);
    line-height: var(--line-height-tight);
    color: var(--text-primary);
  }

  .hero-text {
    max-width: calc(var(--tooltip-max-width) * 1.5);
    color: var(--text-secondary);
    line-height: var(--line-height-relaxed);
  }

  .hero-tiles {
    display: flex;
    flex-wrap: wrap;
    justify-content: center;
    gap: var(--space-2);
    margin: var(--space-4) 0 var(--space-3);
  }

  .recent {
    width: min(100%, calc(var(--tooltip-max-width) * 1.5));
    margin-bottom: var(--space-3);
    text-align: left;
  }

  .recent-title {
    margin-bottom: var(--space-1);
    padding: 0 var(--space-2);
    color: var(--text-tertiary);
    font-size: var(--font-size-sm);
    font-weight: var(--font-weight-semibold);
  }

  .recent-name {
    display: inline-flex;
    align-items: center;
    gap: var(--space-1);
  }

  .hero-keys {
    display: inline-flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: center;
    gap: var(--space-1);
    color: var(--text-tertiary);
    font-size: var(--font-size-sm);
  }

  .hero-sep {
    margin: 0 var(--space-1);
  }
</style>
