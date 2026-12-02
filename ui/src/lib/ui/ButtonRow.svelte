<!-- A row of buttons with the standard gap, outside a dialog footer (which already lays out its
     own buttons). `align` places the group; `wrap` lets it break onto more lines. Other
     attributes (data-*, style) pass through to the row. -->
<script lang="ts">
  import type { Snippet } from "svelte";
  import type { HTMLAttributes } from "svelte/elements";

  type Props = Omit<HTMLAttributes<HTMLDivElement>, "children" | "class"> & {
    align?: "start" | "center" | "end";
    wrap?: boolean;
    children: Snippet;
  };

  let { align = "start", wrap = false, children, ...rest }: Props = $props();
</script>

<div {...rest} class="row {align}" class:wrap>{@render children()}</div>

<style>
  .row {
    display: flex;
    align-items: center;
    gap: var(--space-2);
  }
  .center {
    justify-content: center;
  }
  .end {
    justify-content: flex-end;
  }
  .wrap {
    flex-wrap: wrap;
  }
</style>
