<script lang="ts">
  /** A number the next scan is held to, said as the sentence it completes. */
  import NumberField from '../NumberField.svelte';

  let {
    before,
    after,
    about,
    value,
    placeholder,
    min = 0,
    disabled,
    onChange,
  }: {
    /** The words on either side of the box. Together they name it. */
    before: string;
    after: string;
    about: string;
    value: number | null;
    /** What the engine uses when the box is empty. */
    placeholder: string;
    min?: number;
    disabled: boolean;
    onChange: (value: number | null) => void;
  } = $props();
</script>

<div class="line">
  <span>{before}</span>
  <NumberField {value} {placeholder} {min} {disabled} label="{before}, {after}" {onChange} />
  <span>{after}</span>
</div>
<p>{about}</p>

<style>
  .line {
    display: flex;
    align-items: center;
    gap: var(--space-3);
    color: var(--heading);
  }

  p {
    margin: var(--space-2) 0 0;
    max-width: var(--measure);
    color: var(--text-dim);
  }
</style>
