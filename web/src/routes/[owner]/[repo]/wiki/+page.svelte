<script lang="ts">
  import { onDestroy } from 'svelte';
  import { page } from '$app/state';
  import { goto } from '$app/navigation';
  import RepoHeader from '#lib/components/RepoHeader.svelte';
  import { wiki } from '#lib/api/client.svelte';
  import { isWikiAddress } from '#lib/api/wiki';
  import ConfirmModal from '#lib/components/ConfirmModal.svelte';
  import { createConfirmer } from '#lib/confirm.svelte';
  import { viewerPermission } from '#lib/viewerPermission.svelte';
  import ErrorBanner from '#lib/components/ErrorBanner.svelte';
  import { LatestRepositoryRequestFence } from '#lib/asyncStateOwnership';
  import { createT, formatDate } from '#lib/i18n';

  const t = createT();
  const confirmer = createConfirmer();

  let owner = $derived(page.params.owner!);
  let repo = $derived(page.params.repo!);
  let pageList = $state<any[]>([]);
  let loading = $state(true);
  let error = $state('');
  let showCreate = $state(false);
  let newTitle = $state('');
  let newContent = $state('');
  let createBusy = $state(false);
  let deleteBusy = $state(false);
  // Creating a page is behind `RepoWrite` (card_3625a7b89abb).
  const permission = viewerPermission(() => owner, () => repo);
  let canWrite = $derived(permission.canWrite);
  const listRequests = new LatestRepositoryRequestFence();
  const createRequests = new LatestRepositoryRequestFence();
  let routeGeneration = 0;
  // Nothing is asked of a page that was left: what it derives is gone.
  onDestroy(() => {
    routeGeneration += 1;
  });

  $effect(() => {
    const expectedOwner = owner;
    const expectedRepo = repo;
    routeGeneration += 1;
    pageList = [];
    loading = true;
    error = '';
    showCreate = false;
    newTitle = '';
    newContent = '';
    createBusy = false;
    deleteBusy = false;
    void loadPages(expectedOwner, expectedRepo, routeGeneration);
  });

  function isCurrentRoute(expectedOwner: string, expectedRepo: string, expectedRoute: number) {
    return routeGeneration === expectedRoute && owner === expectedOwner && repo === expectedRepo;
  }

  async function loadPages(expectedOwner: string, expectedRepo: string, expectedRoute: number) {
    if (!isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) return;
    const claim = listRequests.begin(expectedOwner, expectedRepo);
    try {
      loading = true;
      error = '';
      const pages = await wiki.list(expectedOwner, expectedRepo);
      if (listRequests.owns(claim, owner, repo) && isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) {
        pageList = pages;
      }
    } catch (e: any) {
      if (listRequests.owns(claim, owner, repo) && isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) {
        error = e.message;
      }
    } finally {
      if (listRequests.owns(claim, owner, repo) && isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) {
        loading = false;
      }
    }
  }

  async function handleCreate(e: Event) {
    e.preventDefault();
    if (createBusy) return;
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedRoute = routeGeneration;
    const claim = createRequests.begin(expectedOwner, expectedRepo);
    const createdTitle = newTitle;
    const createdContent = newContent;
    try {
      createBusy = true;
      error = '';
      await wiki.create(expectedOwner, expectedRepo, createdTitle, createdContent);
      if (!createRequests.owns(claim, owner, repo) || !isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) return;
      showCreate = false;
      newTitle = '';
      newContent = '';
      await goto(`/${expectedOwner}/${expectedRepo}/wiki/${encodeURIComponent(createdTitle)}`);
    } catch (e: any) {
      if (isCurrentRoute(expectedOwner, expectedRepo, expectedRoute) && createRequests.owns(claim, owner, repo)) {
        error = e.message;
      }
    } finally {
      if (isCurrentRoute(expectedOwner, expectedRepo, expectedRoute) && createRequests.owns(claim, owner, repo)) {
        createBusy = false;
      }
    }
  }

  /** A title of spaces and characters that show nothing is not seen. */
  function shownTitle(title: string): string {
    return /[^\s\p{C}]/u.test(title) ? title : t('wiki.untitled');
  }

  async function handleDelete(title: string) {
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedRoute = routeGeneration;
    if (!(await confirmer.ask({
      title: t('wiki.delete'),
      message: t('wiki.delete_confirm'),
      confirmLabel: t('wiki.delete'),
    }))) return;
    if (deleteBusy || !isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) return;
    deleteBusy = true;
    error = '';
    try {
      await wiki.removeByTitle(expectedOwner, expectedRepo, title);
      if (isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) {
        pageList = pageList.filter((page) => page.title !== title);
      }
    } catch (e: any) {
      if (isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) error = e.message;
    } finally {
      if (isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) deleteBusy = false;
    }
  }
</script>

<svelte:head>
  <title>{t('wiki.title')} · {owner}/{repo} · Plombir Git</title>
</svelte:head>

<div class="page-container">
  <RepoHeader {owner} {repo} activeTab="wiki" starsCount={0} />

  <div class="toolbar">
    <h2>{t('wiki.pages')}</h2>
    {#if canWrite}
      <button class="btn-primary" onclick={() => showCreate = !showCreate}>{t('wiki.new')}</button>
    {/if}
  </div>

  {#if showCreate && canWrite}
    <div class="create-form">
      <form onsubmit={handleCreate}>
        <label>
          {t('wiki.create_form.title')}
          <input type="text" bind:value={newTitle} required placeholder={t('wiki.create_form.title_placeholder')} />
        </label>
        <label>
          {t('wiki.create_form.content')}
          <textarea bind:value={newContent} rows="8" required placeholder={t('wiki.create_form.content_placeholder')}></textarea>
        </label>
        <div class="form-actions">
          <button type="submit" class="btn-primary" disabled={createBusy}>{t('wiki.create_form.submit')}</button>
          <button type="button" class="btn-secondary" onclick={() => showCreate = false}>{t('wiki.create_form.cancel')}</button>
        </div>
      </form>
    </div>
  {/if}

  {#if error}
    <ErrorBanner message={error} />
  {/if}

  {#if loading}
    <p class="text-secondary">{t('common.loading')}</p>
  {:else if pageList.length === 0}
    <div class="empty"><p>{t('wiki.empty')}</p></div>
  {:else}
    <div class="page-list">
      {#each pageList as p}
        {#if p.addressable !== false}
          <a href={`/${owner}/${repo}/wiki/${encodeURIComponent(p.title)}`} class="wiki-item">
            📄 {p.title}
            <span class="text-secondary text-sm">{formatDate(p.updated_at)}</span>
          </a>
        {:else}
          <div class="wiki-item unreachable">
            <span>
              📄
              {#if isWikiAddress(p.title)}
                <a href={`/${owner}/${repo}/wiki/${encodeURIComponent(p.title)}`}>{shownTitle(p.title)}</a>
              {:else}
                {shownTitle(p.title)}
              {/if}
              <span class="text-secondary text-sm">{t('wiki.unreachable')}</span>
            </span>
            {#if canWrite}
              <button class="btn-secondary" onclick={() => handleDelete(p.title)} disabled={deleteBusy}>{t('wiki.delete')}</button>
            {/if}
          </div>
        {/if}
      {/each}
    </div>
  {/if}
</div>

<ConfirmModal {confirmer} />

<style>
  .toolbar { display: flex; align-items: center; justify-content: space-between; margin-bottom: 16px; }
  h2 { font-size: 18px; }

  .btn-primary { padding: 6px 16px; background: var(--fill-green); color: var(--on-fill); border: none; border-radius: var(--radius); font-size: 14px; font-weight: 600; cursor: pointer; }
  .btn-primary:hover { background: var(--fill-green-hover); }
  .btn-secondary { padding: 6px 16px; background: none; color: var(--text-primary); border: 1px solid var(--border); border-radius: var(--radius); font-size: 14px; cursor: pointer; }

  .create-form { background: var(--bg-secondary); border: 1px solid var(--border); border-radius: var(--radius-lg); padding: 24px; margin-bottom: 24px; }
  form { display: flex; flex-direction: column; gap: 14px; }
  label { display: flex; flex-direction: column; gap: 6px; font-size: 13px; font-weight: 600; }
  textarea { font-family: var(--font-mono); font-size: 13px; resize: vertical; }
  .form-actions { display: flex; gap: 8px; margin-top: 8px; }
.empty { text-align: center; padding: 48px; color: var(--text-secondary); }

  .page-list { border: 1px solid var(--border); border-radius: var(--radius); overflow: hidden; }
  .wiki-item {
    display: flex; align-items: center; justify-content: space-between;
    padding: 12px 16px; border-bottom: 1px solid var(--border-light);
    text-decoration: none; color: var(--text-primary); font-size: 14px;
  }
  .wiki-item:last-child { border-bottom: none; }
  .wiki-item:hover { background: var(--bg-secondary); text-decoration: none; }
</style>
