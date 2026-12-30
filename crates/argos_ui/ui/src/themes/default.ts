import type { ThemeModule } from './index.svelte';

/**
 * The theme the window opens with: a darkroom.
 *
 * Bringing back a deleted picture is close to developing one, and this is the
 * room that is done in. The surfaces are the neutral greys a darkroom is
 * painted in so that nothing in it colours a print, and the one saturated
 * colour is the amber of the safelight, the lamp that can be on while the work
 * is under way.
 *
 * So amber means the work: the chosen drive, the progress, the button that
 * starts it, and nothing else. What is known about a drive is a label with a
 * grey edge: it is on every row, and what is on every row must not be louder
 * than the row that was chosen.
 *
 * Every surface is opaque and flat. What is above something is a lighter grey
 * than it, what is cut into something is a darker one, and every control has
 * an edge that can be seen without looking for it.
 */
export default {
  id: 'default',
  name: 'Default',
  scheme: 'dark',
  controls: { checkbox: 'switch', choice: 'dot' },
  tokens: {
    // frame
    '--backdrop': '#26282a',
    '--backdrop-glow': 'none',
    '--window-border': 'transparent',
    '--window-edge': '#5c6063',
    '--window-radius': '6px',
    '--window-shadow': '0 8px 24px rgba(0, 0, 0, 0.5)',
    '--window-inset': '0rem',
    '--main-surface': 'transparent',
    '--main-border': 'transparent',
    '--main-shadow': 'none',
    '--main-radius': '0',

    '--titlebar': 'transparent',
    '--titlebar-border': 'transparent',
    '--titlebar-text': '#ebe8e1',
    '--titlebar-text-size': 'var(--type-md)',
    '--titlebar-text-weight': '600',
    '--titlebar-text-shadow': 'none',

    // caption group
    // Bare glyphs: the buttons of a frame are not part of the work.
    '--winbtn-align': 'center',
    '--winbtn-offset-top': '0rem',
    '--winbtn-offset-right': '0.57rem',
    '--winbtn-height': '1.86rem',
    '--winbtn-width': '2.43rem',
    '--winbtn-close-width': '2.43rem',
    '--winbtn-glyph': '0.86rem',
    '--winbtn-border': 'transparent',
    '--winbtn-radius': '3px',
    '--winbtn-gap': '0.14rem',
    '--winbtn-group': 'transparent',
    '--winbtn-group-border': 'transparent',
    '--winbtn-group-radius': '0',
    '--winbtn-group-shadow': 'none',
    '--winbtn-divider': 'transparent',
    '--winbtn-divider-light': 'transparent',
    '--winbtn-face': 'transparent',
    '--winbtn-text': '#b9b6ae',
    '--winbtn-hover': '#3d4144',
    '--winbtn-hover-text': '#ebe8e1',
    '--winbtn-hover-filter': 'none',
    '--winbtn-close-hover-filter': 'none',
    '--winbtn-active': '#1c1e1f',
    '--winbtn-close': 'transparent',
    '--winbtn-close-text': '#b9b6ae',
    '--winbtn-close-hover': '#a63d33',
    '--winbtn-close-hover-text': '#ffffff',
    '--winbtn-close-active': '#8a3027',
    '--winbtn-stroke': '1.2',
    '--winbtn-face-off': 'transparent',
    '--winbtn-close-off': 'transparent',
    '--winbtn-group-border-off': 'transparent',
    '--winbtn-divider-off': 'transparent',

    // panes
    '--pane': '#303335',
    '--pane-border': '#44484b',
    '--pane-shadow': 'none',
    '--pane-radius': '3px',
    '--scrim': 'rgba(16, 17, 18, 0.66)',
    '--form-pane': '#303335',
    '--form-pane-border': '#44484b',
    '--form-pane-shadow': 'none',
    '--dialog-frame': '#26282a',
    '--dialog-blur': 'none',

    // rows
    '--row': 'transparent',
    '--row-hover': '#2c2f31',
    '--row-hover-border': 'transparent',
    '--row-selected': '#383127',
    '--row-selected-text': '#ebe8e1',
    '--row-selected-border': '#e09a3e',
    '--row-selected-shadow': 'none',
    '--row-radius': '3px',

    '--choice': 'transparent',
    '--choice-border': '#969a9d',
    '--choice-border-selected': '#e09a3e',
    '--choice-mark': 'radial-gradient(circle, #e09a3e 0 42%, transparent 50%)',
    '--choice-shadow': 'none',

    // fields
    '--inset': '#1c1e1f',
    '--inset-border': '#5c6063',
    '--inset-border-hover': '#969a9d',
    '--inset-shadow': 'none',
    '--input-radius': '3px',
    '--field-border': '#85898c',
    '--field-border-hover': '#b9b6ae',
    '--field-border-focus': '#e09a3e',
    '--field-focus-shadow': '0 0 0 1px #e09a3e',
    '--field-radius': '3px',
    '--rule': '#44484b',
    '--track': '#1c1e1f',
    '--track-edge': '#5c6063',
    '--track-lit': '#1c1e1f',

    // buttons
    '--action': '#e09a3e',
    '--action-hover': '#edae5a',
    '--action-active': '#c5832c',
    '--action-text': '#1f1608',
    '--action-text-hover': '#1f1608',
    '--action-border': '#e09a3e',
    '--action-shadow': 'none',
    '--action-shadow-active': 'none',
    '--action-pulse': 'none',
    '--action-pulse-duration': '0s',
    '--button': '#3d4144',
    '--button-hover': '#4a4f52',
    '--button-active': '#303335',
    '--button-text': '#ebe8e1',
    '--button-text-hover': '#ffffff',
    '--button-border': '#85898c',
    '--button-border-hover': '#b9b6ae',
    '--button-shadow': 'none',
    '--button-shadow-active': 'none',
    '--button-disabled': 'transparent',
    '--button-border-disabled': '#54585b',
    '--button-radius': '3px',
    '--link': '#e8b06a',
    '--link-hover': '#f3cb97',

    '--disabled-text': '#85898c',
    '--disabled-opacity': '0.5',

    '--focus-outline': '2px solid #ebe8e1',
    '--focus-offset': '2px',

    // progress
    // Flat, and level with the groove it fills.
    '--ring-highlight': '100%',
    '--ring-edge': '100%',
    '--ring-glow': '0%',
    '--ring-cap': 'butt',
    '--progress-running': '#e09a3e',
    '--progress-paused': '#b9b6ae',
    '--progress-done': '#7fb685',
    '--progress-cancelled': '#85898c',
    '--progress-failed': '#f0857a',
    '--sheen': 'transparent',
    '--sheen-duration': '0s',
    '--sheen-easing': 'linear',

    // controls
    // A slide switch, the kind on the front of a timer.
    '--switch-track': '#1c1e1f',
    '--switch-track-on': '#e09a3e',
    '--switch-border': '#969a9d',
    '--switch-border-on': '#e09a3e',
    '--switch-thumb': '#ebe8e1',
    '--switch-radius': '3px',
    '--switch-thumb-radius': '2px',
    '--check-box': '#1c1e1f',
    '--check-box-checked': '#1c1e1f',
    '--check-border': '#969a9d',
    '--check-border-checked': '#e09a3e',
    '--check-mark': '#e09a3e',
    '--check-radius': '2px',
    '--check-shadow': 'none',
    '--check-border-hover': '#ebe8e1',
    '--check-shadow-hover': 'none',

    // Two weights of the same label: the fact that bears on the recovery is in
    // full ink, the one that does not is in the dimmer one.
    '--badge': 'transparent',
    '--badge-border': '#85898c',
    '--badge-text': '#d8d4c8',
    '--badge-quiet': 'transparent',
    '--badge-quiet-border': '#5c6063',
    '--badge-quiet-text': '#b9b6ae',
    '--badge-radius': '2px',

    '--scrollbar-track': 'transparent',
    '--scrollbar-thumb': '#5c6063',
    '--scrollbar-thumb-hover': '#85898c',
    '--scrollbar-border': 'transparent',
    '--scrollbar-radius': '3px',

    // ground
    '--text-glow': 'none',

    '--text': '#ebe8e1',
    '--text-dim': '#b9b6ae',
    '--text-faint': '#a09d96',
    '--heading': '#ebe8e1',
    '--instruction': '#ebe8e1',

    '--accent': '#e09a3e',
    '--accent-text': '#1f1608',
    '--danger': '#f0857a',

    // The face of whichever desktop this is running on.
    '--font': 'system-ui, sans-serif',
  },
  icons: {
    minimise: '<path d="M2.5 6.5h7" fill="none" stroke="currentColor"/>',
    maximise: '<rect x="2.5" y="2.5" width="7" height="7" fill="none" stroke="currentColor"/>',
    close: '<path d="M2.8 2.8l6.4 6.4M9.2 2.8l-6.4 6.4" fill="none" stroke="currentColor"/>',
    up: '<path d="M4 1.2 6.8 4.6H1.2z" fill="currentColor"/>',
    down: '<path d="M4 4.8 1.2 1.4h5.6z" fill="currentColor"/>',
  },
} satisfies ThemeModule;
