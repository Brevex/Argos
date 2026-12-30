<script lang="ts">
  /**
   * What the next scan is asked for, and how the window looks.
   *
   * A switch chooses what to ask the engine. What a stage does is the engine's,
   * and so is refusing what it cannot run (`A-SHELL-NO-DOMAIN`). Anything that
   * runs at once belongs beside what it acts on, and not here.
   */
  import type { Snippet } from 'svelte';
  import { open as openDialog } from '@tauri-apps/plugin-dialog';

  import { invokerHome } from '../lib/ipc';
  import { session } from '../lib/session.svelte';
  import { areCustomized, changeSettings, resetSettings, settings } from '../lib/settings.svelte';
  import { activeTheme, chooseTheme, loadAllThemes } from '../themes/index.svelte';
  import Button from './Button.svelte';
  import Checkbox from './Checkbox.svelte';
  import Dialog from './Dialog.svelte';
  import NumberField from './NumberField.svelte';
  import Radio from './Radio.svelte';

  let { onClose }: { onClose: () => void } = $props();

  const SECTIONS = {
    recovery: {
      name: 'Recovery',
      lead: 'What the scan looks for. Turning one off makes the scan shorter.',
    },
    output: {
      name: 'Output',
      lead: 'What is saved. Nothing here changes what the scan finds.',
    },
    appearance: { name: 'Appearance', lead: 'You can change this during a scan.' },
  };

  type Section = keyof typeof SECTIONS;

  let openSection = $state<Section>('recovery');

  /** A run under way was asked for already. These are for the next one. */
  const isLocked = $derived(session.isRunning);

  /** Why the photograph could not be chosen. */
  let problem = $state('');

  const themes = loadAllThemes();

  async function chooseReference(): Promise<void> {
    problem = '';
    try {
      const picked = await openDialog({
        title: 'A photograph from the same camera',
        defaultPath: await invokerHome(),
        filters: [{ name: 'Photographs', extensions: ['jpg', 'jpeg', 'JPG', 'JPEG'] }],
      });
      if (picked !== null) changeSettings({ reference: picked });
    } catch (err) {
      problem = String(err);
    }
  }
</script>

{#snippet option(
  field: 'filesystem' | 'carving' | 'reassembly' | 'triage' | 'previews',
  name: string,
  about: string,
  bound?: Snippet,
)}
  <li>
    <label class="option">
      <Checkbox
        checked={settings[field]}
        disabled={isLocked}
        onChange={(on) => changeSettings({ [field]: on })}
      />
      <span class="words">
        <span class="name">{name}</span>
        <span class="about">{about}</span>
      </span>
    </label>
    {#if bound && settings[field]}
      <div class="nested">{@render bound()}</div>
    {/if}
  </li>
{/snippet}

<!-- A number inside the sentence that it completes. -->
{#snippet limit(
  field: 'minLongSide' | 'jobs' | 'reassemblyBudget',
  before: string,
  after: string,
  about: string,
  placeholder: string,
  min = 0,
)}
  <div class="line">
    <span>{before}</span>
    <NumberField
      value={settings[field]}
      {placeholder}
      {min}
      disabled={isLocked}
      label="{before}, {after}"
      onChange={(value) => changeSettings({ [field]: value })}
    />
    <span>{after}</span>
  </div>
  <p>{about}</p>
{/snippet}

{#snippet budget()}
  {@render limit(
    'reassemblyBudget',
    'Give up after',
    'minutes',
    'Set 0 to try every fragment, however long it takes.',
    '120',
  )}
{/snippet}

<Dialog title="Settings" width="48rem" {onClose}>
  <div class="columns">
    <nav aria-label="Settings sections">
      {#each Object.entries(SECTIONS) as [id, { name }] (id)}
        <!-- svelte-ignore a11y_autofocus -->
        <button
          type="button"
          autofocus={id === 'recovery'}
          aria-current={openSection === id ? 'true' : undefined}
          onclick={() => (openSection = id as Section)}
        >
          {name}
        </button>
      {/each}
    </nav>

    <div class="panel">
      <div class="lead">
        <p>
          {isLocked && openSection !== 'appearance'
            ? 'A scan is running. These can be changed when it ends.'
            : SECTIONS[openSection].lead}
        </p>
        {#if openSection !== 'appearance' && areCustomized()}
          <Button kind="link" disabled={isLocked} onclick={resetSettings}>Restore defaults</Button>
        {/if}
      </div>

      <ul>
        {#if openSection === 'recovery'}
          <!-- In the order a scan runs them. -->
          {@render option(
            'filesystem',
            'Filesystem records',
            'Finds files whose records survive, with names and dates.',
          )}
          {@render option(
            'carving',
            'Surface carving',
            'Reads the whole drive for pictures with no records.',
          )}
          {@render option(
            'reassembly',
            'Fragment reassembly',
            'Rejoins pictures stored in pieces. Needs surface carving.',
            budget,
          )}
          {@render option(
            'triage',
            'Labelling',
            'Marks each picture as a photograph or an app asset. Never changes what is recovered.',
          )}
          <li>
            <h3>Fragments with no beginning</h3>
            <p>
              A JPEG that lost its beginning cannot be opened. Argos shows what is left with the
              header of another photograph on the drive, or with the one most cameras write. If
              yours wrote a different one, name a photograph that it took. Needs fragment
              reassembly.
            </p>
            <div class="picker">
              <Button disabled={isLocked} onclick={chooseReference}>
                {settings.reference === null ? 'Choose photograph…' : 'Change photograph…'}
              </Button>
              {#if settings.reference !== null}
                <Button disabled={isLocked} onclick={() => changeSettings({ reference: null })}>Remove</Button>
                <span class="chosen" title={settings.reference}><bdi>{settings.reference}</bdi></span>
              {/if}
            </div>
            {#if problem}<p class="problem" role="alert">{problem}</p>{/if}
          </li>
        {:else if openSection === 'output'}
          {@render option(
            'previews',
            'Thumbnails',
            'Saves a small version of each recovered picture in a previews folder.',
          )}
          <li>
            {@render limit(
              'minLongSide',
              'Save pictures of at least',
              'pixels on the long side',
              'Smaller ones, mostly icons and cache entries, are recorded in the manifest and not saved, except thumbnails of photographs that are lost. Set 0 to save everything.',
              '300',
            )}
          </li>
          <li>
            {@render limit(
              'jobs',
              'Use',
              'worker threads',
              'Left empty, the scan uses all the machine has. Fewer leaves room for other work.',
              'auto',
              1,
            )}
          </li>
        {:else}
          {#await themes then loaded}
            <li>
              <div role="radiogroup" aria-label="Theme">
                {#each loaded as { id, name } (id)}
                  <label class={['theme', { selected: id === activeTheme.id }]}>
                    <Radio
                      name="theme"
                      value={id}
                      checked={id === activeTheme.id}
                      onSelect={() => void chooseTheme(id)}
                    />
                    {name}
                  </label>
                {/each}
              </div>
            </li>
          {/await}
        {/if}
      </ul>
    </div>
  </div>
</Dialog>

<style>
  /* One height for every section, so that choosing another does not resize the
     window under the pointer. */
  .columns {
    display: flex;
    gap: var(--space-6);
    height: 40rem;
    min-height: 0;
  }

  nav {
    display: flex;
    flex: none;
    flex-direction: column;
    gap: var(--space-1);
    width: 8.6rem;
    padding-right: var(--space-5);
    border-right: 1px solid var(--rule);
  }

  nav button {
    padding: var(--space-3);
    text-align: left;
    color: var(--text-dim);
    background: none;
    border: 1px solid transparent;
    border-radius: var(--row-radius);
    cursor: default;
  }

  nav button:hover {
    color: var(--text);
    background: var(--row-hover);
    border-color: var(--row-hover-border);
  }

  .theme:hover:not(.selected) {
    background: var(--row-hover);
    border-color: var(--row-hover-border);
  }

  /* A chosen row of a list, the way the drive table draws one. */
  nav button[aria-current],
  .theme.selected {
    color: var(--row-selected-text);
    background: var(--row-selected);
    border-color: var(--row-selected-border);
    box-shadow: var(--row-selected-shadow);
  }

  nav button:focus-visible {
    outline-offset: -3px;
  }

  .theme:has(:global(:focus-visible)) {
    outline: var(--focus-outline);
    outline-offset: -3px;
  }

  nav button[aria-current]:focus-visible,
  .theme.selected:has(:global(:focus-visible)) {
    outline-color: currentColor;
  }

  .panel {
    flex: 1;
    min-width: 0;
    /* Room for the focus ring at the edge, and for a scrollbar beside the
       words and not on them. */
    padding: 2px var(--space-3) 2px 2px;
    overflow-y: auto;
  }

  .lead {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: var(--space-4);
    margin-bottom: var(--space-3);
    color: var(--text-dim);
  }

  ul {
    margin: 0;
    padding: 0;
    list-style: none;
  }

  li {
    padding: var(--space-4) 0;
  }

  li + li {
    border-top: 1px solid var(--rule);
  }

  p {
    margin: var(--space-1) 0 0;
    max-width: var(--measure);
    color: var(--text-dim);
  }

  .lead p {
    margin: 0;
  }

  .option {
    display: flex;
    gap: var(--space-4);
  }

  .words {
    display: flex;
    flex-direction: column;
    gap: var(--space-1);
    min-width: 0;
  }

  .name,
  .line,
  h3 {
    color: var(--heading);
  }

  .about {
    max-width: var(--measure);
    color: var(--text-dim);
  }

  /* Under the words of the option it bounds: past the checkbox and its gap. */
  .nested {
    margin: var(--space-3) 0 0 calc(2.2rem + var(--space-4));
  }

  .line {
    display: flex;
    align-items: center;
    gap: var(--space-3);
  }

  .line + p {
    margin-top: var(--space-2);
  }

  h3 {
    margin: 0;
    font-size: inherit;
    font-weight: 400;
  }

  .picker {
    display: flex;
    align-items: center;
    gap: var(--space-3);
    margin-top: var(--space-3);
  }

  /* Cut at the front: the end of a path is what tells two photographs apart.
     The `bdi` keeps its slashes where they were. */
  .chosen {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    direction: rtl;
  }

  .problem {
    color: var(--danger);
  }

  .theme {
    display: flex;
    align-items: center;
    gap: var(--space-4);
    padding: var(--space-3) var(--space-4);
    border: 1px solid transparent;
    border-radius: var(--row-radius);
  }

  .theme + .theme {
    margin-top: var(--space-1);
  }
</style>
