<script lang="ts">
  import { page } from '$app/state';
  import RepoHeader from '#lib/components/RepoHeader.svelte';
  import {
    buildMilestoneCreatePayload,
    buildMilestoneUpdatePayload,
    dueDateForInput,
    milestones,
    type Milestone,
    type MilestoneFormState,
  } from '#lib/api/client.svelte';
  import { viewerPermission } from '#lib/viewerPermission.svelte';
  import {
    LatestRepositoryRequestFence,
    LatestRepositoryResourceRequestFence,
  } from '#lib/asyncStateOwnership';
  import { createT, formatDate, formatTranslationFallback } from '#lib/i18n';
  import ConfirmModal from '#lib/components/ConfirmModal.svelte';
  import { createConfirmer } from '#lib/confirm.svelte';
  import ErrorBanner from '#lib/components/ErrorBanner.svelte';
  import { focusHold } from '#lib/focusHold';
  import Markdown from '#lib/components/Markdown.svelte';

  const t = createT();
  const confirmer = createConfirmer();
  const owner = $derived(page.params.owner!);
  const repo = $derived(page.params.repo!);

  let milestoneList = $state<Milestone[]>([]);
  let loading = $state(true);
  let mutationBusy = $state(false);
  let editingLoading = $state(false);
  let error = $state('');
  let filter = $state<'all' | Milestone['state']>('open');
  let editingId = $state<number | null>(null);
  let form = $state<MilestoneFormState>(emptyForm());
  // Creating, editing, closing and deleting milestones is behind `RepoWrite`
  // (card_3625a7b89abb); a reader sees the list without the controls.
  const permission = viewerPermission(() => owner, () => repo);
  let canWrite = $derived(permission.canWrite);
  const milestoneListRequests = new LatestRepositoryRequestFence();
  const milestoneDetailRequests = new LatestRepositoryResourceRequestFence<number>();
  let routeGeneration = 0;
  const focus = focusHold();

  const visibleMilestones = $derived(
    filter === 'all' ? milestoneList : milestoneList.filter((milestone) => milestone.state === filter)
  );

  $effect(() => {
    const expectedOwner = owner;
    const expectedRepo = repo;
    routeGeneration += 1;
    milestoneList = [];
    editingId = null;
    form = emptyForm();
    mutationBusy = false;
    editingLoading = false;
    error = '';
    loading = true;
    void loadMilestones(expectedOwner, expectedRepo, routeGeneration);
  });

  function emptyForm(): MilestoneFormState {
    return { title: '', description: '', dueDate: '', state: 'open' };
  }

  type MilestoneRoute = Readonly<{ owner: string; repo: string; generation: number }>;

  function currentRoute(): MilestoneRoute {
    return { owner, repo, generation: routeGeneration };
  }

  function isCurrentRoute(route: MilestoneRoute) {
    return routeGeneration === route.generation && owner === route.owner && repo === route.repo;
  }

  async function loadMilestones(
    expectedOwner = owner,
    expectedRepo = repo,
    expectedRoute = routeGeneration,
  ) {
    const route = { owner: expectedOwner, repo: expectedRepo, generation: expectedRoute };
    if (!isCurrentRoute(route)) return;
    const claim = milestoneListRequests.begin(expectedOwner, expectedRepo);
    loading = true;
    try {
      const nextMilestones = await milestones.list(expectedOwner, expectedRepo);
      if (milestoneListRequests.owns(claim, owner, repo) && isCurrentRoute(route)) {
        milestoneList = nextMilestones;
      }
    } catch (e: any) {
      if (milestoneListRequests.owns(claim, owner, repo) && isCurrentRoute(route)) {
        error = e.message;
      }
    } finally {
      if (milestoneListRequests.owns(claim, owner, repo) && isCurrentRoute(route)) {
        loading = false;
      }
    }
  }

  function endMutation(route: MilestoneRoute) {
    if (!isCurrentRoute(route)) return;
    mutationBusy = false;
    // The change took the place of a read that was under way: it is still owed.
    if (loading) void loadMilestones(route.owner, route.repo, route.generation);
    void focus.giveBack();
  }

  function milestoneProgress(milestone: Milestone): { open: number; closed: number; percent: number } {
    const open = milestone.open_issues ?? 0;
    const closed = milestone.closed_issues ?? 0;
    const total = open + closed;
    return {
      open,
      closed,
      percent: total > 0 ? Math.round((closed / total) * 100) : 0,
    };
  }

  function milestoneIssuesHref(milestoneId: number): string {
    return `/${owner}/${repo}/issues?milestone_id=${milestoneId}`;
  }

  function milestonePullsHref(milestoneId: number): string {
    return `/${owner}/${repo}/pulls?milestone_id=${milestoneId}`;
  }

  function startCreate() {
    editingId = null;
    form = emptyForm();
  }

  async function startEdit(milestone: Milestone) {
    if (mutationBusy) return;
    const route = currentRoute();
    const expectedId = milestone.id;
    const claim = milestoneDetailRequests.begin(route.owner, route.repo, expectedId);
    editingLoading = true;
    error = '';
    try {
      milestone = await milestones.get(route.owner, route.repo, expectedId);
    } catch (e: any) {
      if (
        milestoneDetailRequests.owns(claim, owner, repo, expectedId) &&
        isCurrentRoute(route)
      ) {
        error = e.message;
      }
      return;
    } finally {
      if (
        milestoneDetailRequests.owns(claim, owner, repo, expectedId) &&
        isCurrentRoute(route)
      ) {
        editingLoading = false;
      }
    }

    if (!milestoneDetailRequests.owns(claim, owner, repo, expectedId) || !isCurrentRoute(route)) return;

    editingId = milestone.id;
    form = {
      title: milestone.title,
      description: milestone.description || '',
      dueDate: dueDateForInput(milestone.due_date),
      state: milestone.state,
    };
  }

  async function saveMilestone(event: SubmitEvent) {
    event.preventDefault();
    if (mutationBusy || !form.title.trim()) return;

    const route = currentRoute();
    const expectedEditingId = editingId;
    const formSnapshot = { ...form };
    milestoneListRequests.begin(route.owner, route.repo);
    focus.take();
    mutationBusy = true;
    error = '';
    try {
      if (expectedEditingId === null) {
        await milestones.create(route.owner, route.repo, buildMilestoneCreatePayload(formSnapshot));
      } else {
        await milestones.update(
          route.owner,
          route.repo,
          expectedEditingId,
          buildMilestoneUpdatePayload(formSnapshot),
        );
      }
      if (!isCurrentRoute(route)) return;
      startCreate();
      await loadMilestones(route.owner, route.repo, route.generation);
    } catch (e: any) {
      if (isCurrentRoute(route)) error = e.message;
    } finally {
      endMutation(route);
    }
  }

  async function toggleState(milestone: Milestone) {
    if (mutationBusy) return;
    const route = currentRoute();
    milestoneListRequests.begin(route.owner, route.repo);
    focus.take();
    mutationBusy = true;
    error = '';
    try {
      await milestones.update(route.owner, route.repo, milestone.id, {
        state: milestone.state === 'open' ? 'closed' : 'open',
      });
      if (!isCurrentRoute(route)) return;
      await loadMilestones(route.owner, route.repo, route.generation);
    } catch (e: any) {
      if (isCurrentRoute(route)) error = e.message;
    } finally {
      endMutation(route);
    }
  }

  async function deleteMilestone(milestone: Milestone) {
    if (mutationBusy || !(await confirmer.ask({
      title: t('milestones.delete_confirm_title'),
      message: t('milestones.delete_confirm', { title: milestone.title }),
      confirmLabel: t('common.delete'),
    }))) return;

    const route = currentRoute();
    milestoneListRequests.begin(route.owner, route.repo);
    focus.take();
    mutationBusy = true;
    error = '';
    try {
      await milestones.delete(route.owner, route.repo, milestone.id);
      if (!isCurrentRoute(route)) return;
      if (editingId === milestone.id) startCreate();
      await loadMilestones(route.owner, route.repo, route.generation);
    } catch (e: any) {
      if (isCurrentRoute(route)) error = e.message;
    } finally {
      endMutation(route);
    }
  }
</script>

<svelte:head>
  <title>{t('milestones.title')} · {owner}/{repo} · Plombir Git</title>
</svelte:head>

<div class="page-container">
  <RepoHeader {owner} {repo} activeTab="milestones" />

  <div class="page-header">
    <div>
      <h1>{t('milestones.title')}</h1>
      <p>{t('milestones.description')}</p>
    </div>
    <select bind:value={filter} aria-label={t('milestones.filter')}>
      <option value="open">{t('milestones.open')}</option>
      <option value="closed">{t('milestones.closed')}</option>
      <option value="all">{t('milestones.all')}</option>
    </select>
  </div>

  {#if error}
    <ErrorBanner message={error} />
  {/if}

  {#if canWrite}
  <section class="editor">
    <h2>{editingId === null ? t('milestones.create') : t('milestones.edit')}</h2>
    <form onsubmit={saveMilestone}>
      <div class="form-grid">
        <label>
          {t('milestones.name')}
          <input bind:value={form.title} required disabled={mutationBusy || editingLoading} />
        </label>
        <label>
          {t('milestones.due_date')}
          <input type="date" bind:value={form.dueDate} disabled={mutationBusy || editingLoading} />
        </label>
      </div>
      <label>
        {t('milestones.details')}
        <textarea bind:value={form.description} rows="3" disabled={mutationBusy || editingLoading}></textarea>
      </label>
      <label class="state-field">
        {t('milestones.state')}
        <select bind:value={form.state} disabled={mutationBusy || editingLoading}>
          <option value="open">{t('milestones.open')}</option>
          <option value="closed">{t('milestones.closed')}</option>
        </select>
      </label>
      <div class="form-actions">
        <button class="btn-primary" type="submit" disabled={mutationBusy || editingLoading || !form.title.trim()}>
          {mutationBusy ? t('common.loading') : t('common.save')}
        </button>
        {#if editingId !== null}
          <button class="btn-outline" type="button" onclick={startCreate} disabled={mutationBusy || editingLoading}>
            {t('common.cancel')}
          </button>
        {/if}
      </div>
    </form>
  </section>
  {/if}

  {#if loading && milestoneList.length === 0}
    <p class="loading">{t('common.loading')}</p>
  {:else if visibleMilestones.length === 0}
    <div class="empty">{t('milestones.empty')}</div>
  {:else}
    <div class="milestone-list">
      {#each visibleMilestones as milestone (milestone.id)}
        {@const progress = milestoneProgress(milestone)}
        <article class="milestone">
          <div class="milestone-main">
            <div class="milestone-title-row">
              <h2>
                <a class="milestone-link" href={milestoneIssuesHref(milestone.id)}>
                  {milestone.title}
                </a>
              </h2>
              <span class:closed={milestone.state === 'closed'} class="state-badge">
                {t(`milestones.${milestone.state}`, undefined, formatTranslationFallback(milestone.state))}
              </span>
            </div>
            {#if milestone.description}
              <div class="milestone-description"><Markdown text={milestone.description} /></div>
            {/if}
            <div class="milestone-progress">
              <div
                class="progress-bar"
                role="progressbar"
                aria-valuenow={progress.percent}
                aria-valuemin={0}
                aria-valuemax={100}
                aria-label={t('milestones.progress_label', { title: milestone.title, percent: progress.percent })}
              >
                <div class="progress-fill" style={`width: ${progress.percent}%`}></div>
              </div>
              <div class="milestone-stats">
                <span class="progress-percent">{t('milestones.progress', { percent: progress.percent })}</span>
                <span>{t('milestones.open_count', { count: progress.open })}</span>
                <span>{t('milestones.closed_count', { count: progress.closed })}</span>
                <a class="milestone-filter-link" href={milestoneIssuesHref(milestone.id)} aria-label={t('milestones.view_issues_for', { title: milestone.title })}>
                  {t('milestones.view_issues')}
                </a>
                <a class="milestone-filter-link" href={milestonePullsHref(milestone.id)} aria-label={t('milestones.view_pulls_for', { title: milestone.title })}>
                  {t('milestones.view_pulls')}
                </a>
              </div>
            </div>
            <div class="milestone-meta">
              {milestone.due_date
                ? t('milestones.due', { date: formatDate(milestone.due_date) })
                : t('milestones.no_due_date')}
            </div>
          </div>
          {#if canWrite}
            <div class="milestone-actions">
              <button class="btn-outline" onclick={() => startEdit(milestone)} disabled={mutationBusy || editingLoading}>{t('common.edit')}</button>
              <button class="btn-outline" onclick={() => toggleState(milestone)} disabled={mutationBusy || editingLoading}>
                {milestone.state === 'open' ? t('milestones.close') : t('milestones.reopen')}
              </button>
              <button class="btn-danger" onclick={() => deleteMilestone(milestone)} disabled={mutationBusy || editingLoading}>{t('common.delete')}</button>
            </div>
          {/if}
        </article>
      {/each}
    </div>
  {/if}
</div>

<ConfirmModal {confirmer} />

<style>
  .page-header { display: flex; align-items: flex-start; justify-content: space-between; gap: 16px; margin-bottom: 20px; }
  .page-header h1 { margin: 0; font-size: 24px; }
  .page-header p { margin: 6px 0 0; color: var(--text-secondary); }
  select, input, textarea {
    border: 1px solid var(--control-border); border-radius: var(--radius); background: var(--bg-primary);
    color: var(--text-primary); padding: 7px 10px; box-sizing: border-box;
  }
  .editor { border: 1px solid var(--border); border-radius: var(--radius); padding: 16px; margin-bottom: 20px; }
  .editor h2 { font-size: 16px; margin: 0 0 12px; }
  .editor label { display: flex; flex-direction: column; gap: 5px; font-size: 13px; color: var(--text-secondary); }
  .editor textarea { width: 100%; resize: vertical; margin-top: 12px; }
  .form-grid { display: grid; grid-template-columns: 2fr 1fr; gap: 12px; }
  .state-field { max-width: 180px; margin-top: 12px; }
  .form-actions, .milestone-actions { display: flex; gap: 8px; margin-top: 12px; flex-wrap: wrap; }
  .loading, .empty { color: var(--text-secondary); text-align: center; padding: 40px; }
  .milestone-list { display: flex; flex-direction: column; gap: 10px; }
  .milestone { display: flex; justify-content: space-between; gap: 16px; border: 1px solid var(--border); border-radius: var(--radius); padding: 14px 16px; }
  .milestone-main { min-width: 0; flex: 1; }
  .milestone-title-row { display: flex; align-items: center; gap: 8px; }
  .milestone h2 { margin: 0; font-size: 16px; }
  .milestone-link { color: var(--text-primary); text-decoration: none; }
  .milestone-link:hover { color: var(--accent); text-decoration: underline; }
  .milestone-description { margin: 8px 0; color: var(--text-secondary); }
  .milestone-progress { margin: 10px 0 6px; max-width: 420px; }
  .progress-bar { height: 8px; border-radius: 999px; background: var(--bg-secondary); overflow: hidden; }
  .progress-fill { height: 100%; background: var(--fill-accent); transition: width 0.2s ease; }
  .milestone-stats { display: flex; flex-wrap: wrap; gap: 10px; align-items: center; margin-top: 6px; font-size: 12px; color: var(--text-secondary); }
  .progress-percent { font-weight: 600; color: var(--text-primary); }
  .milestone-filter-link { color: var(--accent); text-decoration: none; }
  .milestone-filter-link:hover { text-decoration: underline; }
  .milestone-meta { font-size: 12px; color: var(--text-muted); }
  .state-badge { border-radius: 10px; padding: 2px 8px; font-size: 11px; background: var(--success-bg); color: var(--success-text); }
  .state-badge.closed { background: var(--neutral-bg); color: var(--text-secondary); }
  .milestone-actions { align-items: flex-start; margin-top: 0; }
  button { border-radius: var(--radius); padding: 6px 12px; cursor: pointer; }
  .btn-primary { background: var(--fill-accent); border: 1px solid var(--fill-accent); color: var(--on-fill); }
  .btn-outline { background: none; border: 1px solid var(--border); color: var(--text-primary); }
  .btn-danger { background: none; border: 1px solid var(--red); color: var(--red); }
  button:disabled { opacity: 0.5; cursor: not-allowed; }
  @media (max-width: 700px) {
    .form-grid { grid-template-columns: 1fr; }
    .milestone { flex-direction: column; }
  }
</style>
