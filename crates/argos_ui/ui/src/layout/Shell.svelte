<script lang="ts">
  import { onMount, untrack } from 'svelte';
  import { getCurrentWindow } from '@tauri-apps/api/window';
  import { open as openDialog } from '@tauri-apps/plugin-dialog';

  import type { Device } from '../lib/dto';
  import * as ipc from '../lib/ipc';
  import { session, type Job } from '../lib/session.svelte';
  import { restoreSettings } from '../lib/settings.svelte';
  import { restoreTheme } from '../themes/index.svelte';
  import Activity from './Activity.svelte';
  import Button from './Button.svelte';
  import Caption from './Caption.svelte';
  import Destination from './Destination.svelte';
  import Dialog from './Dialog.svelte';
  import DriveTable from './DriveTable.svelte';
  import JobChoice from './JobChoice.svelte';
  import SettingsDialog from './SettingsDialog.svelte';

  const CLOCK_INTERVAL_MS = 500;
  const IMAGE_EXTENSIONS = ['img', 'dd', 'raw', 'bin', 'iso'];

  const appWindow = getCurrentWindow();

  let isConnected = $state(false);
  let listingState = $state<'reading' | 'failed' | 'read'>('reading');
  let devices = $state<Device[]>([]);
  let images = $state<string[]>([]);
  let source = $state('');

  $effect(() => {
    const image = session.run.copyResult?.image;
    if (image !== undefined) untrack(() => addImage(image));
  });

  async function refreshDevices(): Promise<void> {
    listingState = 'reading';
    session.run.problem = '';
    try {
      const { devices: listed } = isConnected
        ? await ipc.listDevices().catch(reconnect)
        : await reconnect();
      devices = listed.filter((device) => device.kind === 'disk');
      listingState = 'read';
    } catch (err) {
      devices = [];
      listingState = 'failed';
      session.run.problem = String(err);
    }
    if (![...devices.map((device) => device.path), ...images].includes(source)) source = '';
  }

  async function reconnect() {
    isConnected = false;
    await ipc.connect();
    isConnected = true;
    return ipc.listDevices();
  }

  async function openImage(): Promise<void> {
    try {
      const picked = await openDialog({
        title: 'Open a drive image',
        defaultPath: await ipc.invokerHome(),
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

  function addImage(path: string): void {
    if (!images.includes(path)) images.push(path);
  }

  let job = $state<Job>('scan');
  let destinations = $state<Record<Job, string>>({ scan: '', acquire: '' });

  const missingInput = $derived.by(() => {
    if (source === '') return 'drive';
    if (destinations[job] === '') return job === 'acquire' ? 'copy' : 'folder';
    return null;
  });

  const mainAction = $derived.by(() => {
    const canRequest = !session.isRequestPending;
    if (session.run.isStopping && session.job === 'acquire') {
      return { label: 'Stopping…', isEnabled: false, run: () => undefined };
    }
    if (session.run.isStopping) {
      return { label: 'Skip saving…', isEnabled: canRequest, run: () => (pendingQuestion = 'skip') };
    }
    if (session.isRunning) return { label: 'Cancel', isEnabled: canRequest, run: () => session.stop() };
    return {
      label: job === 'acquire' ? 'Copy drive' : 'Start scan',
      isEnabled: canRequest && isConnected && missingInput === null,
      run: () => session.start(job, source, destinations[job]),
    };
  });

  function chooseJob(chosen: Job): void {
    job = chosen;
    if (session.phase === 'idle') session.job = chosen;
  }

  let isFocused = $state(true);
  let isSettingsOpen = $state(false);
  let pendingQuestion = $state<'quit' | 'skip' | null>(null);

  const question = $derived.by(() => {
    if (pendingQuestion === 'quit') {
      return {
        title: 'Close Argos?',
        text:
          session.job === 'acquire'
            ? 'The drive is still being copied. Closing now leaves the file unfinished. Copying the drive to the same file goes on from there.'
            : 'A recovery is still running. Closing now can lose pictures it has found and not saved. To keep them, cancel the recovery first.',
        confirmLabel: 'Close anyway',
        dismissLabel: 'Keep running',
        confirm: () => appWindow.destroy(),
      };
    }
    if (pendingQuestion === 'skip') {
      return {
        title: 'Skip saving?',
        text: 'Pictures that were found and not saved yet will be lost. Finding them again means scanning the drive again.',
        confirmLabel: 'Skip saving',
        dismissLabel: 'Keep saving',
        confirm: () => session.stop(),
      };
    }
    return null;
  });

  $effect(() => {
    if (!session.isRunning) pendingQuestion = null;
  });

  onMount(() => {
    void restoreTheme();
    void restoreSettings();
    const listeners = [
      ipc.onNotification((notification) => session.handle(notification)),
      appWindow.onFocusChanged(({ payload }) => (isFocused = payload)),
      appWindow.onCloseRequested((event) => {
        if (!session.isRunning) return;
        event.preventDefault();
        pendingQuestion = 'quit';
      }),
    ];
    void refreshDevices();
    const clock = setInterval(() => session.advanceClock(), CLOCK_INTERVAL_MS);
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
    inactive={isSettingsOpen || pendingQuestion !== null || !isFocused}
    buttons={[
      { icon: 'minimise', label: 'Minimise', press: () => void appWindow.minimize() },
      { icon: 'maximise', label: 'Maximise', press: () => void appWindow.toggleMaximize() },
      { icon: 'close', label: 'Close', press: () => void appWindow.close() },
    ]}
  />

  <main>
    <div class="form">
      <DriveTable
        {devices}
        {images}
        listing={listingState}
        selected={source}
        disabled={session.isRunning}
        onSelect={(path) => (source = path)}
        onRefresh={refreshDevices}
        onOpenImage={openImage}
        onSettings={() => (isSettingsOpen = true)}
      />
      <JobChoice {job} disabled={session.isRunning} onChange={chooseJob} />
      <Destination
        value={destinations[job]}
        kind={job === 'acquire' ? 'file' : 'folder'}
        disabled={session.isRunning}
        onChange={(path) => (destinations[job] = path)}
        onProblem={(reason) => (session.run.problem = reason)}
      />
    </div>

    <Activity {missingInput} />

    <div class="controls">
      {#if session.isRunning && !session.run.isStopping && session.job === 'scan'}
        <Button large width="9.4rem" disabled={session.isRequestPending} onclick={() => session.togglePause()}>
          {session.run.isPaused ? 'Resume' : 'Pause'}
        </Button>
      {/if}
      <Button
        kind={session.isRunning ? 'ordinary' : 'action'}
        large
        width="16.9rem"
        disabled={!mainAction.isEnabled}
        onclick={mainAction.run}
      >
        {mainAction.label}
      </Button>
    </div>
  </main>
</div>

{#if question}
  <Dialog title={question.title} width="32rem" onClose={() => (pendingQuestion = null)}>
    <p>{question.text}</p>
    <div class="answers">
      <Button
        onclick={() => {
          void question.confirm();
          pendingQuestion = null;
        }}
      >
        {question.confirmLabel}
      </Button>
      <!-- svelte-ignore a11y_autofocus -->
      <Button autofocus onclick={() => (pendingQuestion = null)}>{question.dismissLabel}</Button>
    </div>
  </Dialog>
{/if}

{#if isSettingsOpen}
  <SettingsDialog onClose={() => (isSettingsOpen = false)} />
{/if}

<style>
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
    overflow: hidden;
  }

  .window::before {
    content: '';
    position: absolute;
    inset: 0;
    z-index: 3;
    pointer-events: none;
    border-radius: inherit;
    box-shadow: inset 0 0 0 1px var(--window-border);
  }

  main {
    flex: 1;
    min-height: 0;
    overflow: hidden;
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: var(--block-gap);
    margin: 0 var(--window-inset) var(--window-inset);
    padding: var(--pane-pad) clamp(0.857rem, 3vw, 2.3rem);
    background: var(--main-surface);
    border: 1px solid var(--main-border);
  }

  .form {
    width: 100%;
    max-width: 70rem;
    flex: none;
    display: flex;
    flex-direction: column;
    gap: var(--block-gap);
    padding: var(--pane-pad) clamp(0.8rem, 2vw, 1.375rem);
    background: var(--form-pane);
    border: 1px solid var(--form-pane-border);
    border-radius: var(--pane-radius);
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
