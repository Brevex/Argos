<script lang="ts">
  /**
   * Block one: what a job can be pointed at.
   *
   * Every column is copied from what the engine reported. This table decides
   * nothing about a drive: not its class, not whether being mounted matters.
   * It repeats, because those are forensic judgements and they belong to the
   * engine (`A-SHELL-NO-DOMAIN`).
   *
   * An image file sits in the same list, because to the engine it is the same
   * kind of source. Only its path is shown: nothing has read it yet, and
   * nothing here may.
   */
  import type { Device } from '../../lib/dto';
  import { bytes, kind } from '../../lib/format';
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
    /** Paths of drive images opened in this window. */
    images: string[];
    /** Where the listing stands: an empty table means three different things. */
    listing: 'reading' | 'failed' | 'read';
    selected: string;
    disabled: boolean;
    onSelect: (path: string) => void;
    onRefresh: () => void;
    onOpenImage: () => void;
    onSettings: () => void;
  } = $props();

  const nothing = $derived.by(() => {
    if (devices.length + images.length > 0) return '';
    if (listing === 'reading') return 'Looking for drives…';
    if (listing === 'failed') return 'The drives could not be listed. Refresh to try again.';
    return 'No drives found. Connect one and refresh, or open an image file.';
  });
</script>

{#snippet row(path: string, columns: { note: string | null; kind: string; size: string; device?: Device })}
  <label class:selected={selected === path} class:disabled>
    <Radio name="drive" value={path} checked={selected === path} {disabled} {onSelect} />

    <span class="name" title={columns.note === null ? path : `${path}, ${columns.note}`}>
      {path}
      {#if columns.note !== null}<span class="model">{columns.note}</span>{/if}
    </span>
    <span class="kind">
      {columns.kind}
      <!-- A fact about the drive, so it stands beside the other one, where it
           is read before the drive is chosen. What it means for a recovery is
           the engine's to say. -->
      {#if columns.device?.trim === 'enabled'}<span class="seal">TRIM</span>{/if}
    </span>
    <span class="size">{columns.size}</span>
    <span class="mounted">
      {#if columns.device && columns.device.mounts.length > 0}
        <span
          class="seal"
          class:quiet={!columns.device.writableMount}
          title={columns.device.mounts.join('\n')}
        >
          {columns.device.writableMount ? 'mounted, writable' : 'mounted read-only'}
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

    <!-- At the far end of the line, away from anything that touches a drive. -->
    <span class="far"><Button onclick={onSettings}>Settings</Button></span>
  </header>

  <div class="table" role="radiogroup" aria-labelledby="drive-heading">
    {#if nothing !== ''}
      <p class="empty">{nothing}</p>
    {/if}

    {#each devices as device (device.path)}
      {@render row(device.path, {
        note: device.model,
        kind: kind(device.class),
        size: device.capacityBytes === null ? 'size unknown' : bytes(device.capacityBytes),
        device,
      })}
    {/each}
    {#each images as path (path)}
      {@render row(path, { note: null, kind: 'image file', size: '' })}
    {/each}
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

  /* Four rows, whatever is in them, so nothing under the table moves when the
     list arrives, and a scrollbar appears only for a fifth. */
  .table {
    height: calc(var(--row-height) * 4 + 2px);
    /* So the edge of a chosen row and the edge of the table are two lines with
       a gap, and not one thick one. */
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

  /* The whole row, or a viewer reads half of it as still available. The one
     being worked on keeps its ink: it is what the figures below are about. */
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

  /*
   * A seal: one fact the operating system reported about this drive, in the
   * fewest words. The loud one bears on whether a recovery can be trusted; the
   * quiet one describes the drive and asks nothing.
   */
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
