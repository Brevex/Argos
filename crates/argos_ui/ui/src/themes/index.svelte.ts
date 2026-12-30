/**
 * The themes there are, and the one in force.
 *
 * Applying a theme writes its tokens onto the document root and names there
 * the shapes its controls take. No component is mounted again, so a theme can
 * be changed in the middle of a scan.
 */

import { loadPreferences, savePreferences } from '../lib/settings.svelte';
import type defaultTheme from './default';

/** One glyph a theme draws. */
export type ThemeIcon = keyof typeof defaultTheme.icons;

/**
 * A theme, as `themes/<id>.ts` exports it. The default one says which tokens and glyphs there are, and
 * another that leaves one out does not compile.
 */
export interface ThemeModule {
  /** What its file is called and what is stored. */
  readonly id: string;
  /** Name shown in the theme picker, and the only thing it shows. */
  readonly name: string;
  readonly scheme: 'dark' | 'light';
  /** The shape of a control, where themes disagree about more than its colour. */
  readonly controls: {
    readonly checkbox: 'switch' | 'checkbox' | 'bracket';
    readonly choice: 'dot' | 'radio' | 'bracket';
  };
  readonly tokens: Readonly<Record<keyof typeof defaultTheme.tokens, string>>;
  readonly icons: Readonly<Record<ThemeIcon, string>>;
}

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
