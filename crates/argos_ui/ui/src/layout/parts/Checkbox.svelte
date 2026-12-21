<script lang="ts">
  /**
   * On or off, in whichever of the three shapes the theme draws it.
   *
   * A real checkbox in every one of them: focusable, operated by the keyboard
   * and announced as a checkbox, with `appearance: none` handing the drawing to
   * the theme. Whoever uses it wraps it in the `label` that names it.
   */
  let {
    checked,
    disabled = false,
    onChange,
  }: {
    checked: boolean;
    disabled?: boolean;
    onChange: (on: boolean) => void;
  } = $props();
</script>

<input
  type="checkbox"
  {checked}
  {disabled}
  onchange={(event) => onChange(event.currentTarget.checked)}
/>

<style>
  /*
   * The same footprint whichever shape it takes, so the words beside it do not
   * move when the theme changes. A tick box is drawn centred in the switch's
   * width, which also leaves it a target far bigger than the box.
   */
  input {
    appearance: none;
    -webkit-appearance: none;
    position: relative;
    flex: none;
    margin: 0;
    width: 2.2rem;
    height: 1.2rem;
    background: none;
    border: 0;
    cursor: default;
  }

  input:disabled {
    opacity: var(--disabled-opacity);
  }

  input:focus-visible {
    outline: var(--focus-outline);
    outline-offset: 2px;
  }

  /* a switch: a track with a thumb that slides across it */
  :global(html[data-checkbox='switch']) input {
    border-radius: var(--switch-radius);
    background: var(--switch-track);
    border: 1px solid var(--switch-border);
    transition:
      background 130ms ease,
      border-color 130ms ease;
  }

  :global(html[data-checkbox='switch']) input::after {
    content: '';
    position: absolute;
    top: 50%;
    left: 0.13rem;
    transform: translateY(-50%);
    width: 0.86rem;
    height: 0.86rem;
    border-radius: var(--switch-thumb-radius);
    background: var(--switch-thumb);
    transition: left 130ms ease;
  }

  :global(html[data-checkbox='switch']) input:checked {
    background: var(--switch-track-on);
    border-color: var(--switch-border-on);
  }

  :global(html[data-checkbox='switch']) input:checked::after {
    left: calc(100% - 0.99rem);
  }

  /* a tick box: a sunken well with a mark cut into it */
  :global(html[data-checkbox='checkbox']) input::before {
    content: '';
    position: absolute;
    top: 50%;
    left: 50%;
    transform: translate(-50%, -50%);
    width: 1.05rem;
    height: 1.05rem;
    background: var(--check-box);
    border: 1px solid var(--check-border);
    border-radius: var(--check-radius);
    box-shadow: var(--check-shadow);
  }

  :global(html[data-checkbox='checkbox']) input:checked::before {
    background: var(--check-box-checked);
    border-color: var(--check-border-checked);
  }

  :global(html[data-checkbox='checkbox']) input:checked::after {
    content: '';
    position: absolute;
    top: 50%;
    left: 50%;
    width: 0.62rem;
    height: 0.34rem;
    transform: translate(-50%, -70%) rotate(-45deg);
    border-left: 0.16rem solid var(--check-mark);
    border-bottom: 0.16rem solid var(--check-mark);
  }

  :global(html[data-checkbox='checkbox']) input:hover:not(:disabled)::before {
    border-color: var(--check-border-hover);
    box-shadow: var(--check-shadow-hover);
  }

  /* brackets: a cell that is lit or unlit */
  :global(html[data-checkbox='bracket']) input::before {
    content: '[ ]';
    position: absolute;
    top: 50%;
    left: 50%;
    transform: translate(-50%, -50%);
    /* An absolutely positioned box offset from the left shrinks to the room
       left of it, which is narrower than three characters: without this the
       brackets stack one above the other. */
    width: max-content;
    white-space: pre;
    font-family: var(--font);
    font-size: var(--type-sm);
    line-height: 1;
    color: var(--check-border);
  }

  :global(html[data-checkbox='bracket']) input:checked::before {
    content: '[X]';
    color: var(--check-mark);
  }

  :global(html[data-checkbox='bracket']) input:hover:not(:disabled)::before {
    color: var(--check-border-checked);
  }
</style>
