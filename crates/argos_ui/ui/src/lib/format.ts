/**
 * How figures are written, and nothing else. No value computed here has a part
 * in what is recovered or how it is ranked (`A-SHELL-NO-DOMAIN`).
 */

const BYTE_UNITS = ['B', 'KiB', 'MiB', 'GiB', 'TiB', 'PiB'];

/** A byte count, in the largest unit that leaves it under 1024. */
export function formatBytes(count: number): string {
  let value = count;
  let unit = 0;
  while (value >= 1024 && unit < BYTE_UNITS.length - 1) {
    value /= 1024;
    unit += 1;
  }
  const digits = unit === 0 || value >= 100 ? 0 : value >= 10 ? 1 : 2;
  return `${value.toFixed(digits)} ${BYTE_UNITS[unit]}`;
}

/** The class of a drive, the way people write it. */
export function formatDriveClass(driveClass: string): string {
  return driveClass === 'ssd' || driveClass === 'hdd' ? driveClass.toUpperCase() : driveClass;
}

/** A duration as `MM:SS`, or `H:MM:SS` once it passes an hour. */
export function formatDuration(seconds: number): string {
  const whole = Math.floor(seconds);
  const hours = Math.floor(whole / 3600);
  const minutesAndSeconds = [Math.floor((whole % 3600) / 60), whole % 60].map((part) =>
    part.toString().padStart(2, '0'),
  );
  return (hours > 0 ? [hours, ...minutesAndSeconds] : minutesAndSeconds).join(':');
}

/**
 * A count with its thousands apart.
 *
 * In the language of the interface and not of the machine: `1.284` beside
 * `3.40 GiB` would make one dot mean two things.
 */
export function formatCount(count: number): string {
  return count.toLocaleString('en-US');
}

/**
 * A fraction from 0 to 1 as a whole percentage, rounded down: a hundred says
 * that the work is over, and not that it nearly is.
 */
export function percentage(fraction: number): number {
  return Math.floor(fraction * 100);
}
