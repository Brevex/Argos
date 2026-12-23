/**
 * The themes there are, and the one in force.
 *
 * Applying a theme writes its tokens onto the document root and names there
 * the shapes its controls take. No component is mounted again, so a theme can
 * be changed in the middle of a scan.
 */

import { remember, stored } from '../lib/settings.svelte';
import type { ThemeIcon, ThemeModule } from './contract';

/** The theme a window opens with, and what an unknown id falls back to. */
const DEFAULT = 'default';

/**
 * Every theme by id, in the order they are listed, each loaded when it is
 * needed. A new one is its file and a line here.
 */
const THEMES: Record<string, () => Promise<{ default: ThemeModule }>> = {
  [DEFAULT]: () => import('./default'),
  aero: () => import('./aero'),
  retro: () => import('./retro'),
};

let current = $state.raw<ThemeModule>();

/** The theme in force. There is none until the first has loaded. */
export const active = {
  get id(): string {
    return current?.id ?? DEFAULT;
  },
  /** One glyph's artwork: the inside of an `<svg>`. */
  icon(name: ThemeIcon): string {
    return current?.icons[name] ?? '';
  },
};

async function load(id: string): Promise<ThemeModule> {
  const module = THEMES[Object.hasOwn(THEMES, id) ? id : DEFAULT]!;
  return (await module()).default;
}

/** All of them, for a list to choose from. */
export function everyTheme(): Promise<ThemeModule[]> {
  return Promise.all(Object.keys(THEMES).map(load));
}

async function apply(id: string): Promise<void> {
  current = await load(id);
  const { style, dataset } = document.documentElement;
  for (const [token, value] of Object.entries(current.tokens)) style.setProperty(token, value);
  // Read by the component that draws the control.
  Object.assign(dataset, current.controls);
  style.colorScheme = current.scheme;
}

/** Applies the theme that was last chosen. */
export async function restore(): Promise<void> {
  await apply(String((await stored())['theme']));
}

/** Applies a theme, and keeps the choice for the next time. */
export async function choose(id: string): Promise<void> {
  await apply(id);
  await remember({ theme: id });
}
