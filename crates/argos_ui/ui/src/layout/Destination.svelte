<script lang="ts">
  /**
   * Where the job writes: a folder for pictures, a new file for a copy.
   *
   * A destination on the drive being read would overwrite what is being
   * recovered. The engine refuses it before it creates anything; this field
   * only says so. The picker returns a path and gives the page no access to it.
   */
  import { open, save } from '@tauri-apps/plugin-dialog';

  import { invokerHome } from '../lib/ipc';
  import Button from './Button.svelte';

  let {
    value,
    disabled,
    kind,
    onChange,
    onProblem,
  }: {
    value: string;
    disabled: boolean;
    kind: 'folder' | 'file';
    onChange: (path: string) => void;
    /** The picker did not open, and this is why. */
    onProblem: (reason: string) => void;
  } = $props();

  const words = $derived(
    kind === 'file'
      ? { title: 'Copy to', hint: 'A new file, not on the drive being copied' }
      : { title: 'Save to', hint: 'A folder that is not on the drive being scanned' },
  );

  async function browse(): Promise<void> {
    try {
      const { title } = words;
      const defaultPath = value || (await invokerHome());
      const picked =
        kind === 'file'
          ? await save({ title, defaultPath })
          : await open({ title, defaultPath, directory: true });
      if (picked !== null) onChange(picked);
    } catch (err) {
      onProblem(String(err));
    }
  }
</script>

<section>
  <label for="destination">{words.title}</label>

  <div class="line">
    <input
      id="destination"
      type="text"
      {value}
      {disabled}
      placeholder={words.hint}
      spellcheck="false"
      autocomplete="off"
      oninput={(event) => onChange(event.currentTarget.value)}
    />
    <Button {disabled} onclick={browse}>Browse…</Button>
  </div>
</section>

<style>
  label {
    display: block;
    margin-bottom: var(--space-3);
    color: var(--heading);
  }

  .line {
    display: flex;
    gap: var(--space-3);
  }

  input {
    flex: 1;
    min-width: 0;
    padding: var(--space-3) var(--space-4);
    color: var(--text);
    background: var(--inset);
    border: 1px solid;
    border-color: var(--field-border);
    border-radius: var(--field-radius);
  }

  input:hover:not(:disabled) {
    border-color: var(--field-border-hover);
  }

  /* The caret and the edge say where the keyboard is. The ring that buttons
     get would be a second frame around the same box. */
  input:focus {
    outline: none;
    border-color: var(--field-border-focus);
    box-shadow: var(--field-focus-shadow);
  }

  input::placeholder {
    color: var(--text-faint);
    opacity: 1;
  }

  input:disabled {
    color: var(--disabled-text);
    border-color: var(--button-border-disabled);
  }
</style>
