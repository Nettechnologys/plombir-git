<script lang="ts">
  import { createT, formatTranslationFallback } from '#lib/i18n';

  const t = createT();

  interface Props {
    status: string;
  }

  let { status }: Props = $props();

  // The colours are classes, so `contrast.test.ts` measures them.
  const KIND: Record<string, string> = {
    running: 'running',
    success: 'success',
    failed: 'failed',
    failure: 'failed',
    error: 'failed',
    canceled: 'over',
    cancelled: 'over',
    skipped: 'over',
  };

  const kind = $derived(KIND[status] ?? 'waiting');
</script>

<span class="badge {kind}">
  {#if status === 'running'}
    <span class="spinner"></span>
  {:else if status === 'success'}
    ✓
  {:else if status === 'failed' || status === 'failure' || status === 'error'}
    ✗
  {:else if status === 'manual'}
    ▶
  {:else if status === 'waiting_approval'}
    ◷
  {:else if status === 'canceled' || status === 'cancelled'}
    −
  {:else if status === 'skipped'}
    ○
  {:else}
    ●
  {/if}
  {t(`pipeline.status.${status}`, undefined, formatTranslationFallback(status))}
</span>

<style>
  .badge {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    padding: 2px 8px;
    border-radius: 12px;
    font-size: 12px;
    font-weight: 600;
  }

  .waiting { color: var(--warning-text); background: var(--warning-bg); }
  .running { color: var(--accent-weak-text); background: var(--accent-weak); }
  .success { color: var(--success-text); background: var(--success-bg); }
  .failed { color: var(--danger-text); background: var(--danger-bg); }
  .over { color: var(--text-secondary); background: var(--neutral-bg); }

  .spinner {
    width: 10px;
    height: 10px;
    border: 2px solid currentColor;
    border-top-color: transparent;
    border-radius: 50%;
    animation: spin 0.8s linear infinite;
  }

  @keyframes spin {
    to { transform: rotate(360deg); }
  }
</style>
