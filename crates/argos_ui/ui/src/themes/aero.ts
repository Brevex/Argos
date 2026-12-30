import type { ThemeModule } from './index.svelte';

/**
 * Aero: the glass desktop.
 */
export default {
  id: 'aero',
  name: 'Aero',
  scheme: 'light',
  // A tick box and a bevelled radio: the source draws both, and a sliding
  // switch is a decade too late for this window.
  controls: { checkbox: 'checkbox', choice: 'radio' },
  tokens: {
    // frame
    // `.window`: a translucent blue wash, a white band low on the glass, a
    // black outline and a white line just inside it.
    '--backdrop': 'rgba(70, 162, 255, 0.37)',
    '--backdrop-glow':
      'linear-gradient(180deg, transparent 20%, rgba(255, 255, 255, 0.7) 40%, transparent 41%)',

    // `outline: solid 1px #000000` and `inset 0 0 0 1px #fcfcfc`.
    '--window-edge': '#000000',
    '--window-border': '#fcfcfc',
    '--window-radius': '0.33rem',
    '--window-shadow': '0 3px 10px #000000',
    // `padding: 5px` with `padding-top: 0` — the title bar meets the top edge
    // and the body sits inside a five-pixel band on the other three sides.
    '--window-inset': '0.33rem',

    // `.window-body`: flat, opaque, cut into the frame.
    '--main-surface': '#f0eff2',
    // The source writes `outline: inset 1px`, which is a border style rather
    // than a colour; this is the grey that style resolves to on that surface.
    '--main-border': '#6b7f92',
    '--main-shadow': 'none',
    '--main-radius': '0',

    // Light on the glass: a pool in each corner, and the slanted streaks that
    // ran the width of every window. The streaks are fixed to the viewport, so
    // a dialog's strip shows the part of them it is lying on.
    '--titlebar':
      'linear-gradient(135deg, rgba(255, 255, 255, 0.33) 70px, transparent 100px), ' +
      'linear-gradient(225deg, rgba(255, 255, 255, 0.33) 70px, transparent 100px), ' +
      'linear-gradient(54deg, transparent 0 15%, rgba(255, 255, 255, 0.16) 17% 18%, ' +
      'transparent 20% 24%, rgba(255, 255, 255, 0.13) 25% 26%, transparent 28% 34%, ' +
      'rgba(255, 255, 255, 0.14) 36% 40%, transparent 41% 43%, ' +
      'rgba(255, 255, 255, 0.13) 44% 47%, transparent 49% 56%, ' +
      'rgba(255, 255, 255, 0.15) 57% 63%, transparent 66% 73%, ' +
      'rgba(255, 255, 255, 0.14) 74% 79%, transparent 81%) 0 0 / 100vw 100vh no-repeat fixed',
    '--titlebar-border': 'transparent',
    '--titlebar-text': '#000000',
    // `.title-bar-text`: eight stacked white glows. That stack is what makes
    // black text legible on glass, and one glow does not do it.
    '--titlebar-text-size': 'var(--type-sm)',
    '--titlebar-text-weight': '400',
    '--titlebar-text-shadow':
      '0 0 10px #fff, 0 0 10px #fff, 0 0 10px #fff, 0 0 10px #fff, ' +
      '0 0 10px #fff, 0 0 10px #fff, 0 0 10px #fff, 0 0 10px #fff',

    // caption group
    // `.title-bar-controls`: pulled up so the buttons meet the window's top
    // edge, 20px tall, 27px wide, and 45px for the close.
    '--winbtn-align': 'flex-start',
    '--winbtn-offset-top': '0rem',
    '--winbtn-offset-right': '0.33rem',
    '--winbtn-height': '1.38rem',
    '--winbtn-width': '1.86rem',
    '--winbtn-close-width': '3.1rem',
    '--winbtn-glyph': '0.97rem',
    '--winbtn-border': 'transparent',
    '--winbtn-radius': '0',
    '--winbtn-gap': '0rem',
    '--winbtn-group': 'transparent',
    '--winbtn-group-border': 'transparent',
    // Square where the group meets the top edge, 4px where it leaves it.
    '--winbtn-group-radius': '0 0 0.27rem 0.27rem',
    '--winbtn-group-shadow': 'none',
    // `.title-bar-controls > button:hover { outline: solid 1px #000 }` is the
    // only edge the source draws between them.
    '--winbtn-divider': 'rgba(0, 0, 0, 0.35)',
    '--winbtn-divider-light': 'rgba(255, 255, 255, 0.35)',

    // Minimise and maximise, and what they do under the pointer and under the
    // press. The cyan at the foot of the hover fill is the source's, and it is
    // the whole reason an Aero caption button reads as lit rather than tinted.
    '--winbtn-face':
      'linear-gradient(180deg, #b8c5d3 0%, rgba(174, 174, 174, 0.494) 50%, ' +
      'rgba(132, 132, 132, 0.475) 50%, #728aa9 100%)',
    '--winbtn-text': '#000000',
    '--winbtn-hover-text': '#000000',
    '--winbtn-hover':
      'linear-gradient(180deg, #b3d6ed 0%, #83b5d7 50%, #2978ae 50%, #09fdfa 100%)',
    '--winbtn-hover-filter': 'drop-shadow(0 4px 4px #5cc4ef)',
    '--winbtn-active':
      'linear-gradient(180deg, #a0bacb 0%, #57a4b3 50%, #0b3f5b 50%, #13d5c4 100%)',

    // Close. Red at rest, and the hover carries a band of yellow at its foot —
    // which is the source's, and is what that button actually did.
    '--winbtn-close':
      'linear-gradient(180deg, #efb1a1 0%, #d5836f 51%, #ab4732 51%, #c17f6e 100%)',
    '--winbtn-close-text': '#ffffff',
    '--winbtn-close-hover':
      'linear-gradient(180deg, #f99b8b 0%, #ed6c56 51%, #ab220c 51%, ' +
      '#d22405 72%, #f4e679 100%)',
    '--winbtn-close-hover-text': '#ffffff',
    '--winbtn-close-hover-filter': 'drop-shadow(0 4px 4px rgba(255, 0, 0, 0.467))',
    '--winbtn-close-active':
      'linear-gradient(180deg, #d1a993 0%, #b7745b 51%, #8a1f09 52%, #f0c928 100%)',
    '--winbtn-stroke': '1',

    // The source has no unfocused window. Withdrawing the faces and the red is
    // what that desktop did, and it is the one place here that is inference
    // rather than port.
    '--winbtn-face-off': 'rgba(255, 255, 255, 0.25)',
    '--winbtn-close-off': 'rgba(255, 255, 255, 0.25)',
    '--winbtn-group-border-off': 'transparent',
    '--winbtn-divider-off': 'rgba(0, 0, 0, 0.18)',

    // panes
    // `fieldset`: a hairline in `#cdd7db` with a white line inside it.
    '--pane': '#f0eff2',
    '--pane-border': '#d5dfe5',
    '--pane-shadow': 'inset 0 0 0 1px #ffffff',
    '--pane-radius': '0.2rem',
    '--form-pane': 'transparent',
    '--form-pane-border': 'transparent',
    '--form-pane-shadow': 'none',
    // A dialog is a window: the same glass and the same band around the panel.
    '--dialog-frame':
      'linear-gradient(180deg, transparent 20%, rgba(255, 255, 255, 0.7) 40%, transparent 41%), ' +
      'rgba(70, 162, 255, 0.37)',
    '--dialog-blur': 'blur(3px)',
    // Nothing. This desktop did not dim what a dialog was in front of: the
    // window behind lost its caption's colours, and the dialog cast a shadow.
    '--scrim': 'transparent',

    // rows
    // The list the file manager drew: a pale wash with no break in it, unlike
    // a button, inside a line of the same blue.
    '--row': 'transparent',
    '--row-hover': 'linear-gradient(180deg, #fafbfd 0%, #ebf3fd 100%)',
    '--row-hover-border': '#b8d6fb',
    '--row-selected': 'linear-gradient(180deg, #dcebfc 0%, #c1dcfc 100%)',
    '--row-selected-text': '#000000',
    '--row-selected-border': '#7da2ce',
    '--row-selected-shadow': 'inset 0 0 0 1px rgba(255, 255, 255, 0.5)',
    '--row-radius': '0.2rem',

    // `input[type="radio"]`: a sunken white well with a cyan bead in a dark rim.
    '--choice': '#f6f6f6',
    '--choice-border': '#8e8f8f',
    '--choice-border-selected': '#8e8f8f',
    '--choice-mark':
      'radial-gradient(circle, #a9e6f5 0 10%, #2f9fd0 24%, #1b6a94 38%, #17394f 44%, ' +
      'transparent 50%), #f6f6f6',
    '--choice-shadow': 'inset 0 0 0 1px #f4f4f4, inset 1px 1px 2px 1px #b4b4b4',

    // fields
    // A list box is white with one grey line round it. The text field takes the
    // same line: its own, dark along the top and nearly white elsewhere, was
    // drawn for a white dialog and disappears on this grey one.
    '--inset': '#ffffff',
    '--inset-border': '#828790',
    '--inset-border-hover': '#5794bf',
    '--inset-shadow': 'none',
    '--input-radius': '0',
    '--field-border': '#828790',
    '--field-border-hover': '#5794bf',
    '--field-border-focus': '#3d7bad',
    '--field-focus-shadow': 'none',
    '--field-radius': '2px',
    '--rule': '#d5dfe5',

    // The progress arc's channel. Not in the source; the greys are the ones it
    // builds its resting button out of.
    '--track': '#dbdbdb',
    '--track-edge': '#8e8f8f',
    '--track-lit': '#fcfcfc',

    // buttons
    // Two flat halves with the break just above the middle, a grey outline and
    // a white line inside it. Hover turns it blue; the press darkens it and
    // sinks its top edge.
    '--button': 'linear-gradient(180deg, #f2f2f2 45%, #ebebeb 45%, #cfcfcf 100%)',
    '--button-hover': 'linear-gradient(180deg, #eaf6fd 45%, #bee6fd 45%, #a7d9f5 100%)',
    '--button-active':
      'linear-gradient(180deg, #e5f4fc 0%, #c4e5f6 30%, #c4e5f6 50%, #98d1ef 50%, #68b3db 100%)',
    '--button-text': '#000000',
    '--button-text-hover': '#000000',
    '--button-border': '#707070',
    '--button-border-hover': '#3c7fb1',
    '--button-shadow': 'inset 0 0 0 1px rgba(255, 255, 255, 0.8)',
    '--button-shadow-active':
      'inset 1px 1px 0 rgba(0, 0, 0, 0.2), inset -1px 1px 0 rgba(0, 0, 0, 0.07)',
    '--button-disabled': '#f4f4f4',
    '--button-border-disabled': '#adb2b5',
    '--button-radius': '3px',

    // The default button, the one the Enter key would press: the same button
    // with a cyan light inside its edge that breathes in and out.
    '--action': 'linear-gradient(180deg, #f2f2f2 45%, #ebebeb 45%, #cfcfcf 100%)',
    '--action-hover': 'linear-gradient(180deg, #eaf6fd 45%, #bee6fd 45%, #a7d9f5 100%)',
    '--action-active':
      'linear-gradient(180deg, #e5f4fc 0%, #c4e5f6 30%, #c4e5f6 50%, #98d1ef 50%, #68b3db 100%)',
    '--action-text': '#000000',
    '--action-text-hover': '#000000',
    '--action-border': '#3c7fb1',
    '--action-shadow': 'inset 0 0 0 1px #a6dcf4',
    '--action-shadow-active':
      'inset 1px 1px 0 rgba(0, 0, 0, 0.2), inset -1px 1px 0 rgba(0, 0, 0, 0.07)',
    '--action-pulse': 'inset 0 0 3px 1px #34deff',
    '--action-pulse-duration': '1s',

    '--link': '#0066cc',
    '--link-hover': '#2a5d8a',

    '--disabled-text': '#838383',
    '--disabled-opacity': '1',

    '--focus-outline': '1px dotted #000000',
    '--focus-offset': '-3px',

    // progress
    // The three colours the system's own progress bar had: under way, held and
    // stopped by an error. The bands either side are mixed from them.
    '--ring-highlight': '22%',
    '--ring-edge': '62%',
    '--ring-glow': '0%',
    '--ring-cap': 'butt',
    '--progress-running': '#0bd82c',
    '--progress-paused': '#e6df1b',
    '--progress-done': '#0bd82c',
    '--progress-cancelled': '#9d9d9d',
    '--progress-failed': '#ef0000',
    '--sheen': 'rgba(255, 255, 255, 0.5)',
    '--sheen-duration': '2.1s',
    '--sheen-easing': 'cubic-bezier(0.45, 0, 0.55, 1)',

    // controls
    // The switch is not this theme's idiom, but the contract is total, so it
    // is drawn in the same greys and blues as everything else.
    '--switch-track': 'linear-gradient(180deg, #cfcfcf 0%, #ebebeb 100%)',
    '--switch-track-on': 'linear-gradient(180deg, #68b2da 0%, #a7d9f5 100%)',
    '--switch-border': '#757575',
    '--switch-border-on': '#3c7fb1',
    '--switch-thumb': 'linear-gradient(180deg, #fcfcfc 0%, #dbdbdb 100%)',
    '--switch-radius': '0.2rem',
    '--switch-thumb-radius': '0.14rem',

    // `input[type="checkbox"] + label::before`, verbatim — the well, its four
    // inset lines and the tick's own colour.
    '--check-box': '#f6f6f6',
    '--check-box-checked': '#f6f6f6',
    '--check-border': '#8e8f8f',
    '--check-border-checked': '#8e8f8f',
    '--check-border-hover': '#3c7fb1',
    '--check-mark': '#4e64a1',
    '--check-radius': '0',
    '--check-shadow':
      'inset 0 0 0 1px #f4f4f4, inset 1px 1px 0 1px #aeaeae, ' +
      'inset -1px -1px 0 1px #dddddd, inset 3px 3px 6px #cccccc',
    '--check-shadow-hover':
      'inset 0 0 0 1px #def9fa, inset 1px 1px 0 1px #79c6f9, ' +
      'inset -1px -1px 0 1px #c6e9fc, inset 3px 3px 6px #b1dffd',

    // The seal on a drive row. Not in the source: a plain label with the
    // fieldset's kind of edge, and amber ink where the fact is a warning.
    '--badge': 'transparent',
    '--badge-border': '#b9bec6',
    '--badge-text': '#7a5210',
    '--badge-quiet': 'transparent',
    '--badge-quiet-border': '#cdd7db',
    '--badge-quiet-text': '#5a5a5a',
    '--badge-radius': '0.14rem',

    // Not in the source. The thumb is its button, the channel its sunken well.
    '--scrollbar-track': '#f0eff2',
    '--scrollbar-thumb':
      'linear-gradient(90deg, #fcfcfc 0%, #ebebeb 51%, #dbdbdb 51%, #cfcfcf 100%)',
    '--scrollbar-thumb-hover':
      'linear-gradient(90deg, #eaf6fd 0%, #d9f0fc 51%, #bce5fc 51%, #a7d9f5 100%)',
    '--scrollbar-border': '#cdd7db',
    '--scrollbar-radius': '0.14rem',

    // ground
    '--text-glow': 'none',

    '--text': '#000000',
    '--text-dim': '#3a3a3a',
    '--text-faint': '#6d6d6d',
    '--heading': '#000000',
    // The blue this desktop wrote its main instruction in.
    '--instruction': '#003399',

    '--accent': '#3c7fb1',
    '--accent-text': '#ffffff',
    '--danger': '#a81e1e',

    // The source loads Segoe UI from Microsoft's own CDN. This window ships
    // Selawik instead — metric-compatible, bundled, and it renders offline.
    '--font': '"Segoe UI", Selawik, "Noto Sans", Carlito, sans-serif',
  },
  icons: {
    // The three caption glyphs, from the source's own `assets/*.svg`: a shape
    // filled with a white-to-grey gradient over a `#535666` outline. Placed
    // into the twelve-unit box this layout draws them in, and their gradient
    // ids made unique so three of them on one page do not share one.
    minimise:
      '<defs><linearGradient id="aero-min-f" x1="0" y1="1" x2="0" y2="0">' +
      '<stop offset="0" stop-color="#e4e4e4"/><stop offset="1" stop-color="#fff"/>' +
      '</linearGradient></defs>' +
      '<g transform="translate(1.485 4.122)">' +
      '<rect x="0.75" y="0.75" width="7.52941" height="2.25686" fill="url(#aero-min-f)"/>' +
      '<path d="M8.27942.75V3.00687H.75V.75H8.27942m.75-.75H0V3.75687H9.02942V0Z" fill="#535666"/>' +
      '</g>',
    maximise:
      '<defs><linearGradient id="aero-max-f" x1="0" y1="1" x2="0" y2="0">' +
      '<stop offset="0" stop-color="#dadada"/><stop offset="1" stop-color="#fff"/>' +
      '</linearGradient></defs>' +
      '<g transform="translate(1.479 2.229)">' +
      '<path d="M.75.75V6.79163H8.2917V.75ZM6.78474,5.26385H2.257V2.20831H6.78474Z" ' +
      'fill="url(#aero-max-f)"/>' +
      '<path d="M8.29169.75V6.79163H.75V.75H8.29169M2.257,5.26385H6.78473V2.20831H2.257V5.26385' +
      'M9.04169,0H0V7.54163H9.04169V0ZM3.007,2.95831H6.03473V4.51385H3.007V2.95831Z" ' +
      'fill="#535666"/>' +
      '</g>',
    close:
      '<defs><linearGradient id="aero-close-f" x1="0" y1="1" x2="0" y2="0">' +
      '<stop offset="0" stop-color="#dadada"/><stop offset="1" stop-color="#fff"/>' +
      '</linearGradient></defs>' +
      '<g transform="translate(1.158 2.287)">' +
      '<polygon points="5.949 3.71 8.18 6.676 5.949 6.676 4.848 5.186 4.842 5.194 4.836 5.186 ' +
      '3.735 6.676 1.504 6.676 3.735 3.71 1.504 0.75 3.71 0.75 4.842 2.223 5.975 0.75 8.18 0.75 ' +
      '5.949 3.71" fill="url(#aero-close-f)"/>' +
      '<path d="M8.18013.75,5.94894,3.70973l2.23119,2.9662H5.94894L4.84834,5.18562l-.00617.00824' +
      'L4.8363,5.18562,3.73539,6.67593H1.5045l2.23089-2.9662L1.5045.75h2.205L4.84217,2.22266,' +
      '5.97512.75h2.205M9.68475,0H5.60585L5.38068.29268,4.84225.99255,4.304.29276,4.07884,0H0' +
      'L.90559,1.20143l1.891,2.50879L.90511,6.22513.002,7.42593H4.1138l.22485-.30436.50359-.68172' +
      '.50339.68164.22484.30444H9.68279L8.7795,6.22508,6.88781,3.71022,8.779,1.20146,9.68475,0Z" ' +
      'fill="#545767"/>' +
      '</g>',
    // The two arrows a number field steps with.
    up: '<path d="M4 1.4l3 3.2H1z" fill="currentColor"/>',
    down: '<path d="M4 4.6l-3-3.2h6z" fill="currentColor"/>',
  },
} satisfies ThemeModule;
