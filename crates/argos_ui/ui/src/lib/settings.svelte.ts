import type { ScanRequest } from './dto';
import { readPreferences, writePreferences } from './ipc';

const DEFAULTS = {
  filesystem: true,
  carving: true,
  reassembly: true,
  triage: true,
  previews: true,
  minLongSide: null as number | null,
  jobs: null as number | null,
  reassemblyBudget: null as number | null,
  reference: null as string | null,
};

type ScanSettings = typeof DEFAULTS;

const SETTING_NAMES = Object.keys(DEFAULTS) as (keyof ScanSettings)[];

export const settings = $state<ScanSettings>({ ...DEFAULTS });

export function changeSettings(changes: Partial<ScanSettings>): void {
  Object.assign(settings, changes);
  if (changes.reassembly) settings.carving = true;
  if (!settings.carving) settings.reassembly = false;
  void savePreferences({ recovery: settings });
}

export function areCustomized(): boolean {
  return SETTING_NAMES.some((name) => settings[name] !== DEFAULTS[name]);
}

export function resetSettings(): void {
  changeSettings(DEFAULTS);
}

export async function restoreSettings(): Promise<void> {
  const saved = asRecord((await loadPreferences())['recovery']);
  for (const name of SETTING_NAMES) {
    if (isUsable(name, saved[name])) Object.assign(settings, { [name]: saved[name] });
  }
  if (!settings.carving) settings.reassembly = false;
}

function isUsable(name: keyof ScanSettings, value: unknown): boolean {
  if (name === 'reference') return typeof value === 'string';
  if (typeof DEFAULTS[name] === 'boolean') return typeof value === 'boolean';
  return Number.isSafeInteger(value) && Number(value) >= 0;
}

export function toScanRequest(source: string, out: string): ScanRequest {
  const { reassemblyBudget, ...others } = settings;
  return {
    source,
    out,
    ...others,
    reassemblyBudgetSeconds: reassemblyBudget === null ? null : reassemblyBudget * 60,
  };
}

let preferences: Promise<Record<string, unknown>> | undefined;

export function loadPreferences(): Promise<Record<string, unknown>> {
  preferences ??= readPreferences()
    .then((text) => asRecord(JSON.parse(text)))
    .catch(() => ({}));
  return preferences;
}

export async function savePreferences(sections: Record<string, unknown>): Promise<void> {
  const merged = Object.assign(await loadPreferences(), sections);
  await writePreferences(JSON.stringify(merged)).catch(() => undefined);
}

function asRecord(value: unknown): Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}
