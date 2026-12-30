/**
 * The themes there are, and the one in force.
 *
 * Applying a theme writes its tokens onto the document root and names there
 * the shapes its controls take. No component is mounted again, so a theme can
 * be changed in the middle of a scan.
 */

import { loadPreferences, savePreferences } from '../lib/settings.svelte';

/**
 * What a theme gives the layout.
 *
 * A theme is presentation: a name, a colour scheme, the shapes its controls
 * take, a value for every token the layout reads, and the artwork of a few
 * glyphs. It has no markup, no behaviour and no sight of what the engine says.
 *
 * A token can hold a gradient, a bevel, a corner or a texture, and not only a
 * colour. That is what lets one set of components look like three generations
 * of interface. Sizes and positions are the layout's and the same under every
 * theme, except for the window's frame and the buttons that hang from it: the
 * frame is what a generation of windows looks like.
 *
 * A theme that leaves out a token or a glyph does not compile.
 */

/** Every custom property the layout reads. */
const TOKENS = [
  // The frame band itself — the surface between the window's outer edge and
  // its client area, which the title bar is part of rather than sitting on
  // top of. Where a theme leaves it translucent, the real desktop shows
  // through it, because the window is transparent outside what it paints.
  '--backdrop',
  '--backdrop-glow',

  // The window's own edge: the bright line just inside it, the dark line that
  // separates it from the desktop, its corner and the shadow it casts.
  //
  // `--window-inset` is how far the client area sits inside that edge — the
  // width of the frame band itself. Zero makes the frame a hairline; a real
  // measure makes it the wide translucent border a window of a certain
  // generation had, with the desktop showing through it.
  '--window-border',
  '--window-edge',
  '--window-radius',
  '--window-shadow',
  '--window-inset',

  // The client area: the surface the controls actually sit on, inside the
  // frame. A theme that wants no distinction between frame and client gives
  // this no fill and no border.
  '--main-surface',
  '--main-border',
  '--main-shadow',
  '--main-radius',

  // The title bar across the top of that frame.
  '--titlebar',
  '--titlebar-border',
  '--titlebar-text',
  '--titlebar-text-size',
  '--titlebar-text-weight',
  '--titlebar-text-shadow',

  // Minimise, maximise and close: where the group sits against the frame, how
  // big its buttons are, and what one looks like in each of its states.
  //
  // The geometry is here rather than in the layout because the group belongs
  // to the frame: one generation hangs it flush from the window's top edge in
  // a divided glass strip, another floats three bare glyphs beside the title.
  // Both are the same three buttons in the same order.
  '--winbtn-align',
  '--winbtn-offset-top',
  '--winbtn-offset-right',
  '--winbtn-height',
  '--winbtn-width',
  '--winbtn-close-width',
  '--winbtn-glyph',
  // Each button's own edge and corner, and the air between them. A frame that
  // divides one strip into three gives these no colour and no gap; a frame
  // that floats three separate targets draws each one.
  '--winbtn-border',
  '--winbtn-radius',
  '--winbtn-gap',
  '--winbtn-group',
  '--winbtn-group-border',
  '--winbtn-group-radius',
  '--winbtn-group-shadow',
  '--winbtn-divider',
  '--winbtn-divider-light',
  '--winbtn-face',
  '--winbtn-text',
  '--winbtn-hover',
  '--winbtn-hover-text',
  // The light a caption button throws when the pointer is on it. A filter
  // rather than a shadow, because the group clips its children and a shadow
  // drawn inside one would be cut off at its edges.
  '--winbtn-hover-filter',
  '--winbtn-close-hover-filter',
  '--winbtn-active',
  '--winbtn-close',
  '--winbtn-close-text',
  '--winbtn-close-hover',
  '--winbtn-close-hover-text',
  '--winbtn-close-active',
  '--winbtn-stroke',
  // The same three buttons on a window that does not have the focus. Measured
  // off the reference's own background window: the faces give way to the
  // glass, the edges between them go pale, and the close is not red — being
  // dangerous is a property of the window you are working in.
  '--winbtn-face-off',
  '--winbtn-close-off',
  '--winbtn-group-border-off',
  '--winbtn-divider-off',

  // A panel: the strip the figures sit in, and the inside of a dialog.
  '--pane',
  '--pane-border',
  '--pane-shadow',
  '--pane-radius',
  // What lies over the main window while a dialog is in front of it.
  '--scrim',

  // The sheet the drive table and the destination field share.
  //
  // Whether they share one at all is a theme's decision: giving this no fill,
  // no border and no shadow leaves the two controls sitting directly on the
  // client area as two separate things, which is what some designs want and
  // others do not.
  '--form-pane',
  '--form-pane-border',
  '--form-pane-shadow',

  // A dialog is a window. `--dialog-frame` is the material its frame is made
  // of, the band its title sits on and, where `--window-inset` gives it width,
  // the border around its panel as well.
  //
  // This is the only glass in the application that can be real. The window's
  // own frame sits over the desktop, which no filter here can reach; a dialog
  // sits over the window, which is this page, so a blur behind it blurs
  // something.
  '--dialog-frame',
  '--dialog-blur',

  // Rows in the drive table, and the one that is selected. Everything on that
  // one is set in `--row-selected-text`, so a theme may invert it.
  '--row',
  '--row-hover',
  '--row-hover-border',
  '--row-selected',
  '--row-selected-text',
  '--row-selected-border',
  '--row-selected-shadow',
  '--row-radius',

  // The one-of-many control on each row. `--choice-mark` is what fills it
  // when the row is the chosen one, and the border is what shows that the
  // others can be.
  '--choice',
  '--choice-border',
  '--choice-border-selected',
  '--choice-mark',
  '--choice-shadow',

  // Inset surfaces: the drive table, the job cards, the progress track.
  // `--inset-shadow` is the sunken bevel — the dark line along the top inside
  // edge and the light one along the bottom that make a surface read as cut
  // into the sheet rather than laid on it.
  //
  // A groove is closed by two lines of unequal weight: `--track-edge` along
  // the outer edge, where a channel is deepest, and the lighter `--track-lit`
  // along the inner one. Both are drawn over the filled part as well as the
  // empty, because the groove does not stop where the fill starts.
  '--inset',
  '--inset-border',
  '--inset-border-hover',
  '--inset-shadow',
  '--input-radius',

  // A box that takes typing. Separate from the surfaces above because one of
  // these desktops edges a text field differently on each of its four sides,
  // so the borders are whole `border-color` values.
  '--field-border',
  '--field-border-hover',
  '--field-border-focus',
  '--field-focus-shadow',
  '--field-radius',

  // The line between two things that are not controls: figures in the strip,
  // rows of settings. Quieter than any edge a control has to be found by.
  '--rule',

  '--track',
  '--track-edge',
  '--track-lit',

  // Three kinds, and the layout uses no others: the button that runs the job,
  // the ordinary button, and the one that is a word rather than an object.
  //
  // Every fill is a whole background value rather than a colour, so a theme
  // can make a button a gloss, a flat block or an outline without the layout
  // knowing which. The `-text-hover` pair exists for the themes whose hover
  // *inverts* rather than lightens: swapping the ground without swapping the
  // ink leaves a label the same colour as what is now behind it.
  '--action',
  '--action-hover',
  '--action-active',
  '--action-text',
  '--action-text-hover',
  '--action-border',
  '--action-shadow',
  '--action-shadow-active',
  // The shadow the action breathes towards, and how long a breath takes. `0s`
  // for a theme whose buttons hold still.
  '--action-pulse',
  '--action-pulse-duration',
  '--button',
  '--button-hover',
  '--button-active',
  '--button-text',
  '--button-text-hover',
  '--button-border',
  '--button-border-hover',
  '--button-shadow',
  '--button-shadow-active',
  '--button-disabled',
  '--button-border-disabled',
  '--button-radius',
  '--link',
  '--link-hover',

  // What a control that cannot be used looks like. A theme whose disabled
  // state is a paler ink sets the colour and leaves the opacity at 1; one
  // that fades the whole control does the reverse.
  '--disabled-text',
  '--disabled-opacity',

  // The keyboard's own mark, as an outline: never only a colour, because the
  // ring has to be visible on a control whose colours already changed for
  // another reason — and never a shadow, because a shadow is what half these
  // controls already use to draw their own edge.
  '--focus-outline',
  '--focus-offset',

  // What the arcs are made of. The colour itself is the state's, below; these
  // say how much of it survives in each part, and are shares rather than
  // colours because a colour mixed here would be mixed before there was a
  // state to mix from.
  //
  // The arc is banded across its width rather than shaded along its length:
  // `--ring-highlight` is the band along its inner edge and `--ring-edge` the
  // one along its outer edge, both mixed towards white. `100%` is a flat arc.
  // `--ring-glow` is mixed towards nothing, and `0%` is no glow.
  '--ring-highlight',
  '--ring-edge',
  '--ring-glow',
  '--ring-cap',

  // One meaning, one colour, declared once for every theme: a run under way,
  // a run suspended, a run that finished, one stopped early, one that failed.
  // The layout decides which state a run is in; a theme decides only what
  // each of them looks like.
  '--progress-running',
  '--progress-paused',
  '--progress-done',
  '--progress-cancelled',
  '--progress-failed',

  // The highlight that travels the filled part of the arc, the way a progress
  // bar of a certain vintage did. How wide it is and how far it goes are the
  // layout's; a theme decides what it is made of, how long it takes and how it
  // accelerates. One that wants none sets the duration to `0s`, which is what
  // stops the animation from running at all rather than merely hiding it.
  '--sheen',
  '--sheen-duration',
  '--sheen-easing',

  // A binary control drawn as a sliding switch.
  '--switch-track',
  '--switch-track-on',
  '--switch-border',
  '--switch-border-on',
  '--switch-thumb',
  '--switch-radius',
  '--switch-thumb-radius',

  // The same control drawn as a tick box. Which of the two a theme gets is
  // [`ThemeControls.checkbox`](ThemeControls); both sets are supplied either
  // way, because a theme that changes its mind should not have to be edited
  // in two places to do it.
  '--check-box',
  '--check-box-checked',
  '--check-border',
  '--check-border-checked',
  '--check-mark',
  '--check-radius',
  '--check-shadow',
  // A tick box lights up under the pointer on the desktop this theme comes
  // from — the well turns pale blue and its edge with it.
  '--check-border-hover',
  '--check-shadow-hover',

  // The seal on a drive row: what the operating system says about that medium
  // that a person should know before trusting a result. Two weights — one for
  // a fact that bears on the recovery, one for a fact that merely describes
  // the medium.
  '--badge',
  '--badge-border',
  '--badge-text',
  '--badge-quiet',
  '--badge-quiet-border',
  '--badge-quiet-text',
  '--badge-radius',

  // The scrollbar, which is a control like any other and reads as an
  // afterthought when it is the one thing left in the browser's own style.
  '--scrollbar-track',
  '--scrollbar-thumb',
  '--scrollbar-thumb-hover',
  '--scrollbar-border',
  '--scrollbar-radius',

  // The bloom a phosphor dot leaves around whatever it lights: a `text-shadow`
  // on the large figures, and on nothing smaller, because around a thin letter
  // it is a blur. `none` for a theme with no phosphor.
  '--text-glow',

  // Text.
  '--text',
  '--text-dim',
  '--text-faint',
  '--heading',
  // The one sentence that says what is happening or what to do next.
  '--instruction',

  // Meaning. These name a role, never a colour: a theme decides what "danger"
  // looks like, the layout only decides what is dangerous.
  '--accent',
  '--accent-text',
  '--danger',

  '--font',
] as const;

/** One custom property the base layout reads. */
export type ThemeToken = (typeof TOKENS)[number];

/**
 * The shape a control takes, where themes disagree about the kind of object
 * and not only about its colour.
 *
 * Each is an attribute of the document root, and the component that draws the
 * control selects on it. To the keyboard and to a screen reader it is the same
 * control in every shape.
 */
export interface ThemeControls {
  /**
   * How something that is on or off is drawn: a sliding switch, a tick box,
   * or a lit cell in square brackets.
   */
  readonly checkbox: 'switch' | 'checkbox' | 'bracket';
  /**
   * How the chosen one of several is marked: a filled dot, a bevelled radio
   * button, or a lit cell in round brackets.
   */
  readonly choice: 'dot' | 'radio' | 'bracket';
}

/**
 * Every glyph a theme draws: the inside of an `<svg>` whose `viewBox`, and
 * whose place, are the layout's.
 */
const ICONS = [
  /** Minimise, maximise, close. `viewBox="0 0 12 12"`. */
  'minimise',
  'maximise',
  'close',
  /** The two halves of a number field's stepper. `viewBox="0 0 8 6"`. */
  'up',
  'down',
] as const;

/** One glyph a theme draws. */
export type ThemeIcon = (typeof ICONS)[number];

/** A theme, as `themes/<id>.ts` exports it. */
export interface ThemeModule {
  /** What its file is called and what is stored. */
  readonly id: string;
  /** Name shown in the theme picker, and the only thing it shows. */
  readonly name: string;
  /**
   * What the browser should assume about the page's own colours, so form
   * controls and scrollbars match rather than fighting the theme.
   */
  readonly scheme: 'dark' | 'light';
  /** Which shape each control of two minds takes. */
  readonly controls: ThemeControls;
  /** A value for every token. Total by construction. */
  readonly tokens: Readonly<Record<ThemeToken, string>>;
  /** Artwork for every glyph. Total by construction. */
  readonly icons: Readonly<Record<ThemeIcon, string>>;
}

/** Compiles only for `true`. */
type Holds<T extends true> = T;

/**
 * Fails to compile when a theme could leave something out: when a value is
 * optional, a list of names is open, or a word the layout cannot draw passes
 * for a scheme or a shape.
 */
export type Contract = [
  Holds<{} extends ThemeModule['tokens'] ? false : true>,
  Holds<{} extends ThemeModule['icons'] ? false : true>,
  Holds<string extends ThemeModule['scheme'] | ThemeControls[keyof ThemeControls] ? false : true>,
];

/** The theme a window opens with, and what an unknown id falls back to. */
const DEFAULT_THEME = 'default';

/**
 * Every theme by id, in the order they are listed, each loaded when it is
 * needed. A new one is its file and a line here.
 */
const THEME_LOADERS: Record<string, () => Promise<{ default: ThemeModule }>> = {
  [DEFAULT_THEME]: () => import('./default'),
  aero: () => import('./aero'),
  retro: () => import('./retro'),
};

let current = $state.raw<ThemeModule>();

/** The theme in force. There is none until the first has loaded. */
export const activeTheme = {
  get id(): string {
    return current?.id ?? DEFAULT_THEME;
  },
  /** One glyph's artwork: the inside of an `<svg>`. */
  icon(name: ThemeIcon): string {
    return current?.icons[name] ?? '';
  },
};

async function loadTheme(id: string): Promise<ThemeModule> {
  const importTheme = THEME_LOADERS[Object.hasOwn(THEME_LOADERS, id) ? id : DEFAULT_THEME]!;
  return (await importTheme()).default;
}

/** All of them, for a list to choose from. */
export function loadAllThemes(): Promise<ThemeModule[]> {
  return Promise.all(Object.keys(THEME_LOADERS).map(loadTheme));
}

async function applyTheme(id: string): Promise<void> {
  current = await loadTheme(id);
  const { style, dataset } = document.documentElement;
  for (const [token, value] of Object.entries(current.tokens)) style.setProperty(token, value);
  // Read by the component that draws the control.
  Object.assign(dataset, current.controls);
  style.colorScheme = current.scheme;
}

/** Applies the theme that was last chosen. */
export async function restoreTheme(): Promise<void> {
  await applyTheme(String((await loadPreferences())['theme']));
}

/** Applies a theme, and keeps the choice for the next time. */
export async function chooseTheme(id: string): Promise<void> {
  await applyTheme(id);
  await savePreferences({ theme: id });
}
