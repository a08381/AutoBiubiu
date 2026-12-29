<script lang="ts">
  import Icon from './Icon.svelte';
  import { errorMessage } from './format';
  import type { ReleaseUpdate } from './types';

  let { update, onopen, onclose }: {
    update: ReleaseUpdate; onopen: () => Promise<void>; onclose: () => void;
  } = $props();
  const nativePopover = typeof HTMLElement !== 'undefined' && 'showPopover' in HTMLElement.prototype;
  let expanded = $state(false);
  let opening = $state(false);
  let error = $state('');

  async function open(): Promise<void> {
    if (opening) return;
    opening = true;
    error = '';
    try { await onopen(); }
    catch (cause: unknown) { error = `打开更新页面失败：${errorMessage(cause)}`; }
    finally { opening = false; }
  }
</script>

<section class="rail-update" role="status" aria-label="应用更新提示">
  <button type="button" class="rail-version" popovertarget={nativePopover ? 'update-details' : undefined}
    aria-expanded={nativePopover ? undefined : expanded} aria-controls="update-details"
    onclick={nativePopover ? undefined : () => { expanded = !expanded; }}
    title="发现新版本 v{update.latestVersion}" aria-label="当前 v{update.currentVersion}，发现新版本 v{update.latestVersion}">
    <span>v{update.currentVersion}</span>
  </button>
  <div id="update-details" class="update-details" popover={nativePopover ? 'auto' : undefined} hidden={!nativePopover && !expanded}>
    <strong>发现新版本 v{update.latestVersion}</strong>
    <button type="button" class="icon-button" aria-label="暂时关闭更新提示" title="暂时关闭更新提示" onclick={onclose}><Icon name="close" size={15} /></button>
    <p class="muted">当前 v{update.currentVersion}，可前往 Release 页面下载更新。</p>
    {#if error}<p class="error" role="alert">{error}</p>{/if}
    <button type="button" class="secondary" disabled={opening} onclick={open}>{opening ? '正在打开…' : '查看更新'}</button>
  </div>
</section>
