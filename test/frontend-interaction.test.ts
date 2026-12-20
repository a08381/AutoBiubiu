// @vitest-environment jsdom

import { mount, tick, unmount } from 'svelte';
import { describe, expect, it, vi } from 'vitest';
import type { Snapshot } from '../src/lib/types';

const desktop = vi.hoisted(() => ({ invoke: vi.fn(), isTauri: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => desktop);
vi.mock('@tauri-apps/api/window', () => ({
  getCurrentWindow: () => ({
    isMaximized: vi.fn().mockResolvedValue(false),
    onResized: vi.fn().mockResolvedValue(() => {}),
    minimize: vi.fn(),
    toggleMaximize: vi.fn(),
    close: vi.fn(),
  }),
}));

import ClientSettingsPanel from '../src/lib/ClientSettingsPanel.svelte';
import App from '../src/App.svelte';

const snapshot: Snapshot = {
  appSettings: { shutdownAfterCompletion: false, closeBehavior: 'background' },
  shutdownAt: null,
  clientSettings: { executablePath: 'C:\\Games\\biubiu\\biubiu.exe', debugPort: 9333 },
  connection: { connected: false, loggedIn: false },
  membership: { expiresAt: null, kind: 'unknown', checkedAt: null },
  operation: null,
  authenticated: false,
  updatedAt: null,
  activities: [],
  mappings: {},
  plan: { groups: [], skipped: [], totalSeconds: 0 },
  run: { status: 'idle', logs: [], results: [], pending: null, group: null, elapsed: 0, durationHistory: [] },
  dataDir: 'C:\\AutoBiubiu\\data',
  version: '0.3.10',
};

describe('前端真实 DOM 交互', () => {
  it('提交编辑后的客户端路径和端口，并显示保存结果', async () => {
    const target = document.createElement('div');
    document.body.append(target);
    const onsave = vi.fn().mockResolvedValue(true);
    const component = mount(ClientSettingsPanel, {
      target,
      props: {
        settings: { executablePath: 'C:\\Games\\biubiu\\biubiu.exe', debugPort: 9333 },
        locked: false,
        saving: false,
        onsave,
      },
    });
    const path = target.querySelector<HTMLInputElement>('#client-path');
    const port = target.querySelector<HTMLInputElement>('#client-port');
    const form = target.querySelector<HTMLFormElement>('form');
    expect(path && port && form).toBeTruthy();
    path!.value = 'C:\\Games\\other\\biubiu.exe';
    path!.dispatchEvent(new Event('input', { bubbles: true }));
    port!.value = '9444';
    port!.dispatchEvent(new Event('input', { bubbles: true }));
    form!.dispatchEvent(new SubmitEvent('submit', { bubbles: true, cancelable: true }));
    await tick();
    await tick();
    expect(onsave).toHaveBeenCalledWith({ executablePath: 'C:\\Games\\other\\biubiu.exe', debugPort: 9444 });
    expect(target.textContent).toContain('设置已保存');
    await unmount(component);
    target.remove();
  });

  it('保存失败时保留错误提示并不伪装成成功', async () => {
    const target = document.createElement('div');
    document.body.append(target);
    const onsave = vi.fn().mockResolvedValue(false);
    const component = mount(ClientSettingsPanel, {
      target,
      props: {
        settings: { executablePath: 'C:\\Games\\biubiu\\biubiu.exe', debugPort: 9333 },
        locked: false,
        saving: false,
        onsave,
      },
    });
    const path = target.querySelector<HTMLInputElement>('#client-path')!;
    path.value = 'C:\\Games\\other\\biubiu.exe';
    path.dispatchEvent(new Event('input', { bubbles: true }));
    target.querySelector<HTMLFormElement>('form')!.dispatchEvent(
      new SubmitEvent('submit', { bubbles: true, cancelable: true }),
    );
    await tick();
    await tick();
    expect(onsave).toHaveBeenCalledTimes(1);
    expect(target.textContent).toContain('设置尚未确认保存');
    expect(target.textContent).not.toContain('设置已保存，');
    await unmount(component);
    target.remove();
  });

  it('应用设置保存失败时回滚原生开关并显示错误', async () => {
    Object.defineProperty(window, 'matchMedia', {
      configurable: true,
      value: () => ({ matches: false, addEventListener: vi.fn(), removeEventListener: vi.fn() }),
    });
    desktop.isTauri.mockReturnValue(true);
    desktop.invoke.mockImplementation(async (command: string, args?: { action?: string }) => {
      if (command === 'get_state') return snapshot;
      if (command === 'check_update') return null;
      if (command === 'dispatch' && args?.action === 'app-settings') throw new Error('模拟保存失败');
      return undefined;
    });
    const target = document.createElement('div');
    document.body.append(target);
    const component = mount(App, { target });
    await new Promise((resolve) => setTimeout(resolve, 10));
    await tick();
    await tick();
    target.querySelector<HTMLButtonElement>('button[title="设置"]')!.click();
    await tick();
    const checkbox = target.querySelector<HTMLInputElement>('input[aria-labelledby="shutdown-label"]');
    expect(checkbox?.checked).toBe(false);
    checkbox!.click();
    await new Promise((resolve) => setTimeout(resolve, 10));
    await tick();
    await tick();
    expect(checkbox!.checked).toBe(false);
    expect(target.textContent, JSON.stringify(desktop.invoke.mock.calls)).toContain('模拟保存失败');
    await unmount(component);
    target.remove();
    desktop.invoke.mockReset();
    desktop.isTauri.mockReset();
  });

  it('轮询返回旧设置时保留用户正在编辑的路径草稿', async () => {
    Object.defineProperty(window, 'matchMedia', {
      configurable: true,
      value: () => ({ matches: false, addEventListener: vi.fn(), removeEventListener: vi.fn() }),
    });
    const callbacks: (() => void)[] = [];
    const interval = vi.spyOn(window, 'setInterval').mockImplementation(((handler: TimerHandler) => {
      if (typeof handler === 'function') callbacks.push(handler as () => void);
      return 1;
    }) as typeof window.setInterval);
    desktop.isTauri.mockReturnValue(true);
    desktop.invoke.mockImplementation(async (command: string) => {
      if (command === 'get_state') return snapshot;
      if (command === 'check_update') return null;
      return undefined;
    });
    const target = document.createElement('div');
    document.body.append(target);
    const component = mount(App, { target });
    await new Promise((resolve) => setTimeout(resolve, 10));
    await tick();
    target.querySelector<HTMLButtonElement>('button[title="设置"]')!.click();
    await tick();
    const path = target.querySelector<HTMLInputElement>('#client-path')!;
    path.value = 'C:\\Games\\draft\\biubiu.exe';
    path.dispatchEvent(new Event('input', { bubbles: true }));
    expect(callbacks.length).toBeGreaterThanOrEqual(2);
    callbacks.forEach((callback) => callback());
    await new Promise((resolve) => setTimeout(resolve, 10));
    await tick();
    expect(target.querySelector<HTMLInputElement>('#client-path')?.value).toBe('C:\\Games\\draft\\biubiu.exe');
    await unmount(component);
    interval.mockRestore();
    target.remove();
    desktop.invoke.mockReset();
    desktop.isTauri.mockReset();
  });

  it('mutate 显示操作失败，并在成功重试后清除错误和解除按钮锁', async () => {
    Object.defineProperty(window, 'matchMedia', {
      configurable: true,
      value: () => ({ matches: false, addEventListener: vi.fn(), removeEventListener: vi.fn() }),
    });
    desktop.isTauri.mockReturnValue(true);
    let fail = true;
    desktop.invoke.mockImplementation(async (command: string, args?: { action?: string }) => {
      if (command === 'get_state') return snapshot;
      if (command === 'check_update') return null;
      if (command === 'dispatch' && args?.action === 'connect' && fail) {
        fail = false;
        throw new Error('模拟连接失败');
      }
      return undefined;
    });
    const target = document.createElement('div');
    document.body.append(target);
    const component = mount(App, { target });
    await new Promise((resolve) => setTimeout(resolve, 10));
    await tick();
    const connect = target.querySelector<HTMLButtonElement>('.connection-controls button')!;
    connect.click();
    await new Promise((resolve) => setTimeout(resolve, 10));
    await tick();
    expect(target.textContent).toContain('模拟连接失败');
    expect(connect.disabled).toBe(false);
    connect.click();
    await new Promise((resolve) => setTimeout(resolve, 10));
    await tick();
    expect(desktop.invoke.mock.calls.filter(([, args]) => (args as { action?: string } | undefined)?.action === 'connect')).toHaveLength(2);
    expect(target.textContent).not.toContain('模拟连接失败');
    await unmount(component);
    target.remove();
    desktop.invoke.mockReset();
    desktop.isTauri.mockReset();
  });
});
