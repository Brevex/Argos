<script lang="ts">
  /**
   * What a job can be pointed at: the drives, and the images opened by hand.
   *
   * Every column repeats what the engine reported. What a mounted drive, or one
   * that trims, means for a recovery is the engine's to judge
   * (`A-SHELL-NO-DOMAIN`). Of an image only the path is known, because nothing
   * has read it yet.
   */
  import type { Device } from '../lib/dto';
  import { formatBytes, formatDriveClass } from '../lib/format';
  import Button from './Button.svelte';
  import Radio from './Radio.svelte';

  let {
    devices,
    images,
    listing,
    selected,
    disabled,
    onSelect,
    onRefresh,
    onOpenImage,
    onSettings,
  }: {
    devices: Device[];
    /** Paths of the images opened in this window. */
    images: string[];
    /** How far the list of drives is. An empty one means three things. */
    listing: 'reading' | 'failed' | 'read';
    selected: string;
    disabled: boolean;
    onSelect: (path: string) => void;
    onRefresh: () => void;
    onOpenImage: () => void;
    onSettings: () => void;
  } = $props();

  const EMPTY = {
    reading: 'Looking for drives…',
    failed: 'The drives could not be listed. Refresh to try again.',
    read: 'No drives found. Connect one and refresh, or open an image file.',
  };

  function formatCapacity(device: Device): string {
    return device.capacityBytes === null ? 'size unknown' : formatBytes(device.capacityBytes);
  }
</script>

{#snippet row(path: string, device?: Device)}
  <label class={{ selected: selected === path, disabled }}>
    <Radio name="drive" value={path} checked={selected === path} {disabled} {onSelect} />

    <span class="name" title={device?.model ? `${path}, ${device.model}` : path}>
      {path}
      {#if device?.model}<span class="model">{device.model}</span>{/if}
    </span>
    <span class="kind">
      {device ? formatDriveClass(device.class) : 'image file'}
      {#if device?.trim === 'enabled'}<span class="seal">TRIM</span>{/if}
    </span>
    <span class="size">{device ? formatCapacity(device) : ''}</span>
    <span class="mounted">
      {#if device && device.mounts.length > 0}
        <span class={['seal', { quiet: !device.writableMount }]} title={device.mounts.join('\n')}>
          {device.writableMount ? 'mounted, writable' : 'mounted read-only'}
        </span>
      {/if}
    </span>
  </label>
{/snippet}

<section>
  <header>
    <h2 id="drive-heading">Drive</h2>
    <Button
      width="6.4rem"
      disabled={disabled || listing === 'reading'}
      onclick={onRefresh}
      title="Look for drives again"
    >
      {listing === 'reading' ? 'Refreshing…' : 'Refresh'}
    </Button>
    <Button {disabled} onclick={onOpenImage} title="Use a copy of a drive saved in a file">
      Open image…
    </Button>
    <!-- At the far end, away from what touches a drive. -->
    <span class="far"><Button onclick={onSettings}>Settings</Button></span>
  </header>

  <div class="table" role="radiogroup" aria-labelledby="drive-heading">
    {#each devices as device (device.path)}
      {@render row(device.path, device)}
    {/each}
    {#each images as path (path)}
      {@render row(path)}
    {/each}
    {#if devices.length + images.length === 0}
      <p class="empty">{EMPTY[listing]}</p>
    {/if}
  </div>
</section>

<style>
  header {
    display: flex;
    align-items: center;
    gap: var(--space-3);
    margin-bottom: var(--space-3);
  }

  h2 {
    margin: 0;
    margin-right: var(--space-2);
    font-size: var(--type-sm);
    font-weight: 400;
    color: var(--heading);
  }

  .far {
    margin-left: auto;
  }

  /* Four rows, whatever is in them, so that nothing below moves when the list
     arrives. A fifth brings a scrollbar. */
  .table {
    height: calc(var(--row-height) * 4 + 2px);
    /* Between the edge of a chosen row and that of the table. */
    padding: 2px;
    border: 1px solid var(--inset-border);
    border-radius: var(--input-radius);
    background: var(--inset);
    box-shadow: var(--inset-shadow);
    overflow-y: auto;
  }

  .empty {
    display: grid;
    place-items: center;
    height: 100%;
    margin: 0;
    color: var(--text-dim);
  }

  label {
    display: grid;
    grid-template-columns: minmax(1rem, max-content) minmax(0, 2.3fr) minmax(0, 0.9fr) minmax(0, 0.6fr) 9rem;
    align-items: center;
    gap: var(--space-4);
    /* A quarter of the table, less its share of the gap around the rows. */
    height: calc(var(--row-height) - 1px);
    padding: 0 var(--space-5);
    color: var(--text);
    background: var(--row);
    border: 1px solid transparent;
    border-radius: var(--row-radius);
  }

  label:hover:not(.disabled, .selected) {
    background: var(--row-hover);
    border-color: var(--row-hover-border);
  }

  label.selected {
    color: var(--row-selected-text);
    background: var(--row-selected);
    border-color: var(--row-selected-border);
    box-shadow: var(--row-selected-shadow);
  }

  label:has(:focus-visible) {
    outline: var(--focus-outline);
    outline-offset: -3px;
  }

  label.selected:has(:focus-visible) {
    outline-color: currentColor;
  }

  .name {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .model {
    margin-left: var(--space-3);
  }

  .model,
  .kind,
  .size {
    color: var(--text-dim);
  }

  /* The row in use keeps its ink: it is what the figures below are about. */
  .disabled:not(.selected) :is(.name, .model, .kind, .size) {
    color: var(--disabled-text);
  }

  .kind {
    display: flex;
    align-items: center;
    gap: var(--space-3);
    white-space: nowrap;
  }

  .size {
    font-variant-numeric: tabular-nums;
    text-align: right;
  }

  .mounted {
    display: flex;
    justify-content: flex-end;
    min-width: 0;
  }

  /* A fact about the drive in the fewest words. The loud one bears on what can
     be recovered, the quiet one only describes. */
  .seal {
    flex: none;
    padding: 0 var(--space-2);
    font-size: var(--type-xs);
    line-height: 1.5;
    white-space: nowrap;
    color: var(--badge-text);
    background: var(--badge);
    border: 1px solid var(--badge-border);
    border-radius: var(--badge-radius);
  }

  .seal.quiet {
    color: var(--badge-quiet-text);
    background: var(--badge-quiet);
    border-color: var(--badge-quiet-border);
  }

  .disabled:not(.selected) .seal {
    color: var(--disabled-text);
    background: none;
    border-color: var(--button-border-disabled);
  }

  /* One ink on the chosen row, whatever the theme filled it with. */
  .selected :is(.model, .kind, .size, .seal) {
    color: inherit;
  }

  .selected .seal {
    background: none;
    border-color: color-mix(in srgb, currentColor 45%, transparent);
  }
</style>
