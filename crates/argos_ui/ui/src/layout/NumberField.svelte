<script lang="ts">
  /**
   * A whole number, with a stepper that the theme draws. The platform's own
   * cannot be reached by any theme.
   *
   * An empty box is not zero. It leaves the number to the engine, whose own
   * the box shows meanwhile.
   */
  import { activeTheme } from '../themes/index.svelte';

  let {
    value,
    placeholder,
    min,
    disabled,
    label,
    onChange,
  }: {
    value: number | null;
    /** What the engine uses when the box is empty. */
    placeholder: string;
    min: number;
    disabled: boolean;
    /** What a screen reader says: the words around the box are no label. */
    label: string;
    onChange: (value: number | null) => void;
  } = $props();

  let input: HTMLInputElement;

  /** Takes a number that can be used, and shows what was taken. */
  function commit(entered: number): void {
    const next = Number.isFinite(entered) && entered >= min ? Math.floor(entered) : null;
    input.value = String(next ?? '');
    onChange(next);
  }

  /** One step up or down, from the number the box shows. */
  function step(by: number): void {
    const current = value ?? Number(placeholder);
    commit(Math.max(min, (Number.isFinite(current) ? current : min) + by));
  }
</script>

<span class={['spin', { disabled }]}>
  <input
    bind:this={input}
    class="number"
    type="number"
    {min}
    step="1"
    {placeholder}
    {disabled}
    aria-label={label}
    value={value ?? ''}
    onchange={() => commit(input.valueAsNumber)}
  />
  <!-- Out of the tab order: the box itself takes the arrow keys. -->
  <span class="steps">
    <button type="button" tabindex="-1" {disabled} aria-label="{label}, one more" onclick={() => step(1)}>
      <svg viewBox="0 0 8 6" aria-hidden="true">{@html activeTheme.icon('up')}</svg>
    </button>
    <button type="button" tabindex="-1" {disabled} aria-label="{label}, one less" onclick={() => step(-1)}>
      <svg viewBox="0 0 8 6" aria-hidden="true">{@html activeTheme.icon('down')}</svg>
    </button>
  </span>
</span>

<style>
  .spin {
    display: inline-flex;
    align-items: stretch;
    width: 5rem;
    height: 1.64rem;
    background: var(--inset);
    border: 1px solid;
    border-color: var(--field-border);
    border-radius: var(--field-radius);
    overflow: hidden;
  }

  .spin:hover:not(.disabled) {
    border-color: var(--field-border-hover);
  }

  .spin:focus-within {
    border-color: var(--field-border-focus);
    box-shadow: var(--field-focus-shadow);
  }

  .spin.disabled {
    border-color: var(--button-border-disabled);
  }

  .number {
    flex: 1;
    min-width: 0;
    padding: 0 var(--space-3);
    background: none;
    border: 0;
    color: var(--text);
    font-variant-numeric: tabular-nums;
    /* The platform's own arrows go, here and below. */
    appearance: textfield;
    -moz-appearance: textfield;
  }

  .number::-webkit-outer-spin-button,
  .number::-webkit-inner-spin-button {
    appearance: none;
    -webkit-appearance: none;
    margin: 0;
  }

  .number:focus {
    outline: none;
  }

  .number::placeholder {
    color: var(--text-faint);
    opacity: 1;
  }

  .number:disabled,
  .number:disabled::placeholder {
    color: var(--disabled-text);
  }

  .steps {
    display: flex;
    flex: none;
    flex-direction: column;
    width: 1.14rem;
    border-left: 1px solid var(--rule);
  }

  .steps button {
    flex: 1;
    display: grid;
    place-items: center;
    min-height: 0;
    padding: 0;
    color: var(--button-text);
    background: var(--button);
    border: 0;
    cursor: default;
  }

  .steps button + button {
    border-top: 1px solid var(--rule);
  }

  .steps button:hover:not(:disabled) {
    color: var(--button-text-hover);
    background: var(--button-hover);
  }

  .steps button:active:not(:disabled) {
    background: var(--button-active);
  }

  .steps button:disabled {
    color: var(--disabled-text);
    background: var(--button-disabled);
  }

  .steps svg {
    width: 0.5rem;
    height: 0.38rem;
  }
</style>
