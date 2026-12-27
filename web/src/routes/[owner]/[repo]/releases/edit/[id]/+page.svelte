<script lang="ts">
  import { onDestroy } from 'svelte';
  import { page } from '$app/state';
  import { goto } from '$app/navigation';
  import RepoHeader from '#lib/components/RepoHeader.svelte';
  import { releases, buildReleaseUpdatePayload, type RepoPermission } from '#lib/api/client.svelte';
  import ErrorBanner from '#lib/components/ErrorBanner.svelte';
  import { canWriteRepo, loadViewerPermission } from '#lib/repoPermission';
  import {
    LatestRepositoryResourceRequestFence,
    type RepositoryResourceRequestClaim,
  } from '#lib/asyncStateOwnership';
  import { createT } from '#lib/i18n';

  const t = createT();

  const owner = $derived(page.params.owner!);
  const repo = $derived(page.params.repo!);
  const releaseId = $derived(parseInt(page.params.id!, 10));

  let loading = $state(true);
  let submitting = $state(false);
  let error = $state('');
  let notFound = $state(false);

  let tagName = $state('');
  let releaseTitle = $state('');
  let body = $state('');
  let isDraft = $state(false);
  let isPrerelease = $state(false);
  // Editing a release is behind `RepoWrite` (card_3625a7b89abb).
  let viewerPermission = $state<RepoPermission | null>(null);
  let canWrite = $derived(canWriteRepo(viewerPermission));
  const releaseRequests = new LatestRepositoryResourceRequestFence<number>();
  let routeGeneration = 0;
  // Nothing is asked of a page that was left: what it derives is gone.
  onDestroy(() => {
    routeGeneration += 1;
  });

  $effect(() => {
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedReleaseId = releaseId;
    const expectedRoute = ++routeGeneration;

    resetRouteState();
    if (!Number.isFinite(expectedReleaseId) || expectedReleaseId <= 0) {
      notFound = true;
      loading = false;
      return;
    }
    void loadRelease(expectedOwner, expectedRepo, expectedReleaseId, expectedRoute);
  });

  function resetRouteState() {
    loading = true;
    submitting = false;
    error = '';
    notFound = false;
    tagName = '';
    releaseTitle = '';
    body = '';
    isDraft = false;
    isPrerelease = false;
    viewerPermission = null;
  }

  function isCurrentRoute(
    expectedOwner: string,
    expectedRepo: string,
    expectedReleaseId: number,
    expectedRoute: number,
  ) {
    return (
      routeGeneration === expectedRoute &&
      owner === expectedOwner &&
      repo === expectedRepo &&
      releaseId === expectedReleaseId
    );
  }

  function ownsReleaseClaim(
    claim: RepositoryResourceRequestClaim<number>,
    expectedOwner: string,
    expectedRepo: string,
    expectedReleaseId: number,
    expectedRoute: number,
  ) {
    return (
      releaseRequests.owns(claim, owner, repo, releaseId) &&
      isCurrentRoute(expectedOwner, expectedRepo, expectedReleaseId, expectedRoute)
    );
  }

  async function loadRelease(
    expectedOwner: string,
    expectedRepo: string,
    expectedReleaseId: number,
    expectedRoute: number,
  ) {
    const claim = releaseRequests.begin(expectedOwner, expectedRepo, expectedReleaseId);
    try {
      const [release, permission] = await Promise.all([
        releases.get(expectedOwner, expectedRepo, expectedReleaseId),
        loadViewerPermission(expectedOwner, expectedRepo),
      ]);
      if (
        !ownsReleaseClaim(
          claim,
          expectedOwner,
          expectedRepo,
          expectedReleaseId,
          expectedRoute,
        )
      ) return;
      viewerPermission = permission;
      tagName = release.tag_name || '';
      releaseTitle = release.title || '';
      body = release.body || '';
      isDraft = !!release.is_draft;
      isPrerelease = !!release.is_prerelease;
    } catch (e) {
      if (
        ownsReleaseClaim(
          claim,
          expectedOwner,
          expectedRepo,
          expectedReleaseId,
          expectedRoute,
        )
      ) error = e instanceof Error ? e.message : String(e);
    } finally {
      if (
        ownsReleaseClaim(
          claim,
          expectedOwner,
          expectedRepo,
          expectedReleaseId,
          expectedRoute,
        )
      ) loading = false;
    }
  }

  async function handleSubmit(e: Event) {
    e.preventDefault();
    if (submitting) return;

    if (!releaseTitle.trim()) {
      error = t('releases.release_title_required');
      return;
    }

    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedReleaseId = releaseId;
    const expectedRoute = routeGeneration;
    const payload = buildReleaseUpdatePayload({
      title: releaseTitle,
      body,
      is_draft: isDraft,
      is_prerelease: isPrerelease,
    });

    submitting = true;
    error = '';
    try {
      await releases.update(expectedOwner, expectedRepo, expectedReleaseId, payload);
      if (
        !isCurrentRoute(expectedOwner, expectedRepo, expectedReleaseId, expectedRoute)
      ) return;
      await goto(`/${expectedOwner}/${expectedRepo}/releases`);
    } catch (e) {
      if (isCurrentRoute(expectedOwner, expectedRepo, expectedReleaseId, expectedRoute)) {
        error = e instanceof Error ? e.message : String(e);
      }
    } finally {
      if (isCurrentRoute(expectedOwner, expectedRepo, expectedReleaseId, expectedRoute)) {
        submitting = false;
      }
    }
  }
</script>

<svelte:head>
  <title>{t('releases.edit_page_title')} · {owner}/{repo} · Plombir Git</title>
</svelte:head>

<div class="page-container">
  <RepoHeader owner={owner!} repo={repo!} activeTab="releases" />

  <div class="page-header">
    <h1>{t('releases.edit')} #{releaseId}</h1>
  </div>

  {#if notFound}
    <div class="empty">
      <p>{t('releases.invalid_id')}</p>
      <a href={`/${owner}/${repo}/releases`} class="btn-primary">{t('releases.title')}</a>
    </div>
  {:else if error}
    <ErrorBanner message={error} />
  {/if}

  {#if loading}
    <p class="loading-text">{t('common.loading')}</p>
  {:else if !notFound && !error && !canWrite}
    <p class="write-required">{t('repo.write_required')}</p>
  {:else if !notFound}
    <form class="release-form" onsubmit={handleSubmit}>
      <div class="form-group">
        <label for="release-tag">{t('releases.tag')}</label>
        <input id="release-tag" type="text" value={tagName} disabled class="input" />
      </div>

      <div class="form-group">
        <label for="release-title">{t('releases.release_title')}&nbsp;<span class="required">*</span></label>
        <input
          type="text"
          id="release-title"
          bind:value={releaseTitle}
          placeholder={t('releases.release_title_placeholder')}
          required
          class="input"
        />
      </div>

      <div class="form-group">
        <label for="body">{t('releases.body')}</label>
        <textarea
          id="body"
          bind:value={body}
          placeholder={t('releases.body_placeholder')}
          rows="8"
          class="textarea"
        ></textarea>
      </div>

      <div class="form-group checkbox-group">
        <label class="checkbox-label">
          <input type="checkbox" bind:checked={isDraft} />
          <span>{t('releases.is_draft')}</span>
        </label>
      </div>

      <div class="form-group checkbox-group">
        <label class="checkbox-label">
          <input type="checkbox" bind:checked={isPrerelease} />
          <span>{t('releases.is_prerelease')}</span>
        </label>
      </div>

      <div class="form-actions">
        <a href={`/${owner}/${repo}/releases`} class="btn-secondary">{t('common.cancel')}</a>
        <button type="submit" class="btn-primary" disabled={submitting}>
          {submitting ? t('common.saving', 'Saving...') : t('releases.edit')}
        </button>
      </div>
    </form>
  {/if}
</div>

<style>
  .page-header {
    margin-bottom: 24px;
  }

  h1 {
    font-size: 24px;
    font-weight: 600;
  }

  .write-required {
    padding: 24px 0;
    color: var(--text-secondary);
  }

  .loading-text {
    color: var(--text-secondary);
    text-align: center;
    padding: 48px;
  }

  .empty {
    text-align: center;
    padding: 48px;
    color: var(--text-secondary);
    background: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius);
  }

  .release-form {
    background: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius);
    padding: 24px;
  }

  .form-group {
    margin-bottom: 20px;
  }

  .form-group label {
    display: block;
    font-size: 14px;
    font-weight: 600;
    color: var(--text-primary);
    margin-bottom: 6px;
  }

  .required {
    color: var(--red);
  }

  .input,
  .textarea {
    width: 100%;
    padding: 8px 12px;
    font-size: 14px;
    color: var(--text-primary);
    background: var(--bg-primary);
    border: 1px solid var(--control-border);
    border-radius: var(--radius);
    box-sizing: border-box;
  }

  .input:disabled {
    color: var(--text-muted);
  }

  .textarea {
    min-height: 180px;
    resize: vertical;
  }

  .checkbox-group {
    margin-bottom: 12px;
  }

  .checkbox-label {
    display: flex;
    align-items: center;
    gap: 8px;
    font-size: 14px;
  }

  .form-actions {
    display: flex;
    justify-content: flex-end;
    gap: 8px;
  }

  .btn-primary {
    padding: 6px 16px;
    background: var(--fill-orange);
    color: var(--on-fill);
    border: none;
    border-radius: var(--radius);
    font-size: 14px;
    font-weight: 600;
    cursor: pointer;
    text-decoration: none;
  }

  .btn-primary:hover {
    background: var(--fill-orange-hover);
    text-decoration: none;
  }

  .btn-secondary {
    padding: 6px 16px;
    border: 1px solid var(--border);
    background: var(--bg-primary);
    color: var(--text-primary);
    border-radius: var(--radius);
    text-decoration: none;
    font-size: 14px;
  }
</style>
