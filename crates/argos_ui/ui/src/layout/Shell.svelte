<script lang="ts">
  /**
   * The base layout, and the only structure this application has.
   *
   * One screen, three blocks and one button: choose a drive, choose where the
   * pictures go, watch what happens. There are no other views and no navigation,
   * because there is nothing else the tool does — everything a scan produces
   * lands in the destination folder, and the manifest beside it is the record.
   *
   * A theme contributes values for the tokens this markup reads and nothing
   * else: no component here is ever swapped, so switching a theme costs
   * nothing and loses nothing, including mid-scan.
   */
  import { onMount, untrack } from 'svelte';
  import { getCurrentWindow } from '@tauri-apps/api/window';
  import { open as openDialog } from '@tauri-apps/plugin-dialog';

  import type { Device } from '../lib/dto';
  import * as ipc from '../lib/ipc';
  import { session, subscribe } from '../lib/session.svelte';
  import { settings } from '../lib/settings.svelte';
  import { active, apply, remembered } from '../themes/active.svelte';

  import TitleBar from './parts/TitleBar.svelte';
  import DriveTable from './parts/DriveTable.svelte';
  import JobChoice, { type Job } from './parts/JobChoice.svelte';
  import Destination from './parts/Destination.svelte';
  import Activity from './parts/Activity.svelte';
  import Button from './parts/Button.svelte';
  import ConfirmDialog from './parts/ConfirmDialog.svelte';
  import SettingsDialog from './parts/SettingsDialog.svelte';

  /** How often the elapsed clock advances while a scan runs. */
  const TICK_MS = 500;

  /** Extensions a raw drive image is usually given. The picker offers any file. */
  const IMAGE_EXTENSIONS = ['img', 'dd', 'raw', 'bin', 'iso'];

  let devices = $state<Device[]>([]);
  /** Drive images opened in this window, in the order they were. */
  let images = $state<string[]>([]);
  let source = $state('');
  let destination = $state('');
  let busy = $state(false);
  /** Whether there is an engine on the other end to ask. */
  let connected = $state(false);
  let listing = $state<'reading' | 'failed' | 'read'>('reading');
  let settingsOpen = $state(false);
  /**
   * What the window is asking before a run loses something for good: closing
   * it, or giving up the writing a cancelled one still has to do.
   *
   * Only ever while a run is under way. A window with nothing running closes
   * on the first press, because there is nothing to lose by closing it.
   */
  let asking = $state<'quit' | 'skip' | null>(null);
  let job = $state<Job>('scan');
  /** Where each job writes, kept apart so switching does not lose either. */
  let imagePath = $state('');

  const target = $derived(job === 'acquire' ? imagePath : destination);
  /** What a run still needs to be told, asked for one thing at a time. */
  const missing = $derived.by(() => {
    if (source === '') return 'drive';
    if (target === '') return job === 'acquire' ? 'copy' : 'folder';
    return null;
  });
  const ready = $derived(connected && missing === null && !busy);

  /**
   * The single button: what it says, what it does, and whether it can be
   * pressed.
   *
   * Cancel stops the search and lets the run write what the search found: on a
   * large drive, the hours of reading that came before the press. That writing
   * is itself a stage worth minutes, so it can be given up too — but it is
   * asked about first, because it sits where Cancel was and a double press
   * would otherwise throw away the very thing Cancel promised to keep. A copy
   * has nothing after its stop, so there its button is spent.
   */
  const action = $derived.by(() => {
    if (session.stopping) {
      return session.job === 'acquire'
        ? { label: 'Stopping…', enabled: false, press: () => undefined }
        : { label: 'Skip saving…', enabled: !busy, press: () => (asking = 'skip') };
    }
    if (session.running) return { label: 'Cancel', enabled: !busy, press: stop };
    return { label: job === 'acquire' ? 'Copy drive' : 'Start scan', enabled: ready, press: start };
  });

  // A run that ended while the question was up answered it.
  $effect(() => {
    if (!session.running) asking = null;
  });

  // A finished copy is the thing to scan next, so it joins the list by itself.
  $effect(() => {
    const image = session.acquired?.image;
    if (image !== undefined) untrack(() => addImage(image));
  });

  /** Takes the job, and shows its own figures while there are none to lose. */
  function choose(chosen: Job): void {
    job = chosen;
    if (session.phase === 'idle') session.job = chosen;
  }

  function addImage(path: string): void {
    if (!images.includes(path)) images.push(path);
  }

  /**
   * Reads what this machine has, connecting to the engine first when there is
   * no connection, so the same button recovers from an engine that would not
   * start or that stopped.
   *
   * The engine runs with the privileges this window already holds, so what is
   * listed here is what a scan will actually be able to read. A selection that
   * no longer exists is dropped rather than carried.
   */
  async function refresh(): Promise<void> {
    listing = 'reading';
    session.problem = '';
    try {
      if (!connected) await ipc.connect();
      connected = true;
      // Whole disks only. A scan of one partition cannot see the partition
      // table, the space between partitions, or the residue an earlier
      // filesystem left behind, and this tool exists to read the whole medium.
      const inventory = await ipc.devices();
      devices = inventory.devices.filter((device) => device.kind === 'disk');
      listing = 'read';
    } catch (err) {
      connected = false;
      devices = [];
      listing = 'failed';
      session.problem = String(err);
    }
    if (![...devices.map((device) => device.path), ...images].includes(source)) source = '';
  }

  /** Adds a copy of a drive to the list and chooses it. */
  async function openImage(): Promise<void> {
    try {
      const picked = await openDialog({
        title: 'Open a drive image',
        multiple: false,
        directory: false,
        defaultPath: (await ipc.invokerHome().catch(() => '')) || undefined,
        filters: [
          { name: 'Drive images', extensions: IMAGE_EXTENSIONS },
          { name: 'All files', extensions: ['*'] },
        ],
      });
      if (typeof picked !== 'string') return;
      addImage(picked);
      source = picked;
    } catch (err) {
      session.problem = String(err);
    }
  }

  async function start(): Promise<void> {
    busy = true;
    session.problem = '';
    session.job = job;
    session.phase = 'connecting';
    try {
      // The settings panel builds this, and it opens on the engine's own
      // defaults — so a window nobody has touched runs exactly what
      // `argos scan <source> --out <destination>` runs, and one that has been
      // touched runs the same scan the equivalent flags would (`A-CLI-FIRST`).
      // Every field is a field of `ScanRequest`; nothing is decided here.
      if (job === 'acquire') {
        // Copying does not scan what it copied. Two jobs, asked for one at a
        // time, so the person choosing to read a failing disk exactly once is
        // not then made to read it again by the same button.
        const copy = await ipc.acquireStart(source, imagePath);
        session.begin(copy.source, 'acquire');
        return;
      }
      const started = await ipc.scanStart(settings.request(source, destination));
      session.begin(started.source);
    } catch (err) {
      session.problem = String(err);
      session.phase = 'failed';
    } finally {
      busy = false;
    }
  }

  async function stop(): Promise<void> {
    busy = true;
    // Set before the call, not after it: the engine stops at the next artifact
    // boundary and the run can go on for a moment afterwards, and a screen
    // that says nothing in that moment is a screen the user presses again.
    session.stopping = true;
    try {
      await ipc.scanCancel();
    } catch (err) {
      session.problem = String(err);
      session.stopping = false;
    } finally {
      busy = false;
    }
  }

  /**
   * Closes for real, having been told to.
   *
   * `destroy` rather than `close`: a close is a request, and this window
   * answers requests with the very dialog that produced this call.
   */
  function quit(): void {
    asking = null;
    void getCurrentWindow().destroy();
  }

  /** Gives up the writing a cancelled run still has to do. */
  function skip(): void {
    asking = null;
    void stop();
  }

  /**
   * Suspends the run, or lets it carry on.
   *
   * Nothing recovered is discarded either way and the medium stays open, so
   * this is not a smaller Cancel: it is how a scan that runs for hours gives
   * the machine back without losing the hours. Which way it goes is read from
   * the engine's own state, never from a flag this window keeps.
   */
  async function suspend(): Promise<void> {
    busy = true;
    try {
      await (session.paused ? ipc.scanResume() : ipc.scanPause());
    } catch (err) {
      session.problem = String(err);
    } finally {
      busy = false;
    }
  }

  onMount(() => {
    void remembered().then(apply);
    // The panel opens on whatever was last chosen. Read once, here, so the
    // button and the panel cannot disagree about what the next scan will run.
    void settings.restore();

    let unlisten: (() => void) | undefined;
    void subscribe().then((stop) => {
      unlisten = stop;
    });
    void refresh();

    // Every way out arrives here: the caption's X, the window menu, Alt+F4.
    // A recovery is hours of reading a disk that may not survive being read
    // again, and one stray press must not be able to end it.
    let unclose: (() => void) | undefined;
    void getCurrentWindow()
      .onCloseRequested((event) => {
        // Left unprevented, the close goes through as it always has: nothing
        // is running, so there is nothing to lose by letting the window go.
        if (!session.running) return;
        event.preventDefault();
        asking = 'quit';
      })
      .then((off) => {
        unclose = off;
      });

    const tick = setInterval(() => {
      if (session.phase === 'scanning') session.now = Date.now();
    }, TICK_MS);

    return () => {
      unlisten?.();
      unclose?.();
      clearInterval(tick);
    };
  });
</script>

<div class="window">
  <TitleBar covered={settingsOpen || asking !== null} />

  <main>
    <div class="form">
      <DriveTable
        {devices}
        {images}
        {listing}
        selected={source}
        disabled={session.running}
        onSelect={(path) => (source = path)}
        onRefresh={() => void refresh()}
        onOpenImage={() => void openImage()}
        onSettings={() => (settingsOpen = true)}
      />
      <JobChoice {job} disabled={session.running} onChange={choose} />
      <Destination
        value={target}
        kind={job === 'acquire' ? 'file' : 'folder'}
        disabled={session.running}
        onChange={(path) => (job === 'acquire' ? (imagePath = path) : (destination = path))}
        onProblem={(reason) => (session.problem = reason)}
      />
    </div>

    <Activity {missing} />

    <div class="controls">
      <!-- Only while there is something to suspend: not once the engine is
           winding down, and not for a copy, which has no stages to stop
           between. -->
      {#if session.running && !session.stopping && session.job === 'scan'}
        <Button large width="9.4rem" disabled={busy} onclick={suspend}>
          {session.paused ? 'Resume' : 'Pause'}
        </Button>
      {/if}
      <!-- The accent is for starting. Stopping is offered, never urged. -->
      <Button
        kind={session.running ? 'ordinary' : 'action'}
        large
        width="16.9rem"
        disabled={!action.enabled}
        onclick={action.press}
      >
        {action.label}
      </Button>
    </div>
  </main>
</div>

{#if asking === 'quit'}
  <ConfirmDialog
    title="Close Argos?"
    text={session.job === 'acquire'
      ? 'The drive is still being copied. Closing now leaves the file unfinished.'
      : 'A recovery is still running. Closing now can lose pictures it has found and not saved. To keep them, cancel the recovery first.'}
    confirm="Close anyway"
    keep="Keep running"
    onConfirm={quit}
    onKeep={() => (asking = null)}
  />
{:else if asking === 'skip'}
  <ConfirmDialog
    title="Skip saving?"
    text="Pictures that were found and not saved yet will be lost. Finding them again means scanning the drive again."
    confirm="Skip saving"
    keep="Keep saving"
    onConfirm={skip}
    onKeep={() => (asking = null)}
  />
{/if}

{#if settingsOpen}
  <SettingsDialog
    active={active.id}
    onChoose={(id) => void apply(id)}
    onClose={() => (settingsOpen = false)}
  />
{/if}

<style>
  /*
   * The frame and the layout's scale.
   *
   * The system draws no decorations, so the edge, the corner and the shadow
   * around this application are these rules and nothing else.
   *
   * Every measure that dominates the window's height is derived from it, with
   * a floor and a ceiling, so the blocks shrink together and nothing ever has
   * to scroll. `vh` rather than a media query because the frame is continuous:
   * there is no size at which the layout becomes a different layout. These
   * measures are the layout's, never a theme's — a theme decides colour, edge,
   * corner, texture and typeface, and a control sits in the same place under
   * all of them.
   */
  .window {
    --block-gap: clamp(0.5rem, 1.45vh, 1.1rem);
    --pane-pad: clamp(0.65rem, 1.6vh, 1.2rem);
    --row-height: clamp(1.8rem, 3.5vh, 2.7rem);
    --ring-size: clamp(4.6rem, 14.5vh, 9.6rem);
    --ring-gap: clamp(1.5rem, 7vw, 5.5rem);

    position: relative;
    display: flex;
    flex-direction: column;
    height: 100%;
    background-color: var(--backdrop);
    background-image: var(--backdrop-glow);
    border: 1px solid var(--window-edge);
    border-radius: var(--window-radius);
    box-shadow: var(--window-shadow);
    /* The corner has to cut what is inside it, or a pane's own corner would
       show through the frame's. */
    overflow: hidden;
  }

  /* The bright line inside the dark one. Its own element because a theme with
     no shadow cannot have one appended to `none`. */
  .window::before {
    content: '';
    position: absolute;
    inset: 0;
    z-index: 3;
    pointer-events: none;
    border-radius: inherit;
    box-shadow: inset 0 0 0 1px var(--window-border);
  }

  /* The client area, inside the frame band. On a theme whose frame is a
     hairline this is the whole window and nothing shows; on one with a wide
     translucent border it is the sheet the controls sit on, and the band
     around it is the frame. */
  main {
    flex: 1;
    min-height: 0;
    /* Nothing here scrolls. The blocks have fixed heights and the activity
       block takes whatever is left over, so a warning or an error arriving
       cannot move them. */
    overflow: hidden;
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: var(--block-gap);
    margin: 0 var(--window-inset) var(--window-inset);
    padding: var(--pane-pad) clamp(0.857rem, 3vw, 2.3rem);
    background: var(--main-surface);
    border: 1px solid var(--main-border);
    border-radius: var(--main-radius);
    box-shadow: var(--main-shadow);
  }

  /* Whether choosing what to read and choosing where to write are one sheet or
     two separate controls is the theme's call, so this carries no appearance
     of its own beyond what a theme gives it. */
  .form {
    width: 100%;
    max-width: 70rem;
    /* Never shrinks. Its height is fixed by the drive table's, and a sheet that
       gave ground would clip a row rather than hide one. */
    flex: none;
    display: flex;
    flex-direction: column;
    gap: var(--block-gap);
    padding: var(--pane-pad) clamp(0.8rem, 2vw, 1.375rem);
    background: var(--form-pane);
    border: 1px solid var(--form-pane-border);
    border-radius: var(--pane-radius);
    box-shadow: var(--form-pane-shadow);
  }

  .controls {
    display: flex;
    align-items: center;
    gap: var(--space-3);
  }
</style>
