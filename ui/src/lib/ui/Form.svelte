<!-- A form whose fields stack in one column with the standard gap. Attributes (id, onsubmit,
     novalidate, autocomplete) pass through to the <form>; `element` exposes it to the parent. -->
<script lang="ts">
  import type { Snippet } from "svelte";
  import type { HTMLFormAttributes } from "svelte/elements";

  type Props = Omit<HTMLFormAttributes, "children" | "class"> & {
    element?: HTMLFormElement | undefined;
    children: Snippet;
  };

  let { element = $bindable(), children, ...rest }: Props = $props();
</script>

<form {...rest} bind:this={element} class="form">{@render children()}</form>

<style>
  .form {
    display: flex;
    flex-direction: column;
    gap: var(--space-3);
  }
</style>
