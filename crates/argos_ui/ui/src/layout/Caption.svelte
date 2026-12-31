<script lang="ts">
  import { activeTheme, type ThemeIcon } from '../themes/index.svelte';

  interface CaptionButton {
    icon: Extract<ThemeIcon, 'minimise' | 'maximise' | 'close'>;
    label: string;
    press: () => void;
  }

  let {
    title,
    level,
    id,
    buttons,
    drag = false,
    inactive = false,
  }: {
    title: string;
    level: 'h1' | 'h2';
    id?: string;
    buttons: CaptionButton[];
    drag?: boolean;
    inactive?: boolean;
  } = $props();

  const region = $derived(drag ? '' : undefined);
</script>

<header data-tauri-drag-region={region} class={{ inactive }}>
  <svelte:element this={level} {id} class="title" data-tauri-drag-region={region}>
    {title}
  </svelte:element>

  <div class="group">
    {#each buttons as button (button.icon)}
      <button
        type="button"
        class={{ close: button.icon === 'close' }}
        aria-label={button.label}
        onclick={button.press}
      >
        <svg viewBox="0 0 12 12" aria-hidden="true">{@html activeTheme.icon(button.icon)}</svg>
      </button>
    {/each}
  </div>
</header>

<style>
  header {
    display: flex;
    align-items: center;
    flex: none;
    height: var(--caption-height);
    padding: 0 var(--winbtn-offset-right) 0 var(--space-6);
    user-select: none;
    -webkit-user-select: none;
    background: var(--titlebar);
    border-bottom: 1px solid var(--titlebar-border);
  }

  .title {
    margin: 0;
    font-size: var(--titlebar-text-size);
    font-weight: var(--titlebar-text-weight);
    color: var(--titlebar-text);
    text-shadow: var(--titlebar-text-shadow);
  }

  .group {
    display: flex;
    align-items: stretch;
    gap: var(--winbtn-gap);
    margin-left: auto;
    align-self: var(--winbtn-align);
    border: solid transparent;
    border-width: 0 1px;
    border-radius: var(--winbtn-group-radius);
    overflow: hidden;
  }

  button {
    display: grid;
    place-items: center;
    width: var(--winbtn-width);
    height: var(--winbtn-height);
    padding: 0;
    color: var(--winbtn-text);
    background: var(--winbtn-face);
    border: 1px solid transparent;
    border-radius: var(--winbtn-radius);
    cursor: default;
  }

  button + button {
    border-left-color: var(--winbtn-divider);
    box-shadow: inset 1px 0 0 var(--winbtn-divider-light);
  }

  .close {
    width: var(--winbtn-close-width);
    color: var(--winbtn-close-text);
    background: var(--winbtn-close);
  }

  svg {
    width: var(--winbtn-glyph);
    height: var(--winbtn-glyph);
    stroke-width: var(--winbtn-stroke);
  }

  .inactive button {
    background: var(--winbtn-face-off);
  }

  .inactive .close {
    background: var(--winbtn-close-off);
  }

  .inactive button + button {
    border-left-color: var(--winbtn-divider-off);
  }

  header button:hover {
    color: var(--winbtn-hover-text);
    background: var(--winbtn-hover);
  }

  header button:active {
    background: var(--winbtn-active);
  }

  header .close:hover {
    color: var(--winbtn-close-hover-text);
    background: var(--winbtn-close-hover);
  }

  header .close:active {
    background: var(--winbtn-close-active);
  }

  .group:has(button:hover) {
    filter: var(--winbtn-hover-filter);
  }

  .group:has(.close:hover) {
    filter: var(--winbtn-close-hover-filter);
  }

  button:focus-visible {
    outline-offset: -3px;
  }
</style>
