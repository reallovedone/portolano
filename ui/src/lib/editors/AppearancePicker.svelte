<!-- Icon and colour pickers of a connection or folder ("General" section of the editors).
     Both are ChoiceGroups (real radio inputs, hidden but focusable), so they are announced as
     groups and work from the keyboard like the Settings window's choices.
     Empty icon = the kind's own icon; empty colour = no colour (both are stored as "absent"). -->
<script lang="ts">
  import { nodeIcon } from "../design/icons/nodeIcons";
  import { NODE_COLORS, NODE_ICON_NAMES } from "../design/nodeAppearance";
  import { t, type StringKey } from "../i18n/strings";
  import type { NodeKind } from "../tree/model";
  import ChoiceGroup from "../ui/ChoiceGroup.svelte";
  import FormRow from "../ui/FormRow.svelte";
  import Hint from "../ui/Hint.svelte";
  import KindIcon from "../ui/KindIcon.svelte";
  import TextField from "../ui/TextField.svelte";

  let {
    kind,
    icon = $bindable(),
    color = $bindable(),
    id,
  }: {
    /** Kind of the node: its icon is the "Default" choice. */
    kind: NodeKind;
    icon?: string | undefined;
    color?: string | undefined;
    /** Prefix for element ids and radio group names. */
    id: string;
  } = $props();

  let query = $state("");

  /** "hard-drive" -> "Hard drive": the name of an icon, for its tooltip and accessible name. */
  const iconLabel = (name: string): string => {
    const words = name.replace(/-/g, " ");
    return words.charAt(0).toUpperCase() + words.slice(1);
  };

  const matches = $derived.by(() => {
    const needle = query.trim().toLowerCase().replace(/\s+/g, "-");
    return needle === "" ? NODE_ICON_NAMES : NODE_ICON_NAMES.filter((name) => name.includes(needle));
  });

  // Empty value = the kind's own icon, always offered first.
  const iconOptions = $derived([
    { value: "", label: t("editor.iconDefault") },
    ...matches.map((name) => ({ value: name as string, label: iconLabel(name) })),
  ]);

  const colorOptions = $derived([
    { value: "", label: t("editor.colorNone") },
    ...NODE_COLORS.map((name) => ({ value: name as string, label: t(`nodeColor.${name}` as StringKey) })),
  ]);
</script>

<FormRow label={t("editor.icon")}>
  <div class="icons">
    <TextField
      type="search"
      size="compact"
      bind:value={query}
      placeholder={t("editor.iconSearch")}
      aria-label={t("editor.iconSearch")}
      autocomplete="off"
      onkeydown={(e: KeyboardEvent) => {
        // Enter in the search must not save the whole form.
        if (e.key === "Enter") e.preventDefault();
      }}
    />
    <ChoiceGroup
      label={t("editor.icon")}
      variant="tile"
      captions={false}
      options={iconOptions}
      value={icon ?? ""}
      onselect={(value: string) => (icon = value === "" ? undefined : value)}
    >
      {#snippet preview(value: string)}
        {@const Glyph = value === "" ? null : nodeIcon(value)}
        {#if value === ""}
          <KindIcon {kind} size={20} />
        {:else if Glyph}
          <Glyph size={20} strokeWidth={1.75} aria-hidden="true" />
        {/if}
      {/snippet}
    </ChoiceGroup>
    {#if matches.length === 0}
      <Hint role="status">{t("editor.iconNoMatch", { query: query.trim() })}</Hint>
    {/if}
  </div>
</FormRow>

<FormRow label={t("editor.color")} hint={t("editor.colorHint")}>
  <ChoiceGroup
    label={t("editor.color")}
    variant="swatch"
    captions={false}
    options={colorOptions}
    value={color ?? ""}
    onselect={(value: string) => (color = value === "" ? undefined : value)}
  >
    {#snippet preview(value: string)}
      {#if value === ""}
        <span class="dot none"></span>
      {:else}
        <span class="dot" style:background="var(--node-{value})"></span>
      {/if}
    {/snippet}
  </ChoiceGroup>
</FormRow>

<style>
  .icons {
    display: flex;
    flex-direction: column;
    gap: var(--space-2);
    min-width: 0;
  }

  .dot {
    display: inline-block;
    width: var(--space-6);
    height: var(--space-6);
    border-radius: var(--radius-full);
  }
  .dot.none {
    border: 1px dashed var(--border-strong);
  }
</style>
