/**
 * What a person chose for the next scan, and the file it is kept in.
 *
 * Every choice is a field of the engine's `ScanRequest`. What a stage does, and
 * whether a request makes sense, is the engine's to say, and it refuses one it
 * cannot run (`A-SHELL-NO-DOMAIN`).
 *
 * The file is not the web view's own storage. The window runs as the
 * administrator, so everybody at this computer would share what is stored
 * there, and nobody would find it.
 */

import type { ScanRequest } from './dto';
import { readPreferences, writePreferences } from './ipc';

/**
 * What a scan does unless told otherwise. `null` leaves a value to the engine.
 *
 * These are the defaults of `argos scan`, with thumbnails: a session holds
 * thousands of files, and a folder of small pictures is how a person finds the
 * one they came for.
 */
const DEFAULTS = {
  /** Read the records of the filesystems. */
  filesystem: true,
  /** Read the whole surface for pictures. */
  carving: true,
  /** Join the pictures that carving found in pieces. */
  reassembly: true,
  /** Mark each picture as a photograph or an app asset. */
  triage: true,
  /** Save a small version of each picture. */
  previews: true,
  /** Shortest long side, in pixels, of a picture worth saving. */
  minLongSide: null as number | null,
  /** Worker threads. */
  jobs: null as number | null,
  /** Minutes that joining pieces may take. Zero is no limit. */
  reassemblyBudget: null as number | null,
  /** A photograph whose header is lent to fragments without one. */
  reference: null as string | null,
};

type ScanSettings = typeof DEFAULTS;

const SETTING_NAMES = Object.keys(DEFAULTS) as (keyof ScanSettings)[];

/** What the next scan is asked for. [`changeSettings`](changeSettings) is what changes it. */
export const settings = $state<ScanSettings>({ ...DEFAULTS });

/** Changes some of the choices, and keeps them for the next time. */
export function changeSettings(changes: Partial<ScanSettings>): void {
  Object.assign(settings, changes);
  // Pieces are what carving leaves unfinished, so one switch follows the other.
  // The engine refuses the combination either way.
  if (changes.reassembly) settings.carving = true;
  if (!settings.carving) settings.reassembly = false;
  void savePreferences({ recovery: settings });
}

/** Whether any choice is not the default. */
export function areCustomized(): boolean {
  return SETTING_NAMES.some((name) => settings[name] !== DEFAULTS[name]);
}

/** Goes back to the defaults. */
export function resetSettings(): void {
  changeSettings(DEFAULTS);
}

/** Takes up what was chosen last time, as far as it can be used. */
export async function restoreSettings(): Promise<void> {
  const saved = asRecord((await loadPreferences())['recovery']);
  for (const name of SETTING_NAMES) {
    if (isUsable(name, saved[name])) Object.assign(settings, { [name]: saved[name] });
  }
  if (!settings.carving) settings.reassembly = false;
}

/** Whether a stored value is one that the setting can have. */
function isUsable(name: keyof ScanSettings, value: unknown): boolean {
  if (name === 'reference') return typeof value === 'string';
  if (typeof DEFAULTS[name] === 'boolean') return typeof value === 'boolean';
  return Number.isSafeInteger(value) && Number(value) >= 0;
}

/** The scan these choices ask for. */
export function toScanRequest(source: string, out: string): ScanRequest {
  const { reassemblyBudget, ...others } = settings;
  return {
    source,
    out,
    ...others,
    // Chosen in minutes, sent in seconds.
    reassemblyBudgetSeconds: reassemblyBudget === null ? null : reassemblyBudget * 60,
  };
}

/** The file's preferences, by section, once something has asked for them. */
let preferences: Promise<Record<string, unknown>> | undefined;

/**
 * The stored preferences, read once.
 *
 * Empty when there are none, and when what is there makes no sense: a window
 * without a preference still has to draw.
 */
export function loadPreferences(): Promise<Record<string, unknown>> {
  preferences ??= readPreferences()
    .then((text) => asRecord(JSON.parse(text)))
    .catch(() => ({}));
  return preferences;
}

/**
 * Stores `sections`, and leaves the others as they are.
 *
 * A preference that could not be stored still holds in the window it was
 * chosen in, so nobody is told.
 */
export async function savePreferences(sections: Record<string, unknown>): Promise<void> {
  const merged = Object.assign(await loadPreferences(), sections);
  await writePreferences(JSON.stringify(merged)).catch(() => undefined);
}

/** `value` when it is an object with named fields, and otherwise an empty one. */
function asRecord(value: unknown): Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}
