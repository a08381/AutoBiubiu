import { beforeEach, describe, expect, it, vi } from 'vitest';

const desktop = vi.hoisted(() => ({ invoke: vi.fn(), isTauri: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => desktop);
import { checkUpdate, detectClientInstallations, dispatch, getState, openDataDir, openExternal, openLatestRelease, pickClientDirectory, requestExit } from '../src/lib/ipc';
import {
  canConfigure,
  duration,
  errorMessage,
  formatMembershipTime,
  isoTime,
  mappingDescription,
  matchesPlatform,
  platformLabel,
  prettyJson,
  taskKey,
  taskPlatformId,
  taskStatus,
  validateActivityUrl,
} from '../src/lib/format';
import type { Activity, ActivityTask, AnniversaryProgress, GameMapping, RunState } from '../src/lib/types';
import { filterActivities, focusedActivity } from '../src/lib/workspace';
import { buildDurationTrend, formatTrendDuration } from '../src/lib/durationTrend';
import { render } from 'svelte/server';
import MembershipInfo from '../src/lib/MembershipInfo.svelte';
import ClientSettingsPanel from '../src/lib/ClientSettingsPanel.svelte';
import UpdateBanner from '../src/lib/UpdateBanner.svelte';
import TitleBar from '../src/lib/TitleBar.svelte';
import Anniversary from '../src/lib/Anniversary.svelte';
import DurationTrend from '../src/lib/DurationTrend.svelte';
import RecordList from '../src/lib/RecordList.svelte';

describe('周年庆任务', () => {
  const now = Date.UTC(2026, 11, 17, 4);
  const progress: AnniversaryProgress = {
    tasks: [
      { taskCode: 'winterSaleBuy', name: '完成 1 次冬促抽奖', contributionDays: 1, status: 'DONE' },
      { taskCode: 'growthStory', name: '查看周年庆纪念勋章', contributionDays: 2, status: 'TODO' },
      { taskCode: 'anniversaryVoice', name: '种下一份周年心声', contributionDays: 3, status: 'TODO' },
      { taskCode: 'championLine', name: '冠军专线', contributionDays: 3, status: 'TODO' },
      { taskCode: 'anniversaryPay', name: '购买活动商品', contributionDays: 5, status: 'TODO' },
    ],
    rounds: [{ dropDate: Date.UTC(2026, 11, 18, 16), status: 'WAIT' }],
    countdownTargetTime: Date.UTC(2026, 11, 18, 16), shareCount: 3, pendingCount: 0, poolValue: 123456,
    championGames: [{ gameId: 12, gameName: '测试游戏' }], winterGame: null,
    winter: { startTime: now, endTime: now + 86400000, status: 1, lotteryTicket: 2,
      tasks: [{ title: '签到', subTitle: '每天 1 次', type: 12, status: 3 }] },
  };
  const run: RunState = { status: 'idle', logs: [], results: [], pending: null, elapsed: 0, group: null };
  const snapshot = { connection: { connected: true, loggedIn: true }, anniversary: progress, run, shutdownAt: null, plan: { groups: [], skipped: [], totalSeconds: 0 } };
  const props = { snapshot, now, locked: false, busyAction: null, runBusy: false, stopDisabled: true,
    onaction: async () => true, onstop: () => {} };

  it('显示北京时间掉宝日，今日抽奖任务完成后仍可用完次数，心声和专线默认跳过', () => {
    const { body } = render(Anniversary, { props });
    expect(body).toContain('2026/12/19');
    expect(body).toContain('123,456');
    expect(body).toContain('剩余 2 次抽奖');
    expect(body).not.toMatch(/type="checkbox"[^>]*disabled/);
    expect(body).toMatch(/type="checkbox"[^>]*checked/);
    expect(body).toContain('用完全部可用抽奖次数');
    expect(body).toMatch(/id="anniversary-voice"[^>]*maxlength="50"/);
    expect(body).toContain('本轮不申请');
    expect(body).toContain('手动购买');
    expect(body).toMatch(/<button[^>]*class="primary"(?![^>]*disabled)[^>]*>/);
  });

  it('待核对时禁止再次执行，断开后隐藏账号进度并保留停止入口', () => {
    const countdown = { ...snapshot, shutdownAt: now + 1000 };
    const waiting = render(Anniversary, { props: { ...props, snapshot: countdown } }).body;
    expect(waiting).toMatch(/class="primary"[^>]*disabled/);
    expect(waiting).toContain('请先取消自动关机');
    const expired = render(Anniversary, { props: { ...props, snapshot: countdown, now: now + 1000 } }).body;
    expect(expired).toMatch(/<button[^>]*class="primary"(?![^>]*disabled)[^>]*>/);
    const pending = { ...run, pending: { kind: 'anniversary', taskId: 'growthStory' } };
    const blocked = render(Anniversary, { props: { ...props, snapshot: { ...snapshot, run: pending } } }).body;
    expect(blocked).toMatch(/class="primary"[^>]*disabled/);
    const disconnected = render(Anniversary, { props: { ...props, runBusy: true, stopDisabled: false,
      snapshot: { ...snapshot, connection: { connected: false, loggedIn: false } } } }).body;
    expect(disconnected).not.toContain('123,456');
    expect(disconnected).toContain('停止任务');
  });

  it('没有可加速游戏、有效任务编号或可用抽奖次数时，跳过无法执行的项目', () => {
    const acceleration = { taskCode: 'winterFreeGame', name: '冬促加速', contributionDays: 1, status: 'TODO' };
    const daily = { title: '每日加速', subTitle: '', type: 14, status: 1, taskId: '007' };
    const drawTask = { taskCode: 'winterSaleBuy', name: '冬促抽奖', contributionDays: 1, status: 'TODO' };
    const activity = { ...progress, tasks: [acceleration, drawTask],
      winter: { ...progress.winter, lotteryTicket: 0, tasks: [daily, { title: '签到', subTitle: '', type: 12, status: 1 }] } };
    const view = (anniversary: AnniversaryProgress, clock = now) => render(Anniversary, {
      props: { ...props, now: clock, snapshot: { ...snapshot, anniversary } },
    }).body;
    const empty = view(activity);
    expect(empty).toContain('暂无抽奖次数');
    expect(empty).toMatch(/type="checkbox"[^>]*disabled/);
    expect(empty).toMatch(/class="primary"[^>]*disabled/);

    const mapped = (platformId: number) => render(Anniversary, { props: { ...props, snapshot: {
      ...snapshot, anniversary: activity, plan: { ...snapshot.plan, groups: [
        { id: 'pc', gameName: '测试游戏', gameId: 42, platformId, tasks: [], seconds: 300 },
      ] },
    } } }).body;
    expect(mapped(6)).toMatch(/class="primary"(?![^>]*disabled)[^>]*>/);
    expect(mapped(6)).not.toMatch(/type="checkbox"[^>]*disabled/);
    expect(mapped(7)).toMatch(/class="primary"[^>]*disabled/);

    const available = { ...activity, winter: { ...activity.winter, tasks: [{ ...daily, status: 2 }] } };
    expect(view(available)).toMatch(/class="primary"(?![^>]*disabled)[^>]*>/);
    expect(view(available)).not.toMatch(/type="checkbox"[^>]*disabled/);
    expect(view(available)).toMatch(/type="checkbox"[^>]*checked/);
    const tickets = { ...activity, tasks: [drawTask], winter: { ...activity.winter, lotteryTicket: 2, tasks: [] } };
    expect(view(tickets)).toMatch(/type="checkbox"[^>]*checked/);
    expect(view(tickets)).toMatch(/class="primary"(?![^>]*disabled)[^>]*>/);
    expect(view(available, activity.winter.endTime + 1)).toMatch(/class="primary"[^>]*disabled/);
    expect(view({ ...activity, tasks: [{ ...acceleration, status: 'DONE' }] })).toMatch(/class="primary"(?![^>]*disabled)[^>]*>/);
  });
});

describe('标题栏和更新横幅', () => {
  it('关闭按钮提示与应用设置一致', () => {
    const view = (exitOnClose: boolean) => render(TitleBar, { props: { exitOnClose, onerror: vi.fn() } }).body;
    expect(view(true)).toContain('aria-label="退出应用" title="退出应用"');
    expect(view(false)).toContain('aria-label="关闭到托盘" title="关闭到托盘 · 任务继续运行"');
  });

  it('显示新旧版本、下载入口和关闭按钮', () => {
    const { body } = render(UpdateBanner, { props: {
      update: { currentVersion: '0.3.2', latestVersion: '0.3.10' },
      onopen: async () => {}, onclose: () => {},
    } });
    expect(body).toContain('发现新版本 v0.3.10');
    expect(body).toContain('当前 v0.3.2');
    expect(body).toContain('查看更新');
    expect(body).toContain('暂时关闭更新提示');
    expect(body).toContain('role="status"');
  });
});

describe('客户端设置面板', () => {
  const props = { settings: { executablePath: 'C:\\Games\\biubiu\\biubiu.exe', debugPort: 9333 },
    locked: false, saving: false, onsave: async () => true };
  it('显示已保存路径、端口和自动识别入口', () => {
    const { body } = render(ClientSettingsPanel, { props });
    expect(body).toContain('C:\\Games\\biubiu\\biubiu.exe');
    expect(body).toContain('127.0.0.1:9333');
    expect(body).toContain('重新识别');
    expect(body).toContain('浏览目录');
    expect(body).toContain('保存客户端设置');
  });
  it('非法端口会显示错误且禁止保存', () => {
    const body = render(ClientSettingsPanel, { props: { ...props, settings: { ...props.settings, debugPort: 0 } } }).body;
    expect(body).toContain('aria-invalid="true"');
    expect(body).toContain('端口必须是 1–65535');
    expect(body).toMatch(/type="submit"[^>]*disabled/);
  });
  it('遗留加速或待核对记录时锁定设置并显示原因', () => {
    const body = render(ClientSettingsPanel, { props: { ...props, lockReason: '请先核对待确认记录并停止遗留加速' } }).body;
    expect(body).toContain('请先核对待确认记录并停止遗留加速');
    expect(body).toMatch(/id="client-path"[^>]*disabled/);
    expect(body).toMatch(/id="client-port"[^>]*disabled/);
  });
});

const membershipProps = {
  now: Date.now(),
  connected: true, loggedIn: true, locked: false, refreshing: false, onrefresh: () => {},
  membership: { expiresAt: Date.UTC(2099, 10, 12, 15, 59, 59), kind: 'full' as const, checkedAt: 1794268800000 },
};

describe('会员到期时间', () => {
  it('完整显示北京时间，保留具体日期和时分秒', () => {
    expect(formatMembershipTime(Date.UTC(2026, 10, 12, 15, 59, 59))).toBe('2026年11月12日 23:59:59');
    expect(formatMembershipTime(Date.UTC(2026, 10, 12, 16))).toBe('2026年11月13日 00:00:00');
    for (const value of [undefined, null, 0, -1, 1794499199, Number.NaN, Number.POSITIVE_INFINITY]) {
      expect(formatMembershipTime(value)).toBe('客户端未提供到期时间');
    }
  });

  it('渲染完整到期时间、时区和手动刷新入口', () => {
    const { body } = render(MembershipInfo, { props: membershipProps });
    expect(body).toContain('2099年11月12日 23:59:59');
    expect(body).toContain('北京时间');
    expect(body).toContain('datetime="2099-11-12T15:59:59.000Z"');
    expect(body).toContain('刷新会员到期时间');
  });

  it('断开连接或退出登录后隐藏上一个账号的到期时间', () => {
    const disconnected = render(MembershipInfo, { props: { ...membershipProps, connected: false } }).body;
    expect(disconnected).toContain('连接客户端后查看');
    expect(disconnected).not.toContain('2099年');
    const loggedOut = render(MembershipInfo, { props: { ...membershipProps, loggedIn: false } }).body;
    expect(loggedOut).toContain('请先登录 biubiu');
    expect(loggedOut).not.toContain('2099年');
  });

  it('明确区分未提供时间、试用会员和已经到期', () => {
    const missing = render(MembershipInfo, { props: { ...membershipProps, membership: undefined } }).body;
    expect(missing).toContain('客户端未提供到期时间');
    const trial = render(MembershipInfo, { props: { ...membershipProps,
      membership: { ...membershipProps.membership, kind: 'trial', expiresAt: Date.UTC(2001, 0, 1) } } }).body;
    expect(trial).toContain('试用会员到期');
    expect(trial).toContain('已到期');
    expect(trial).toContain('2001年01月01日 08:00:00');
  });
});

describe('奖励记录', () => {
  it('精简周年庆奖励只显示奖品、活动和时间，旧奖励保留详情和编号', () => {
    const reward = { activityName: 'biubiu 周年庆', prizeName: '纪念勋章', time: Date.UTC(2026, 11, 17, 4) };
    const simple = render(RecordList, { props: { kind: 'rewards', rewards: [reward] } }).body;
    expect(simple).toContain('纪念勋章');
    expect(simple).toContain('biubiu 周年庆');
    expect(simple).toContain('2026/12/17 12:00:00');
    expect(simple).not.toContain('查看返回详情');
    expect(simple).not.toContain('<pre>');

    const old = render(RecordList, { props: { kind: 'rewards', rewards: [
      { ...reward, inventoryDetailId: '001', detail: { award: '奖品详情' }, result: { award: '初始结果' } },
      { ...reward, detail: null, result: { award: '只有结果' } },
    ] } }).body;
    expect(old).toContain('奖品记录编号：001');
    expect(old).toContain('奖品详情');
    expect(old).not.toContain('初始结果');
    expect(old).toContain('只有结果');
  });
});

const activities: Activity[] = [
  { id: 'a', name: '周末加速福利', url: '', tasks: [task({ gameName: 'Counter-Strike 2' })] },
  { id: 'b', name: '限时抽奖活动', url: '', tasks: [task({ title: '完成每日签到' })] },
];

describe('桌面活动工作区', () => {
  it('按活动名、任务名和游戏名搜索，忽略空白与大小写', () => {
    expect(filterActivities(activities, '  counter-STRIKE ', new Set(), false)).toEqual([activities[0]]);
    expect(filterActivities(activities, '抽奖', new Set(), false)).toEqual([activities[1]]);
    expect(filterActivities(activities, '签到', new Set(), false)).toEqual([activities[1]]);
    expect(filterActivities(activities, '不存在', new Set(), false)).toEqual([]);
  });

  describe('时长趋势汇总', () => {
    const history = [
      { time: Date.UTC(2026, 0, 4, 17), membershipSeconds: 7200, accelerationSeconds: 600 },
      { time: Date.UTC(2026, 0, 11, 15), membershipSeconds: 3600, accelerationSeconds: 1200 },
    ];
    const now = Date.UTC(2026, 0, 11, 16);

    it('按北京时间归日并只汇总最近 14 天', () => {
      const trend = buildDurationTrend(history, 'day', now);
      expect(trend).toHaveLength(14);
      expect(trend.at(-8)).toMatchObject({ key: '2026-01-05', membershipSeconds: 7200, accelerationSeconds: 600 });
      expect(trend.at(-2)).toMatchObject({ key: '2026-01-11', membershipSeconds: 3600, accelerationSeconds: 1200 });
    });

    it('按周一分组并格式化天、小时和分钟', () => {
      const trend = buildDurationTrend(history, 'week', now);
      expect(trend).toHaveLength(12);
      expect(trend.at(-2)).toMatchObject({ key: '2026-01-05', membershipSeconds: 10800, accelerationSeconds: 1800 });
      expect(formatTrendDuration(90_000)).toBe('1 天 1 小时');
      expect(formatTrendDuration(91_800)).toBe('1 天 1 小时 30 分钟');
      expect(formatTrendDuration(5_400)).toBe('1 小时 30 分钟');
    });

    it('旧日志导入的加速时长保持不可用，而不是记成零', () => {
      const trend = buildDurationTrend([
        { time: Date.UTC(2026, 0, 4, 17), membershipSeconds: 7200, accelerationSeconds: null },
      ], 'day', now);
      expect(trend.at(-8)).toMatchObject({
        key: '2026-01-05',
        membershipSeconds: 7200,
        accelerationSeconds: 0,
        accelerationComplete: false,
      });
    });

    it('同一天和同一周的部分加速记录保留已核验秒数，图表标明缺口', () => {
      const time = now;
      const mixed = [
        { time, membershipSeconds: 3600, accelerationSeconds: null },
        { time, membershipSeconds: 0, accelerationSeconds: 750 },
      ];
      for (const range of ['day', 'week'] as const) {
        expect(buildDurationTrend(mixed, range, time).at(-1)).toMatchObject({
          accelerationSeconds: 750, accelerationComplete: false,
        });
      }
      const { body } = render(DurationTrend, { props: { history: mixed, now } });
      expect(body).toContain('主动停止和异常中断');
      expect(body).toContain('已发放的会员奖品');
      expect(body).toContain('<strong>12 分钟</strong>');
      expect(body).toMatch(/class="trend-bar acceleration"[^>]*height="[1-9][^"]*"[^>]*>\s*<title>[^<]*12 分钟（记录不完整）/);
    });

    it('仅有缺失记录时显示未记录，短于一分钟的已核验进度显示秒数', () => {
      const entry = { time: now, membershipSeconds: 3600, accelerationSeconds: null };
      const unknown = render(DurationTrend, { props: { history: [entry], now } }).body;
      expect(unknown.match(/<strong>未记录<\/strong>/g)).toHaveLength(2);
      const partial = render(DurationTrend, { props: { history: [entry, { ...entry, accelerationSeconds: 25.75 }], now } }).body;
      expect(partial).toContain('25 秒（记录不完整）');
    });
  });

  it('筛选已选活动不会修改已有勾选或原始活动数组', () => {
    const selected = new Set(['a', 'b']);
    expect(filterActivities(activities, '周末', selected, true)).toEqual([activities[0]]);
    expect([...selected]).toEqual(['a', 'b']);
    expect(filterActivities(activities, '', new Set(['b']), true)).toEqual([activities[1]]);
    expect(activities).toHaveLength(2);
  });

  it('刷新或筛选后聚焦项消失时回退首项，空列表没有详情', () => {
    expect(focusedActivity(activities, 'b')).toBe(activities[1]);
    expect(focusedActivity(activities, 'missing')).toBe(activities[0]);
    expect(focusedActivity(activities, null)).toBe(activities[0]);
    expect(focusedActivity([], 'a')).toBeUndefined();
  });
});

function task(overrides: Partial<ActivityTask> = {}): ActivityTask {
  return { id: 1, type: 7, platformId: 6, canConfigure: true, title: '加速《游戏》10分钟', ...overrides };
}

describe('前端格式化与输入校验', () => {
  it('将时长限制为非负整数并保持分钟补零', () => {
    expect(duration(0)).toBe('00:00');
    expect(duration(125.9)).toBe('02:05');
    expect(duration(-10)).toBe('00:00');
    expect(duration(Number.NaN)).toBe('00:00');
    expect(duration(Number.POSITIVE_INFINITY)).toBe('00:00');
  });

  it('只接受官方活动模板链接并保留活动编号', () => {
    const url = 'https://www.biubiu001.com/activity/activityTemplate?activityUuid=Aa_01-b';
    expect(validateActivityUrl(url)).toBe(url);
    for (const invalid of [
      'https://example.org/activity/activityTemplate?activityUuid=x',
      'https://user@www.biubiu001.com/activity/activityTemplate?activityUuid=x',
      'http://www.biubiu001.com/activity/activityTemplate?activityUuid=x',
      'https://www.biubiu001.com/activity/other?activityUuid=x',
      'https://www.biubiu001.com/activity/activityTemplate?activityUuid=a%2Fb',
      'https://www.biubiu001.com/activity/activityTemplate?activityUuid=',
      'not a url',
    ]) {
      expect(() => validateActivityUrl(invalid)).toThrow();
    }
  });

  it('按后台判定展示任务的配置入口', () => {
    expect(canConfigure(task({ title: '加速《Helios》10分钟' }))).toBe(true);
    expect(canConfigure(task({ title: '加速《GTA6》PS5 版', platformId: 8 }))).toBe(true);
    expect(canConfigure(task({ canConfigure: false }))).toBe(false);
    expect(canConfigure(task({ type: 11, canConfigure: undefined }))).toBe(false);
  });

  it('仅有后台移动端说明时也禁止配置，不显示已有映射', () => {
    const reason = '这是手机端加速任务，PC 客户端不计入';
    const mobile = task({ platformId: 6, canConfigure: false, reason });
    const mapping: GameMapping = { gameId: 42, gameName: '测试游戏', platformId: 6, seconds: 600 };
    expect(canConfigure(mobile)).toBe(false);
    expect(mappingDescription(mobile, mapping)).toBe(reason);
  });

  it('使用后台平台编号，缺失或未知平台时提示确认', () => {
    expect(taskPlatformId(task())).toBe(6);
    expect(taskPlatformId(task({ title: '加速《FPS 游戏》' }))).toBe(6);
    for (const [platformId, label] of [[6, 'PC'], [7, 'Switch'], [8, 'PlayStation'], [9, 'Xbox'], [10, 'Steam Deck']] as const) {
      expect(taskPlatformId(task({ platformId }))).toBe(platformId);
      expect(platformLabel(platformId)).toBe(label);
    }
    const cachedTask = task({ platformId: undefined });
    expect(taskPlatformId(cachedTask)).toBeUndefined();
    expect(mappingDescription(cachedTask)).toContain('平台待确认');
    expect(taskPlatformId(task({ platformId: 99 }))).toBeUndefined();
  });

  it('同名游戏只匹配任务平台，无平台的旧 PC 结果不用于主机', () => {
    const games = [
      { id: 1, name: 'GTA6', platformId: 6 }, { id: 2, name: 'GTA6', platformId: 8 },
      { id: 3, name: 'GTA6', platformId: 9 }, { id: 4, name: 'GTA6', platformId: undefined },
    ];
    const matches = (platformId?: 6 | 8 | 9) => games.filter((game) => matchesPlatform(game.platformId, platformId));
    expect(matches(6).map((game) => game.id)).toEqual([1, 4]);
    expect(matches(8).map((game) => game.id)).toEqual([2]);
    expect(matches(9).map((game) => game.id)).toEqual([3]);
    expect(matches()).toEqual([]);
  });

  it('显示同平台映射，提醒重新匹配主机的旧 PC 或异平台映射', () => {
    const mapped: GameMapping = { gameId: 7, gameName: '测试游戏', areaName: '一区', seconds: 900 };
    const psTask = task({ platformId: 8 });
    expect(mappingDescription(task(), mapped)).toBe('PC · 测试游戏 · 一区 · 15 分钟');
    expect(mappingDescription(psTask, { ...mapped, areaName: undefined, platformId: 8 })).toBe('PlayStation · 测试游戏 · 上次 / 默认区服 · 15 分钟');
    for (const stale of [mapped, { ...mapped, platformId: 6 }, { ...mapped, platformId: 9 }]) {
      const description = mappingDescription(psTask, stale);
      expect(description).toContain('PlayStation · 旧映射需重新匹配');
      expect(description).not.toContain(mapped.gameName);
    }
    expect(mappingDescription(task({ reason: '活动规则不支持' }))).toBe('PC · 活动规则不支持');
    expect(mappingDescription(task({ supported: false }))).toBe('PC · 待匹配游戏，请选择游戏、区服和时长');
    expect(mappingDescription(task({ type: 11, canConfigure: false, description: '请分享活动' }))).toBe('请分享活动');
  });

  it('保持任务编号类型，映射状态和错误详情可读', () => {
    expect(taskKey('activity-1', '001')).toBe('activity-1:001');
    expect(taskStatus(task({ status: 3 }))).toBe('已领取');
    expect(taskStatus(task({ status: 2 }))).toBe('可领取');
    expect(taskStatus(task({ supported: true }))).toBe('待加速');
    expect(taskStatus(task({ supported: false }))).toBe('其他条件');
    expect(errorMessage(new Error('连接失败'))).toBe('连接失败');
    expect(errorMessage({ message: '输入无效' })).toBe('输入无效');
    expect(errorMessage({ error: '后台错误' })).toBe('后台错误');
    expect(errorMessage({ code: 500 })).toBe('操作失败，请查看执行日志后重试。');
  });

  it('为日志和奖励提供稳定的 JSON 与时间值', () => {
    expect(isoTime('2026-11-08T00:00:00.000Z')).toBe('2026-11-08T00:00:00.000Z');
    expect(isoTime('不是时间')).toBeUndefined();
    expect(prettyJson({ award: '测试', count: 1 })).toBe('{\n  "award": "测试",\n  "count": 1\n}');
    expect(prettyJson(undefined)).toBe('暂无返回详情');
  });
});

describe('桌面 IPC 契约', () => {
  beforeEach(() => {
    desktop.invoke.mockReset();
    desktop.isTauri.mockReset().mockReturnValue(true);
  });

  it('状态读取只调用 get_state，并返回后台快照', async () => {
    const snapshot = { version: '0.3.2', run: { status: 'idle' } };
    desktop.invoke.mockResolvedValueOnce(snapshot);
    expect(await getState()).toEqual(snapshot);
    expect(desktop.invoke.mock.calls).toEqual([['get_state', undefined]]);
  });

  it('搜索转发可选平台并返回结果，保存映射保留区服与时长', async () => {
    const results = [{ id: 20, name: 'GTA6', english: 'GTA6', platformId: 8 }];
    desktop.invoke.mockResolvedValueOnce([]).mockResolvedValueOnce(results).mockResolvedValueOnce(undefined);
    expect(await dispatch({ action: 'search', payload: { keyword: 'GTA6' } })).toEqual([]);
    expect(await dispatch({ action: 'search', payload: { keyword: 'GTA6', platformId: 8 } })).toEqual(results);
    const payload = { key: 'activity-1:001', gameId: 20, areaId: null, seconds: 600 };
    await dispatch({ action: 'mapping', payload });
    expect(desktop.invoke.mock.calls).toEqual([
      ['dispatch', { action: 'search', payload: { keyword: 'GTA6' } }],
      ['dispatch', { action: 'search', payload: { keyword: 'GTA6', platformId: 8 } }],
      ['dispatch', { action: 'mapping', payload }],
    ]);
  });

  it('安装识别和目录选择只读，保存配置沿用串行操作通道', async () => {
    desktop.invoke.mockResolvedValue([]);
    await detectClientInstallations();
    await pickClientDirectory();
    const payload = { executablePath: 'C:\\biubiu\\biubiu.exe', debugPort: 9333 };
    await dispatch({ action: 'client-settings', payload });
    expect(desktop.invoke.mock.calls).toEqual([
      ['detect_client_installations', undefined], ['pick_client_directory', undefined],
      ['dispatch', { action: 'client-settings', payload }],
    ]);
  });

  it('应用偏好通过独立设置动作保存', async () => {
    desktop.invoke.mockResolvedValue({ ok: true });
    const payload = { shutdownAfterCompletion: true, closeBehavior: 'exit' as const };
    await dispatch({ action: 'app-settings', payload });
    expect(desktop.invoke).toHaveBeenCalledWith('dispatch', { action: 'app-settings', payload });
  });

  it('会员刷新沿用现有受控操作通道', async () => {
    desktop.invoke.mockResolvedValue({ expiresAt: null });
    await dispatch({ action: 'membership', payload: {} });
    expect(desktop.invoke).toHaveBeenCalledWith('dispatch', { action: 'membership', payload: {} });
  });

  it('更新检测独立于活动调度，跳转使用固定 Release 命令', async () => {
    const update = { currentVersion: '0.3.2', latestVersion: '0.3.10' };
    desktop.invoke.mockResolvedValueOnce(update).mockResolvedValueOnce(undefined).mockResolvedValueOnce(null);
    expect(await checkUpdate()).toEqual(update);
    await openLatestRelease();
    expect(await checkUpdate(true)).toBeNull();
    expect(desktop.invoke.mock.calls).toEqual([
      ['check_update', { manual: false }], ['open_latest_release', undefined], ['check_update', { manual: true }],
    ]);
  });

  it('停止、外链、记录目录与退出使用固定的桌面命令', async () => {
    desktop.invoke.mockResolvedValue(undefined);
    await dispatch({ action: 'stop', payload: {} });
    await openExternal('https://www.biubiu001.com/activity/activityTemplate?activityUuid=test');
    await openDataDir();
    await requestExit();
    expect(desktop.invoke.mock.calls).toEqual([
      ['dispatch', { action: 'stop', payload: {} }],
      ['open_external', { url: 'https://www.biubiu001.com/activity/activityTemplate?activityUuid=test' }],
      ['open_data_dir', undefined],
      ['request_exit', undefined],
    ]);
  });

  it('普通浏览器不会尝试调用后台，后台错误原样返回供界面显示', async () => {
    desktop.isTauri.mockReturnValue(false);
    await expect(getState()).rejects.toThrow('当前窗口未接入桌面后台');
    expect(desktop.invoke).not.toHaveBeenCalled();
    desktop.isTauri.mockReturnValue(true);
    desktop.invoke.mockRejectedValueOnce(new Error('状态文件损坏'));
    await expect(getState()).rejects.toThrow('状态文件损坏');
  });
});
