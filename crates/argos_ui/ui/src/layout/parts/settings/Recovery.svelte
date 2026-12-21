<script lang="ts">
  /**
   * What the next scan looks for.
   *
   * A switch chooses what to ask the engine for. What a stage does and what it
   * finds are the engine's, and it refuses a combination it cannot run rather
   * than being pre-judged here (`A-SHELL-NO-DOMAIN`).
   */
  import { open } from '@tauri-apps/plugin-dialog';

  import { settings } from '../../../lib/settings.svelte';
  import Button from '../Button.svelte';
  import Limit from './Limit.svelte';
  import Option from './Option.svelte';

  let { locked }: { locked: boolean } = $props();

  let problem = $state('');

  /**
   * Names the photograph whose tables are lent.
   *
   * A file rather than a switch, because the technique cannot work without
   * one: there is nothing to fall back on if no sibling is named.
   */
  async function chooseReference(): Promise<void> {
    problem = '';
    try {
      const picked = await open({
        multiple: false,
        directory: false,
        title: 'A photograph from the same camera',
        filters: [{ name: 'Photographs', extensions: ['jpg', 'jpeg', 'JPG', 'JPEG'] }],
      });
      if (typeof picked === 'string') settings.setReference(picked);
    } catch (err) {
      problem = String(err);
    }
  }
</script>

<!-- In the order a scan runs them. -->
<Option
  name="Filesystem records"
  about="Finds files whose records survive, with names and dates."
  checked={settings.filesystem}
  disabled={locked}
  onChange={(on) => settings.setStage('filesystem', on)}
/>
<Option
  name="Surface carving"
  about="Reads the whole drive for pictures with no records."
  checked={settings.carving}
  disabled={locked}
  onChange={(on) => settings.setStage('carving', on)}
/>
<Option
  name="Fragment reassembly"
  about="Rejoins pictures stored in pieces. Needs surface carving."
  checked={settings.reassembly}
  disabled={locked}
  onChange={(on) => settings.setStage('reassembly', on)}
>
  <Limit
    before="Give up after"
    after="minutes"
    about="Set 0 to try every fragment, however long it takes."
    value={settings.reassemblyBudget}
    placeholder="120"
    disabled={locked}
    onChange={(value) => settings.setNumber('reassemblyBudget', value)}
  />
</Option>
<Option
  name="Labelling"
  about="Marks each picture as a photograph or an app asset. Never changes what is recovered."
  checked={settings.triage}
  disabled={locked}
  onChange={(on) => settings.setFlag('triage', on)}
/>

<li>
  <h3>Fragments with no beginning</h3>
  <p>
    A JPEG that lost its beginning cannot be opened. Name a photograph from the same camera and
    Argos borrows its header to show what is left. The results go to a separate
    <code>grafted</code> folder and are not listed in the manifest, because they are not files the
    drive held.
  </p>
  <div class="picker">
    <Button disabled={locked} onclick={chooseReference}>
      {settings.reference === null ? 'Choose photograph…' : 'Change photograph…'}
    </Button>
    {#if settings.reference !== null}
      <Button disabled={locked} onclick={() => settings.setReference(null)}>Remove</Button>
      <span class="chosen" title={settings.reference}><bdi>{settings.reference}</bdi></span>
    {/if}
  </div>
  {#if problem}<p class="problem" role="alert">{problem}</p>{/if}
</li>

<style>
  h3 {
    margin: 0;
    font-size: inherit;
    font-weight: 400;
    color: var(--heading);
  }

  p {
    margin: var(--space-1) 0 0;
    max-width: var(--measure);
    color: var(--text-dim);
  }

  code {
    font-family: inherit;
    color: var(--text);
  }

  .picker {
    display: flex;
    align-items: center;
    gap: var(--space-3);
    margin-top: var(--space-3);
  }

  /* Cut at the front: what tells two photographs apart is the end of the
     path. The `bdi` keeps its slashes where they were. */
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
</style>
