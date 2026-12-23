<script lang="ts">
  /**
   * How far something is, as a figure inside an arc.
   *
   * `null` is something that cannot say how far it is, which is not the same as
   * nought. The groove then stays empty around a dash.
   *
   * The arc is a progress bar bent into a circle. What shades a bar across its
   * height shades this one across its band, so each layer is a circle of its
   * own: the groove, the fill, a light band along the fill's inner edge and a
   * brighter one along the outer, a sweep of light that travels the filled part
   * and never past it, and the two lines that close the groove over it all.
   */
  import { percentage } from '../lib/format';

  let { label, fraction }: { label: string; fraction: number | null } = $props();

  /** The length of a circle. */
  const around = (radius: number) => 2 * Math.PI * radius;

  /** Measures in the drawing's own units. The size on screen is the window's. */
  const SIZE = 176;
  const CENTRE = SIZE / 2;
  const BAND = 10.5;
  const RADIUS = (SIZE - BAND - 0.5) / 2;

  /** The two bands inside the fill, a fifth of its width each. */
  const LIT = BAND * 0.22;
  const EDGE = BAND * 0.2;
  const LIT_RADIUS = RADIUS - BAND / 2 + LIT / 2;
  const EDGE_RADIUS = RADIUS + BAND / 2 - EDGE / 2;

  /** The two lines that close the groove. */
  const INNER_LINE = RADIUS - BAND / 2 + 0.5;
  const OUTER_LINE = RADIUS + BAND / 2 - 0.5;

  /** How long the sweep is. Half the arc would look like a change of colour. */
  const SHEEN = around(RADIUS) * 0.33;

  const uid = $props.id();

  const shown = $derived(fraction ?? 0);
  const percent = $derived(fraction === null ? null : percentage(fraction));
  const filled = $derived(around(RADIUS) * shown);
</script>

{#snippet arc(part: string, radius: number, width: number)}
  <circle
    class={part}
    cx={CENTRE}
    cy={CENTRE}
    r={radius}
    stroke-width={width}
    stroke-dasharray={around(radius)}
    stroke-dashoffset={around(radius) * (1 - shown)}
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

    <circle class="track" cx={CENTRE} cy={CENTRE} r={RADIUS} stroke-width={BAND} />
    <circle class="track-lit" cx={CENTRE} cy={CENTRE} r={LIT_RADIUS} stroke-width={LIT} />
    <circle class="track-far" cx={CENTRE} cy={CENTRE} r={EDGE_RADIUS} stroke-width={EDGE} />

    {#if shown > 0}
      {@render arc('fill', RADIUS, BAND)}
      {@render arc('lit', LIT_RADIUS, LIT)}
      {@render arc('edge', EDGE_RADIUS, EDGE)}
    {/if}

    <!-- With no room to travel it would stand still and look like a flaw. -->
    {#if filled > SHEEN * 1.2}
      <circle
        class="sweep"
        cx={CENTRE}
        cy={CENTRE}
        r={RADIUS}
        stroke-width={BAND - 2}
        stroke-dasharray="{SHEEN} {around(RADIUS)}"
        filter="url(#{uid})"
        style:--sweep-to={SHEEN - filled}
      />
    {/if}

    <circle class="groove-inner" cx={CENTRE} cy={CENTRE} r={INNER_LINE} />
    <circle class="groove-outer" cx={CENTRE} cy={CENTRE} r={OUTER_LINE} />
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
    /* Zero degrees at the top, filling clockwise. */
    transform: rotate(-90deg);
    overflow: visible;
  }

  circle {
    fill: none;
    stroke-linecap: var(--ring-cap);
  }

  .track {
    stroke: var(--track);
  }

  /* The far edge is between the groove's two colours. Mixed here, so that a
     theme with one colour keeps one. */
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

  /* Unequal, because a groove is deeper on one side than on the other. */
  .groove-inner {
    stroke: color-mix(in srgb, var(--track-edge) 55%, var(--track));
    stroke-width: 1;
  }

  .groove-outer {
    stroke: var(--track-edge);
    stroke-width: 1;
  }

  /* Screened, so that it brightens the arc and does not cover it. A theme that
     wants none gives it no duration, and then it never runs. */
  .sweep {
    stroke: var(--sheen);
    mix-blend-mode: screen;
    animation: sweep var(--sheen-duration) var(--sheen-easing) infinite;
  }

  /* Two thirds travel and one third rest. */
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

  /* What the sweep says, that the run is alive, the clock below says too. */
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
