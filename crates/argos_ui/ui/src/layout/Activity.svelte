<script lang="ts">
  /**
   * What the engine is doing, as it does it.
   *
   * Every figure is one the engine sent, except the time left, which is a guess
   * and says so with its `≈`. Pictures are counted when they reach the
   * destination folder. While the drive is being read that is none, and zero is
   * then the truth about the run (`A-CONFIDENCE-HONEST`).
   */
  import { bytes, count, duration } from '../lib/format';
  import { session } from '../lib/session.svelte';
  import Ring from './Ring.svelte';

  let {
    missing,
  }: {
    /** What has to be chosen next before a run can start. */
    missing: 'drive' | 'folder' | 'copy' | null;
  } = $props();

  const NEXT = {
    drive: 'Choose a drive.',
    folder: 'Choose where to save the pictures.',
    copy: 'Choose where to save the copy.',
  };

  const run = $derived(session.run);
  const copying = $derived(session.job === 'acquire');
  const remaining = $derived(session.remaining);

  const status = $derived.by(() => {
    switch (session.phase) {
      case 'connecting':
        return 'Starting the recovery engine…';
      case 'scanning': {
        // Said from the press on, or the wait would look like a button that
        // did nothing.
        if (run.stopping) {
          return copying
            ? 'Stopping. What has been copied stays in the file.'
            : 'Stopping. Saving the pictures found so far.';
        }
        const doing = session.doing || 'Starting…';
        const progress = session.percent === null ? doing : `${doing}: ${session.percent}%`;
        if (run.paused) return `Paused. ${progress}`;
        return session.still ? `${doing}: still working` : progress;
      }
      case 'done':
        if (!copying) return 'Finished. Every candidate on the drive was examined.';
        if (run.copy?.stoppedEarly) return 'Stopped. The file ends where the copy did.';
        if (run.copy?.complete) return 'Finished. Every sector was read into the file.';
        return 'Finished. The drive was copied.';
      case 'cancelled':
        return 'Recovery cancelled. What it had saved is in the destination folder.';
      case 'failed':
        return copying ? 'The copy failed.' : 'The scan failed.';
      default:
        return missing === null ? 'Ready to start.' : NEXT[missing];
    }
  });

  /**
   * What the figures leave out of a run that ended. The part of a drive that
   * was never tried and the part that would not be read are two facts, and are
   * never added up (`A-CONFIDENCE-HONEST`).
   */
  const account = $derived.by(() => {
    if (session.phase !== 'done') return '';
    const said = [];
    if (run.omitted > 0) {
      said.push(`${count(run.omitted)} system assets were recorded in the manifest and not saved.`);
    }
    if (run.copy?.stoppedEarly) said.push(`${count(run.copy.notAttempted)} sectors were never read.`);
    if (run.copy && run.copy.unreadableRegions > 0) {
      said.push(
        `${count(run.copy.unreadableRegions)} runs of sectors could not be read and are filled with zeroes in the file.`,
      );
    }
    return said.join(' ');
  });

  /** What the arcs take their colour from. */
  const state = $derived(
    session.phase === 'failed' || session.phase === 'cancelled' || session.phase === 'done'
      ? session.phase
      : run.paused
        ? 'paused'
        : 'running',
  );
</script>

{#snippet figure(name: string, value: string)}
  <div>
    <dt>{name}</dt>
    <dd>{value}</dd>
  </div>
{/snippet}

<section>
  <p class="status" role="status">{status}</p>

  <div class="rings" data-state={state}>
    {#if copying}
      <Ring label="Copy" fraction={session.scanned} />
    {:else}
      <Ring label="Scan" fraction={session.scanned} />
      <Ring label="Recovery" fraction={session.saved} />
    {/if}
  </div>

  <dl class="stats">
    {#if copying}
      {@render figure('Sectors copied', count(run.copy?.recovered ?? run.work.done))}
      {@render figure('Total sectors', count(run.copy?.sectors ?? run.work.total))}
      {@render figure('Unreadable runs', count(run.copy?.unreadableRegions ?? 0))}
      {@render figure('Never read', count(run.copy?.notAttempted ?? 0))}
    {:else}
      {@render figure('Pictures recovered', count(run.pictures))}
      {@render figure('Data read', bytes(run.read.done))}
      {@render figure('Data recovered', bytes(run.stored))}
    {/if}
    {@render figure('Elapsed', duration(session.elapsed))}
    {@render figure('Remaining', remaining === null ? '—' : `≈ ${duration(remaining)}`)}
  </dl>

  <div class="notes">
    {#if run.problem}
      <p class="problem" role="alert">{run.problem}</p>
    {:else if account}
      <p>{account}</p>
    {/if}
  </div>
</section>

<style>
  section {
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    /* Takes every pixel the fixed blocks left. */
    flex: 1 1 auto;
    min-height: 0;
    width: 100%;
    overflow: hidden;
  }

  .status {
    margin: 0 0 var(--block-gap);
    font-size: var(--type-lg);
    color: var(--instruction);
    text-align: center;
  }

  .rings {
    display: flex;
    gap: var(--ring-gap);
    margin-bottom: var(--block-gap);
  }

  .rings[data-state='running'] {
    --ring: var(--progress-running);
  }

  .rings[data-state='paused'] {
    --ring: var(--progress-paused);
  }

  .rings[data-state='done'] {
    --ring: var(--progress-done);
  }

  .rings[data-state='cancelled'] {
    --ring: var(--progress-cancelled);
  }

  .rings[data-state='failed'] {
    --ring: var(--progress-failed);
  }

  .stats {
    display: grid;
    /* As many equal columns as there are figures: a copy has one more. */
    grid-auto-flow: column;
    grid-auto-columns: minmax(0, 1fr);
    width: 100%;
    max-width: 56.25rem;
    margin: 0;
    padding: var(--space-3) 0;
    background: var(--pane);
    border: 1px solid var(--pane-border);
    border-radius: var(--pane-radius);
    box-shadow: var(--pane-shadow);
  }

  .stats > div {
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: var(--space-1);
    padding: 0 var(--space-3);
    min-width: 0;
  }

  /* The rule between two figures stops short of the box, so that the strip is
     one panel with divisions and not five boxes in a row. */
  .stats > div + div {
    position: relative;
  }

  .stats > div + div::before {
    content: '';
    position: absolute;
    left: 0;
    top: var(--space-2);
    bottom: var(--space-2);
    border-left: 1px solid var(--rule);
  }

  dt {
    color: var(--text-dim);
    text-align: center;
  }

  dd {
    margin: 0;
    font-size: var(--type-xl);
    line-height: 1.3;
    font-variant-numeric: tabular-nums;
    text-shadow: var(--text-glow);
    white-space: nowrap;
  }

  /* Its line is kept free when there is nothing to say, so that nothing above
     moves when there is. A message too long for it scrolls. */
  .notes {
    flex: 0 1 auto;
    width: 100%;
    max-width: 56.25rem;
    min-height: 1.5em;
    margin-top: var(--space-3);
    overflow-y: auto;
    text-align: center;
    color: var(--text-dim);
  }

  .notes p {
    margin: 0;
  }

  .problem {
    color: var(--danger);
    overflow-wrap: anywhere;
    user-select: text;
    -webkit-user-select: text;
  }
</style>
