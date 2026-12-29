<script lang="ts">
  import { buildDurationTrend, formatTrendDuration, type TrendRange } from './durationTrend';
  import type { DurationHistoryRecord } from './types';

  let { history = [], now }: { history?: DurationHistoryRecord[]; now: number } = $props();
  let range = $state<TrendRange>('day');
  const shanghaiDay = $derived(Math.floor((now + 8 * 3600000) / 86400000));
  const buckets = $derived(buildDurationTrend(history, range, shanghaiDay * 86400000));
  const membershipTotal = $derived(buckets.reduce((total, bucket) => total + bucket.membershipSeconds, 0));
  const accelerationTotal = $derived(buckets.reduce((total, bucket) => total + bucket.accelerationSeconds, 0));
  const accelerationComplete = $derived(buckets.every((bucket) => bucket.accelerationComplete));
  const accelerationLabel = $derived(recordedDuration(accelerationTotal, accelerationComplete));

  function recordedDuration(seconds: number, complete: boolean): string {
    if (!seconds && !complete) return '未记录';
    if (seconds > 0 && seconds < 1) return '不足 1 秒';
    return seconds > 0 && seconds < 60 ? Math.floor(seconds) + ' 秒' : formatTrendDuration(seconds);
  }

  function chartMax(key: 'membershipSeconds' | 'accelerationSeconds'): number {
    return Math.max(3600, ...buckets.map((bucket) => bucket[key]));
  }
</script>

<section class="trend-page page-enter" aria-label="时长趋势">
  <div class="trend-toolbar">
    <div><strong>{range === 'day' ? '最近 14 天' : '最近 12 周'}</strong><span>北京时间 · 统计正常结束、主动停止和异常中断时已核验的进度</span></div>
    <div class="theme-options" aria-label="趋势时间范围">
      <button type="button" class:active={range === 'day'} aria-pressed={range === 'day'} onclick={() => { range = 'day'; }}>按天</button>
      <button type="button" class:active={range === 'week'} aria-pressed={range === 'week'} onclick={() => { range = 'week'; }}>按周</button>
    </div>
  </div>
  <div class="trend-summary">
    <article><span>会员获得</span><strong>{formatTrendDuration(membershipTotal)}</strong><small>{range === 'day' ? '近 14 天' : '近 12 周'}</small></article>
    <article><span>加速累计</span><strong>{accelerationLabel}</strong>
      <small>{accelerationComplete ? range === 'day' ? '近 14 天' : '近 12 周' : '记录不完整，仅汇总已记录时长'}</small></article>
  </div>
  <div class="trend-charts">
    {#each [
      { key: 'membershipSeconds' as const, title: '会员时长', description: '按会员到期时间增量统计，历史缺口按已发放的会员奖品补记并去重。', color: 'membership', max: chartMax('membershipSeconds') },
      { key: 'accelerationSeconds' as const, title: '加速时长', description: '累计本工具核验到的有效加速时间。', color: 'acceleration', max: chartMax('accelerationSeconds') },
    ] as chart}
      <article class="trend-card">
        <header><div><h2>{chart.title}</h2><p>{chart.description}</p></div><strong>{chart.key === 'membershipSeconds' ? formatTrendDuration(membershipTotal) : accelerationLabel}</strong></header>
        <div class="trend-plot">
          <div class="trend-scale"><span>{formatTrendDuration(chart.max)}</span><span>0</span></div>
          <svg width="100%" height="150" role="img"
            aria-label="{chart.title}趋势，{range === 'day' ? '最近 14 天' : '最近 12 周'}">
            <line x1="0" y1="20" x2="100%" y2="20" class="trend-gridline" />
            <line x1="0" y1="82" x2="100%" y2="82" class="trend-gridline" />
            <line x1="0" y1="144" x2="100%" y2="144" class="trend-baseline" />
            {#each buckets as bucket, index}
              {@const value = bucket[chart.key]}
              {@const complete = chart.key !== 'accelerationSeconds' || bucket.accelerationComplete}
              {@const step = 100 / buckets.length}
              {@const x = (index + 0.2) * step}
              {@const barHeight = value ? Math.max(2, value / chart.max * 118) : 0}
              {@const label = bucket.key + ' · ' + recordedDuration(value, complete) + (complete ? '' : '（记录不完整）')}
              <rect class="trend-bar {chart.color}" x="{x}%" y={144 - barHeight} width="{0.6 * step}%" height={barHeight} rx="3">
                <title>{label}</title>
              </rect>
              {#if !complete}
                <line x1="{x}%" x2="{x + 0.6 * step}%" y1="148" y2="148" stroke="var(--warning)" stroke-width="3"><title>{label}</title></line>
              {/if}
            {/each}
          </svg>
          <div class="trend-labels" class:trend-labels-weekly={range === 'week'}>
            {#each buckets as bucket, index}
              <span class:trend-label-hidden={range === 'day' && index % 2 !== 0}>{bucket.label}</span>
            {/each}
          </div>
        </div>
      </article>
    {/each}
  </div>
  {#if !history.length}
    <p class="trend-empty">任务结束或中断后，这里会显示已核验的会员和加速时长。</p>
  {:else if !accelerationComplete}
    <p class="trend-empty">加速图下方的短横线标出旧记录缺失的时段，柱高只计已记录的加速时长。</p>
  {/if}
</section>
