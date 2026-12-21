<script lang="ts">
  /**
   * Settings: what the next scan is asked for, and how the window looks.
   *
   * One section at a time, chosen from the rail. These are preferences;
   * anything that runs now and produces files belongs beside the thing it acts
   * on rather than here.
   */
  import { session } from '../../lib/session.svelte';
  import { settings } from '../../lib/settings.svelte';
  import Button from './Button.svelte';
  import Dialog from './Dialog.svelte';
  import Appearance from './settings/Appearance.svelte';
  import Output from './settings/Output.svelte';
  import Recovery from './settings/Recovery.svelte';

  let {
    active,
    onChoose,
    onClose,
  }: { active: string; onChoose: (id: string) => void; onClose: () => void } = $props();

  const SECTIONS = [
    {
      id: 'recovery',
      name: 'Recovery',
      lead: 'What the scan looks for. Turning one off makes the scan shorter.',
    },
    {
      id: 'output',
      name: 'Output',
      lead: 'What is saved. Nothing here changes what the scan finds.',
    },
    { id: 'appearance', name: 'Appearance', lead: 'You can change this during a scan.' },
  ] as const;

  type SectionId = (typeof SECTIONS)[number]['id'];

  let open = $state<SectionId>('recovery');

  const section = $derived(SECTIONS.find(({ id }) => id === open)!);

  /** A run is under way, so these apply to the next one rather than to it. */
  const locked = $derived(session.running);
</script>

<Dialog title="Settings" width="48rem" {onClose}>
  <div class="columns">
    <nav aria-label="Settings sections">
      {#each SECTIONS as { id, name } (id)}
        <!-- svelte-ignore a11y_autofocus -->
        <button
          type="button"
          autofocus={id === 'recovery'}
          aria-current={open === id ? 'true' : undefined}
          onclick={() => (open = id)}
        >
          {name}
        </button>
      {/each}
    </nav>

    <div class="panel">
      <div class="lead">
        <!-- Said rather than hidden: a control that silently did nothing is
             worse than one that explains when it will take effect. -->
        <p>
          {locked && open !== 'appearance'
            ? 'A scan is running. These can be changed when it ends.'
            : section.lead}
        </p>
        {#if open !== 'appearance' && settings.customized}
          <Button kind="link" disabled={locked} onclick={() => settings.reset()}>
            Restore defaults
          </Button>
        {/if}
      </div>

      <ul>
        {#if open === 'recovery'}
          <Recovery {locked} />
        {:else if open === 'output'}
          <Output {locked} />
        {:else}
          <Appearance {active} {onChoose} />
        {/if}
      </ul>
    </div>
  </div>
</Dialog>

<style>
  /* One height for every section, so choosing another does not resize the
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

  /* The selected row of a list, drawn the way the drive table draws one. */
  nav button[aria-current] {
    color: var(--row-selected-text);
    background: var(--row-selected);
    border-color: var(--row-selected-border);
    box-shadow: var(--row-selected-shadow);
  }

  nav button:focus-visible {
    outline-offset: -3px;
  }

  nav button[aria-current]:focus-visible {
    outline-color: currentColor;
  }

  .panel {
    flex: 1;
    min-width: 0;
    /* Room for the ring of whatever sits against the edge, and a gutter so
       the scrollbar is beside the words rather than on them. */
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

  .lead p {
    margin: 0;
  }

  ul {
    margin: 0;
    padding: 0;
    list-style: none;
  }

  /* The rows are the sections' own, and what they look like as a list is
     decided once, here. */
  ul > :global(li) {
    padding: var(--space-4) 0;
  }

  ul > :global(li + li) {
    border-top: 1px solid var(--rule);
  }
</style>
