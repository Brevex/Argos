import type { Acquired, Notification, Summary } from './dto';
import { percentage } from './format';
import * as ipc from './ipc';
import { toScanRequest } from './settings.svelte';

export type Job = 'scan' | 'acquire';

type Phase = 'idle' | 'connecting' | 'scanning' | 'done' | 'cancelled' | 'failed';

const READ_STAGE = 'carve';
const SAVE_STAGE = 'report';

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

const STALLED_AFTER_MS = 20_000;

interface Progress {
  done: number;
  total: number;
}

function emptyRun() {
  const none: Progress = { done: 0, total: 0 };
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
    copyResult: null as Acquired | null,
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
  job = $state<Job>('scan');
  run = $state(emptyRun());
  isRequestPending = $state(false);

  get isRunning(): boolean {
    return this.phase === 'connecting' || this.phase === 'scanning';
  }

  get stageLabel(): string {
    return STAGE_LABELS[this.run.stage] ?? this.run.stage;
  }

  get stagePercentage(): number | null {
    const { unit, stageProgress } = this.run;
    return hasPercentage(unit) && stageProgress.total > 0 ? percentage(fraction(stageProgress)) : null;
  }

  get isStalled(): boolean {
    const { advancedAt, now } = this.run;
    return advancedAt > 0 && now - advancedAt >= STALLED_AFTER_MS;
  }

  get readFraction(): number | null {
    const { readProgress, stage, unit, stageProgress } = this.run;
    if (readProgress.total > 0) return fraction(readProgress);
    if (stage === SAVE_STAGE || stage === 'manifest') return 1;
    return hasPercentage(unit) ? fraction(stageProgress) : null;
  }

  get savedFraction(): number {
    return this.phase === 'done' ? 1 : fraction(this.run.saveProgress);
  }

  get elapsedSeconds(): number {
    return Math.max(0, this.run.now - this.run.startedAt) / 1000;
  }

  get remainingSeconds(): number | null {
    const { stage, readProgress, isPaused, pausedMs } = this.run;
    if (this.phase !== 'scanning' || stage !== READ_STAGE || isPaused || readProgress.done <= 0) return null;
    const seconds = this.elapsedSeconds - pausedMs / 1000;
    return seconds > 0 ? ((readProgress.total - readProgress.done) * seconds) / readProgress.done : null;
  }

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
    if (this.phase === 'connecting') this.phase = accepted ? 'scanning' : 'failed';
  }

  async stop(): Promise<void> {
    this.run.isStopping = true;
    if (!(await this.request(ipc.cancelRun))) this.run.isStopping = false;
  }

  async togglePause(): Promise<void> {
    await this.request(this.run.isPaused ? ipc.resumeScan : ipc.pauseScan);
  }

  advanceClock(): void {
    if (this.phase === 'scanning') this.run.now = Date.now();
  }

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
      case 'unreadable':
        break;
    }
  }

  private recordProgress(stage: string, progress: Progress): void {
    const { run } = this;
    if (stage === READ_STAGE) run.readProgress = progress;
    if (stage === SAVE_STAGE) run.saveProgress = progress;
    if (stage !== run.stage) return;
    if (progress.done !== run.stageProgress.done || progress.total !== run.stageProgress.total) run.advancedAt = Date.now();
    run.stageProgress = progress;
  }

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

  private applySummary(summary: Summary): void {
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

  private endRun(phase: Phase): void {
    this.run.isStopping = false;
    this.run.isPaused = false;
    this.run.now = Date.now();
    this.phase = phase;
  }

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

function hasPercentage(unit: string): boolean {
  return unit !== 'steps';
}

export const session = new Session();
