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
import { toScanRequest } from './settings.svelte';

/** What a drive can be read for: its pictures, or a copy of it. */
export type Job = 'scan' | 'acquire';

type Phase = 'idle' | 'connecting' | 'scanning' | 'done' | 'cancelled' | 'failed';

/** The stage that reads the medium from end to end. */
const READ_STAGE = 'carve';

/** The stage that writes the pictures. */
const SAVE_STAGE = 'report';

/**
 * What each stage is called on screen, the passes of a copy included.
 *
 * One that is missing here is shown by the engine's name for it: that still
 * says that the run is moving.
 */
const STAGE_LABELS: Record<string, string> = {
  [READ_STAGE]: 'Reading the drive',
  filesystem: 'Reading filesystem records',
  validation: 'Checking what was found',
  reassembly: 'Rebuilding fragmented pictures',
  [SAVE_STAGE]: 'Saving recovered pictures',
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
const STALLED_AFTER_MS = 20_000;

/** How far something is, by the engine's count. */
interface Progress {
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
  stageProgress: Progress;
  /** When `stageProgress` last changed, which is not when it last arrived. */
  advancedAt: number;
  /** How much of the medium has been read. */
  readProgress: Progress;
  /**
   * How far the saving is, in bytes gone through. More than were saved: a
   * duplicate, or a picture too small to keep, costs the same reading and
   * reaches no folder.
   */
  saveProgress: Progress;
  /** Pictures in the destination folder. */
  pictureCount: number;
  /** Their bytes. */
  storedBytes: number;
  /** Pictures recorded in the manifest and kept out of the folder. */
  omittedCount: number;
  /** What a copy produced, once it has ended. */
  copyResult: Acquired | null;
  /** The engine's last warning, which is the reason when a failure follows. */
  lastWarning: string;
  /** What went wrong. */
  problem: string;
  /** A stop was asked for, and the engine is finishing what it was writing. */
  isStopping: boolean;
  /** The engine says that it is suspended. A press alone does not make it so. */
  isPaused: boolean;
  /** When it was suspended, and the milliseconds it had been before that. */
  pausedAt: number;
  pausedMs: number;
  /** When the run was asked for, and the time as far as the screen knows. */
  startedAt: number;
  now: number;
}

/** What a window that has run nothing shows. */
function emptyRun(): Run {
  const none = { done: 0, total: 0 };
  return {
    stage: '',
    unit: '',
    stageProgress: none,
    advancedAt: 0,
    readProgress: none,
    saveProgress: none,
    pictureCount: 0,
    storedBytes: 0,
    omittedCount: 0,
    copyResult: null,
    lastWarning: '',
    problem: '',
    isStopping: false,
    isPaused: false,
    pausedAt: 0,
    pausedMs: 0,
    startedAt: 0,
    now: 0,
  };
}

class Session {
  phase = $state<Phase>('idle');

  /** Which of the two jobs the figures are about. */
  job = $state<Job>('scan');

  run = $state(emptyRun());

  /** Whether a request is on its way, and the next press has to wait. */
  isRequestPending = $state(false);

  /** Whether there is a run, and so something to stop. */
  get isRunning(): boolean {
    return this.phase === 'connecting' || this.phase === 'scanning';
  }

  /** What the engine is doing, in words. */
  get stageLabel(): string {
    return STAGE_LABELS[this.run.stage] ?? this.run.stage;
  }

  /** How far the stage under way is, or `null` when it cannot say. */
  get stagePercentage(): number | null {
    const { unit, stageProgress } = this.run;
    return hasPercentage(unit) && stageProgress.total > 0 ? percentage(fraction(stageProgress)) : null;
  }

  /** Whether the stage under way has stood still for a while. */
  get isStalled(): boolean {
    const { advancedAt, now } = this.run;
    return advancedAt > 0 && now - advancedAt >= STALLED_AFTER_MS;
  }

  /**
   * How much of the medium has been read, from 0 to 1.
   *
   * This stays the reading's figure while later stages run: a percentage of
   * what was found, under a label that says "Scan", would pass for one of the
   * drive. A run that reads only filesystem records has no such figure, and
   * shows the stage under way.
   */
  get readFraction(): number | null {
    const { readProgress, stage, unit, stageProgress } = this.run;
    if (readProgress.total > 0) return fraction(readProgress);
    if (stage === SAVE_STAGE || stage === 'manifest') return 1;
    return hasPercentage(unit) ? fraction(stageProgress) : null;
  }

  /** How far the saving is, from 0 to 1. A run that ended reached its end. */
  get savedFraction(): number {
    return this.phase === 'done' ? 1 : fraction(this.run.saveProgress);
  }

  /** Seconds since the run was asked for, up to its end. */
  get elapsedSeconds(): number {
    return Math.max(0, this.run.now - this.run.startedAt) / 1000;
  }

  /**
   * Seconds left of reading the medium, at the pace so far.
   *
   * `null` in every other stage. Their pace depends on what the reading found,
   * and a countdown that reaches zero while the run goes on is not believed
   * again.
   */
  get remainingSeconds(): number | null {
    const { stage, readProgress, isPaused, pausedMs } = this.run;
    if (this.phase !== 'scanning' || stage !== READ_STAGE || isPaused || readProgress.done <= 0) return null;
    const seconds = this.elapsedSeconds - pausedMs / 1000;
    return seconds > 0 ? ((readProgress.total - readProgress.done) * seconds) / readProgress.done : null;
  }

  /** Asks for a run. What the last one left on screen goes. */
  async start(job: Job, source: string, target: string): Promise<void> {
    this.job = job;
    this.run = emptyRun();
    this.run.startedAt = this.run.now = Date.now();
    this.phase = 'connecting';
    const accepted = await this.request(() =>
      job === 'acquire'
        ? ipc.startCopy(source, target)
        : ipc.startScan(toScanRequest(source, target)),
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
    this.run.isStopping = true;
    if (!(await this.request(ipc.cancelRun))) this.run.isStopping = false;
  }

  /** Suspends the run, or lets it go on. It keeps everything either way. */
  async togglePause(): Promise<void> {
    await this.request(this.run.isPaused ? ipc.resumeScan : ipc.pauseScan);
  }

  /** Moves the clock on while a run is under way. */
  advanceClock(): void {
    if (this.phase === 'scanning') this.run.now = Date.now();
  }

  /** Takes in one message of the engine. */
  handle(notification: Notification): void {
    const { run } = this;
    switch (notification.method) {
      case 'stageBegan': {
        const { stage, unit, total } = notification.params;
        run.stage = stage;
        run.unit = unit;
        run.advancedAt = Date.now();
        this.recordProgress(stage, { done: 0, total });
        break;
      }
      case 'progress': {
        const { stage, done, total } = notification.params;
        this.recordProgress(stage, { done, total });
        break;
      }
      case 'stageDone': {
        // Its last step may have been too small to be told.
        const { total } = run.stageProgress;
        if (notification.params.stage === run.stage) this.recordProgress(run.stage, { done: total, total });
        break;
      }
      case 'acquireProgress': {
        const { pass, done, total } = notification.params;
        run.stage = pass;
        run.unit = 'sectors';
        this.recordProgress(pass, { done, total });
        break;
      }
      case 'stored':
        run.pictureCount = notification.params.artifacts;
        run.storedBytes = notification.params.bytes;
        break;
      case 'warning':
        run.lastWarning = notification.params.text;
        break;
      case 'state':
        this.applyState(notification.params.state);
        break;
      case 'acquired':
        run.copyResult = notification.params;
        this.endRun('done');
        break;
      case 'finished':
        this.applySummary(notification.params);
        break;
      // The drive table says what is known about a drive, before it is chosen.
      case 'unreadable':
        break;
    }
  }

  /** Takes in how far a stage is. */
  private recordProgress(stage: string, progress: Progress): void {
    const { run } = this;
    if (stage === READ_STAGE) run.readProgress = progress;
    if (stage === SAVE_STAGE) run.saveProgress = progress;
    if (stage !== run.stage) return;
    if (progress.done !== run.stageProgress.done || progress.total !== run.stageProgress.total) run.advancedAt = Date.now();
    run.stageProgress = progress;
  }

  /** Takes in the state the engine says that it is in. */
  private applyState(state: string): void {
    const { run } = this;
    const isPaused = state === 'paused';
    if (isPaused && !run.isPaused) run.pausedAt = Date.now();
    if (!isPaused && run.isPaused) run.pausedMs += Date.now() - run.pausedAt;
    run.isPaused = isPaused;
    if (state === 'cancelled') this.phase = 'cancelled';
    if (state === 'failed' && this.isRunning) {
      run.problem = run.lastWarning;
      this.endRun('failed');
    }
  }

  /** Takes the engine's own account of a scan that ended. */
  private applySummary(summary: Summary): void {
    // A search given up halfway has no result to show: its figures would be
    // read as what the medium holds. What it saved is in its folder.
    if (summary.state === 'cancelled') {
      this.run = emptyRun();
      this.phase = 'cancelled';
      return;
    }
    this.run.pictureCount = summary.artifacts;
    this.run.storedBytes = summary.bytes;
    this.run.omittedCount = summary.omitted;
    this.endRun(summary.state === 'failed' ? 'failed' : 'done');
  }

  /** Ends the run. The figures stay, and the clock stops with it. */
  private endRun(phase: Phase): void {
    this.run.isStopping = false;
    this.run.isPaused = false;
    this.run.now = Date.now();
    this.phase = phase;
  }

  /** Sends a request, and shows its refusal. Says whether it was accepted. */
  private async request(send: () => Promise<unknown>): Promise<boolean> {
    this.isRequestPending = true;
    try {
      await send();
      return true;
    } catch (err) {
      this.run.problem = String(err);
      return false;
    } finally {
      this.isRequestPending = false;
    }
  }
}

function fraction({ done, total }: Progress): number {
  return total > 0 ? Math.min(1, done / total) : 0;
}

/**
 * Whether what is counted in `unit` makes a percentage.
 *
 * `steps` do not, and the engine uses the word for that reason: the steps of
 * rebuilding a picture take from seconds to over an hour, the long ones come
 * first, and a run at 2% may have done most of its work.
 */
function hasPercentage(unit: string): boolean {
  return unit !== 'steps';
}

/** The run this window shows. */
export const session = new Session();
