import { loadPreferences, savePreferences } from '../lib/settings.svelte';
import type defaultTheme from './default';

export type ThemeIcon = keyof typeof defaultTheme.icons;

export interface ThemeModule {
  readonly id: string;
  readonly name: string;
  readonly scheme: 'dark' | 'light';
  readonly controls: {
    readonly checkbox: 'switch' | 'checkbox' | 'bracket';
    readonly choice: 'dot' | 'radio' | 'bracket';
  };
  readonly tokens: Readonly<Record<keyof typeof defaultTheme.tokens, string>>;
  readonly icons: Readonly<Record<ThemeIcon, string>>;
}

const DEFAULT_THEME = 'default';

const THEME_LOADERS: Record<string, () => Promise<{ default: ThemeModule }>> = {
  [DEFAULT_THEME]: () => import('./default'),
  aero: () => import('./aero'),
  retro: () => import('./retro'),
};

let current = $state.raw<ThemeModule>();

export const activeTheme = {
  get id(): string {
    return current?.id ?? DEFAULT_THEME;
  },
  icon(name: ThemeIcon): string {
    return current?.icons[name] ?? '';
  },
};

async function loadTheme(id: string): Promise<ThemeModule> {
  const importTheme = THEME_LOADERS[Object.hasOwn(THEME_LOADERS, id) ? id : DEFAULT_THEME]!;
  return (await importTheme()).default;
}

export function loadAllThemes(): Promise<ThemeModule[]> {
  return Promise.all(Object.keys(THEME_LOADERS).map(loadTheme));
}

async function applyTheme(id: string): Promise<void> {
  current = await loadTheme(id);
  const { style, dataset } = document.documentElement;
  for (const [token, value] of Object.entries(current.tokens)) style.setProperty(token, value);
  Object.assign(dataset, current.controls);
  style.colorScheme = current.scheme;
}

export async function restoreTheme(): Promise<void> {
  await applyTheme(String((await loadPreferences())['theme']));
}

export async function chooseTheme(id: string): Promise<void> {
  await applyTheme(id);
  await savePreferences({ theme: id });
}
