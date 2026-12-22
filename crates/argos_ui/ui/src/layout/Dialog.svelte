<script lang="ts">
  /**
   * A window in front of the main one, with the same frame and caption.
   *
   * It is the platform's own modal: the browser keeps the focus inside, makes
   * what is behind it inert and turns Escape into a request to close.
   */
  import type { Snippet } from 'svelte';

  import Caption from './Caption.svelte';

  let {
    title,
    width,
    onClose,
    children,
  }: {
    title: string;
    /** How wide it is at most. It never outgrows the main window. */
    width: string;
    /** Dismissal: the X, Escape and a press outside all arrive here. */
    onClose: () => void;
    children: Snippet;
  } = $props();

  const uid = $props.id();

  let element: HTMLDialogElement;

  $effect(() => {
    // A dialog that is removed instead of closed does not give the focus back.
    const opener = document.activeElement;
    element.showModal();
    return () => {
      if (opener instanceof HTMLElement) opener.focus();
    };
  });
</script>

<!-- The element fills the main window, so a press on it and not on the frame
     is a press outside. Escape is the keyboard's version. -->
<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions -->
<dialog
  bind:this={element}
  aria-labelledby={uid}
  onclick={(event) => event.target === element && onClose()}
  oncancel={(event) => {
    event.preventDefault();
    onClose();
  }}
  onclose={onClose}
>
  <div class="frame" style:width="min({width}, 100%)">
    <Caption
      {title}
      level="h2"
      id={uid}
      buttons={[{ icon: 'close', label: 'Close', press: onClose }]}
    />
    <div class="body">
      {@render children()}
    </div>
  </div>
</dialog>

<style>
  dialog {
    width: 100%;
    max-width: none;
    height: 100%;
    max-height: none;
    margin: 0;
    padding: var(--space-6);
    color: inherit;
    background: var(--scrim);
    border: 0;
  }

  dialog[open] {
    display: grid;
    place-items: center;
  }

  dialog::backdrop {
    background: none;
  }

  /* Sized against the viewport rather than in fixed measures: the main window
     can be small, and a dialog that outgrew it would have no way out. */
  .frame {
    position: relative;
    display: flex;
    flex-direction: column;
    max-height: 100%;
    min-height: 0;
    background: var(--dialog-frame);
    backdrop-filter: var(--dialog-blur);
    -webkit-backdrop-filter: var(--dialog-blur);
    border: 1px solid var(--window-edge);
    border-radius: var(--window-radius);
    box-shadow: var(--window-shadow);
    overflow: hidden;
  }

  /* The same bright line inside the dark edge that the main window has. */
  .frame::before {
    content: '';
    position: absolute;
    inset: 0;
    z-index: 1;
    pointer-events: none;
    border-radius: inherit;
    box-shadow: inset 0 0 0 1px var(--window-border);
  }

  .body {
    display: flex;
    flex-direction: column;
    min-height: 0;
    margin: 0 var(--window-inset) var(--window-inset);
    padding: var(--space-5) var(--space-6) var(--space-6);
    background: var(--pane);
    border: 1px solid var(--main-border);
    border-radius: var(--main-radius);
    box-shadow: var(--main-shadow);
  }
</style>
