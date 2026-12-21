<script lang="ts">
  /**
   * Block two: where the job's output is written.
   *
   * A recovery writes pictures into a folder; a copy writes one file. Both are
   * the same question, where does this go, so they are the same block and only
   * the picker and the words change.
   *
   * Required, and required for a reason the engine enforces rather than this
   * field: a destination inside the medium under analysis would write onto the
   * evidence, and the engine refuses that before it creates anything. Browsing
   * here grants the window no filesystem access — the picker returns a path,
   * and the path is a string like any other.
   */
  import { open, save } from '@tauri-apps/plugin-dialog';

  import * as ipc from '../../lib/ipc';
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
    /** `folder` for recovered pictures, `file` for a copy of a drive. */
    kind: 'folder' | 'file';
    onChange: (path: string) => void;
    /** A picker that would not open, in the words of whoever refused. */
    onProblem: (reason: string) => void;
  } = $props();

  const words = $derived(
    kind === 'file'
      ? { title: 'Copy to', hint: 'A new file, not on the drive being copied' }
      : { title: 'Save to', hint: 'A folder that is not on the drive being scanned' },
  );

  async function browse(): Promise<void> {
    // The window runs as an administrator, so a picker left to its own devices
    // opens in the administrator's home rather than in the home of the person
    // looking at it.
    const start = value !== '' ? value : await ipc.invokerHome().catch(() => '');
    const defaultPath = start === '' ? undefined : start;
    try {
      // A copy names a file that does not exist yet, which is a save dialog; a
      // recovery names a folder that does, which is an open dialog.
      const picked =
        kind === 'file'
          ? await save({ title: words.title, defaultPath })
          : await open({ directory: true, multiple: false, title: words.title, defaultPath });
      if (typeof picked === 'string') onChange(picked);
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

  /* The caret and the edge say where the keyboard is; the ring drawn for
     buttons would be a second frame around the same box. */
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
