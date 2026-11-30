<script lang="ts">
  import { onDestroy } from 'svelte';
  import { copyToClipboard } from '#lib/clipboard';
  import { createT } from '#lib/i18n';

  /**
   * A small icon button that copies `value` and confirms it in place: the icon
   * turns into a green tick with a short pop and a "Copied" bubble rises above
   * it, then the button returns to rest. Meant to sit next to whatever it
   * copies — a repository name, a commit hash.
   */
  let { value, label }: { value: string; label: string } = $props();
  const t = createT();
  const RESET_MS = 1600;

  let state = $state<'idle' | 'pending' | 'copied' | 'error'>('idle');
  let generation = 0;
  let disposed = false;
  let resetTimer: ReturnType<typeof setTimeout> | undefined;
  const title = $derived(state === 'copied' ? t('common.copied') : state === 'error' ? t('common.copy_failed') : label);

  function settle(next: 'idle' | 'copied' | 'error') {
    clearTimeout(resetTimer);
    state = next;
    if (next !== 'idle') resetTimer = setTimeout(() => (state = 'idle'), RESET_MS);
  }

  // A new value starts over: a tick left from the old one would claim it.
  $effect.pre(() => {
    value;
    generation += 1;
    settle('idle');
  });
  onDestroy(() => {
    disposed = true;
    generation += 1;
    clearTimeout(resetTimer);
  });

  async function copy(event: MouseEvent) {
    // Often placed inside a link or a clickable row.
    event.preventDefault();
    event.stopPropagation();
    if (!value || state === 'pending') return;
    const claim = ++generation;
    const snapshot = value;
    clearTimeout(resetTimer);
    state = 'pending';
    const isCurrent = () => !disposed && claim === generation && snapshot === value;
    const copied = await copyToClipboard(snapshot, isCurrent);
    // An older value or a detached control cannot announce a later result.
    if (!isCurrent()) return;
    settle(copied ? 'copied' : 'error');
  }
</script>

<span class="copy-button-wrap">
  <button
    type="button"
    class="copy-button"
    class:copied={state === 'copied'}
    class:failed={state === 'error'}
    disabled={!value}
    aria-disabled={state === 'pending'}
    aria-label={title}
    {title}
    onclick={copy}
  >
    {#if state === 'copied'}
      <svg class="icon tick" width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="m5 12.5 4.5 4.5L19 7" /></svg>
    {:else}
      <svg class="icon" width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="8" y="8" width="12" height="12" rx="2" /><path d="M16 8V5a2 2 0 0 0-2-2H5a2 2 0 0 0-2 2v9a2 2 0 0 0 2 2h3" /></svg>
    {/if}
  </button>
  {#if state === 'copied'}
    <span class="bubble" aria-hidden="true">{t('common.copied')}</span>
  {/if}
  <!-- Only while there is something to say: a list of commits would otherwise
       carry one idle live region per row, and a page's own status would no
       longer be the first one on it. -->
  {#if state === 'copied' || state === 'error'}
    <span class="visually-hidden" role="status" aria-live="polite" aria-atomic="true">
      {state === 'copied' ? t('common.copied') : t('common.copy_failed')}
    </span>
  {/if}
</span>

<style>
  .copy-button-wrap {
    position: relative;
    display: inline-flex;
    vertical-align: middle;
  }
  .copy-button {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 26px;
    height: 26px;
    padding: 0;
    border: 1px solid transparent;
    border-radius: var(--radius);
    background: none;
    color: var(--text-muted);
    cursor: pointer;
    transition: color 0.15s, background-color 0.15s, border-color 0.15s;
  }
  .copy-button:hover:not(:disabled) {
    background: var(--bg-hover);
    border-color: var(--border);
    color: var(--text-primary);
  }
  .copy-button:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }
  .copy-button:disabled,
  .copy-button[aria-disabled='true'] {
    cursor: default;
    opacity: 0.65;
  }
  .copy-button.copied,
  .copy-button.copied:hover {
    color: var(--green);
    border-color: color-mix(in srgb, var(--green) 45%, transparent);
    background: color-mix(in srgb, var(--green) 12%, transparent);
  }
  .copy-button.failed {
    color: var(--red);
  }
  .tick {
    animation: copy-pop 0.32s cubic-bezier(0.34, 1.56, 0.64, 1);
  }
  .tick path {
    stroke-dasharray: 22;
    stroke-dashoffset: 0;
    animation: copy-draw 0.3s ease-out;
  }
  .bubble {
    position: absolute;
    bottom: calc(100% + 6px);
    left: 50%;
    padding: 2px 8px;
    border-radius: 999px;
    background: var(--green-dim);
    color: #fff;
    font-size: 11px;
    font-weight: 600;
    line-height: 18px;
    white-space: nowrap;
    pointer-events: none;
    transform: translateX(-50%);
    animation: copy-bubble 1.6s ease-out forwards;
    z-index: 10;
  }
  .visually-hidden {
    position: absolute;
    width: 1px;
    height: 1px;
    padding: 0;
    margin: -1px;
    overflow: hidden;
    clip-path: inset(50%);
    white-space: nowrap;
  }
  @keyframes copy-pop {
    0% { transform: scale(0.4); }
    100% { transform: scale(1); }
  }
  @keyframes copy-draw {
    from { stroke-dashoffset: 22; }
    to { stroke-dashoffset: 0; }
  }
  @keyframes copy-bubble {
    0% { opacity: 0; transform: translate(-50%, 4px); }
    15% { opacity: 1; transform: translate(-50%, 0); }
    75% { opacity: 1; transform: translate(-50%, 0); }
    100% { opacity: 0; transform: translate(-50%, -3px); }
  }
  @media (prefers-reduced-motion: reduce) {
    .tick,
    .tick path,
    .bubble {
      animation: none;
    }
  }
</style>
