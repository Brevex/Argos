<script lang="ts">
  import { percentage } from '../lib/format';

  let { label, fraction }: { label: string; fraction: number | null } = $props();

  const circumference = (radius: number) => 2 * Math.PI * radius;

  const SIZE = 176;
  const CENTER = SIZE / 2;
  const BAND_WIDTH = 10.5;
  const RADIUS = (SIZE - BAND_WIDTH - 0.5) / 2;

  const HIGHLIGHT_WIDTH = BAND_WIDTH * 0.22;
  const EDGE_WIDTH = BAND_WIDTH * 0.2;
  const HIGHLIGHT_RADIUS = RADIUS - BAND_WIDTH / 2 + HIGHLIGHT_WIDTH / 2;
  const EDGE_RADIUS = RADIUS + BAND_WIDTH / 2 - EDGE_WIDTH / 2;

  const INNER_LINE_RADIUS = RADIUS - BAND_WIDTH / 2 + 0.5;
  const OUTER_LINE_RADIUS = RADIUS + BAND_WIDTH / 2 - 0.5;

  const SHEEN_LENGTH = circumference(RADIUS) * 0.33;

  const uid = $props.id();

  const filledFraction = $derived(fraction ?? 0);
  const percent = $derived(fraction === null ? null : percentage(fraction));
  const filledLength = $derived(circumference(RADIUS) * filledFraction);
</script>

{#snippet arc(part: string, radius: number, width: number)}
  <circle
    class={part}
    cx={CENTER}
    cy={CENTER}
    r={radius}
    stroke-width={width}
    stroke-dasharray={circumference(radius)}
    stroke-dashoffset={circumference(radius) * (1 - filledFraction)}
  />
{/snippet}

<div class="ring">
  <svg
    viewBox="0 0 {SIZE} {SIZE}"
    role="img"
    aria-label={percent === null ? `${label}, progress not measurable` : `${label} ${percent}%`}
  >
    <defs>
      <filter id={uid} x="-25%" y="-25%" width="150%" height="150%">
        <feGaussianBlur stdDeviation="6" />
      </filter>
    </defs>

    <circle class="track" cx={CENTER} cy={CENTER} r={RADIUS} stroke-width={BAND_WIDTH} />
    <circle class="track-lit" cx={CENTER} cy={CENTER} r={HIGHLIGHT_RADIUS} stroke-width={HIGHLIGHT_WIDTH} />
    <circle class="track-far" cx={CENTER} cy={CENTER} r={EDGE_RADIUS} stroke-width={EDGE_WIDTH} />

    {#if filledFraction > 0}
      {@render arc('fill', RADIUS, BAND_WIDTH)}
      {@render arc('lit', HIGHLIGHT_RADIUS, HIGHLIGHT_WIDTH)}
      {@render arc('edge', EDGE_RADIUS, EDGE_WIDTH)}
    {/if}

    {#if filledLength > SHEEN_LENGTH * 1.2}
      <circle
        class="sweep"
        cx={CENTER}
        cy={CENTER}
        r={RADIUS}
        stroke-width={BAND_WIDTH - 2}
        stroke-dasharray="{SHEEN_LENGTH} {circumference(RADIUS)}"
        filter="url(#{uid})"
        style:--sweep-to={SHEEN_LENGTH - filledLength}
      />
    {/if}

    <circle class="groove-inner" cx={CENTER} cy={CENTER} r={INNER_LINE_RADIUS} />
    <circle class="groove-outer" cx={CENTER} cy={CENTER} r={OUTER_LINE_RADIUS} />
  </svg>
  <div class="face">
    <span class="label">{label}</span>
    {#if percent === null}
      <span class="value">&mdash;</span>
    {:else}
      <span class="value">{percent}<span class="unit">%</span></span>
    {/if}
  </div>
</div>

<style>
  .ring {
    position: relative;
    width: var(--ring-size);
    height: var(--ring-size);
  }

  svg {
    width: 100%;
    height: 100%;
    transform: rotate(-90deg);
    overflow: visible;
  }

  circle {
    fill: none;
  }

  .track {
    stroke: var(--track);
  }

  .track-lit {
    stroke: var(--track-lit);
  }

  .track-far {
    stroke: color-mix(in srgb, var(--track-lit) 55%, var(--track));
  }

  .fill {
    stroke: var(--ring);
    filter: drop-shadow(
      0 0 0.24rem color-mix(in srgb, var(--ring) var(--ring-glow), transparent)
    );
    transition: stroke-dashoffset 240ms ease-out;
  }

  .lit {
    stroke: color-mix(in srgb, var(--ring) var(--ring-highlight), white);
    transition: stroke-dashoffset 240ms ease-out;
  }

  .edge {
    stroke: color-mix(in srgb, var(--ring) var(--ring-edge), white);
    transition: stroke-dashoffset 240ms ease-out;
  }

  .groove-inner {
    stroke: color-mix(in srgb, var(--track-edge) 55%, var(--track));
    stroke-width: 1;
  }

  .groove-outer {
    stroke: var(--track-edge);
    stroke-width: 1;
  }

  .sweep {
    stroke: var(--sheen);
    mix-blend-mode: screen;
    animation: sweep var(--sheen-duration) var(--sheen-easing) infinite;
  }

  @keyframes sweep {
    0% {
      stroke-dashoffset: 0;
      opacity: 0;
    }
    12% {
      opacity: 1;
    }
    54% {
      opacity: 1;
    }
    66% {
      stroke-dashoffset: var(--sweep-to);
      opacity: 0;
    }
    100% {
      stroke-dashoffset: var(--sweep-to);
      opacity: 0;
    }
  }

  @media (prefers-reduced-motion: reduce) {
    .sweep {
      display: none;
    }
  }

  .face {
    position: absolute;
    inset: 0;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
  }

  .label {
    font-size: var(--type-sm);
    color: var(--text-dim);
  }

  .value {
    font-size: var(--type-2xl);
    line-height: 1.2;
    font-variant-numeric: tabular-nums;
    color: var(--text);
    text-shadow: var(--text-glow);
  }

  .unit {
    margin-left: var(--space-1);
    font-size: var(--type-md);
    color: var(--text-dim);
  }
</style>
