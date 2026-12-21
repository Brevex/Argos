<script lang="ts">
  /** How the window looks: the themes there are, by name, and the one in force. */
  import { loadTheme, themeIds } from '../../../themes';
  import Radio from '../Radio.svelte';

  let { active, onChoose }: { active: string; onChoose: (id: string) => void } = $props();

  const themes = Promise.all(themeIds().map(loadTheme));
</script>

{#await themes then loaded}
  <li>
    <div role="radiogroup" aria-label="Theme">
      {#each loaded as { id, name } (id)}
        <label class:selected={id === active}>
          <Radio name="theme" value={id} checked={id === active} onSelect={onChoose} />
          {name}
        </label>
      {/each}
    </div>
  </li>
{/await}

<style>
  label {
    display: flex;
    align-items: center;
    gap: var(--space-4);
    padding: var(--space-3) var(--space-4);
    border: 1px solid transparent;
    border-radius: var(--row-radius);
  }

  label + label {
    margin-top: var(--space-1);
  }

  label:hover:not(.selected) {
    background: var(--row-hover);
    border-color: var(--row-hover-border);
  }

  label.selected {
    color: var(--row-selected-text);
    background: var(--row-selected);
    border-color: var(--row-selected-border);
    box-shadow: var(--row-selected-shadow);
  }

  label:has(:global(:focus-visible)) {
    outline: var(--focus-outline);
    outline-offset: -3px;
  }

  label.selected:has(:global(:focus-visible)) {
    outline-color: currentColor;
  }
</style>
