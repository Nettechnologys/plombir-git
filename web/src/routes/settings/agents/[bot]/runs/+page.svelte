<script lang="ts">
  import { page } from '$app/state';
  import { goto } from '$app/navigation';
  import {
    agentRunLogHref,
    agentRuns,
    formatRunDuration,
    type AgentRun,
  } from '#lib/api/client.svelte';
  import { LatestRequestFence } from '#lib/asyncStateOwnership';
  import { isAuthReady, isLoggedIn } from '#lib/stores/auth.svelte';
  import ErrorBanner from '#lib/components/ErrorBanner.svelte';
  import { createT, formatDate, formatTranslationFallback } from '#lib/i18n';

  // The bot's owner reads every run of it here (ADR-0001 D10,
  // card_f07e83bd6bf4): status, where it worked, its pull request, how long it
  // took and why it failed — and may cancel one still under way, through the
  // bot: the run is theirs to stop also where they cannot read the repository
  // (card_e574bdc1b5c0).
  const t = createT();

  let bot = $derived(page.params.bot!);
  let runList = $state<AgentRun[]>([]);
  let loading = $state(true);
  let error = $state('');
  let cancellingRunId = $state<number | null>(null);
  const runRequests = new LatestRequestFence<string>();

  $effect(() => {
    const expectedBot = bot;
    if (!isAuthReady()) return;
    if (!isLoggedIn()) {
      goto('/login');
      return;
    }
    runList = [];
    error = '';
    void loadRuns(expectedBot);
  });

  async function loadRuns(expectedBot: string) {
    const claim = runRequests.begin(expectedBot);
    try {
      loading = true;
      const next = await agentRuns.forBot(expectedBot);
      if (runRequests.owns(claim, bot)) runList = Array.isArray(next) ? next : [];
    } catch (err: any) {
      if (runRequests.owns(claim, bot)) error = err?.message ?? String(err);
    } finally {
      if (runRequests.owns(claim, bot)) loading = false;
    }
  }

  async function cancelRun(run: AgentRun) {
    if (cancellingRunId !== null) return;
    const expectedBot = bot;
    cancellingRunId = run.id;
    error = '';
    try {
      await agentRuns.cancelForBot(expectedBot, run.id);
      // `200` is this request ending the run: the row says so without asking
      // the whole list again.
      if (expectedBot === bot) {
        runList = runList.map((candidate) =>
          candidate.id === run.id
            ? { ...candidate, status: 'cancelled', active: false, can_cancel: false }
            : candidate,
        );
      }
    } catch (err: any) {
      if (expectedBot === bot) error = err?.message || t('agent_runs.cancel_failed');
    } finally {
      if (expectedBot === bot) cancellingRunId = null;
    }
  }
</script>

<svelte:head>
  <title>{t('agent_runs.page_title', { bot })} · Plombir Git</title>
</svelte:head>

<div class="page-container agent-runs-page">
  <p class="back"><a href="/settings/agents">{t('agent_runs.back')}</a></p>
  <header class="page-header">
    <h1>{t('agent_runs.page_title', { bot })}</h1>
    <p>{t('agent_runs.page_intro')}</p>
  </header>

  {#if error}
    <ErrorBanner message={error} />
  {/if}

  {#if loading}
    <p class="muted">{t('common.loading')}</p>
  {:else if runList.length === 0}
    <div class="empty-state">{t('agent_runs.empty')}</div>
  {:else}
    <div class="table-wrap">
      <table class="run-table">
        <thead>
          <tr>
            <th>{t('agent_runs.col_status')}</th>
            <th>{t('agent_runs.col_where')}</th>
            <th>{t('agent_runs.col_result')}</th>
            <th>{t('agent_runs.col_duration')}</th>
            <th>{t('agent_runs.col_started')}</th>
            <th></th>
          </tr>
        </thead>
        <tbody>
          {#each runList as run (run.id)}
            <tr class="agent-run" data-run={run.id} data-status={run.status}>
              <td>
                <span class="agent-run-status status-{run.status}">
                  {t(`agent_runs.status.${run.status}`, undefined, formatTranslationFallback(run.status))}
                </span>
              </td>
              <td>
                {#if run.repository}
                  <a href={`/${run.repository}`}>{run.repository}</a>
                  {#if run.issue_number !== null}
                    · <a class="agent-run-issue" href={`/${run.repository}/issues/${run.issue_number}`}>
                      {t('agent_runs.issue', { number: run.issue_number })}
                    </a>
                  {/if}
                {/if}
              </td>
              <td>
                {#if run.pull_request_number !== null && run.repository}
                  <a class="agent-run-pr" href={`/${run.repository}/pulls/${run.pull_request_number}`}>
                    {t('agent_runs.pull_request', { number: run.pull_request_number })}
                  </a>
                {/if}
                {#if run.question && run.issue_number !== null && run.repository}
                  {#if run.question.comment_id !== null}
                    <a class="agent-run-question" href={`/${run.repository}/issues/${run.issue_number}#comment-${run.question.comment_id}`}>
                      {run.question.waiting ? t('agent_runs.question_waiting') : t('agent_runs.question')}
                    </a>
                  {:else}
                    <span class="agent-run-question">{t('agent_runs.question_deleted')}</span>
                  {/if}
                {/if}
                {#if run.created_issues?.length && run.repository}
                  <div class="agent-run-created-issues">
                    {#each run.created_issues as created (created.number)}
                      <a class="agent-run-created-issue" href={`/${run.repository}/issues/${created.number}`}>
                        {t('agent_runs.issue', { number: created.number })}
                      </a>
                    {/each}
                  </div>
                {/if}
                {#if run.failure_reason && run.status !== 'succeeded'}
                  <div class="agent-run-reason">{run.failure_reason}</div>
                {/if}
                {#if run.pipeline_id !== null && run.repository}
                  <div>
                    <a class="agent-run-log" href={agentRunLogHref(run.repository, run.pipeline_id)}>
                      {run.active ? t('agent_runs.live_log') : t('agent_runs.log')}
                    </a>
                  </div>
                {/if}
              </td>
              <td class="agent-run-duration">{formatRunDuration(run.duration_secs)}</td>
              <td>{formatDate(run.created_at)}</td>
              <td>
                {#if run.can_cancel && run.active}
                  <button
                    type="button"
                    class="btn cancel-run"
                    onclick={() => cancelRun(run)}
                    disabled={cancellingRunId !== null}
                  >
                    {cancellingRunId === run.id ? t('agent_runs.cancelling') : t('agent_runs.cancel')}
                  </button>
                {/if}
              </td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {/if}
</div>

<style>
  .agent-runs-page { max-width: 1080px; }
  .back { margin: 0 0 12px; }
  .page-header { margin-bottom: 16px; }
  h1 { margin: 0 0 6px; font-size: 28px; }
  .page-header p, .muted { margin: 0; color: var(--text-secondary); }
  .table-wrap { overflow-x: auto; }
  .run-table { width: 100%; border-collapse: collapse; font-size: 13px; }
  .run-table th, .run-table td {
    text-align: left;
    padding: 8px 10px;
    border-bottom: 1px solid var(--border);
    vertical-align: top;
  }
  .agent-run-status {
    border-radius: 999px;
    padding: 2px 8px;
    font-size: 12px;
    font-weight: 600;
    white-space: nowrap;
    background: var(--bg-secondary);
  }
  .agent-run-status.status-succeeded { color: var(--success-text); }
  .agent-run-status.status-asked { color: var(--warning-text); }
  .agent-run-status.status-failed,
  .agent-run-status.status-timed_out { color: var(--danger-text); }
  .agent-run-reason { color: var(--danger-text); }
  .agent-run-created-issues { display: flex; flex-wrap: wrap; gap: 6px; }
  .agent-run-duration { white-space: nowrap; }
</style>
