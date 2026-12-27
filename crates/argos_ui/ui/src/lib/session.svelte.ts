/**
 * One run of the engine, from asking for it to its last word.
 *
 * Every figure here is the engine's own, out of a message. The window weighs
 * no confidence, compares no score and judges no picture: a second opinion
 * formed here would be a second implementation of forensics that nobody
 * reviews (`A-SHELL-NO-DOMAIN`). What counts as recovered is what reached the
 * destination folder, never what was only seen (`A-CONFIDENCE-HONEST`).
 */

import type { Acquired, Notification, Summary } from './dto';
import { percentage } from './format';
import * as ipc from './ipc';
import { request } from './settings.svelte';

/** What a drive can be read for: its pictures, or a copy of it. */
export type Job = 'scan' | 'acquire';

type Phase = 'idle' | 'connecting' | 'scanning' | 'done' | 'cancelled' | 'failed';

/** The stage that reads the medium from end to end. */
const READING = 'carve';

/** The stage that writes the pictures. */
const SAVING = 'report';

/**
 * What each stage is called on screen, the passes of a copy included.
 *
 * One that is missing here is shown by the engine's name for it: that still
 * says that the run is moving.
 */
const STAGES: Record<string, string> = {
  [READING]: 'Reading the drive',
  filesystem: 'Reading filesystem records',
  validation: 'Checking what was found',
  reassembly: 'Rebuilding fragmented pictures',
  [SAVING]: 'Saving recovered pictures',
  manifest: 'Writing the manifest',
  sweep: 'Copying the drive',
  refine: 'Reading around the damage',
  retry: 'Retrying the sectors that failed',
  checksum: 'Computing the checksum',
};

/**
 * How long a figure may stand still and still be shown.
 *
 * The engine repeats its last figure every second to say that it is alive.
 * Repeated on screen for minutes, the same figure says that it is stuck.
 */
const STALE_MS = 20_000;

/** How far something is, by the engine's count. */
interface Figure {
  done: number;
  total: number;
}

/** What one run leaves on screen. */
interface Run {
  /** The stage under way, by the engine's name for it. */
  stage: string;
  /** What that stage counts. */
  unit: string;
  /** How far that stage is. */
  work: Figure;
  /** When `work` last changed, which is not when it last arrived. */
  movedAt: number;
  /** How much of the medium has been read. */
  read: Figure;
  /**
   * How far the saving is, in bytes gone through. More than were saved: a
   * duplicate, or a picture too small to keep, costs the same reading and
   * reaches no folder.
   */
  saving: Figure;
  /** Pictures in the destination folder. */
  pictures: number;
  /** Their bytes. */
  stored: number;
  /** Pictures recorded in the manifest and kept out of the folder. */
  omitted: number;
  /** What a copy produced, once it has ended. */
  copy: Acquired | null;
  /** The engine's last warning, which is the reason when a failure follows. */
  warning: string;
  /** What went wrong. */
  problem: string;
  /** A stop was asked for, and the engine is finishing what it was writing. */
  stopping: boolean;
  /** The engine says that it is suspended. A press alone does not make it so. */
  paused: boolean;
  /** When it was suspended, and the milliseconds it had been before that. */
  pausedAt: number;
  pausedFor: number;
  /** When the run was asked for, and the time as far as the screen knows. */
  startedAt: number;
  now: number;
}

/** What a window that has run nothing shows. */
function blank(): Run {
  const none = { done: 0, total: 0 };
  return {
    stage: '',
    unit: '',
    work: none,
    movedAt: 0,
    read: none,
    saving: none,
    pictures: 0,
    stored: 0,
    omitted: 0,
    copy: null,
    warning: '',
    problem: '',
    stopping: false,
    paused: false,
    pausedAt: 0,
    pausedFor: 0,
    startedAt: 0,
    now: 0,
  };
}

class Session {
  phase = $state<Phase>('idle');

  /** Which of the two jobs the figures are about. */
  job = $state<Job>('scan');

  run = $state(blank());

  /** Whether a request is on its way, and the next press has to wait. */
  busy = $state(false);

  /** Whether there is a run, and so something to stop. */
  get running(): boolean {
    return this.phase === 'connecting' || this.phase === 'scanning';
  }

  /** What the engine is doing, in words. */
  get doing(): string {
    return STAGES[this.run.stage] ?? this.run.stage;
  }

  /** How far the stage under way is, or `null` when it cannot say. */
  get percent(): number | null {
    const { unit, work } = this.run;
    return divisible(unit) && work.total > 0 ? percentage(fraction(work)) : null;
  }

  /** Whether the stage under way has stood still for a while. */
  get still(): boolean {
    const { movedAt, now } = this.run;
    return movedAt > 0 && now - movedAt >= STALE_MS;
  }

  /**
   * How much of the medium has been read, from 0 to 1.
   *
   * This stays the reading's figure while later stages run: a percentage of
   * what was found, under a label that says "Scan", would pass for one of the
   * drive. A run that reads only filesystem records has no such figure, and
   * shows the stage under way.
   */
  get scanned(): number | null {
    const { read, stage, unit, work } = this.run;
    if (read.total > 0) return fraction(read);
    if (stage === SAVING || stage === 'manifest') return 1;
    return divisible(unit) ? fraction(work) : null;
  }

  /** How far the saving is, from 0 to 1. A run that ended reached its end. */
  get saved(): number {
    return this.phase === 'done' ? 1 : fraction(this.run.saving);
  }

  /** Seconds since the run was asked for, up to its end. */
  get elapsed(): number {
    return Math.max(0, this.run.now - this.run.startedAt) / 1000;
  }

  /**
   * Seconds left of reading the medium, at the pace so far.
   *
   * `null` in every other stage. Their pace depends on what the reading found,
   * and a countdown that reaches zero while the run goes on is not believed
   * again.
   */
  get remaining(): number | null {
    const { stage, read, paused, pausedFor } = this.run;
    if (this.phase !== 'scanning' || stage !== READING || paused || read.done <= 0) return null;
    const seconds = this.elapsed - pausedFor / 1000;
    return seconds > 0 ? ((read.total - read.done) * seconds) / read.done : null;
  }

  /** Asks for a run. What the last one left on screen goes. */
  async start(job: Job, source: string, target: string): Promise<void> {
    this.job = job;
    this.run = blank();
    this.run.startedAt = this.run.now = Date.now();
    this.phase = 'connecting';
    const accepted = await this.ask(() =>
      job === 'acquire'
        ? ipc.acquireStart(source, target)
        : ipc.scanStart(request(source, target)),
    );
    // A message can overtake this answer, and that of a short run says that it
    // is over.
    if (this.phase === 'connecting') this.phase = accepted ? 'scanning' : 'failed';
  }

  /**
   * Stops the run, which writes what it has found first. Asked for again, it
   * gives up the writing too.
   */
  async stop(): Promise<void> {
    this.run.stopping = true;
    if (!(await this.ask(ipc.scanCancel))) this.run.stopping = false;
  }

  /** Suspends the run, or lets it go on. It keeps everything either way. */
  async suspend(): Promise<void> {
    await this.ask(this.run.paused ? ipc.scanResume : ipc.scanPause);
  }

  /** Moves the clock on while a run is under way. */
  tick(): void {
    if (this.phase === 'scanning') this.run.now = Date.now();
  }

  /** Takes in one message of the engine. */
  hear(message: Notification): void {
    const { run } = this;
    switch (message.method) {
      case 'stageBegan': {
        const { stage, unit, total } = message.params;
        run.stage = stage;
        run.unit = unit;
        run.movedAt = Date.now();
        this.move(stage, { done: 0, total });
        break;
      }
      case 'progress': {
        const { stage, done, total } = message.params;
        this.move(stage, { done, total });
        break;
      }
      case 'stageDone': {
        // Its last step may have been too small to be told.
        const { total } = run.work;
        if (message.params.stage === run.stage) this.move(run.stage, { done: total, total });
        break;
      }
      case 'acquireProgress': {
        const { pass, done, total } = message.params;
        run.stage = pass;
        run.unit = 'sectors';
        this.move(pass, { done, total });
        break;
      }
      case 'stored':
        run.pictures = message.params.artifacts;
        run.stored = message.params.bytes;
        break;
      case 'warning':
        run.warning = message.params.text;
        break;
      case 'state':
        this.turn(message.params.state);
        break;
      case 'acquired':
        run.copy = message.params;
        this.end('done');
        break;
      case 'finished':
        this.finish(message.params);
        break;
      // The drive table says what is known about a drive, before it is chosen.
      case 'unreadable':
        break;
    }
  }

  /** Takes in how far a stage is. */
  private move(stage: string, figure: Figure): void {
    const { run } = this;
    if (stage === READING) run.read = figure;
    if (stage === SAVING) run.saving = figure;
    if (stage !== run.stage) return;
    if (figure.done !== run.work.done || figure.total !== run.work.total) run.movedAt = Date.now();
    run.work = figure;
  }

  /** Takes in the state the engine says that it is in. */
  private turn(state: string): void {
    const { run } = this;
    const paused = state === 'paused';
    if (paused && !run.paused) run.pausedAt = Date.now();
    if (!paused && run.paused) run.pausedFor += Date.now() - run.pausedAt;
    run.paused = paused;
    if (state === 'cancelled') this.phase = 'cancelled';
    if (state === 'failed' && this.running) {
      run.problem = run.warning;
      this.end('failed');
    }
  }

  /** Takes the engine's own account of a scan that ended. */
  private finish(summary: Summary): void {
    // A search given up halfway has no result to show: its figures would be
    // read as what the medium holds. What it saved is in its folder.
    if (summary.state === 'cancelled') {
      this.run = blank();
      this.phase = 'cancelled';
      return;
    }
    this.run.pictures = summary.artifacts;
    this.run.stored = summary.bytes;
    this.run.omitted = summary.omitted;
    this.end(summary.state === 'failed' ? 'failed' : 'done');
  }

  /** Ends the run. The figures stay, and the clock stops with it. */
  private end(phase: Phase): void {
    this.run.stopping = false;
    this.run.paused = false;
    this.run.now = Date.now();
    this.phase = phase;
  }

  /** Sends a request, and shows its refusal. Says whether it was accepted. */
  private async ask(send: () => Promise<unknown>): Promise<boolean> {
    this.busy = true;
    try {
      await send();
      return true;
    } catch (err) {
      this.run.problem = String(err);
      return false;
    } finally {
      this.busy = false;
    }
  }
}

function fraction({ done, total }: Figure): number {
  return total > 0 ? Math.min(1, done / total) : 0;
}

/**
 * Whether what is counted in `unit` makes a percentage.
 *
 * `steps` do not, and the engine uses the word for that reason: the steps of
 * rebuilding a picture take from seconds to over an hour, the long ones come
 * first, and a run at 2% may have done most of its work.
 */
function divisible(unit: string): boolean {
  return unit !== 'steps';
}

/** The run this window shows. */
export const session = new Session();
