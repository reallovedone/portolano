<!-- A range slider with its current value written beside it. `oninput` follows the thumb while it
     is dragged; `onchange` fires once on release (or a key press), the moment to save. `format`
     writes the value for the eye and for screen readers (aria-valuetext). The parent owns the
     value (one-way), so a preview can follow `oninput` before anything is saved. -->
<script lang="ts">
  let {
    label,
    value,
    min,
    max,
    step = 1,
    format = String,
    describedby,
    oninput,
    onchange,
  }: {
    /** Accessible name. */
    label: string;
    value: number;
    min: number;
    max: number;
    step?: number;
    format?: (value: number) => string;
    /** Id of the element that describes the slider (a hint). */
    describedby?: string;
    oninput?: (value: number) => void;
    onchange?: (value: number) => void;
  } = $props();
</script>

<div class="slider">
  <input
    type="range"
    {min}
    {max}
    {step}
    {value}
    aria-label={label}
    aria-describedby={describedby}
    aria-valuetext={format(value)}
    oninput={(event) => oninput?.(Number(event.currentTarget.value))}
    onchange={(event) => onchange?.(Number(event.currentTarget.value))}
  />
  <output>{format(value)}</output>
</div>

<style>
  .slider {
    display: flex;
    align-items: center;
    gap: var(--space-3);
  }
  input {
    flex: 1;
    min-width: 0;
    accent-color: var(--accent);
  }
  input:focus-visible {
    outline: var(--focus-ring-width) solid var(--focus-ring);
    outline-offset: var(--focus-ring-offset);
  }
  output {
    min-width: var(--space-12);
    text-align: right;
    color: var(--text-secondary);
    font-size: var(--font-size-md);
    font-variant-numeric: tabular-nums;
  }
</style>
