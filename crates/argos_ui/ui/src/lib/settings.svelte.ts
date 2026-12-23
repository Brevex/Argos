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
import { preferencesRead, preferencesWrite } from './ipc';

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

type Choices = typeof DEFAULTS;

const FIELDS = Object.keys(DEFAULTS) as (keyof Choices)[];

/** What the next scan is asked for. [`change`](change) is what changes it. */
export const settings = $state<Choices>({ ...DEFAULTS });

/** Changes some of the choices, and keeps them for the next time. */
export function change(choices: Partial<Choices>): void {
  Object.assign(settings, choices);
  // Pieces are what carving leaves unfinished, so one switch follows the other.
  // The engine refuses the combination either way.
  if (choices.reassembly) settings.carving = true;
  if (!settings.carving) settings.reassembly = false;
  void remember({ recovery: settings });
}

/** Whether any choice is not the default. */
export function customized(): boolean {
  return FIELDS.some((field) => settings[field] !== DEFAULTS[field]);
}

/** Goes back to the defaults. */
export function reset(): void {
  change(DEFAULTS);
}

/** Takes up what was chosen last time, as far as it can be used. */
export async function restore(): Promise<void> {
  const chosen = record((await stored())['recovery']);
  for (const field of FIELDS) {
    const value = chosen[field];
    const usable =
      typeof DEFAULTS[field] === 'boolean'
        ? typeof value === 'boolean'
        : field === 'reference'
          ? typeof value === 'string'
          : Number.isSafeInteger(value) && Number(value) >= 0;
    if (usable) Object.assign(settings, { [field]: value });
  }
  if (!settings.carving) settings.reassembly = false;
}

/** The scan these choices ask for. */
export function request(source: string, out: string): ScanRequest {
  const { reassemblyBudget, ...choices } = settings;
  return {
    source,
    out,
    ...choices,
    // Chosen in minutes, sent in seconds.
    reassemblyBudgetSeconds: reassemblyBudget === null ? null : reassemblyBudget * 60,
  };
}

/** The file's contents, by section, once something has asked for them. */
let contents: Promise<Record<string, unknown>> | undefined;

/**
 * The stored preferences, read once.
 *
 * Empty when there are none, and when what is there makes no sense: a window
 * without a preference still has to draw.
 */
export function stored(): Promise<Record<string, unknown>> {
  contents ??= preferencesRead()
    .then((text) => record(JSON.parse(text)))
    .catch(() => ({}));
  return contents;
}

/**
 * Stores `sections`, and leaves the others as they are.
 *
 * A preference that could not be stored still holds in the window it was
 * chosen in, so nobody is told.
 */
export async function remember(sections: Record<string, unknown>): Promise<void> {
  const all = Object.assign(await stored(), sections);
  await preferencesWrite(JSON.stringify(all)).catch(() => undefined);
}

/** `value` when it is an object with named fields, and otherwise an empty one. */
function record(value: unknown): Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}
