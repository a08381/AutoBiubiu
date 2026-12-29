<script lang="ts">
  import { duration, formatTime } from './format';
  import Icon from './Icon.svelte';
  import { PC_PLATFORM_ID, type DispatchRequest, type MutationRequest, type Snapshot } from './types';

  interface Props {
    snapshot: Pick<Snapshot, 'connection' | 'anniversary' | 'run' | 'shutdownAt' | 'plan'> | null;
    now: number;
    locked: boolean;
    busyAction: DispatchRequest['action'] | null;
    runBusy: boolean;
    stopDisabled: boolean;
    onaction: (request: MutationRequest) => Promise<boolean>;
    onstop: () => void;
  }

  let { snapshot, now, locked, busyAction, runBusy, stopDisabled, onaction, onstop }: Props = $props();
  let voice = $state('');
  let championGameId = $state<number | null>(null);
  let draw = $state(true);
  let confirmation = $state<HTMLDialogElement>();

  const run = $derived(snapshot?.run);
  const signedIn = $derived(snapshot?.connection.connected && snapshot.connection.loggedIn);
  const progress = $derived(signedIn ? snapshot?.anniversary : null);
  const refreshing = $derived(busyAction === 'anniversary-refresh');
  const blocked = $derived(locked || !signedIn || Boolean(run?.pending || run?.ownedGameId));
  const open = $derived(progress?.winter.status === 1 && now >= progress.winter.startTime && now <= progress.winter.endTime);
  const remaining = $derived(Math.ceil(((progress?.countdownTargetTime ?? now) - now) / 1000));
  const todo = $derived(new Set(progress?.tasks.filter(task => task.status === 'TODO').map(task => task.taskCode)));
  const feedback = $derived(todo.has('anniversaryVoice') ? voice.trim() : '');
  const champion = $derived(todo.has('championLine') ? progress?.championGames.find(game => game.gameId === championGameId) : undefined);
  const accelerated = $derived(progress?.tasks.some(task => task.taskCode === 'winterFreeGame' && task.status === 'DONE'));
  const canAccelerate = $derived(todo.has('winterFreeGame') && Boolean(progress?.winterGame));
  const mappedPc = $derived(snapshot?.plan.groups.some(group => group.platformId === PC_PLATFORM_ID));
  const winterClaim = $derived(progress?.winter.tasks.some(task => {
    if (task.taskId == null || task.taskId === '') return false;
    if (task.type === 12) return task.status === 1 || task.status === 2;
    return task.type === 14 && (task.status === 2 || (task.status === 1 && (accelerated || canAccelerate || mappedPc)));
  }));
  const canDraw = $derived(open && Boolean(progress?.winter.lotteryTicket || winterClaim));
  const shuttingDown = $derived((snapshot?.shutdownAt ?? 0) > now);
  const canStart = $derived(open && !blocked && !shuttingDown && Boolean(feedback || champion || (canDraw && draw) || winterClaim
    || todo.has('growthStory') || todo.has('yearReview') || canAccelerate));

  function resetOptions(): void {
    voice = '';
    championGameId = null;
    draw = true;
  }

  $effect(() => {
    if (!signedIn || busyAction === 'connect') {
      confirmation?.close();
      resetOptions();
    }
  });

  async function start(): Promise<void> {
    confirmation?.close();
    const accepted = await onaction({ action: 'anniversary-start', payload: {
      draw: canDraw && draw,
      ...(feedback && { voice: feedback }),
      ...(champion && { championGameId: champion.gameId }),
    } });
    if (accepted) resetOptions();
  }
</script>

<section class="records-page page-enter anniversary" aria-labelledby="page-title">
  <div class="records-toolbar">
    <div class="drop-calendar">
      <strong>掉宝日</strong>
      {#each progress?.rounds ?? [] as round}
        {@const date = formatTime(round.dropDate, 'date')}
        <span>{date}
          {#if date === formatTime(now, 'date')}<span class="tag good">今天</span>
          {:else if round.status === 'WAIT' && round.dropDate > now}<span class="tag">未开始</span>{/if}
        </span>
      {/each}
    </div>
    <button type="button" class="secondary" disabled={blocked} onclick={() => onaction({ action: 'anniversary-refresh', payload: {} })}>
      <Icon name="refresh" size={15} />{refreshing ? '正在刷新…' : '刷新周年庆'}
    </button>
  </div>
  <div class="records-content">
    {#if progress}
      <dl class="plan-summary drop-summary">
        <div><dt>每轮可得</dt><dd>{progress.shareCount} <small>/ 3 份</small></dd></div>
        <div><dt>{progress.pendingCount ? '待开启 · 前往客户端' : '待开启'}</dt><dd>{progress.pendingCount} <small>份</small></dd></div>
        <div><dt>全服会员奖池</dt><dd>{progress.poolValue.toLocaleString('zh-CN')} <small>天</small></dd></div>
        {#if remaining > 0}
          <div><dt>距下轮掉宝</dt><dd>{Math.floor(remaining / 86400)} <small>天</small>
            {String(Math.floor(remaining / 3600) % 24).padStart(2, '0')}:{duration(remaining % 3600)}</dd></div>
        {/if}
      </dl>
      <div class="anniversary-columns">
        <section aria-label="掉宝任务">
          <div class="section-heading"><h2>掉宝任务</h2><span class="muted">已完成 {progress.tasks.filter(task => task.status === 'DONE').length} / {progress.tasks.length}</span></div>
          {#each progress.tasks as task (task.taskCode)}
            <div class="anniversary-task">
              <div>{task.name}</div>
              <span class="muted" title="为全服奖池贡献的会员天数">+{task.contributionDays} 天</span>
              <span class="tag" class:good={task.status === 'DONE'}>{task.status === 'DONE' ? '已完成' : task.taskCode === 'anniversaryPay' ? '手动购买' : '待完成'}</span>
            </div>
          {/each}
          {#if open && todo.has('winterFreeGame')}
            <p class="muted">{progress.winterGame ? '本轮加速游戏 · ' + progress.winterGame.gameName : '暂无匹配的冬促限免游戏'}</p>
          {:else if accelerated}
            <p class="muted">今日冬促加速已完成，本轮跳过加速。</p>
          {/if}
        </section>
        <section aria-label="冬促与本轮选项">
          <div class="section-heading"><h2>冬促心愿</h2><span class="muted">剩余 {progress.winter.lotteryTicket} 次抽奖</span></div>
          <p class="muted">{formatTime(progress.winter.startTime, 'date')} 至 {formatTime(progress.winter.endTime, 'date')}</p>
          {#each progress.winter.tasks as task}
            <div class="anniversary-task">
              <div>{task.title}{#if task.subTitle}<p class="muted">{task.subTitle}</p>{/if}</div>
              <span class="tag" class:good={task.status === 3}>{task.status === 3 ? '已领取' : task.type === 8 ? '手动邀请' : task.status === 2 ? '可领取' : '待完成'}</span>
            </div>
          {/each}
          <label class="click-tasks"><input type="checkbox" checked={canDraw && draw} disabled={blocked || !canDraw}
            onchange={(event) => { draw = event.currentTarget.checked; }} />用完全部可用抽奖次数</label>
          {#if open && !canDraw}
            <p class="muted">暂无抽奖次数，本轮也没有可领取次数的任务。</p>
          {/if}
          {#if todo.has('anniversaryVoice')}
            <label class="field" for="anniversary-voice">周年心声 · 选填，最多 50 字</label>
            <input id="anniversary-voice" class="full" bind:value={voice} maxlength="50" placeholder="写下希望 biubiu 改进的地方，留空跳过" disabled={blocked || !open} />
          {/if}
          {#if todo.has('championLine')}
            <label class="field" for="champion-game">冠军专线免费体验抽签</label>
            <select id="champion-game" class="full" bind:value={championGameId} disabled={blocked || !open || !progress.championGames.length}>
              <option value={null}>{progress.championGames.length ? '本轮不申请' : '暂无可申请的游戏'}</option>
              {#each progress.championGames as game (game.gameId)}<option value={game.gameId}>{game.gameName}</option>{/each}
            </select>
          {/if}
        </section>
      </div>
    {:else}
      <div class="empty-state detail-empty"><span class="empty-icon"><Icon name="game" size={32} /></span>
        <h3>{!snapshot?.connection.connected ? '连接客户端后查看周年庆' : !signedIn ? '请先登录 biubiu，再连接客户端' : refreshing ? '正在读取周年庆进度…' : '点击“刷新周年庆”读取账号进度'}</h3>
      </div>
    {/if}
  </div>
  {#if progress || runBusy || run?.ownedGameId}
    <div class="records-toolbar anniversary-actions">
      <p role="status">{#if runBusy && !run?.anniversary}常规活动正在运行
        {:else if refreshing}正在读取周年庆进度…
        {:else if shuttingDown}请先取消自动关机，再启动任务。
        {:else if progress && !open}活动尚未开放或已结束，请刷新周年庆进度。
        {:else if run?.anniversary && run.message && run.status !== 'error'}{run.message}
        {:else if canStart}完成免费任务，领取冬促签到和加速奖励。
        {:else if !blocked}当前没有可执行的任务。{/if}
        {#if runBusy && run?.anniversary && run.group} · {run.group.gameName} {duration(run.elapsed)} / {duration(run.group.seconds)}{/if}
      </p>
      {#if runBusy}
        <button type="button" class="danger" disabled={stopDisabled} onclick={onstop}><Icon name="stop" size={15} />{run?.status === 'stopping' ? '正在停止…' : '停止任务'}</button>
      {:else if run?.ownedGameId}
        <button type="button" class="secondary" disabled={locked} onclick={() => onaction({ action: 'stop-owned', payload: {} })}>停止遗留加速</button>
      {:else}
        <button type="button" class="primary" disabled={!canStart} onclick={() => feedback || champion ? confirmation?.showModal() : start()}>
          <Icon name="play" size={16} />{busyAction === 'anniversary-start' ? '正在启动…' : '一键完成免费任务'}
        </button>
      {/if}
    </div>
  {/if}
</section>

<dialog bind:this={confirmation} aria-labelledby="anniversary-confirm-title">
  <button type="button" class="dialog-close" aria-label="关闭周年庆提交确认" onclick={() => confirmation?.close()}>×</button>
  <h2 id="anniversary-confirm-title">确认向 biubiu 提交</h2>
  <dl class="pending-details">
    {#if feedback}<div><dt>周年心声</dt><dd>{feedback}</dd></div>{/if}
    {#if champion}<div><dt>专线抽签</dt><dd>{champion.gameName} · 免费体验申请</dd></div>{/if}
  </dl>
  <button type="button" class="primary full" disabled={!canStart} onclick={start}>确认提交并开始任务</button>
</dialog>
