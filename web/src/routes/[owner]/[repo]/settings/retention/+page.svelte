<script lang="ts">
  import { page } from '$app/state';
  import { ciRetention, type CiRetentionPolicy } from '#lib/api/client.svelte';
  import ConfirmModal from '#lib/components/ConfirmModal.svelte';
  import ErrorBanner from '#lib/components/ErrorBanner.svelte';
  import { LatestRepositoryRequestFence } from '#lib/asyncStateOwnership';
  import { createConfirmer } from '#lib/confirm.svelte';
  import { createT } from '#lib/i18n';

  const t = createT();
  const confirmer = createConfirmer();

  const owner = $derived(page.params.owner!);
  const repo = $derived(page.params.repo!);
  let artifactDays = $state(30);
  let cacheDays = $state(7);
  // Empty: the setting of the server holds.
  let logDays = $state<number | null>(null);
  let defaultLogDays = $state<number | null>(null);
  let loading = $state(true);
  // The numbers above are placeholders until the policy is here: a form over
  // them would save the placeholders.
  let loaded = $state(false);
  let busy = $state(false);
  let error = $state('');
  let message = $state('');
  const policyRequests = new LatestRepositoryRequestFence();
  let routeGeneration = 0;

  $effect(() => {
    const expectedOwner = owner;
    const expectedRepo = repo;
    routeGeneration += 1;
    artifactDays = 30;
    cacheDays = 7;
    logDays = null;
    defaultLogDays = null;
    loading = true;
    loaded = false;
    busy = false;
    error = '';
    message = '';
    void load(expectedOwner, expectedRepo, routeGeneration);
  });

  function isCurrentRoute(expectedOwner: string, expectedRepo: string, expectedRoute: number) {
    return routeGeneration === expectedRoute && owner === expectedOwner && repo === expectedRepo;
  }

  function fillPolicy(policy: CiRetentionPolicy) {
    artifactDays = policy.artifact_retention_days;
    cacheDays = policy.cache_retention_days;
    logDays = policy.log_retention_days ?? null;
    defaultLogDays = policy.default_log_retention_days ?? null;
  }

  async function load(expectedOwner: string, expectedRepo: string, expectedRoute: number) {
    if (!isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) return;
    const claim = policyRequests.begin(expectedOwner, expectedRepo);
    try {
      loading = true;
      const policy = await ciRetention.get(expectedOwner, expectedRepo);
      if (policyRequests.owns(claim, owner, repo) && isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) {
        fillPolicy(policy);
        loaded = true;
        error = '';
      }
    } catch (e: any) {
      if (policyRequests.owns(claim, owner, repo) && isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) {
        error = e.message;
      }
    } finally {
      if (policyRequests.owns(claim, owner, repo) && isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) {
        loading = false;
      }
    }
  }

  function retry() {
    error = '';
    void load(owner, repo, routeGeneration);
  }

  async function save(event: SubmitEvent) {
    event.preventDefault();
    if (busy) return;
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedRoute = routeGeneration;
    const claim = policyRequests.begin(expectedOwner, expectedRepo);
    const policy = {
      artifact_retention_days: artifactDays,
      cache_retention_days: cacheDays,
      log_retention_days: logDays ?? null,
    };
    try {
      busy = true;
      error = '';
      message = '';
      const updated = await ciRetention.update(expectedOwner, expectedRepo, policy);
      if (policyRequests.owns(claim, owner, repo) && isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) {
        fillPolicy(updated);
        message = t('settings.retention.saved');
        error = '';
      }
    } catch (e: any) {
      if (policyRequests.owns(claim, owner, repo) && isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) {
        error = e.message;
      }
    } finally {
      if (isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) busy = false;
    }
  }

  async function cleanup() {
    if (busy) return;
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedRoute = routeGeneration;
    if (!(await confirmer.ask({
      title: t('settings.retention.cleanup_title'),
      message: t('settings.retention.cleanup_confirm'),
      confirmLabel: t('settings.retention.cleanup_accept'),
      details: {
        title: t('settings.retention.cleanup_what'),
        lines: [
          t('settings.retention.cleanup_artifacts'),
          t('settings.retention.cleanup_caches'),
          t('settings.retention.cleanup_logs'),
        ],
      },
    })) || busy || !isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) return;
    try {
      busy = true;
      error = '';
      message = '';
      const result = await ciRetention.cleanup(expectedOwner, expectedRepo);
      if (isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) {
        message = t('settings.retention.cleaned', {
          artifacts: result.artifacts_deleted,
          caches: result.caches_deleted,
          logs: result.logs_deleted,
        }) + (result.failures ? ` ${t('settings.retention.cleanup_failures', { count: result.failures })}` : '');
        error = '';
      }
    } catch (e: any) {
      if (isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) error = e.message;
    } finally {
      if (isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) busy = false;
    }
  }
</script>

<svelte:head><title>{t('settings.retention.title')} · {owner}/{repo}</title></svelte:head>
<div class="settings-page">
  <header><h1>{t('settings.retention.title')}</h1><p>{t('settings.retention.desc')}</p></header>
  {#if error}<ErrorBanner message={error} />{/if}
  {#if message}<div class="message" role="status">{message}</div>{/if}
  {#if loading}
    <p>{t('settings.retention.loading')}</p>
  {:else if !loaded}
    <button type="button" class="btn" onclick={retry}>{t('common.retry')}</button>
  {:else}
    <form onsubmit={save}>
      <label for="artifact-days">{t('settings.retention.artifact_days')}</label>
      <input id="artifact-days" type="number" min="1" max="3650" bind:value={artifactDays} disabled={busy} required />
      <label for="cache-days">{t('settings.retention.cache_days')}</label>
      <input id="cache-days" type="number" min="1" max="3650" bind:value={cacheDays} disabled={busy} required />
      <label for="log-days">{t('settings.retention.log_days')}</label>
      <input id="log-days" type="number" min="1" max="3650" bind:value={logDays} disabled={busy} aria-describedby="log-days-hint" />
      <small id="log-days-hint">{defaultLogDays === null
        ? t('settings.retention.log_days_kept')
        : t('settings.retention.log_days_default', { days: defaultLogDays })}</small>
      <div class="actions">
        <button class="btn btn-primary" disabled={busy} aria-busy={busy}>{t('settings.retention.save')}</button>
        <button type="button" class="btn" onclick={cleanup} disabled={busy} aria-busy={busy}>{t('settings.retention.cleanup')}</button>
      </div>
    </form>
  {/if}
</div>

<ConfirmModal {confirmer} />
<style>.settings-page{max-width:760px}header{margin-bottom:24px}header p{color:var(--text-secondary)}form{display:grid;gap:10px;max-width:520px}input{padding:8px 10px}small{color:var(--text-secondary)}.actions{display:flex;gap:8px;margin-top:8px}.message{padding:12px;margin-bottom:16px;border:1px solid var(--border);border-radius:var(--radius)}</style>
