export type TaskId = string | number;
export type Timestamp = string | number;

export const PC_PLATFORM_ID = 6;
export type PlatformId = typeof PC_PLATFORM_ID | 7 | 8 | 9 | 10;

export interface Connection {
  connected: boolean;
  loggedIn: boolean;
}

export interface ActivityTask {
  id: TaskId;
  type: number;
  status?: number;
  title: string;
  description?: string;
  awardNum?: number;
  clickReward?: boolean;
  canConfigure?: boolean;
  finishCount?: number;
  supported?: boolean;
  reason?: string;
  gameName?: string | null;
  platformId?: number | null;
  seconds?: number | null;
}

export interface Activity {
  id: string;
  name: string;
  url: string;
  tasks: ActivityTask[];
  cover?: string;
  startTime?: Timestamp;
  endTime?: Timestamp;
  isOver?: boolean;
  tickets?: number;
  rules?: unknown;
  freeGiftModule?: unknown;
  error?: string;
}

interface AnniversaryGame {
  gameId: number;
  gameName: string;
}

export interface AnniversaryProgress {
  tasks: { taskCode: string; name: string; contributionDays: number; status: string }[];
  rounds: { dropDate: number; status: string }[];
  shareCount: number;
  pendingCount: number;
  poolValue: number;
  countdownTargetTime: number | null;
  championGames: AnniversaryGame[];
  winterGame: AnniversaryGame | null;
  winter: {
    lotteryTicket: number;
    startTime: number;
    endTime: number;
    status: number;
    tasks: { taskId?: TaskId; type: number; status: number; title: string; subTitle: string }[];
  };
}

export interface GameMapping {
  gameId: number;
  gameName: string;
  platformId?: number | null;
  areaId?: number | null;
  areaName?: string;
  seconds?: number;
  manual?: boolean;
}

export interface GameArea {
  areaId: number;
  name: string;
}

export interface SearchGame {
  id: number;
  name: string;
  english: string;
  platformId?: number | null;
  areas: GameArea[];
}

export interface PlannedTask {
  key: string;
  activityId: string;
  activityName: string;
  taskId: TaskId;
  title: string;
  seconds: number;
  status?: number;
  manual?: boolean;
  endTime?: Timestamp;
}

export interface TaskGroup {
  id: string;
  gameId: number;
  platformId?: number | null;
  areaId?: number | null;
  gameName: string;
  access?: 'member' | 'limited-free' | 'free-catalog';
  tasks: PlannedTask[];
  seconds: number;
}

export interface Plan {
  groups: TaskGroup[];
  skipped: { key?: string; activityId?: string; reason: string }[];
  totalSeconds: number;
}

export interface RunLog {
  time: Timestamp;
  level: string;
  message: string;
}

export interface PrizeRecord {
  time: Timestamp;
  activityId?: string;
  activityName?: string;
  inventoryDetailId?: string | number | null;
  beforeTickets?: number;
  prizeName?: string;
  result?: unknown;
  detail?: unknown;
}

export interface DurationHistoryRecord {
  time: Timestamp;
  membershipSeconds: number;
  accelerationSeconds: number | null;
}

export interface PendingOperation {
  kind: string;
  activityId?: string;
  activityName?: string;
  taskId?: TaskId;
  taskName?: string;
  startedAt?: Timestamp;
  beforeTickets?: number;
  inventoryDetailId?: string | number | null;
}

export type RunStatus = 'idle' | 'starting' | 'running' | 'stopping' | 'stopped'
  | 'completed' | 'error' | 'interrupted';

export interface RunState {
  status: RunStatus;
  logs: RunLog[];
  results: PrizeRecord[];
  pending: PendingOperation | null;
  group: TaskGroup | null;
  elapsed: number;
  message?: string;
  membershipEarned?: string | null;
  acceleratedSecondsTotal?: number;
  durationHistory?: DurationHistoryRecord[];
  ownedGameId?: number | null;
  cleanupError?: string | null;
  day?: string;
  plan?: Plan | null;
  selectedIds?: string[];
  autoClickTasks?: boolean;
  anniversary?: boolean;
  startedAt?: Timestamp;
}

export interface Membership {
  expiresAt: number | null;
  kind: 'full' | 'trial' | 'unknown';
  checkedAt: number | null;
}

export interface ClientSettings {
  executablePath: string;
  debugPort: number;
}

export interface AppSettings {
  shutdownAfterCompletion: boolean;
  closeBehavior: 'background' | 'exit';
}

export interface ClientInstallation {
  executablePath: string;
  source: string;
}

export interface Snapshot {
  appSettings: AppSettings;
  shutdownAt: number | null;
  clientSettings?: ClientSettings;
  connection: Connection;
  membership?: Membership;
  operation: DispatchRequest['action'] | null;
  authenticated: boolean;
  updatedAt: Timestamp | null;
  activities: Activity[];
  anniversary?: AnniversaryProgress | null;
  mappings: Record<string, GameMapping>;
  plan: Plan;
  run: RunState;
  dataDir?: string;
  version?: string;
}

export interface ReleaseUpdate {
  currentVersion: string;
  latestVersion: string;
}

export type DispatchRequest =
  | { action: 'connect' | 'membership' | 'stop' | 'stop-owned' | 'cancel-shutdown' | 'anniversary-refresh'; payload: Record<string, never> }
  | { action: 'anniversary-start'; payload: { voice?: string; championGameId?: number; draw: boolean } }
  | { action: 'client-settings'; payload: ClientSettings }
  | { action: 'release-owned'; payload: { gameId: number; confirmed: true } }
  | { action: 'app-settings'; payload: AppSettings }
  | { action: 'scan'; payload: { publicOnly?: boolean } }
  | { action: 'import'; payload: { url: string } }
  | { action: 'search'; payload: { keyword: string; platformId?: PlatformId } }
  | { action: 'mapping'; payload: { key: string; gameId: number; areaId: number | null; seconds: number } }
  | { action: 'start'; payload: { ids: string[]; autoClickTasks: boolean } }
  | { action: 'open'; payload: { id: string } }
  | { action: 'reconcile'; payload: { confirmed: true } };

export type SearchRequest = Extract<DispatchRequest, { action: 'search' }>;
export type MutationRequest = Exclude<DispatchRequest, SearchRequest>;
