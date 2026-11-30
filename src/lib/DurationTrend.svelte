<script lang="ts">
  import { buildDurationTrend, formatTrendDuration, type TrendRange } from './durationTrend';
  import type { DurationHistoryRecord } from './types';

  let { history = [] }: { history?: DurationHistoryRecord[] } = $props();
  let range = $state<TrendRange>('day');
  const buckets = $derived(buildDurationTrend(history, range));
  const membershipTotal = $derived(buckets.reduce((total, bucket) => total + bucket.membershipSeconds, 0));
  const accelerationTotal = $derived(buckets.reduce((total, bucket) => total + bucket.accelerationSeconds, 0));
  const accelerationComplete = $derived(buckets.every((bucket) => bucket.accelerationComplete));

  function chartMax(key: 'membershipSeconds' | 'accelerationSeconds'): number {
    return Math.max(3600, ...buckets.map((bucket) => bucket[key]));
  }
</script>

<section class="trend-page page-enter" aria-label="时长趋势">
  <div class="trend-toolbar">
    <div><strong>{range === 'day' ? '最近 14 天' : '最近 12 周'}</strong><span>北京时间 · 仅统计已完成轮次</span></div>
    <div class="theme-options" aria-label="趋势时间范围">
      <button type="button" class:active={range === 'day'} aria-pressed={range === 'day'} onclick={() => { range = 'day'; }}>按天</button>
      <button type="button" class:active={range === 'week'} aria-pressed={range === 'week'} onclick={() => { range = 'week'; }}>按周</button>
    </div>
  </div>
  <div class="trend-summary">
    <article><span>会员获得</span><strong>{formatTrendDuration(membershipTotal)}</strong><small>{range === 'day' ? '近 14 天' : '近 12 周'}</small></article>
    <article><span>加速累计</span><strong>{accelerationComplete ? formatTrendDuration(accelerationTotal) : '部分不可用'}</strong>
      <small>{accelerationComplete ? range === 'day' ? '近 14 天' : '近 12 周' : '旧日志未保存有效加速时长'}</small></article>
  </div>
  <div class="trend-charts">
    {#each [
      { key: 'membershipSeconds' as const, title: '会员时长', description: '根据客户端确认的会员到期时间增量统计。', color: 'membership', max: chartMax('membershipSeconds') },
      { key: 'accelerationSeconds' as const, title: '加速时长', description: '累计本工具核验到的有效加速时间。', color: 'acceleration', max: chartMax('accelerationSeconds') },
    ] as chart}
      <article class="trend-card">
        <header><div><h2>{chart.title}</h2><p>{chart.description}</p></div><strong>{formatTrendDuration(chart.key === 'membershipSeconds' ? membershipTotal : accelerationTotal)}</strong></header>
        <div class="trend-plot">
          <div class="trend-scale"><span>{formatTrendDuration(chart.max)}</span><span>0</span></div>
          <svg viewBox="0 0 640 180" preserveAspectRatio="none" role="img"
            aria-label="{chart.title}趋势，{range === 'day' ? '最近 14 天' : '最近 12 周'}">
            <line x1="34" y1="20" x2="630" y2="20" class="trend-gridline" />
            <line x1="34" y1="82" x2="630" y2="82" class="trend-gridline" />
            <line x1="34" y1="144" x2="630" y2="144" class="trend-baseline" />
            {#each buckets as bucket, index}
              {@const value = bucket[chart.key]}
              {@const complete = chart.key !== 'accelerationSeconds' || bucket.accelerationComplete}
              {@const width = Math.min(26, 520 / buckets.length)}
              {@const x = 52 + index * (560 / buckets.length)}
              {@const barHeight = complete && value ? Math.max(2, value / chart.max * 118) : 0}
              <rect class="trend-bar {chart.color}" x={x} y={144 - barHeight} width={width} height={barHeight} rx="3">
                <title>{bucket.key} · {complete ? formatTrendDuration(value) : '旧日志未保存有效加速时长'}</title>
              </rect>
            {/each}
          </svg>
        </div>
        <div class="trend-labels" class:trend-labels-weekly={range === 'week'}>
          {#each buckets as bucket, index}
            <span class:trend-label-hidden={range === 'day' && index % 2 !== 0}>{bucket.label}</span>
          {/each}
        </div>
      </article>
    {/each}
  </div>
  {#if !history.length}
    <p class="trend-empty">完成一轮任务后，这里会开始记录会员获得时长和有效加速时长。</p>
  {:else if history.some((record) => record.accelerationSeconds === null)}
    <p class="trend-empty">旧日志可恢复会员时长，但没有每轮有效加速秒数；加速趋势仅显示有记录的时段。</p>
  {/if}
</section>
