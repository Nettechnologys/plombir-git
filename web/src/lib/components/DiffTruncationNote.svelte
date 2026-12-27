<script lang="ts">
  // The server reads and answers with only so much of a diff. Whoever reviews it
  // has to know that there is more than the page shows (card_9eb4da06959c).
  import type { DiffContent } from '#lib/api/pulls';
  import { createT } from '#lib/i18n';

  const t = createT();

  let { diff }: { diff: DiffContent } = $props();
</script>

{#if diff.truncated}
  <p class="diff-truncated" role="status">
    {#if diff.files_complete === false}
      {t('pulls.compare.files_left_out', { shown: diff.files_changed.length, count: diff.stats.at_least ? `${diff.stats.files_changed}+` : diff.stats.files_changed })}
    {:else}
      {t('pulls.compare.patches_left_out')}
    {/if}
  </p>
{/if}
{#if diff.stats.attributes_ignored}
  <p class="diff-truncated attributes-ignored" role="status">{t('pulls.compare.attributes_ignored')}</p>
{/if}

<style>
  .diff-truncated { margin: 0; padding: 10px 12px; border: 1px solid var(--border); border-radius: var(--radius); color: var(--text-secondary); font-size: 13px; }
</style>
