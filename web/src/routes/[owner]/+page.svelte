<script lang="ts">
  import { page } from '$app/state';
  import { untrack } from 'svelte';
  import { orgs, repos, type Organization } from '#lib/api/client.svelte';
  import { getUser, isLoggedIn } from '#lib/stores/auth.svelte';
  import ErrorBanner from '#lib/components/ErrorBanner.svelte';
  import Pagination from '#lib/components/Pagination.svelte';
  import { leftForLastPage, listHref, pageNumber } from '#lib/utils/listAddress';
  import { LatestRequestFence } from '#lib/asyncStateOwnership';
  import { createT, formatDate } from '#lib/i18n';

  const t = createT();

  let owner = $derived(page.params.owner!);
  let repoList = $state<any[]>([]);
  let currentPage = $derived(pageNumber(page.url));
  let totalPages = $state<number | null>(null);
  const repoRequests = new LatestRequestFence<string>();
  // Set once the owner turns out to be an organization rather than an account.
  let org = $state<Organization | null>(null);
  // Whether this viewer may create a repository in this namespace.
  let canCreate = $state(false);
  let loading = $state(true);
  let error = $state('');
  let routeGeneration = 0;

  $effect(() => {
    const expectedOwner = owner;
    routeGeneration += 1;
    repoList = [];
    totalPages = null;
    org = null;
    canCreate = false;
    loading = true;
    error = '';
    void resolveNamespace(expectedOwner, routeGeneration);
  });

  $effect(() => {
    const expected = [owner, currentPage] as const;
    untrack(() => void loadRepos(...expected));
  });

  function pageHref(number: number): string {
    return listHref(`/${owner}`, number);
  }

  function isCurrentRoute(expectedOwner: string, expectedRoute: number): boolean {
    return routeGeneration === expectedRoute && owner === expectedOwner;
  }

  async function loadRepos(expectedOwner: string, expectedPage: number) {
    const claim = repoRequests.begin(expectedOwner);
    loading = true;
    error = '';
    try {
      const result = await repos.list(expectedOwner, expectedPage);
      if (!repoRequests.owns(claim, owner)) return;
      if (await leftForLastPage(expectedPage, result, pageHref)) return;
      repoList = result.data;
      totalPages = result.pagination?.total_pages ?? 1;
    } catch (e: any) {
      if (!repoRequests.owns(claim, owner)) return;
      error = e.message;
      totalPages = null;
    } finally {
      if (repoRequests.owns(claim, owner)) loading = false;
    }
  }

  /**
   * Which kind of owner this page is showing, and whether the viewer may add a
   * repository to it. The route serves users and organizations alike, and used
   * to render both as a bare list of repositories: an organization reached from
   * a repository's breadcrumb was a dead end, with no way back to the page that
   * owns it and no way to create anything.
   *
   * Every step is allowed to fail quietly. A name that is not a visible
   * organization is simply a user profile, and a listing this instance refuses
   * leaves the action hidden — a button that promises a 403 is worse than no
   * button.
   */
  async function resolveNamespace(expectedOwner: string, expectedRoute: number) {
    if (!isCurrentRoute(expectedOwner, expectedRoute)) return;
    let found: Organization;
    try {
      found = await orgs.get(expectedOwner);
    } catch (_) {
      // A user profile: only its own owner gets the create action.
      if (isCurrentRoute(expectedOwner, expectedRoute)) {
        canCreate = isLoggedIn() === true && getUser()?.username === expectedOwner;
      }
      return;
    }
    // The viewer may have navigated on while the lookup was in flight.
    if (!isCurrentRoute(expectedOwner, expectedRoute)) return;
    org = found;
    if (!isLoggedIn()) return;
    try {
      const mine = await orgs.list();
      if (!isCurrentRoute(expectedOwner, expectedRoute)) return;
      // The server says whether the viewer's role may create here, so this
      // action cannot drift from the gate that answers it.
      canCreate = mine.some(
        (candidate) =>
          candidate.name === expectedOwner && candidate.viewer_can_create_repositories === true,
      );
    } catch (_) {
      // Leave the action hidden.
    }
  }
</script>

<svelte:head>
  <title>{owner} · Plombir Git</title>
</svelte:head>

<div class="page-container-narrow">
  <div class="profile-header">
    <div class="avatar">{org ? '🏢' : '👤'}</div>
    <div class="info">
      <h1>{org?.display_name || owner}</h1>
      {#if org}
        <p class="handle">@{org.name}</p>
        {#if org.description}<p class="org-desc">{org.description}</p>{/if}
      {/if}
    </div>
    <div class="header-actions">
      {#if org}
        <a href={`/orgs/${org.name}`} class="btn btn-outline">{t('profile.org_page')}</a>
      {/if}
      {#if canCreate}
        <a href={`/dashboard?owner=${encodeURIComponent(owner)}`} class="btn btn-primary">
          + {t('dashboard.new_repo')}
        </a>
      {/if}
    </div>
  </div>

  {#if error}
    <ErrorBanner message={error} />
  {/if}

  {#if loading}
    <p class="text-secondary">{t('common.loading')}</p>
  {:else if repoList.length === 0}
    <div class="empty">
      <p>{t('profile.no_repos')}</p>
      {#if canCreate}
        <a href={`/dashboard?owner=${encodeURIComponent(owner)}`} class="btn btn-primary empty-action">
          + {t('dashboard.new_repo')}
        </a>
      {/if}
    </div>
  {:else}
    <div class="repo-list">
      {#each repoList as repo}
        <a href={`/${owner}/${repo.name}`} class="repo-item">
          <div class="repo-icon">
            {repo.is_private ? '🔒' : '📂'}
          </div>
          <div class="repo-info">
            <div class="repo-name">
              {owner}/{repo.name}
              {#if repo.is_private}
                <span class="badge">{t('profile.private')}</span>
              {/if}
            </div>
            <div class="repo-desc">{repo.description || t('common.no_description')}</div>
            <div class="repo-meta">
              {repo.stars_count || 0} ⭐ · {t('common.updated', { date: formatDate(repo.updated_at) })}
            </div>
          </div>
        </a>
      {/each}
    </div>
  {/if}

  <Pagination page={currentPage} {totalPages} href={pageHref} label={t('common.repositories')} />
</div>

<style>
  .profile-header {
    display: flex;
    align-items: center;
    gap: 16px;
    margin-bottom: 32px;
    padding-bottom: 24px;
    border-bottom: 1px solid var(--border);
  }

  .avatar {
    width: 64px;
    height: 64px;
    border-radius: 50%;
    background: var(--bg-secondary);
    border: 1px solid var(--border);
    display: flex;
    align-items: center;
    justify-content: center;
    font-size: 28px;
  }

  .info {
    flex: 1;
    min-width: 0;
  }

  .info h1 {
    font-size: 22px;
    margin: 0;
  }

  .handle {
    font-size: 13px;
    color: var(--text-secondary);
    margin: 2px 0 0;
  }

  .org-desc {
    font-size: 13px;
    color: var(--text-secondary);
    margin: 6px 0 0;
  }

  .header-actions {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-shrink: 0;
  }

  .header-actions .btn {
    text-decoration: none;
    white-space: nowrap;
  }
  .header-actions .btn:hover { text-decoration: none; }

  .empty {
    text-align: center;
    padding: 60px 24px;
    color: var(--text-secondary);
  }

  .empty-action {
    margin-top: 12px;
    text-decoration: none;
  }
  .empty-action:hover { text-decoration: none; }

  @media (max-width: 600px) {
    .profile-header {
      flex-wrap: wrap;
    }
    .header-actions {
      width: 100%;
    }
  }

  .repo-list {
    display: flex;
    flex-direction: column;
    gap: 0;
  }

  .repo-item {
    display: flex;
    align-items: flex-start;
    gap: 12px;
    padding: 16px 20px;
    border-bottom: 1px solid var(--border-light);
    text-decoration: none;
    color: var(--text-primary);
  }
  .repo-item:hover { background: var(--bg-secondary); text-decoration: none; }
  .repo-item:first-child { border-top: 1px solid var(--border-light); }

  .repo-icon { font-size: 20px; margin-top: 2px; }

  .repo-info { flex: 1; }

  .repo-name {
    font-weight: 600;
    font-size: 15px;
    color: var(--accent);
  }

  .badge {
    font-size: 11px;
    font-weight: 500;
    padding: 1px 6px;
    border: 1px solid var(--border);
    border-radius: 10px;
    color: var(--text-secondary);
    margin-left: 8px;
    vertical-align: middle;
  }

  .repo-desc {
    font-size: 13px;
    color: var(--text-secondary);
    margin-top: 2px;
  }

  .repo-meta {
    font-size: 12px;
    color: var(--text-muted);
    margin-top: 6px;
  }
</style>
