<script lang="ts">
  import { page } from '$app/state';
  import { mirrors, buildMirrorPayload, type RepositoryMirror } from '#lib/api/client.svelte';
  import { LatestRepositoryRequestFence } from '#lib/asyncStateOwnership';
  import { createT, formatDateTime } from '#lib/i18n';
  import ConfirmModal from '#lib/components/ConfirmModal.svelte';
  import { createConfirmer } from '#lib/confirm.svelte';
  import ErrorBanner from '#lib/components/ErrorBanner.svelte';
  import { focusHold } from '#lib/focusHold';
  import { poll } from '#lib/polling';

  const t = createT();
  const confirmer = createConfirmer();
  const owner = $derived(page.params.owner!);
  const repo = $derived(page.params.repo!);

  let mirror = $state<RepositoryMirror | null>(null);
  let loading = $state(true);
  // Whether the server has said what is configured, "nothing" included. Until
  // it has, an empty form would offer to create a mirror over the real one.
  let loaded = $state(false);
  let saving = $state(false);
  let syncing = $state(false);
  let deleting = $state(false);
  let error = $state('');
  // Why the mirror could not be read. The next answer takes it back.
  let readError = $state('');
  // The server refuses to say how the pass is getting on.
  let isLost = $state(false);
  let success = $state('');
  /** `success` says that a pass has begun, which is untrue once it has ended. */
  let saysBegun = false;
  let url = $state('');
  let username = $state('');
  let password = $state('');
  let clearPassword = $state(false);
  let intervalHours = $state(24);
  // The server is at it, whoever asked for it. `syncing` is this page asking.
  const underWay = $derived(Boolean(mirror?.syncing) && !isLost);
  const mirrorRequests = new LatestRepositoryRequestFence();
  let routeGeneration = 0;
  const focus = focusHold();

  $effect(() => {
    const expectedOwner = owner;
    const expectedRepo = repo;
    routeGeneration += 1;
    fillForm(null);
    loading = true;
    loaded = false;
    saving = false;
    syncing = false;
    deleting = false;
    error = '';
    readError = '';
    isLost = false;
    success = '';
    saysBegun = false;
    void loadMirror(expectedOwner, expectedRepo, routeGeneration);
  });

  $effect(() => {
    if (!underWay) return;
    const [expectedOwner, expectedRepo, expectedRoute] = [owner, repo, routeGeneration];
    return poll(() => readProgress(expectedOwner, expectedRepo, expectedRoute), (cause, isOver) => {
      readError = (cause as Error)?.message || t('settings.mirror.load_failed');
      isLost = isOver;
      if (!isOver) return;
      success = '';
      void focus.giveBack();
    });
  });

  const storedHours = (from: RepositoryMirror | null) =>
    Math.max(1, Math.round((from?.sync_interval_seconds ?? 86400) / 3600));

  function fillForm(next: RepositoryMirror | null) {
    mirror = next;
    url = next?.url ?? '';
    username = next?.username ?? '';
    password = '';
    clearPassword = false;
    intervalHours = storedHours(next);
  }

  /** What was read again. A field that differs from the last answer is being edited and stays. */
  function refresh(next: RepositoryMirror | null) {
    const before = mirror;
    if (!next) {
      // A mirror that is gone takes its form along; a new one being typed stays.
      if (before) fillForm(null);
      return;
    }
    mirror = next;
    if (before?.syncing && !next.syncing) {
      // One that was cut short left no word of itself, and is no success.
      const succeeded = next.last_sync_at !== before.last_sync_at && !next.last_sync_error;
      if (succeeded) success = t('settings.mirror.synced');
      else if (saysBegun) success = '';
      saysBegun = false;
    }
    if (url === (before?.url ?? '')) url = next.url;
    if (username === (before?.username ?? '')) username = next.username ?? '';
    if (intervalHours === storedHours(before)) intervalHours = storedHours(next);
  }

  function isCurrentRoute(expectedOwner: string, expectedRepo: string, expectedRoute: number) {
    return routeGeneration === expectedRoute && owner === expectedOwner && repo === expectedRepo;
  }

  function isBusy() {
    return saving || syncing || deleting;
  }

  function isNotConfigured(cause: any) {
    return String(cause?.message || '').toLowerCase().includes('no mirror configured');
  }

  async function loadMirror(expectedOwner: string, expectedRepo: string, expectedRoute: number) {
    if (!isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) return;
    const claim = mirrorRequests.begin(expectedOwner, expectedRepo);
    try {
      loading = true;
      readError = '';
      isLost = false;
      const next = await mirrors.get(expectedOwner, expectedRepo);
      if (mirrorRequests.owns(claim, owner, repo) && isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) {
        refresh(next);
        loaded = true;
      }
    } catch (err: any) {
      if (mirrorRequests.owns(claim, owner, repo) && isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) {
        if (isNotConfigured(err)) {
          refresh(null);
          loaded = true;
        } else {
          readError = err.message || t('settings.mirror.load_failed');
        }
      }
    } finally {
      if (mirrorRequests.owns(claim, owner, repo) && isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) {
        loading = false;
      }
    }
  }

  /** How the pass that is under way is getting on. Whatever else the page does goes first. */
  async function readProgress(expectedOwner: string, expectedRepo: string, expectedRoute: number) {
    if (isBusy() || loading || !isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) return;
    const claim = mirrorRequests.begin(expectedOwner, expectedRepo);
    let next: RepositoryMirror | null = null;
    let failure: unknown;
    try {
      next = await mirrors.get(expectedOwner, expectedRepo);
    } catch (cause) {
      // Somebody else removed it.
      if (!isNotConfigured(cause)) failure = cause;
    }
    if (!mirrorRequests.owns(claim, owner, repo) || !isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) return;
    if (failure) throw failure;
    readError = '';
    if (!next) success = '';
    refresh(next);
    if (!next?.syncing) void focus.giveBack();
  }

  function payload() {
    // `has_credentials` is the server's word for "there is a stored password
    // here" — the value itself never comes back, so it is also the only thing
    // that tells an untouched password field apart from an empty one.
    return buildMirrorPayload(
      { url, username, password, clearPassword, intervalHours },
      Boolean(mirror?.has_credentials)
    );
  }

  async function saveMirror(event: SubmitEvent) {
    event.preventDefault();
    if (isBusy()) return;
    if (!url.trim()) {
      error = t('settings.mirror.url_required');
      return;
    }
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedRoute = routeGeneration;
    const claim = mirrorRequests.begin(expectedOwner, expectedRepo);
    const nextPayload = payload();

    focus.take();
    try {
      saving = true;
      error = '';
      success = '';
      saysBegun = false;
      const wasConfigured = Boolean(mirror);
      const next = mirror
        ? await mirrors.update(expectedOwner, expectedRepo, nextPayload)
        : await mirrors.create(expectedOwner, expectedRepo, nextPayload);
      if (mirrorRequests.owns(claim, owner, repo) && isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) {
        fillForm(next);
        success = wasConfigured ? t('settings.mirror.updated') : t('settings.mirror.created');
      }
    } catch (err: any) {
      if (mirrorRequests.owns(claim, owner, repo) && isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) {
        error = err.message || t('settings.mirror.save_failed');
      }
    } finally {
      if (isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) saving = false;
      void focus.giveBack();
    }
  }

  async function syncMirror() {
    if (isBusy()) return;
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedRoute = routeGeneration;
    const claim = mirrorRequests.begin(expectedOwner, expectedRepo);
    focus.take();
    try {
      syncing = true;
      error = '';
      success = '';
      await mirrors.sync(expectedOwner, expectedRepo);
      if (!mirrorRequests.owns(claim, owner, repo) || !isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) return;
      success = t('settings.mirror.sync_started');
      saysBegun = true;
      if (mirror) mirror = { ...mirror, syncing: true };
      await loadMirror(expectedOwner, expectedRepo, expectedRoute);
    } catch (err: any) {
      if (mirrorRequests.owns(claim, owner, repo) && isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) {
        error = err.message || t('settings.mirror.sync_failed');
      }
    } finally {
      if (isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) syncing = false;
      void focus.giveBack();
    }
  }

  async function removeMirror() {
    if (isBusy() || !mirror || !(await confirmer.ask({
      title: t('settings.mirror.delete'),
      message: t('settings.mirror.delete_confirm'),
      confirmLabel: t('settings.mirror.delete'),
    }))) return;
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedRoute = routeGeneration;
    const claim = mirrorRequests.begin(expectedOwner, expectedRepo);

    focus.take();
    try {
      deleting = true;
      error = '';
      success = '';
      await mirrors.remove(expectedOwner, expectedRepo);
      if (mirrorRequests.owns(claim, owner, repo) && isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) {
        fillForm(null);
        success = t('settings.mirror.deleted');
      }
    } catch (err: any) {
      if (mirrorRequests.owns(claim, owner, repo) && isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) {
        error = err.message || t('settings.mirror.delete_failed');
      }
    } finally {
      if (isCurrentRoute(expectedOwner, expectedRepo, expectedRoute)) deleting = false;
      void focus.giveBack();
    }
  }

  function formatDate(value: string | null) {
    return value ? formatDateTime(value) : t('common.never');
  }
</script>

<svelte:head>
  <title>{t('settings.mirror.title')} · {owner}/{repo} · Plombir Git</title>
</svelte:head>

<div class="mirror-page">
  <div class="page-header">
    <div>
      <h1>{t('settings.mirror.title')}</h1>
      <p>{t('settings.mirror.desc')}</p>
    </div>
  </div>

  {#if success}
    <div class="success-banner" role="status">{success}</div>
  {/if}

  {#if error || readError}
    <ErrorBanner message={error || readError} />
  {/if}

  {#if loading && !loaded}
    <div class="loading">{t('common.loading')}</div>
  {:else if !loaded}
    <button type="button" class="btn" onclick={() => void loadMirror(owner, repo, routeGeneration)}>{t('common.retry')}</button>
  {:else}
    <section class="section">
      <h2>{mirror ? t('settings.mirror.edit_title') : t('settings.mirror.create_title')}</h2>
      <form class="mirror-form" onsubmit={saveMirror}>
        <div class="form-group">
          <label for="mirror-url">{t('settings.mirror.url')}</label>
          <input id="mirror-url" type="url" bind:value={url} placeholder="https://github.com/org/repo.git" disabled={saving} />
        </div>

        <div class="form-row">
          <div class="form-group">
            <label for="mirror-username">{t('settings.mirror.username')}</label>
            <input id="mirror-username" type="text" bind:value={username} autocomplete="username" disabled={saving} />
          </div>
          <div class="form-group">
            <label for="mirror-password">{t('settings.mirror.password')}</label>
            <input id="mirror-password" type="password" bind:value={password} autocomplete="new-password" disabled={saving || clearPassword} placeholder={mirror?.has_credentials ? t('settings.mirror.password_placeholder') : ''} />
          </div>
        </div>

        <!-- A blank password box means "keep the stored credential", because the
             stored one is never shown and so cannot be edited away. Revoking it
             therefore needs its own control — without this checkbox, deleting
             the whole mirror was the only way to take an access token back. -->
        {#if mirror?.has_credentials}
          <div class="form-group checkbox-group">
            <label for="mirror-clear-password">
              <input id="mirror-clear-password" type="checkbox" bind:checked={clearPassword} disabled={saving} />
              {t('settings.mirror.clear_password')}
            </label>
            <p class="hint">{t('settings.mirror.clear_password_hint')}</p>
          </div>
        {/if}

        <div class="form-group small">
          <label for="mirror-interval">{t('settings.mirror.interval_hours')}</label>
          <input id="mirror-interval" type="number" min="1" max="8760" step="1" bind:value={intervalHours} disabled={saving} />
        </div>

        <div class="actions">
          <button class="btn btn-primary" type="submit" disabled={saving || !url.trim()}>
            {saving ? t('common.loading') : t('common.save')}
          </button>
          {#if mirror}
            <button class="btn btn-outline" type="button" onclick={syncMirror} disabled={underWay || syncing || saving || deleting}>
              {underWay ? t('settings.mirror.syncing') : syncing ? t('common.loading') : t('settings.mirror.sync_now')}
            </button>
            <button class="btn btn-danger" type="button" onclick={removeMirror} disabled={underWay || deleting || saving || syncing}>
              {deleting ? t('common.loading') : t('settings.mirror.delete')}
            </button>
          {/if}
        </div>
      </form>
    </section>

    {#if mirror}
      <section class="section">
        <h2>{t('settings.mirror.status')}</h2>
        <dl class="status-grid">
          <div>
            <dt>{t('settings.mirror.state')}</dt>
            <dd>
              {#if underWay}
                {t('settings.mirror.syncing')}
              {:else}
                <span class:error-state={mirror.status === 'error'}>{mirror.status}</span>
              {/if}
            </dd>
          </div>
          <div>
            <dt>{t('settings.mirror.last_sync')}</dt>
            <dd>{formatDate(mirror.last_sync_at)}</dd>
          </div>
          <div>
            <dt>{t('settings.mirror.next_sync')}</dt>
            <dd>{formatDate(mirror.next_sync_at)}</dd>
          </div>
        </dl>

        {#if mirror.last_sync_error && !underWay}
          <div class="error-detail" role="alert">{mirror.last_sync_error}</div>
        {/if}
      </section>
    {:else}
      <div class="empty-state">{t('settings.mirror.empty')}</div>
    {/if}
  {/if}
</div>

<ConfirmModal {confirmer} />

<style>
  .mirror-page {
    max-width: 900px;
  }

  .page-header {
    margin-bottom: 2rem;
  }

  h1 {
    font-size: 1.75rem;
    margin: 0 0 0.5rem;
    color: var(--text-primary);
  }

  h2 {
    font-size: 1.1rem;
    margin: 0 0 1rem;
    color: var(--text-primary);
  }

  p {
    margin: 0;
    color: var(--text-secondary);
    font-size: 0.95rem;
  }

  .section {
    margin-bottom: 2.5rem;
    padding-bottom: 2rem;
    border-bottom: 1px solid var(--border);
  }

  .mirror-form {
    display: flex;
    flex-direction: column;
    gap: 1rem;
  }

  .form-row {
    display: grid;
    grid-template-columns: minmax(0, 1fr) minmax(0, 1fr);
    gap: 1rem;
  }

  .form-group {
    display: flex;
    flex-direction: column;
    gap: 0.5rem;
  }

  .form-group.small {
    max-width: 180px;
  }

  .checkbox-group label {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    font-weight: 500;
  }

  .checkbox-group input {
    width: auto;
    padding: 0;
  }

  .hint {
    font-size: 0.85rem;
    color: var(--text-secondary);
  }

  label {
    font-size: 0.85rem;
    font-weight: 600;
    color: var(--text-primary);
  }

  input {
    padding: 0.65rem 0.75rem;
    border: 1px solid var(--control-border);
    border-radius: 6px;
    background: var(--bg-primary);
    color: var(--text-primary);
    font-size: 0.95rem;
  }

  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: 0.75rem;
  }

  .btn {
    border: 1px solid var(--border);
    border-radius: 6px;
    padding: 0.65rem 1rem;
    cursor: pointer;
    font-weight: 600;
    background: var(--bg-secondary);
    color: var(--text-primary);
  }

  .btn:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }

  .btn-primary {
    background: var(--fill-accent);
    border-color: var(--fill-accent);
    color: var(--on-fill);
  }

  .btn-danger {
    background: var(--fill-red);
    border-color: var(--fill-red);
    color: var(--on-fill);
  }

  .status-grid {
    display: grid;
    grid-template-columns: repeat(3, minmax(0, 1fr));
    gap: 1rem;
    margin: 0;
  }

  .status-grid div {
    padding: 1rem;
    border: 1px solid var(--border);
    border-radius: 6px;
    background: var(--bg-secondary);
  }

  dt {
    margin-bottom: 0.35rem;
    color: var(--text-secondary);
    font-size: 0.8rem;
    font-weight: 600;
    text-transform: uppercase;
  }

  dd {
    margin: 0;
    color: var(--text-primary);
  }

  .error-state {
    color: var(--red);
    font-weight: 600;
  }

  .empty-state,
  .loading,
  .error-detail {
    padding: 1rem;
    border-radius: 6px;
    margin-bottom: 1rem;
  }

  .error-detail {
    background: var(--danger-bg);
    color: var(--danger-text);
  }

  .empty-state,
  .loading {
    background: var(--bg-secondary);
    color: var(--text-secondary);
    border: 1px solid var(--border);
  }

  @media (max-width: 720px) {
    .form-row,
    .status-grid {
      grid-template-columns: 1fr;
    }
  }
</style>
