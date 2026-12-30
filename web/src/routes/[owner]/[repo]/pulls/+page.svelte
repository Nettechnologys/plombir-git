<script lang="ts">
  import { goto } from '$app/navigation';
  import { page } from '$app/state';
  import { untrack } from 'svelte';
  import RepoHeader from '#lib/components/RepoHeader.svelte';
  import BotBadge from '#lib/components/BotBadge.svelte';
  import ImportedBadge from '#lib/components/ImportedBadge.svelte';
  import LabelChip from '#lib/components/LabelChip.svelte';
  import { labels, milestones, pulls, repos } from '#lib/api/client.svelte';
  import type { RepositoryFork } from '#lib/api/repos';
  import { getUser } from '#lib/stores/auth.svelte';
  import { viewerPermission } from '#lib/viewerPermission.svelte';
  import { safeHexColor } from '#lib/utils/color';
  import ErrorBanner from '#lib/components/ErrorBanner.svelte';
  import Pagination from '#lib/components/Pagination.svelte';
  import { filterValue, leftForLastPage, listHref, pageNumber, positiveIntParam } from '#lib/utils/listAddress';
  import { compareHref, headLabel, parseHeadRef } from '#lib/pullHeadRef';
  import {
    LatestRepositoryRequestFence,
    LatestRepositoryResourceRequestFence,
  } from '#lib/asyncStateOwnership';
  import { createT, formatDate, formatTranslationFallback } from '#lib/i18n';

  const t = createT();
  const FILTERS = ['open', 'closed', 'merged'];

  let owner = $derived(page.params.owner!);
  let repo = $derived(page.params.repo!);
  let prList = $state<any[]>([]);
  // Which filter and page the rows on the screen are of: they stay there until
  // the ones that were asked for are read.
  let listed = '';
  let loading = $state(true);
  let error = $state('');
  let filterState = $derived(filterValue(page.url, 'state', FILTERS));
  let filterMilestoneId = $derived(positiveIntParam(page.url, 'milestone_id'));
  let filterLabel = $derived(page.url.searchParams.get('label') || undefined);
  let filterMilestoneTitle = $state<string | null>(null);
  let currentPage = $derived(pageNumber(page.url));
  let totalPages = $state<number | null>(null);
  // What the list shows: an answer for another filter or page is a late one.
  let shown = $derived(`${filterState}:${filterMilestoneId ?? ''}:${filterLabel ?? ''}:${currentPage}`);
  let showCreate = $state(false);
  let newTitle = $state('');
  let newBody = $state('');
  let newHead = $state('');
  // Filled from the branch list's default marker once it loads (or from the
  // compare page's `?base=`): a literal `main` sat in the select on a
  // repository without such a branch and was sent as the base.
  let newBase = $state('');
  let newDraft = $state(false);
  let newLabels = $state<string[]>([]);
  let labelOptions = $state<Array<{ id: number; name: string; color: string }>>([]);
  let labelColors = $derived(new Map(labelOptions.map((label) => [label.name, label.color])));
  let labelsLoading = $state(true);
  let labelsError = $state('');
  const permission = viewerPermission(() => owner, () => repo);
  let branches = $state<any[]>([]);
  let branchesLoading = $state(false);
  let branchesError = $state('');
  let templateLoaded = $state(false);
  let creating = $state(false);
  const pullListRequests = new LatestRepositoryResourceRequestFence<string>();
  const branchRequests = new LatestRepositoryRequestFence();
  const labelListRequests = new LatestRepositoryRequestFence();
  const milestoneTitleRequests = new LatestRepositoryResourceRequestFence<number>();
  let routeGeneration = 0;

  // The head of a pull request may live in a fork (card_87f9b1c97489). The
  // server reads `head: "<fork owner>:<branch>"`, looks the fork up as
  // `<fork owner>/<this repo's name>` and accepts it only when it is a direct
  // fork of this repository — exactly what `GET /forks` lists, so that list,
  // narrowed to forks that kept the name, is the set of heads worth offering.
  // `''` names this repository itself.
  const FORK_PAGE_SIZE = 100;
  const MAX_FORK_PAGES = 10;
  let headRepoOwner = $state('');
  let forks = $state<RepositoryFork[]>([]);
  let forksError = $state('');
  // A head owner the URL asked for that the fork list did not (yet) name.
  let requestedHeadOwner = $state('');
  let headBranches = $state<any[]>([]);
  let headBranchesLoading = $state(false);
  let headBranchesError = $state('');
  const forkRequests = new LatestRepositoryRequestFence();
  const headBranchRequests = new LatestRepositoryResourceRequestFence<string>();

  let headIsFork = $derived(headRepoOwner !== '' && headRepoOwner !== owner);
  let headBranchOptions = $derived(headIsFork ? headBranches : branches);
  let headBranchesBusy = $derived(headIsFork ? headBranchesLoading : branchesLoading);
  let headRepoOptions = $derived.by(() => {
    const me = getUser()?.username ?? '';
    const owners = forks.map((fork) => fork.owner_name);
    if (requestedHeadOwner && requestedHeadOwner !== owner && !owners.includes(requestedHeadOwner)) {
      owners.push(requestedHeadOwner);
    }
    // The caller's own forks first: they are the ones a person opening a pull
    // request from the UI almost always means.
    return [...new Set(owners)]
      .filter((name) => name && name !== owner)
      .sort((a, b) => Number(b === me) - Number(a === me))
      .map((name) => ({ owner: name, mine: name === me }));
  });
  let compareLink = $derived(
    newHead && newBase
      ? compareHref(owner, repo, newBase, { owner: headIsFork ? headRepoOwner : null, branch: newHead })
      : '',
  );

  $effect(() => {
    const expectedOwner = owner;
    const expectedRepo = repo;
    routeGeneration += 1;
    prList = [];
    totalPages = null;
    branches = [];
    branchesLoading = false;
    branchesError = '';
    showCreate = false;
    newTitle = '';
    newBody = '';
    newHead = '';
    newBase = '';
    newDraft = false;
    newLabels = [];
    labelOptions = [];
    labelsLoading = true;
    labelsError = '';
    templateLoaded = false;
    creating = false;
    error = '';
    headRepoOwner = '';
    forks = [];
    forksError = '';
    requestedHeadOwner = '';
    headBranches = [];
    headBranchesLoading = false;
    headBranchesError = '';
    headBranchRequests.begin(expectedOwner, expectedRepo, '');
    void loadBranches(expectedOwner, expectedRepo, routeGeneration);
    void loadForks(expectedOwner, expectedRepo, routeGeneration);
    void loadLabelOptions(expectedOwner, expectedRepo);
    // `?new=1&base=…&head=…` — the compare page's "Create pull request" lands
    // here with the form to open. Read once per route, not tracked: the query
    // is an instruction, not state this page mirrors.
    untrack(() => applyCreatePrefill(expectedOwner, expectedRepo, routeGeneration));
  });

  $effect(() => {
    const expected = [owner, repo, filterState, filterMilestoneId, filterLabel, currentPage] as const;
    untrack(() => void loadPRs(...expected));
  });

  $effect(() => {
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedMilestoneId = filterMilestoneId;
    untrack(() => void loadMilestoneTitle(expectedOwner, expectedRepo, expectedMilestoneId));
  });

  async function loadMilestoneTitle(
    expectedOwner: string,
    expectedRepo: string,
    expectedMilestoneId: number | undefined,
  ) {
    filterMilestoneTitle = null;
    if (expectedMilestoneId === undefined) return;
    const claim = milestoneTitleRequests.begin(expectedOwner, expectedRepo, expectedMilestoneId);
    try {
      const m = await milestones.get(expectedOwner, expectedRepo, expectedMilestoneId);
      if (filterMilestoneId === expectedMilestoneId && milestoneTitleRequests.owns(claim, owner, repo, expectedMilestoneId)) {
        filterMilestoneTitle = m?.title ?? null;
      }
    } catch {
      if (filterMilestoneId === expectedMilestoneId && milestoneTitleRequests.owns(claim, owner, repo, expectedMilestoneId)) {
        filterMilestoneTitle = null;
      }
    }
  }

  function applyCreatePrefill(expectedOwner: string, expectedRepo: string, expectedRoute: number) {
    const query = page.url.searchParams;
    if (query.get('new') !== '1') return;
    const base = query.get('base');
    const head = parseHeadRef(query.get('head') ?? '');
    if (base) newBase = base;
    if (head.owner && head.owner !== expectedOwner) {
      requestedHeadOwner = head.owner;
      headRepoOwner = head.owner;
      void loadHeadBranches(head.owner, expectedOwner, expectedRepo, expectedRoute);
    }
    newHead = head.branch;
    void openCreate();
  }

  async function loadForks(
    expectedOwner = owner,
    expectedRepo = repo,
    expectedRoute = routeGeneration,
  ) {
    if (!isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) return;
    const claim = forkRequests.begin(expectedOwner, expectedRepo);
    const current = () =>
      forkRequests.owns(claim, owner, repo) && isCurrentRoute(expectedOwner, expectedRepo, expectedRoute);
    forksError = '';
    try {
      const found: RepositoryFork[] = [];
      for (let pageNumber = 1; pageNumber <= MAX_FORK_PAGES; pageNumber += 1) {
        const response = await repos.forks(expectedOwner, expectedRepo, pageNumber, FORK_PAGE_SIZE);
        if (!current()) return;
        const rows = response?.data ?? [];
        found.push(...rows);
        if (rows.length === 0 || pageNumber >= (response?.pagination?.total_pages ?? 1)) break;
      }
      forks = found.filter((fork) => fork.name === expectedRepo && !fork.deleted_at);
    } catch (e: any) {
      if (current()) {
        forks = [];
        forksError = e?.message || t('pulls.create_form.forks_unavailable');
      }
    }
  }

  async function loadHeadBranches(
    forkOwner: string,
    expectedOwner = owner,
    expectedRepo = repo,
    expectedRoute = routeGeneration,
  ) {
    if (!isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) return;
    const claim = headBranchRequests.begin(expectedOwner, expectedRepo, forkOwner);
    const current = () =>
      headBranchRequests.owns(claim, owner, repo, headRepoOwner) &&
      isCurrentRoute(expectedOwner, expectedRepo, expectedRoute);
    headBranches = [];
    headBranchesLoading = true;
    headBranchesError = '';
    try {
      const next = await repos.branches(forkOwner, expectedRepo);
      if (current()) headBranches = next ?? [];
    } catch (e: any) {
      if (current()) {
        headBranches = [];
        headBranchesError = e?.message || t('pulls.create_form.fork_branches_unavailable');
      }
    } finally {
      if (current()) headBranchesLoading = false;
    }
  }

  function selectHeadRepo(nextOwner: string) {
    if (nextOwner === headRepoOwner) return;
    headRepoOwner = nextOwner;
    newHead = '';
    if (nextOwner && nextOwner !== owner) {
      void loadHeadBranches(nextOwner, owner, repo, routeGeneration);
    } else {
      headBranchRequests.begin(owner, repo, '');
      headBranches = [];
      headBranchesLoading = false;
      headBranchesError = '';
    }
  }

  function isCurrentRoute(expectedOwner: string, expectedRepo: string, expectedRoute: number) {
    return routeGeneration === expectedRoute && owner === expectedOwner && repo === expectedRepo;
  }

  async function loadLabelOptions(expectedOwner: string, expectedRepo: string) {
    const claim = labelListRequests.begin(expectedOwner, expectedRepo);
    try {
      labelsLoading = true;
      labelsError = '';
      const nextLabels = await labels.list(expectedOwner, expectedRepo);
      if (labelListRequests.owns(claim, owner, repo)) {
        labelOptions = Array.isArray(nextLabels) ? nextLabels : [];
      }
    } catch (e: any) {
      if (labelListRequests.owns(claim, owner, repo)) {
        labelOptions = [];
        labelsError = e.message;
      }
    } finally {
      if (labelListRequests.owns(claim, owner, repo)) labelsLoading = false;
    }
  }

  function toggleNewLabel(name: string, selected: boolean) {
    if (selected) {
      if (!newLabels.includes(name)) newLabels = [...newLabels, name];
      return;
    }
    newLabels = newLabels.filter((label) => label !== name);
  }

  function pageHref(
    number: number,
    filter = filterState,
    milestoneId: number | null = filterMilestoneId ?? null,
    label: string | null = filterLabel ?? null,
  ): string {
    return listHref(`/${owner}/${repo}/pulls`, number, {
      state: filter === FILTERS[0] ? undefined : filter,
      milestone_id: milestoneId !== null ? String(milestoneId) : undefined,
      label: label ?? undefined,
    });
  }

  function selectFilter(nextFilter: string) {
    if (filterState === nextFilter) return;
    void goto(pageHref(1, nextFilter), { reset: false });
  }

  function selectLabelFilter(nextLabel: string) {
    const normalized = nextLabel || undefined;
    if (filterLabel === normalized) return;
    void goto(pageHref(1, filterState, filterMilestoneId ?? null, normalized ?? null), { reset: false });
  }

  async function loadPRs(
    expectedOwner = owner,
    expectedRepo = repo,
    expectedFilter = filterState,
    expectedMilestoneId = filterMilestoneId,
    expectedLabel = filterLabel,
    expectedPage = currentPage,
    expectedRoute = routeGeneration,
  ) {
    if (!isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) return;
    const key = `${expectedFilter}:${expectedMilestoneId ?? ''}:${expectedLabel ?? ''}:${expectedPage}`;
    const claim = pullListRequests.begin(expectedOwner, expectedRepo, key);
    try {
      loading = true;
      error = '';
      const nextPulls = expectedLabel !== undefined
        ? await pulls.list(
            expectedOwner,
            expectedRepo,
            expectedFilter,
            expectedPage,
            undefined,
            expectedMilestoneId,
            [expectedLabel],
          )
        : expectedMilestoneId !== undefined
          ? await pulls.list(
              expectedOwner,
              expectedRepo,
              expectedFilter,
              expectedPage,
              undefined,
              expectedMilestoneId,
            )
          : await pulls.list(expectedOwner, expectedRepo, expectedFilter, expectedPage);
      if (
        pullListRequests.owns(claim, owner, repo, shown) &&
        isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)
      ) {
        if (await leftForLastPage(expectedPage, nextPulls, pageHref)) return;
        prList = nextPulls.data;
        listed = shown;
        totalPages = nextPulls.pagination?.total_pages ?? 1;
      }
    } catch (e: any) {
      if (
        pullListRequests.owns(claim, owner, repo, shown) &&
        isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)
      ) {
        error = e.message;
        totalPages = null;
        if (listed !== shown) prList = [];
      }
    } finally {
      if (
        pullListRequests.owns(claim, owner, repo, shown) &&
        isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)
      ) {
        loading = false;
      }
    }
  }

  async function loadBranches(
    expectedOwner = owner,
    expectedRepo = repo,
    expectedRoute = routeGeneration,
  ) {
    if (!isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) return;
    const claim = branchRequests.begin(expectedOwner, expectedRepo);
    branchesLoading = true;
    branchesError = '';
    try {
      const nextBranches = await repos.branches(expectedOwner, expectedRepo);
      if (
        branchRequests.owns(claim, owner, repo) &&
        isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)
      ) {
        branches = nextBranches;
        branchesError = '';
        const listed: any[] = nextBranches ?? [];
        if (!listed.some((b) => b.name === newBase)) {
          newBase = listed.find((b) => b.is_default)?.name ?? listed[0]?.name ?? '';
        }
      }
    } catch (e: any) {
      if (
        branchRequests.owns(claim, owner, repo) &&
        isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)
      ) {
        branches = [];
        branchesError = e?.message || t('pulls.create_form.branches_unavailable');
      }
    } finally {
      if (
        branchRequests.owns(claim, owner, repo) &&
        isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)
      ) {
        branchesLoading = false;
      }
    }
  }

  async function handleCreate(e: Event) {
    e.preventDefault();
    if (creating) return;
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedRoute = routeGeneration;
    pullListRequests.begin(expectedOwner, expectedRepo, shown);
    try {
      creating = true;
      error = '';
      const labelsShown = permission.canWrite && !labelsLoading && !labelsError;
      const picked = labelsShown ? newLabels.filter((name) => labelColors.has(name)) : [];
      await pulls.create(expectedOwner, expectedRepo, {
        title: newTitle,
        body: newBody || undefined,
        head_branch: newHead,
        head_owner: headIsFork ? headRepoOwner : null,
        base_branch: newBase,
        draft: newDraft,
        ...(picked.length > 0 ? { labels: picked } : {}),
      });
      if (!isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) return;
      showCreate = false;
      newTitle = '';
      newBody = '';
      newDraft = false;
      newLabels = [];
      // The new one is at the top of the first page.
      if (currentPage > 1) await goto(pageHref(1), { reset: false });
      else await loadPRs(expectedOwner, expectedRepo, filterState, filterMilestoneId, filterLabel, 1, expectedRoute);
    } catch (e: any) {
      if (isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) error = e.message;
    } finally {
      if (isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) creating = false;
    }
  }

  async function openCreate() {
    if (showCreate) {
      showCreate = false;
      return;
    }
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedRoute = routeGeneration;
    try {
      if (!templateLoaded) {
        const template = await pulls.template(expectedOwner, expectedRepo);
        if (!isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) return;
        if (template?.content && !newBody) newBody = template.content;
        templateLoaded = true;
      }
      showCreate = true;
    } catch (e: any) {
      if (isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) error = e.message;
    }
  }
</script>

<svelte:head>
  <title>{t('pulls.title')} · {owner}/{repo} · Plombir Git</title>
</svelte:head>

<div class="page-container">
  <RepoHeader {owner} {repo} activeTab="pulls" starsCount={0} />

  <div class="gh-toolbar pulls-toolbar">
    <div class="filter-tabs">
      <button
        class="filter-btn btn btn-outline btn-sm"
        class:active={filterState === 'open'}
        onclick={() => selectFilter('open')}
      >
        {t('pulls.tabs.open')}
      </button>
      <button
        class="filter-btn btn btn-outline btn-sm"
        class:active={filterState === 'closed'}
        onclick={() => selectFilter('closed')}
      >
        {t('pulls.tabs.closed')}
      </button>
      <button
        class="filter-btn btn btn-outline btn-sm"
        class:active={filterState === 'merged'}
        onclick={() => selectFilter('merged')}
      >
        {t('pulls.tabs.merged')}
      </button>
    </div>
    <div class="toolbar-controls">
      {#if labelOptions.length > 0 || filterLabel !== undefined}
        <select
          class="label-filter-select"
          aria-label={t('pulls.filter_label')}
          value={filterLabel ?? ''}
          onchange={(event) => selectLabelFilter(event.currentTarget.value)}
        >
          <option value="">{t('pulls.all_labels')}</option>
          {#if filterLabel !== undefined && !labelOptions.some((label) => label.name === filterLabel)}
            <option value={filterLabel}>{filterLabel}</option>
          {/if}
          {#each labelOptions as label (label.id)}
            <option value={label.name}>{label.name}</option>
          {/each}
        </select>
      {/if}
      <button class="btn-primary" onclick={openCreate}>
        {t('pulls.new')}
      </button>
    </div>
  </div>

  {#if filterMilestoneId !== undefined}
    <div class="milestone-filter-banner">
      <span>{t('milestones.filtered_by', { title: filterMilestoneTitle ?? `#${filterMilestoneId}` })}</span>
      <div class="milestone-filter-actions">
        <a href={`/${owner}/${repo}/issues?milestone_id=${filterMilestoneId}`}>{t('milestones.view_issues')}</a>
        <a href={pageHref(1, filterState, null, filterLabel ?? null)}>{t('milestones.clear_filter')}</a>
      </div>
    </div>
  {/if}

  {#if filterLabel !== undefined}
    <div class="milestone-filter-banner label-filter-banner">
      <span>
        {t('pulls.filtered_by_label', { label: filterLabel })}
      </span>
      <div class="milestone-filter-actions">
        <a href={pageHref(1, filterState, filterMilestoneId ?? null, null)}>{t('milestones.clear_filter')}</a>
      </div>
    </div>
  {/if}

  {#if showCreate}
    <div class="create-form gh-card">
      <h2>{t('pulls.create_form.title')}</h2>
      {#if branchesError}
        <ErrorBanner class="branch-load-error">
          <span>{t('pulls.create_form.branches_unavailable')}</span>
          <button
            type="button"
            class="btn btn-sm btn-outline"
            onclick={() => loadBranches(owner, repo, routeGeneration)}
            disabled={branchesLoading}
          >
            {t('common.retry')}
          </button>
        </ErrorBanner>
      {/if}
      <form onsubmit={handleCreate}>
        <div class="head-repo-row">
          <label>
            {t('pulls.create_form.head_repository')}
            <select
              class="head-repo-select"
              value={headRepoOwner}
              onchange={(event) => selectHeadRepo(event.currentTarget.value)}
              disabled={creating}
            >
              <option value="">{owner}/{repo}</option>
              {#each headRepoOptions as option (option.owner)}
                <option value={option.owner}>
                  {option.owner}/{repo}{option.mine ? ` ${t('pulls.create_form.your_fork')}` : ''}
                </option>
              {/each}
            </select>
          </label>
          {#if forksError}
            <span class="forks-note" role="status">{t('pulls.create_form.forks_unavailable')}</span>
          {/if}
        </div>
        {#if headIsFork && headBranchesError}
          <ErrorBanner class="branch-load-error head-branch-error">
            <span>{t('pulls.create_form.fork_branches_unavailable')}</span>
            <button
              type="button"
              class="btn btn-sm btn-outline"
              onclick={() => loadHeadBranches(headRepoOwner, owner, repo, routeGeneration)}
              disabled={headBranchesLoading}
            >
              {t('common.retry')}
            </button>
          </ErrorBanner>
        {/if}
        <div class="branch-row">
          <label>
            {t('pulls.create_form.from')}
            <select
              bind:value={newHead}
              required
              disabled={creating || headBranchesBusy || (headIsFork ? !!headBranchesError : !!branchesError)}
            >
              <option value="" disabled selected>{t('pulls.create_form.select_branch')}</option>
              {#each headBranchOptions as b}
                <option value={b.name}>{b.name}</option>
              {/each}
            </select>
          </label>
          <span class="arrow" aria-hidden="true">→</span>
          <label>
            {t('pulls.create_form.into')}
            <select bind:value={newBase} required disabled={creating || branchesLoading || !!branchesError}>
              {#each branches as b}
                <option value={b.name}>{b.name} {b.is_default ? t('repo.browser.default_branch') : ''}</option>
              {/each}
            </select>
          </label>
        </div>
        {#if compareLink}
          <a class="compare-link" href={compareLink}>{t('pulls.create_form.compare')}</a>
        {/if}
        <label>
          {t('pulls.create_form.title_label')}
          <input type="text" bind:value={newTitle} required placeholder={t('pulls.create_form.title_placeholder')} disabled={creating} />
        </label>
        <label>
          {t('pulls.create_form.description')} <span class="optional">{t('pulls.create_form.description_hint')}</span>
          <textarea bind:value={newBody} rows="4" placeholder={t('pulls.create_form.description_placeholder')} disabled={creating}></textarea>
        </label>
        <label class="draft-option">
          <input type="checkbox" bind:checked={newDraft} disabled={creating} />
          <span>{t('pulls.create_form.draft')}</span>
        </label>
        {#if permission.canWrite && !labelsLoading && !labelsError && labelOptions.length > 0}
          <fieldset class="create-labels-picker" disabled={creating}>
            <legend>{t('pulls.labels.title')}</legend>
            <div class="create-labels-grid">
              {#each labelOptions as label (label.id)}
                <label class="create-label-option">
                  <input
                    type="checkbox"
                    checked={newLabels.includes(label.name)}
                    onchange={(event) => toggleNewLabel(label.name, event.currentTarget.checked)}
                  />
                  <span
                    class="create-label-dot"
                    style={`background-color: ${safeHexColor(label.color, '#888888')}`}
                    aria-hidden="true"
                  ></span>
                  <span>{label.name}</span>
                </label>
              {/each}
            </div>
          </fieldset>
        {/if}
        <div class="form-actions">
          <button
            type="submit"
            class="btn-primary"
            disabled={creating || branchesLoading || !!branchesError || headBranchesBusy || (headIsFork && !!headBranchesError) || !newHead}
          >{t('pulls.create_form.submit')}</button>
          <button type="button" class="btn-secondary" onclick={() => showCreate = false}>{t('pulls.create_form.cancel')}</button>
        </div>
      </form>
    </div>
  {/if}

  {#if error}
    <ErrorBanner message={error} />
  {/if}

  {#if loading && prList.length === 0}
    <p class="text-secondary">{t('common.loading')}</p>
  {:else if prList.length === 0}
    <div class="empty"><p>{t('pulls.empty', { state: t(`pulls.state_label.${filterState}`, undefined, formatTranslationFallback(filterState)) })}</p></div>
  {:else}
    <div class="pr-list gh-list" aria-busy={loading}>
      {#each prList as pr (pr.id)}
        <a href={`/${owner}/${repo}/pulls/${pr.number}`} class="pr-item gh-list-item">
          <span class="pr-icon">
            {pr.state === 'merged' ? '⊛' : pr.state === 'closed' ? '✓' : '⑂'}
          </span>
          <div class="pr-info">
            <div class="pr-title">
              <span class="pr-title-text">{pr.title}</span>
              {#if pr.is_draft}<span class="draft-badge">{t('pulls.draft')}</span>{/if}
              {#if Array.isArray(pr.labels) && pr.labels.length > 0}
                {#each pr.labels as name (name)}
                  <LabelChip {name} color={labelColors.get(name) ?? null} />
                {/each}
              {/if}
            </div>
            <div class="pr-meta">
              {t('pulls.meta', { number: pr.number, date: formatDate(pr.created_at), author: pr.author || t('common.unknown') })}<BotBadge owner={pr.author_bot_owner} link={false} /><ImportedBadge login={pr.original_author} service={pr.original_service} />
              <span class="branch-label">{headLabel(pr, (branch) => t('pulls.branch_of_a_fork', { branch }))}</span> → <span class="branch-label">{pr.base_branch}</span>
            </div>
          </div>
        </a>
      {/each}
    </div>
  {/if}

  <Pagination page={currentPage} {totalPages} href={pageHref} label={t('pulls.title')} />
</div>

<style>
  .pulls-toolbar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    flex-wrap: wrap;
    margin-bottom: 16px;
  }

  .toolbar-controls {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
    max-width: 100%;
  }

  .label-filter-select {
    max-width: 100%;
    padding: 5px 10px;
    border: 1px solid var(--control-border);
    border-radius: var(--radius);
    background: var(--bg-primary);
    color: var(--text-primary);
    font-size: 13px;
  }

  .create-labels-picker {
    border: 1px solid var(--border);
    border-radius: var(--radius);
    padding: 10px 12px;
    margin: 0;
  }
  .create-labels-picker legend {
    font-size: 13px;
    font-weight: 600;
    padding: 0 4px;
  }
  .create-labels-grid {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    margin-top: 6px;
  }
  .create-label-option {
    flex-direction: row;
    align-items: center;
    gap: 6px;
    padding: 3px 8px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--bg-secondary);
    font-size: 12px;
    font-weight: 500;
    cursor: pointer;
  }
  .create-label-option input {
    width: auto;
    margin: 0;
  }
  .create-label-dot {
    width: 10px;
    height: 10px;
    border-radius: 50%;
    flex-shrink: 0;
  }

  .milestone-filter-banner {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 8px 12px;
    margin-bottom: 14px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--bg-secondary);
    font-size: 13px;
  }

  .milestone-filter-actions {
    display: flex;
    gap: 12px;
  }

  .milestone-filter-actions a {
    color: var(--accent);
    text-decoration: none;
  }

  .milestone-filter-actions a:hover {
    text-decoration: underline;
  }

  .filter-tabs {
    display: flex;
    gap: 6px;
    flex-wrap: wrap;
  }
  .filter-btn {
    color: var(--text-secondary);
  }
  .filter-btn.active { color: var(--text-primary); background: var(--bg-secondary); font-weight: 600; }
  .filter-btn:hover { background: var(--bg-hover); }

  .btn-primary {
    padding: 6px 16px;
    background: var(--fill-accent);
    color: var(--on-fill);
    border: 1px solid var(--fill-accent);
    border-radius: var(--radius);
    font-size: 14px;
    font-weight: 600;
    cursor: pointer;
  }
  .btn-primary:hover { background: var(--fill-accent-hover); }
  .btn-primary:disabled { opacity: 0.5; }

  .btn-secondary {
    padding: 6px 16px;
    background: none;
    color: var(--text-primary);
    border: 1px solid var(--border);
    border-radius: var(--radius);
    font-size: 14px;
    cursor: pointer;
  }

  .create-form {
    padding: 20px;
    margin-bottom: 24px;
  }
  h2 { font-size: 18px; margin-bottom: 16px; }
  form { display: flex; flex-direction: column; gap: 14px; }
  label { display: flex; flex-direction: column; gap: 6px; font-size: 13px; font-weight: 600; }
  .optional { font-weight: 400; color: var(--text-muted); }
  .draft-option { flex-direction: row; align-items: center; font-weight: 500; }
  .draft-option input { width: auto; }
  select { padding: 6px 10px; }
  textarea { font-family: var(--font-mono); font-size: 13px; resize: vertical; }

  .branch-row {
    display: flex;
    flex-wrap: wrap;
    align-items: flex-end;
    gap: 12px;
  }
  .branch-row label, .head-repo-row label { min-width: 0; max-width: 100%; }
  .branch-row select, .head-repo-row select { max-width: 100%; }
  .arrow { font-size: 20px; color: var(--text-muted); margin-bottom: 8px; }

  .head-repo-row {
    display: flex;
    align-items: flex-end;
    gap: 12px;
    flex-wrap: wrap;
  }
  .forks-note { font-size: 12px; color: var(--text-muted); margin-bottom: 8px; }
  .compare-link { align-self: flex-start; font-size: 13px; }

  .form-actions { display: flex; gap: 8px; margin-top: 8px; }
.empty { text-align: center; padding: 48px; color: var(--text-secondary); }

  .pr-item {
    display: flex;
    align-items: flex-start;
    gap: 10px;
    padding: 12px 16px;
    border-bottom: 1px solid var(--border-light);
    text-decoration: none;
    color: var(--text-primary);
  }
  .pr-item:last-child { border-bottom: none; }
  .pr-item:hover { background: var(--bg-secondary); text-decoration: none; }

  .pr-icon { font-size: 14px; margin-top: 3px; color: var(--green); }

  .pr-info { min-width: 0; flex: 1; }
  .pr-title {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 4px;
    font-weight: 600;
    font-size: 15px;
    overflow-wrap: anywhere;
  }
  .pr-title :global(.label-chip) { margin-left: 0; }
  .draft-badge { padding: 1px 6px; border: 1px solid var(--border); border-radius: 10px; color: var(--text-secondary); font-size: 11px; }
  .pr-meta { font-size: 12px; color: var(--text-muted); margin-top: 2px; }

  .branch-label {
    display: inline-block;
    padding: 0 6px;
    border: 1px solid var(--border);
    border-radius: 4px;
    font-family: var(--font-mono);
    font-size: 11px;
    color: var(--accent);
  }
</style>
