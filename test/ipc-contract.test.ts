import { describe, expect, it } from 'vitest';
import contract from '../src-tauri/ipc-contract.json';
import type { DispatchRequest } from '../src/lib/types';

const dispatchActions: Record<DispatchRequest['action'], true> = {
  connect: true,
  membership: true,
  stop: true,
  'stop-owned': true,
  'cancel-shutdown': true,
  'anniversary-refresh': true,
  'anniversary-start': true,
  'client-settings': true,
  'release-owned': true,
  'app-settings': true,
  scan: true,
  import: true,
  search: true,
  mapping: true,
  start: true,
  open: true,
  reconcile: true,
};

const validRequests = [
  { action: 'connect', payload: {} },
  { action: 'membership', payload: {} },
  { action: 'stop', payload: {} },
  { action: 'stop-owned', payload: {} },
  { action: 'cancel-shutdown', payload: {} },
  { action: 'anniversary-refresh', payload: {} },
  { action: 'anniversary-start', payload: { voice: '周年测试', championGameId: 42, draw: true } },
  { action: 'client-settings', payload: { executablePath: 'C:\\biubiu.exe', debugPort: 9222 } },
  { action: 'release-owned', payload: { gameId: 42, confirmed: true } },
  { action: 'app-settings', payload: { shutdownAfterCompletion: false, closeBehavior: 'background' } },
  { action: 'scan', payload: { publicOnly: true } },
  { action: 'import', payload: { url: 'https://www.biubiu001.com/activity/activityTemplate?activityUuid=a' } },
  { action: 'search', payload: { keyword: '游戏', platformId: 6 } },
  { action: 'mapping', payload: { key: 'a:1', gameId: 42, areaId: null, seconds: 60 } },
  { action: 'start', payload: { ids: ['a'], autoClickTasks: false } },
  { action: 'open', payload: { id: 'a' } },
  { action: 'reconcile', payload: { confirmed: true } },
] satisfies DispatchRequest[];

describe('前后端 IPC 约定', () => {
  it('TypeScript action 集与 Rust 使用的共享约定完全一致', () => {
    expect(Object.keys(dispatchActions).sort()).toEqual(Object.keys(contract).sort());
  });

  it('每种操作的 TypeScript payload 与共享有效样例一致', () => {
    expect(validRequests).toEqual(
      Object.entries(contract).map(([action, schema]) => ({ action, payload: schema.valid })),
    );
  });
});
