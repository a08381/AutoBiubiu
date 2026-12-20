import type { DurationHistoryRecord, Timestamp } from './types';

export type TrendRange = 'day' | 'week';

export interface DurationTrendBucket {
  key: string;
  label: string;
  membershipSeconds: number;
  accelerationSeconds: number;
  accelerationComplete: boolean;
}

const shanghaiDate = new Intl.DateTimeFormat('en-CA', {
  timeZone: 'Asia/Shanghai',
  year: 'numeric',
  month: '2-digit',
  day: '2-digit',
});

function dayNumber(dateKey: string): number {
  const year = Number(dateKey.slice(0, 4));
  const month = Number(dateKey.slice(5, 7));
  const day = Number(dateKey.slice(8, 10));
  return Math.floor(Date.UTC(year, month - 1, day) / 86_400_000);
}

function dateKey(day: number): string {
  return new Date(day * 86_400_000).toISOString().slice(0, 10);
}

function shanghaiDayNumber(time: Timestamp): number | undefined {
  const timestamp = new Date(time).getTime();
  if (!Number.isFinite(timestamp)) return undefined;
  const parts = Object.fromEntries(shanghaiDate.formatToParts(timestamp).map((part) => [part.type, part.value]));
  return dayNumber(`${parts.year}-${parts.month}-${parts.day}`);
}

function weekStart(day: number): number {
  return day - ((new Date(day * 86_400_000).getUTCDay() + 6) % 7);
}

export function buildDurationTrend(
  history: DurationHistoryRecord[],
  range: TrendRange,
  now = Date.now(),
): DurationTrendBucket[] {
  const today = shanghaiDayNumber(now);
  if (today === undefined) return [];
  const currentWeek = weekStart(today);
  const firstDay = range === 'day' ? today - 13 : currentWeek - 11 * 7;
  const count = range === 'day' ? 14 : 12;
  const buckets = Array.from({ length: count }, (_, index) => {
    const start = range === 'day' ? firstDay + index : firstDay + index * 7;
    const key = dateKey(start);
    return {
      key,
      label: key.slice(5).replace('-', '/'),
      membershipSeconds: 0,
      accelerationSeconds: 0,
      accelerationComplete: true,
    };
  });
  const indices = new Map(buckets.map((bucket, index) => [bucket.key, index]));

  for (const record of history) {
    const day = shanghaiDayNumber(record.time);
    if (day === undefined) continue;
    const key = dateKey(range === 'day' ? day : weekStart(day));
    const bucket = buckets[indices.get(key) ?? -1];
    if (!bucket) continue;
    bucket.membershipSeconds += Number.isFinite(record.membershipSeconds) ? Math.max(0, record.membershipSeconds) : 0;
    if (record.accelerationSeconds === null) {
      bucket.accelerationComplete = false;
      continue;
    }
    bucket.accelerationSeconds += Number.isFinite(record.accelerationSeconds) ? Math.max(0, record.accelerationSeconds) : 0;
  }
  return buckets;
}

export function formatTrendDuration(seconds: number): string {
  const totalMinutes = Math.floor(Math.max(0, seconds) / 60);
  const days = Math.floor(totalMinutes / 1440);
  const hours = Math.floor((totalMinutes % 1440) / 60);
  const minutes = totalMinutes % 60;
  if (days) return `${days} 天 ${hours} 小时${minutes ? ` ${minutes} 分钟` : ''}`;
  if (hours) return `${hours} 小时 ${minutes} 分钟`;
  return `${minutes} 分钟`;
}
