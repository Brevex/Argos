/**
 * How figures are written, and nothing else. No value computed here has a part
 * in what is recovered or how it is ranked (`A-SHELL-NO-DOMAIN`).
 */

const UNITS = ['B', 'KiB', 'MiB', 'GiB', 'TiB', 'PiB'];

/** A byte count, in the largest unit that leaves it under 1024. */
export function bytes(count: number): string {
  let value = count;
  let unit = 0;
  while (value >= 1024 && unit < UNITS.length - 1) {
    value /= 1024;
    unit += 1;
  }
  const digits = unit === 0 || value >= 100 ? 0 : value >= 10 ? 1 : 2;
  return `${value.toFixed(digits)} ${UNITS[unit]}`;
}

/** The class of a drive, the way people write it. */
export function kind(name: string): string {
  return name === 'ssd' || name === 'hdd' ? name.toUpperCase() : name;
}

/** A duration as `MM:SS`, or `H:MM:SS` once it passes an hour. */
export function duration(seconds: number): string {
  const whole = Math.floor(seconds);
  const hours = Math.floor(whole / 3600);
  const rest = [Math.floor((whole % 3600) / 60), whole % 60].map((part) =>
    part.toString().padStart(2, '0'),
  );
  return (hours > 0 ? [hours, ...rest] : rest).join(':');
}

/**
 * A count with its thousands apart.
 *
 * In the language of the interface and not of the machine: `1.284` beside
 * `3.40 GiB` would make one dot mean two things.
 */
export function count(value: number): string {
  return value.toLocaleString('en-US');
}

/**
 * A fraction from 0 to 1 as a whole percentage, rounded down: a hundred says
 * that the work is over, and not that it nearly is.
 */
export function percentage(fraction: number): number {
  return Math.floor(fraction * 100);
}
