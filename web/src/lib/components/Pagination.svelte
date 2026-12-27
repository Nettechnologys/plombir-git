<script lang="ts">
  /**
   * The way to the other pages of a list. A page is a link, and its number is in
   * the address: see `#lib/utils/listAddress`.
   *
   * It stays while the next page loads, so that the keyboard keeps its place.
   */
  import { createT } from '#lib/i18n';

  let { page, totalPages, href, label }: {
    page: number;
    /** `null` until an answer has said it, and again after a failed one. */
    totalPages: number | null;
    href: (page: number) => string;
    /** What is listed, for a page with more than one list. */
    label: string;
  } = $props();

  const t = createT();
  let last = $derived(Math.max(totalPages ?? 1, 1));
</script>

{#if page <= last && last > 1}
  <nav class="pagination" aria-label={label}>
    {#if page > 1}
      <a class="btn btn-outline" rel="prev" href={href(page - 1)}>{t('common.previous')}</a>
    {:else}
      <span class="btn btn-outline off" aria-hidden="true">{t('common.previous')}</span>
    {/if}
    <span class="page-info" aria-current="page">{t('common.page_info', { page, total: last })}</span>
    {#if page < last}
      <a class="btn btn-outline" rel="next" href={href(page + 1)}>{t('common.next')}</a>
    {:else}
      <span class="btn btn-outline off" aria-hidden="true">{t('common.next')}</span>
    {/if}
  </nav>
{/if}

<style>
  .pagination {
    display: flex;
    align-items: center;
    justify-content: center;
    flex-wrap: wrap;
    gap: 12px;
    margin: 20px 0;
  }

  .page-info {
    color: var(--text-secondary);
    font-size: 14px;
  }

  .off {
    color: var(--text-secondary);
    pointer-events: none;
  }
</style>
