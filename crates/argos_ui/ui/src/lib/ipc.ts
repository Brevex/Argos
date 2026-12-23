/**
 * The window's commands and the engine's messages, with their types.
 *
 * A command goes to the program around this page, and most of them on to the
 * engine. Nothing here decides anything about a recovery. The types in
 * `dto.ts` are generated from the Rust definitions: do not edit that file.
 */

import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';

import type { AcquireStarted, Inventory, Notification, ScanRequest, ScanStarted } from './dto';

/** Starts the engine, in the place of one that was started before. */
export function connect(): Promise<void> {
  return invoke('connect');
}

/** Hands on whatever the engine says without being asked. */
export function onMessage(handle: (message: Notification) => void): Promise<UnlistenFn> {
  return listen<Notification>('argos://engine', ({ payload }) => handle(payload));
}

/** The media this machine exposes. */
export function devices(): Promise<Inventory> {
  return invoke('devices');
}

/** Starts a scan. How it goes arrives as messages. */
export function scanStart(request: ScanRequest): Promise<ScanStarted> {
  return invoke('scan_start', { request });
}

/** Copies a drive into a new file at `to`. How it goes arrives as messages. */
export function acquireStart(source: string, to: string): Promise<AcquireStarted> {
  return invoke('acquire_start', { source, to });
}

/** Suspends the running scan. The engine says when it has. */
export function scanPause(): Promise<void> {
  return invoke('scan_pause');
}

/** Resumes a suspended scan. */
export function scanResume(): Promise<void> {
  return invoke('scan_resume');
}

/** Stops the running scan or copy, which keeps what it has written. */
export function scanCancel(): Promise<void> {
  return invoke('scan_cancel');
}

/**
 * Where a file dialog should open: the home of whoever opened Argos, when that
 * is known. The window's own is the administrator's, where nobody keeps
 * anything.
 */
export async function home(): Promise<string | undefined> {
  return (await invoke<string>('invoker_home').catch(() => '')) || undefined;
}

/** What was last stored with [`preferencesWrite`](preferencesWrite). */
export function preferencesRead(): Promise<string> {
  return invoke('preferences_read');
}

/** Stores `text` in the home of whoever opened Argos. */
export function preferencesWrite(text: string): Promise<void> {
  return invoke('preferences_write', { text });
}
