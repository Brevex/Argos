<script lang="ts">
  /**
   * The window: one screen and one button.
   *
   * Choose a drive, what to do with it and where the result goes, then watch.
   * There is no other view, because the tool does nothing else: what a scan
   * recovers is in the destination folder, with the manifest beside it.
   *
   * A theme gives values to the tokens this markup reads and swaps no
   * component, so changing it in the middle of a scan loses nothing.
   */
  import { onMount, untrack } from 'svelte';
  import { getCurrentWindow } from '@tauri-apps/api/window';
  import { open as openDialog } from '@tauri-apps/plugin-dialog';

  import type { Device } from '../lib/dto';
  import * as ipc from '../lib/ipc';
  import { session, type Job } from '../lib/session.svelte';
  import * as settings from '../lib/settings.svelte';
  import * as themes from '../themes/index.svelte';
  import Activity from './Activity.svelte';
  import Button from './Button.svelte';
  import Caption from './Caption.svelte';
  import Destination from './Destination.svelte';
  import Dialog from './Dialog.svelte';
  import DriveTable from './DriveTable.svelte';
  import JobChoice from './JobChoice.svelte';
  import SettingsDialog from './SettingsDialog.svelte';

  /** How often the clock moves while a run is under way. */
  const TICK_MS = 500;

  /** What an image of a drive is usually called. The dialog offers any file. */
  const IMAGE_EXTENSIONS = ['img', 'dd', 'raw', 'bin', 'iso'];

  const frame = getCurrentWindow();

  let devices = $state<Device[]>([]);
  /** Images opened in this window, in the order they were. */
  let images = $state<string[]>([]);
  let listing = $state<'reading' | 'failed' | 'read'>('reading');
  /** Whether there is an engine to ask. */
  let connected = $state(false);

  let source = $state('');
  let job = $state<Job>('scan');
  /** Where each job writes, apart, so that changing jobs loses neither. */
  let targets = $state<Record<Job, string>>({ scan: '', acquire: '' });

  /** Whether the system says that this is the window being worked in. */
  let focused = $state(true);
  let settingsOpen = $state(false);
  /** What is being asked before a run loses something for good. */
  let asking = $state<'quit' | 'skip' | null>(null);

  /** What has to be chosen next, one thing at a time. */
  const missing = $derived.by(() => {
    if (source === '') return 'drive';
    if (targets[job] === '') return job === 'acquire' ? 'copy' : 'folder';
    return null;
  });

  /**
   * The one button: what it says, whether it can be pressed, and what it does.
   *
   * Cancel ends the search, and the run then saves what the search found. That
   * can take minutes, so it can be given up as well, but only after a question:
   * the button sits where Cancel was, and a double press would throw away what
   * Cancel promised to keep. A copy has nothing left to do after its stop.
   */
  const action = $derived.by(() => {
    const free = !session.busy;
    if (session.run.stopping) {
      return session.job === 'acquire'
        ? { label: 'Stopping…', enabled: false, press: () => undefined }
        : { label: 'Skip saving…', enabled: free, press: () => (asking = 'skip') };
    }
    if (session.running) return { label: 'Cancel', enabled: free, press: () => session.stop() };
    return {
      label: job === 'acquire' ? 'Copy drive' : 'Start scan',
      enabled: free && connected && missing === null,
      press: () => session.start(job, source, targets[job]),
    };
  });

  const question = $derived.by(() => {
    if (asking === 'quit') {
      return {
        title: 'Close Argos?',
        text:
          session.job === 'acquire'
            ? 'The drive is still being copied. Closing now leaves the file unfinished. Copying the drive to the same file goes on from there.'
            : 'A recovery is still running. Closing now can lose pictures it has found and not saved. To keep them, cancel the recovery first.',
        yes: 'Close anyway',
        no: 'Keep running',
        // Asking the window to close would bring this question back.
        act: () => frame.destroy(),
      };
    }
    if (asking === 'skip') {
      return {
        title: 'Skip saving?',
        text: 'Pictures that were found and not saved yet will be lost. Finding them again means scanning the drive again.',
        yes: 'Skip saving',
        no: 'Keep saving',
        act: () => session.stop(),
      };
    }
    return null;
  });

  // A run that ended while the question was up answered it.
  $effect(() => {
    if (!session.running) asking = null;
  });

  // A finished copy is what to scan next, so it joins the list by itself.
  $effect(() => {
    const image = session.run.copy?.image;
    if (image !== undefined) untrack(() => addImage(image));
  });

  function addImage(path: string): void {
    if (!images.includes(path)) images.push(path);
  }

  /** Changes the job, and the figures shown while there are none to lose. */
  function choose(chosen: Job): void {
    job = chosen;
    if (session.phase === 'idle') session.job = chosen;
  }

  /**
   * Lists the drives, starting the engine when there is none: the same button
   * recovers from one that would not start and from one that stopped.
   */
  async function refresh(): Promise<void> {
    listing = 'reading';
    session.run.problem = '';
    try {
      const { devices: found } = connected
        ? await ipc.devices().catch(reconnect)
        : await reconnect();
      // Whole disks only. A partition leaves out the partition table, the space
      // between partitions and what an earlier filesystem left there.
      devices = found.filter((device) => device.kind === 'disk');
      listing = 'read';
    } catch (err) {
      devices = [];
      listing = 'failed';
      session.run.problem = String(err);
    }
    if (![...devices.map((device) => device.path), ...images].includes(source)) source = '';
  }

  async function reconnect() {
    connected = false;
    await ipc.connect();
    connected = true;
    return ipc.devices();
  }

  /** Adds an image of a drive to the list and chooses it. */
  async function openImage(): Promise<void> {
    try {
      const picked = await openDialog({
        title: 'Open a drive image',
        defaultPath: await ipc.home(),
        filters: [
          { name: 'Drive images', extensions: IMAGE_EXTENSIONS },
          { name: 'All files', extensions: ['*'] },
        ],
      });
      if (picked === null) return;
      addImage(picked);
      source = picked;
    } catch (err) {
      session.run.problem = String(err);
    }
  }

  onMount(() => {
    void themes.restore();
    void settings.restore();
    const listeners = [
      ipc.onMessage((message) => session.hear(message)),
      frame.onFocusChanged(({ payload }) => (focused = payload)),
      // Every way out comes through here: the caption, the window's menu, the
      // keyboard. A run is hours of reading a drive that may not survive being
      // read again, and one stray press must not end it.
      frame.onCloseRequested((event) => {
        if (!session.running) return;
        event.preventDefault();
        asking = 'quit';
      }),
    ];
    void refresh();
    const clock = setInterval(() => session.tick(), TICK_MS);
    return () => {
      clearInterval(clock);
      for (const listener of listeners) void listener.then((stop) => stop());
    };
  });
</script>

<div class="window">
  <Caption
    title="Argos"
    level="h1"
    drag
    inactive={settingsOpen || asking !== null || !focused}
    buttons={[
      { icon: 'minimise', label: 'Minimise', press: () => void frame.minimize() },
      { icon: 'maximise', label: 'Maximise', press: () => void frame.toggleMaximize() },
      { icon: 'close', label: 'Close', press: () => void frame.close() },
    ]}
  />

  <main>
    <div class="form">
      <DriveTable
        {devices}
        {images}
        {listing}
        selected={source}
        disabled={session.running}
        onSelect={(path) => (source = path)}
        onRefresh={refresh}
        onOpenImage={openImage}
        onSettings={() => (settingsOpen = true)}
      />
      <JobChoice {job} disabled={session.running} onChange={choose} />
      <Destination
        value={targets[job]}
        kind={job === 'acquire' ? 'file' : 'folder'}
        disabled={session.running}
        onChange={(path) => (targets[job] = path)}
        onProblem={(reason) => (session.run.problem = reason)}
      />
    </div>

    <Activity {missing} />

    <div class="controls">
      <!-- Not while the engine is winding down, and not for a copy, which has no
           stages to stop between. -->
      {#if session.running && !session.run.stopping && session.job === 'scan'}
        <Button large width="9.4rem" disabled={session.busy} onclick={() => session.suspend()}>
          {session.run.paused ? 'Resume' : 'Pause'}
        </Button>
      {/if}
      <!-- The accent is for starting. Stopping is offered and never urged. -->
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

{#if question}
  <Dialog title={question.title} width="32rem" onClose={() => (asking = null)}>
    <p>{question.text}</p>
    <div class="answers">
      <!-- Neither wears the accent, which would recommend it. The safe one has
           the focus, for whoever dismisses a dialog by reflex. -->
      <Button
        onclick={() => {
          void question.act();
          asking = null;
        }}
      >
        {question.yes}
      </Button>
      <!-- svelte-ignore a11y_autofocus -->
      <Button autofocus onclick={() => (asking = null)}>{question.no}</Button>
    </div>
  </Dialog>
{/if}

{#if settingsOpen}
  <SettingsDialog onClose={() => (settingsOpen = false)} />
{/if}

<style>
  /*
   * The frame and the measures of the layout. The system draws no decoration:
   * edge, corner and shadow are these rules.
   *
   * What takes up the window's height is derived from it, with a floor and a
   * ceiling, so that the blocks shrink together and nothing has to scroll.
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
    /* The frame's corner cuts whatever is inside it. */
    overflow: hidden;
  }

  /* The bright line inside the dark one. An element of its own, because no
     shadow can be added to a theme's `none`. */
  .window::before {
    content: '';
    position: absolute;
    inset: 0;
    z-index: 3;
    pointer-events: none;
    border-radius: inherit;
    box-shadow: inset 0 0 0 1px var(--window-border);
  }

  /* What the frame goes around. Under a theme whose frame is a line this is
     the whole window. */
  main {
    flex: 1;
    min-height: 0;
    /* Nothing scrolls. The form's height is fixed and the activity takes what
       is left, so that a message cannot move anything. */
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

  /* One sheet or separate controls: a theme decides by filling this or not. */
  .form {
    width: 100%;
    max-width: 70rem;
    /* A form that gave ground would cut a row of the table in half. */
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

  .controls,
  .answers {
    display: flex;
    align-items: center;
    gap: var(--space-3);
  }

  p {
    margin: 0;
    max-width: var(--measure);
  }

  .answers {
    justify-content: flex-end;
    margin-top: var(--space-6);
  }
</style>
