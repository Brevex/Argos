import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';

import type { AcquireStarted, Inventory, Notification, ScanRequest, ScanStarted } from './dto';

export function connect(): Promise<void> {
  return invoke('connect');
}

export function onNotification(handle: (notification: Notification) => void): Promise<UnlistenFn> {
  return listen<Notification>('argos://engine', ({ payload }) => handle(payload));
}

export function listDevices(): Promise<Inventory> {
  return invoke('devices');
}

export function startScan(request: ScanRequest): Promise<ScanStarted> {
  return invoke('scan_start', { request });
}

export function startCopy(source: string, to: string): Promise<AcquireStarted> {
  return invoke('acquire_start', { source, to });
}

export function pauseScan(): Promise<void> {
  return invoke('scan_pause');
}

export function resumeScan(): Promise<void> {
  return invoke('scan_resume');
}

export function cancelRun(): Promise<void> {
  return invoke('scan_cancel');
}

export async function invokerHome(): Promise<string | undefined> {
  return (await invoke<string>('invoker_home').catch(() => '')) || undefined;
}

export function readPreferences(): Promise<string> {
  return invoke('preferences_read');
}

export function writePreferences(text: string): Promise<void> {
  return invoke('preferences_write', { text });
}
