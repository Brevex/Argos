<script lang="ts">
  /** The main window's own caption: its name, its three buttons, and the drag. */
  import { onMount } from 'svelte';
  import { getCurrentWindow } from '@tauri-apps/api/window';

  import Caption from './Caption.svelte';

  /** Whether a dialog of this application is in front of the window. */
  let { covered }: { covered: boolean } = $props();

  const window = getCurrentWindow();

  /**
   * Whether this is the window being worked in, as far as the system knows.
   *
   * A caption says so: on the desktop one of the themes reproduces, the
   * buttons of a window in the background give up their faces to the glass and
   * the close button gives up its red.
   */
  let focused = $state(true);

  onMount(() => {
    const off = window.onFocusChanged(({ payload }) => (focused = payload));
    return () => void off.then((stop) => stop());
  });
</script>

<Caption
  title="Argos"
  level="h1"
  drag
  inactive={covered || !focused}
  buttons={[
    { icon: 'minimise', label: 'Minimise', press: () => void window.minimize() },
    { icon: 'maximise', label: 'Maximise', press: () => void window.toggleMaximize() },
    { icon: 'close', label: 'Close', press: () => void window.close() },
  ]}
/>
