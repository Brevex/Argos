<script lang="ts">
  /** One thing the next scan does or does not do, and what doing it means. */
  import type { Snippet } from 'svelte';

  import Checkbox from '../Checkbox.svelte';

  let {
    name,
    about,
    checked,
    disabled,
    onChange,
    children,
  }: {
    name: string;
    /** What turning it on does, because that is the choice being made. */
    about: string;
    checked: boolean;
    disabled: boolean;
    onChange: (on: boolean) => void;
    /** A limit on it, shown while it is on. */
    children?: Snippet;
  } = $props();
</script>

<li>
  <label>
    <Checkbox {checked} {disabled} {onChange} />
    <span class="words">
      <span class="name">{name}</span>
      <span class="about">{about}</span>
    </span>
  </label>
  {#if children && checked}
    <div class="nested">{@render children()}</div>
  {/if}
</li>

<style>
  label {
    display: flex;
    gap: var(--space-4);
  }

  .words {
    display: flex;
    flex-direction: column;
    gap: var(--space-1);
    min-width: 0;
  }

  .name {
    color: var(--heading);
  }

  .about {
    max-width: var(--measure);
    color: var(--text-dim);
  }

  /* Under the words of the option it bounds: the checkbox's width and gap. */
  .nested {
    margin: var(--space-3) 0 0 calc(2.2rem + var(--space-4));
  }
</style>
