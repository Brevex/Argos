const BYTE_UNITS = ['B', 'KiB', 'MiB', 'GiB', 'TiB', 'PiB'];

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

export function formatDriveClass(driveClass: string): string {
  return driveClass === 'ssd' || driveClass === 'hdd' ? driveClass.toUpperCase() : driveClass;
}

export function formatDuration(seconds: number): string {
  const whole = Math.floor(seconds);
  const hours = Math.floor(whole / 3600);
  const minutesAndSeconds = [Math.floor((whole % 3600) / 60), whole % 60].map((part) =>
    part.toString().padStart(2, '0'),
  );
  return (hours > 0 ? [hours, ...minutesAndSeconds] : minutesAndSeconds).join(':');
}

export function formatCount(count: number): string {
  return count.toLocaleString('en-US');
}

export function percentage(fraction: number): number {
  return Math.floor(fraction * 100);
}
