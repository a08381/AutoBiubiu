<script lang="ts">
  import { onMount } from 'svelte';
  import { isTauri } from '@tauri-apps/api/core';
  import { getCurrentWindow } from '@tauri-apps/api/window';
  import Icon from './Icon.svelte';

  let { onerror, exitOnClose }: { onerror: (error: unknown) => void; exitOnClose: boolean } = $props();
  const closeLabel = $derived(exitOnClose ? '退出应用' : '关闭到托盘');
  let maximized = $state(false);
  let desktop = $state(false);
  let controlling = $state(false);

  onMount(() => {
    desktop = isTauri();
    if (!desktop) return;
    const current = getCurrentWindow();
    let disposed = false;
    let unlisten: (() => void) | undefined;
    let timer: number;
    let revision = 0;
    const update = async (requested: number) => {
      try {
        const value = await current.isMaximized();
        if (!disposed && requested === revision) maximized = value;
      } catch (error) { if (!disposed && requested === revision) onerror(error); }
    };
    void update(revision);
    void current.onResized(() => {
      if (disposed) return;
      revision++;
      window.clearTimeout(timer);
      timer = window.setTimeout(() => { void update(revision); }, 100);
    }).then((stop) => {
      if (disposed) stop(); else unlisten = stop;
    }).catch((error: unknown) => { if (!disposed) onerror(error); });
    return () => { disposed = true; window.clearTimeout(timer); unlisten?.(); };
  });

  async function control(action: 'minimize' | 'maximize' | 'close'): Promise<void> {
    if (!desktop || controlling) return;
    controlling = true;
    try {
      const current = getCurrentWindow();
      if (action === 'minimize') await current.minimize();
      else if (action === 'maximize') await current.toggleMaximize();
      else await current.close();
    } catch (error) { onerror(error); }
    finally { controlling = false; }
  }
</script>

<div class="titlebar">
  <div class="titlebar-drag" data-tauri-drag-region></div>
  <div class="window-controls">
    <button type="button" aria-label="最小化" title="最小化" disabled={!desktop || controlling} onclick={() => control('minimize')}>
      <span><Icon name="minimize" size={16} /></span>
    </button>
    <button type="button" aria-label={maximized ? '还原窗口' : '最大化'} title={maximized ? '还原窗口' : '最大化'}
      disabled={!desktop || controlling} onclick={() => control('maximize')}>
      <span><Icon name={maximized ? 'restore' : 'maximize'} size={16} /></span>
    </button>
    <button type="button" class="window-close" aria-label={closeLabel} title={exitOnClose ? closeLabel : '关闭到托盘 · 任务继续运行'}
      disabled={!desktop || controlling} onclick={() => control('close')}>
      <span><Icon name="close" size={18} /></span>
    </button>
  </div>
</div>
