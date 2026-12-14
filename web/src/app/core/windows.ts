import { Window } from './models';

/** "22:00" to minutes. As an end, "00:00" means midnight at the end of the day. */
function minutes(time: string): number {
  const [h, m] = time.split(':').map(Number);
  return h * 60 + m;
}

export function clock(min: number): string {
  const m = min % 1440;
  return `${String(Math.floor(m / 60)).padStart(2, '0')}:${String(m % 60).padStart(2, '0')}`;
}

/** The server stores one day per window, so a window past midnight becomes two. */
export function toWindows(weekday: number, from: string, to: string): Window[] {
  const start = minutes(from);
  const end = minutes(to) || 1440;
  if (start < end) return [{ weekday, start_min: start, end_min: end }];
  if (start === end) return [];
  return [
    { weekday, start_min: start, end_min: 1440 },
    { weekday: (weekday + 1) % 7, start_min: 0, end_min: end },
  ];
}
