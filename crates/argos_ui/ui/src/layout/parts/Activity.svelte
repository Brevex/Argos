<script lang="ts">
  /**
   * Block three: what the engine is doing, as it does it.
   *
   * Every figure below has one source, and none of them are estimates except
   * the one labelled as one:
   *
   * - **Pictures recovered** and **Data recovered** are the engine's own counts
   *   of artifacts that reached the output directory. They are *not* candidate
   *   counts. A signature hit that has not passed its format's state machine
   *   is not a recovery, and this pipeline validates after it sweeps — so both
   *   sit at zero while the surface is being read, and that is the truth about
   *   the run rather than a gap to fill (`A-CONFIDENCE-HONEST`).
   *   A run told to leave synthetic assets unwritten records every one of them
   *   in the manifest, and neither figure counts those: they describe the
   *   destination folder, and how many were recorded without being written is
   *   said in words beside the two rings.
   * - **Data read** is bytes read off the drive.
   * - **Elapsed** is a clock.
   * - **Remaining** is arithmetic on the read rate, shown with `≈` because it
   *   is a guess about time and nothing else.
   */
  import { bytes, count, duration } from '../../lib/format';
  import { session } from '../../lib/session.svelte';
  import Ring from './Ring.svelte';

  let {
    missing,
  }: {
    /** The next thing to choose before a run can start, if there is one. */
    missing: 'drive' | 'folder' | 'copy' | null;
  } = $props();

  const NEXT = {
    drive: 'Choose a drive.',
    folder: 'Choose where to save the pictures.',
    copy: 'Choose where to save the copy.',
  } as const;

  const status = $derived.by(() => {
    switch (session.phase) {
      case 'connecting':
        return 'Starting the recovery engine…';
      case 'scanning': {
        // A stop was asked for, and the engine is writing what the search
        // found. Saying so is what makes the wait legible instead of looking
        // like a button that did nothing.
        if (session.stopping) {
          return session.job === 'acquire'
            ? 'Stopping. What has been copied stays in the file.'
            : 'Stopping. Saving the pictures found so far.';
        }
        // The stage, named, because a run spends most of its time in passes
        // that are not the read.
        const doing = session.doing === '' ? 'Starting…' : session.doing;
        const percent = session.doneOfStage;
        const progress = percent === null ? doing : `${doing}: ${percent}%`;
        // In words as well as in the colour of the rings.
        if (session.paused) return `Paused. ${progress}`;
        // A stage whose figure has stopped moving is still working, and saying
        // so is more honest than repeating a percentage that has not changed.
        return session.progressStalled ? `${doing}: still working` : progress;
      }
      case 'done': {
        if (session.job === 'scan') {
          return 'Finished. Every candidate on the drive was examined.';
        }
        const copy = session.acquired;
        if (copy?.stoppedEarly) return 'Stopped. The file ends where the copy did.';
        if (copy?.complete) return 'Finished. Every sector was read into the file.';
        return 'Finished. The drive was copied.';
      }
      case 'cancelled':
        return 'Recovery cancelled. What it had saved is in the destination folder.';
      case 'failed':
        return session.job === 'acquire' ? 'The copy failed.' : 'The scan failed.';
      default:
        return missing === null ? 'Ready to start.' : NEXT[missing];
    }
  });

  /**
   * What the figures do not say about a run that ended.
   *
   * What was left unwritten is said here or nowhere: the manifest records every
   * one of them, and a viewer who is not told has no way to know there is more
   * in it than the files they can see. For a copy, a run its operator stopped
   * and a drive that would not be read are two different facts, never merged
   * (`A-CONFIDENCE-HONEST`).
   */
  const account = $derived.by(() => {
    if (session.phase !== 'done') return '';
    if (session.job === 'scan') {
      return session.omitted === 0
        ? ''
        : `${count(session.omitted)} system assets were recorded in the manifest and not saved.`;
    }
    const copy = session.acquired;
    if (copy === null) return '';
    const said = [];
    if (copy.stoppedEarly) said.push(`${count(copy.notAttempted)} sectors were never read.`);
    if (copy.unreadableRegions > 0) {
      said.push(
        `${count(copy.unreadableRegions)} runs of sectors could not be read and are filled with zeroes in the file.`,
      );
    }
    return said.join(' ');
  });

  const remaining = $derived(session.remaining);

  /**
   * Which of the five things a run can be doing, for the arcs to take their
   * colour from.
   *
   * One meaning, one colour, in every theme: what "under way" looks like is a
   * theme's decision and what is under way is this one's. Named states rather
   * than colours, so no component here ever picks a hue.
   */
  const state = $derived.by(() => {
    if (session.phase === 'failed') return 'failed';
    if (session.phase === 'cancelled') return 'cancelled';
    if (session.phase === 'done') return 'done';
    if (session.paused) return 'paused';
    return 'running';
  });
</script>

<section>
  <p class="status" role="status">{status}</p>

  <div class="rings" data-state={state}>
    {#if session.job === 'acquire'}
      <Ring label="Copy" fraction={session.scanned} />
    {:else}
      <Ring label="Scan" fraction={session.scanned} />
      <Ring label="Recovery" fraction={session.recovered} />
    {/if}
  </div>

  <dl class="stats">
    {#if session.job === 'acquire'}
      <div>
        <dt>Sectors copied</dt>
        <dd>{count(session.acquired?.recovered ?? session.work.done)}</dd>
      </div>
      <div>
        <dt>Total sectors</dt>
        <dd>{count(session.acquired?.sectors ?? session.work.total)}</dd>
      </div>
      <div>
        <dt>Unreadable runs</dt>
        <dd>{count(session.acquired?.unreadableRegions ?? 0)}</dd>
      </div>
      <div>
        <dt>Never read</dt>
        <dd>{count(session.acquired?.notAttempted ?? 0)}</dd>
      </div>
    {:else}
      <div>
        <dt>Pictures recovered</dt>
        <dd>{count(session.artifacts)}</dd>
      </div>
      <div>
        <dt>Data read</dt>
        <dd>{bytes(session.sweep.done)}</dd>
      </div>
      <div>
        <dt>Data recovered</dt>
        <dd>{bytes(session.stored)}</dd>
      </div>
    {/if}
    <div>
      <dt>Elapsed</dt>
      <dd>{duration(session.elapsed)}</dd>
    </div>
    <div>
      <dt>Remaining</dt>
      <dd>{remaining === null ? '—' : `≈ ${duration(remaining)}`}</dd>
    </div>
  </dl>

  <!--
    What went wrong, or what the figures leave out. What the engine *warns*
    about is a property of the drive, and it is stamped on that drive's own row
    in the table above, where it is read before the drive is chosen.
  -->
  <div class="notes">
    {#if session.problem}
      <p class="problem" role="alert">{session.problem}</p>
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

  /*
   * The arcs take their colour from the run's state, and this is the only
   * place that mapping exists.
   */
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

  /* The rule between two figures stops short of the box, so the strip reads
     as one panel with divisions rather than as five boxes in a row. */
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

  /*
   * Set as prose: no box and no coloured edge. What earns the emphasis is the
   * error, and it gets it from its colour and from being last.
   *
   * Its line is kept free whether or not there is anything to say, so nothing
   * above moves when there is; a message too long for it scrolls.
   */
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
