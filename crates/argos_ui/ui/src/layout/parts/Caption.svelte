<script lang="ts">
  /**
   * The strip across the top of a window: its name, and the buttons that act
   * on it.
   *
   * The main window and every dialog wear this same strip. Where the buttons
   * hang and how big they are is the theme's, because the group belongs to the
   * frame rather than to the content; which buttons there are is the caller's.
   */
  import type { ThemeIcon } from '../../themes/contract';
  import { active } from '../../themes/active.svelte';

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
    /** The heading this title is: the window's own, or one inside it. */
    level: 'h1' | 'h2';
    /** Names the element, so a dialog can be labelled by its own title. */
    id?: string;
    buttons: CaptionButton[];
    /** Whether pressing the strip moves the window. */
    drag?: boolean;
    /** Whether another window has the focus. */
    inactive?: boolean;
  } = $props();

  // Present or absent, never `false`: the attribute's presence is the setting.
  const region = $derived(drag ? '' : undefined);
</script>

<header data-tauri-drag-region={region} class:inactive>
  <svelte:element this={level} {id} class="title" data-tauri-drag-region={region}>
    {title}
  </svelte:element>

  <!-- Not a drag region: a drag region takes the press before a button sees
       it, and these are the buttons a window most needs to work. -->
  <div class="group">
    {#each buttons as button (button.icon)}
      <button
        type="button"
        class:close={button.icon === 'close'}
        aria-label={button.label}
        onclick={button.press}
      >
        <svg viewBox="0 0 12 12" aria-hidden="true">{@html active.icon(button.icon)}</svg>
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

  /* One strip, divided, hanging where the theme hangs it. With a transparent
     fill and transparent dividers it is bare glyphs and nothing else. */
  .group {
    display: flex;
    align-items: stretch;
    gap: var(--winbtn-gap);
    margin-left: auto;
    align-self: var(--winbtn-align);
    margin-top: var(--winbtn-offset-top);
    background: var(--winbtn-group);
    /* Sides only. The line across the top of the group is the window's own
       edge, and what closes it underneath is each button's own border. */
    border: 0 solid var(--winbtn-group-border);
    border-left-width: 1px;
    border-right-width: 1px;
    border-radius: var(--winbtn-group-radius);
    box-shadow: var(--winbtn-group-shadow);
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
    border: 1px solid var(--winbtn-border);
    border-radius: var(--winbtn-radius);
    cursor: default;
  }

  /* Two lines on a theme that bevels, a dark one and the light one that
     catches on it, and nothing at all on one that does not. */
  button + button {
    border-left-color: var(--winbtn-divider);
    box-shadow: inset 1px 0 0 var(--winbtn-divider-light);
  }

  .close {
    width: var(--winbtn-close-width);
    color: var(--winbtn-close-text);
    background: var(--winbtn-close);
  }

  /* The theme's drawing says for itself whether it is a line or a filled
     shape. All this decides is its size and the colour it inherits. */
  svg {
    width: var(--winbtn-glyph);
    height: var(--winbtn-glyph);
    stroke-width: var(--winbtn-stroke);
  }

  /* A window in the background gives up its faces. Ahead of the pointer's
     rules, because its buttons still answer the pointer. */
  .inactive .group {
    border-color: var(--winbtn-group-border-off);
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

  /* The light a glass button throws below itself. On the group, because the
     group clips what its children paint. */
  .group:has(button:hover) {
    filter: var(--winbtn-hover-filter);
  }

  .group:has(.close:hover) {
    filter: var(--winbtn-close-hover-filter);
  }

  /* Inside the button: the group would cut a ring drawn around it. */
  button:focus-visible {
    outline-offset: -3px;
  }
</style>
