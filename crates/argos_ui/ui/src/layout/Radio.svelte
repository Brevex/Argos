<script lang="ts">
  let {
    name,
    value,
    checked,
    disabled = false,
    onSelect,
  }: {
    name: string;
    value: string;
    checked: boolean;
    disabled?: boolean;
    onSelect: (value: string) => void;
  } = $props();
</script>

<input type="radio" {name} {value} {checked} {disabled} onchange={() => onSelect(value)} />

<style>
  input {
    appearance: none;
    -webkit-appearance: none;
    display: grid;
    place-items: center;
    flex: none;
    width: 0.93rem;
    height: 0.93rem;
    margin: 0;
    background: var(--choice);
    border: 1px solid var(--choice-border);
    border-radius: 50%;
    box-shadow: var(--choice-shadow);
  }

  input:checked {
    background: var(--choice-mark);
    border-color: var(--choice-border-selected);
  }

  input:focus-visible {
    outline: none;
  }

  :global(html[data-choice='bracket']) input {
    display: inline-block;
    width: max-content;
    height: auto;
    background: none;
    border: 0;
    border-radius: 0;
    box-shadow: none;
    color: var(--choice-border);
    line-height: 1;
    white-space: pre;
  }

  :global(html[data-choice='bracket']) input::before {
    content: '( )';
  }

  :global(html[data-choice='bracket']) input:checked::before {
    content: '(•)';
  }

  :global(html[data-choice='bracket'] label:hover) input:not(:disabled) {
    color: var(--choice-border-selected);
  }

  :global(html[data-choice='bracket']) input:checked,
  :global(html[data-choice='bracket'] label:hover) input:checked {
    color: inherit;
  }
</style>
