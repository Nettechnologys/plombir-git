<script lang="ts">
  import CopyButton from '#lib/components/CopyButton.svelte';
  import { copyToClipboard } from '#lib/clipboard';
  import { createT } from '#lib/i18n';
  import { getUser, isLoggedIn } from '#lib/stores/auth.svelte';
  import { repos } from '#lib/api/client.svelte';
  import { buildHttpCloneUrl, buildSshCloneUrl, downloadApiFile } from '#lib/api/_base';
  import { isUnavailable, optionalSection } from '#lib/optionalSection';
  import { goto } from '$app/navigation';
  import { browser } from '$app/env';
  import { canWriteRepo } from '#lib/repoPermission';
  import type { RepoPermission } from '#lib/api/client.svelte';
  import OverflowTabs from './OverflowTabs.svelte';
  import ErrorBanner from '#lib/components/ErrorBanner.svelte';

  const t = createT();

  interface Props {
    owner: string;
    repo: string;
    activeTab?: string;
    starsCount?: number;
    defaultBranch?: string;
  }

  let { owner, repo, activeTab = 'code', starsCount = 0, defaultBranch }: Props = $props();
  // The viewer's level, read from the same `GET /repos/{owner}/{name}` that
  // settles the archive ref — one request per visit, not two
  // (card_270a0a77fd79). `null` until it arrives and for an anonymous reader.
  let viewerLevel = $state<RepoPermission | null>(null);
  let repoIsPrivate = $state(false);
  // What the signed-in reader may do here, said out loud for someone who was
  // given access to another account's repository — the grant used to be
  // visible only from the granting side (card_d96c59297b09). The owner's own
  // pages, and plain read access to a public repository, need no badge.
  let accessBadge = $derived(
    viewerLevel && getUser()?.username !== owner && (viewerLevel !== 'read' || repoIsPrivate)
      ? viewerLevel
      : null,
  );

  // Action button states
  type WatchState = 'not_watching' | 'watching' | 'ignoring';

  // Both buttons below mutate *relative to the state they display*: `repos.star`
  // is a server-side toggle, and the watch button cycles from whichever state it
  // is showing. So a read that failed must not settle into "off" — that would
  // both state a falsehood about the viewer and aim the next click at the
  // opposite mutation, retracting a star the viewer had already given
  // (card_da6f696b88f2). It resolves to UNKNOWN instead, which the markup shows
  // as its own state and the click handlers answer with a retry.
  const UNKNOWN = 'unknown';
  type Unknown = typeof UNKNOWN;

  let starred = $state<boolean | Unknown>(false);
  let watchState = $state<WatchState | Unknown>('not_watching');
  let starBusy = $state(false);
  let watchBusy = $state(false);
  let forking = $state(false);
  let starsLocalCount = $state(0);
  let archiveRef = $state('main');
  let downloadingArchive = $state(false);
  let downloadError = $state('');
  let forkError = $state('');
  // A star or a watch the server refused: the button goes back, and this says why.
  let reactionError = $state('');
  let forkSuccess = $state('');
  let currentUsername = $derived(getUser()?.username || '');
  let isOwnRepo = $derived(Boolean(currentUsername) && currentUsername === owner);

  // These counters are deliberately non-reactive. Every load or mutation takes
  // ownership of its state slot; a later intent invalidates older responses.
  let archiveRefStateOwner = 0;
  let starStateOwner = 0;
  let watchStateOwner = 0;

  // Sync when prop changes
  $effect(() => {
    starsLocalCount = starsCount;
    if (!isLoggedIn()) {
      starred = false;
    }
  });

  // Clone URLs
  let showClone = $state(false);
  let cloneTab = $state<'http' | 'ssh'>('http');
  let httpCopied = $state(false);
  let sshCopied = $state(false);

  let httpCloneUrl = $derived(buildHttpCloneUrl(owner, repo));
  let sshCloneUrl = $derived(browser ? buildSshCloneUrl(owner, repo, location.hostname) : '');

  async function copyUrl(url: string) {
    // "Copied" only for a copy that happened (card_c30077df5603).
    if (!(await copyToClipboard(url))) return;
    if (cloneTab === 'http') {
      httpCopied = true;
      setTimeout(() => httpCopied = false, 2000);
    } else {
      sshCopied = true;
      setTimeout(() => sshCopied = false, 2000);
    }
  }

  function closeClone() {
    showClone = false;
  }

  function handleCloneClick() {
    showClone = !showClone;
  }

  function handleCloneKeydown(e: KeyboardEvent) {
    if (e.key === 'Escape' && showClone) {
      e.preventDefault();
      closeClone();
    }
  }

  $effect(() => {
    if (showClone) {
      document.getElementById('clone-dropdown')?.focus();
    }
  });

  // Check auth and load initial states
  $effect(() => {
    const expectedOwner = owner;
    const expectedRepo = repo;
    if (isLoggedIn()) {
      void loadStates(expectedOwner, expectedRepo);
    } else {
      starStateOwner += 1;
      watchStateOwner += 1;
      starBusy = false;
      watchBusy = false;
      watchState = 'not_watching';
      reactionError = '';
    }
  });

  $effect(() => {
    const expectedOwner = owner;
    const expectedRepo = repo;
    const fallbackRef = defaultBranch || 'main';
    const archiveOwner = ++archiveRefStateOwner;
    archiveRef = fallbackRef;
    viewerLevel = null;
    repoIsPrivate = false;
    void loadArchiveRef(expectedOwner, expectedRepo, fallbackRef, archiveOwner);
  });

  async function loadArchiveRef(
    expectedOwner: string,
    expectedRepo: string,
    fallbackRef: string,
    archiveOwner: number,
  ) {
    try {
      const repoInfo = await repos.get(expectedOwner, expectedRepo);
      if (
        archiveRefStateOwner === archiveOwner &&
        isCurrentRepo(expectedOwner, expectedRepo)
      ) {
        // One answer, two uses: the viewer's level rides on the same read.
        // A `defaultBranch` the page passed wins over the server's; changing
        // it re-runs the effect and claims a new owner, so this read cannot
        // apply to a prop it did not see.
        // An address a rename or a transfer left: the API followed it to the
        // repository's current one, and the page moves there too, keeping the
        // rest of the path (card_e83bf21a5e5b).
        if (
          repoInfo?.owner_name &&
          (repoInfo.owner_name !== expectedOwner || repoInfo.name !== expectedRepo)
        ) {
          void goto(movedPath(expectedOwner, expectedRepo, repoInfo.owner_name, repoInfo.name), {
            replace: true,
          });
          return;
        }
        viewerLevel = repoInfo?.viewer_permission ?? null;
        repoIsPrivate = repoInfo?.is_private === true;
        if (!defaultBranch && repoInfo?.default_branch) {
          archiveRef = repoInfo.default_branch;
        }
      }
    } catch {
      if (
        archiveRefStateOwner === archiveOwner &&
        isCurrentRepo(expectedOwner, expectedRepo)
      ) {
        archiveRef = fallbackRef;
      }
    }
  }

  /** The current page's address with the repository segment moved. */
  function movedPath(fromOwner: string, fromRepo: string, toOwner: string, toRepo: string) {
    const from = `/${fromOwner}/${fromRepo}`;
    const { pathname, search, hash } = window.location;
    const rest = pathname.startsWith(from) ? pathname.slice(from.length) : '';
    return `/${toOwner}/${toRepo}${rest}${search}${hash}`;
  }

  function isCurrentRepo(expectedOwner: string, expectedRepo: string) {
    return owner === expectedOwner && repo === expectedRepo;
  }

  async function loadStates(expectedOwner: string, expectedRepo: string) {
    reactionError = '';
    // Each slot claims its own state owner, synchronously, before either awaits.
    await Promise.all([
      loadStarState(expectedOwner, expectedRepo),
      loadWatchState(expectedOwner, expectedRepo),
    ]);
  }

  async function loadStarState(expectedOwner: string, expectedRepo: string) {
    const starOwner = ++starStateOwner;
    starBusy = false;

    const stateRes = await optionalSection(
      repos.starred(expectedOwner, expectedRepo),
      `the star state of ${expectedOwner}/${expectedRepo}`,
    );

    if (isUnavailable(stateRes)) {
      if (starStateOwner === starOwner && isCurrentRepo(expectedOwner, expectedRepo)) {
        starred = UNKNOWN;
      }
    } else if (starStateOwner === starOwner && isCurrentRepo(expectedOwner, expectedRepo)) {
      starred = stateRes.starred;
    }
  }

  async function loadWatchState(expectedOwner: string, expectedRepo: string) {
    const watchOwner = ++watchStateOwner;
    watchBusy = false;

    const watchRes = await optionalSection(
      repos.watchStatus(expectedOwner, expectedRepo),
      `the watch state of ${expectedOwner}/${expectedRepo}`,
    );

    if (isUnavailable(watchRes)) {
      if (watchStateOwner === watchOwner && isCurrentRepo(expectedOwner, expectedRepo)) {
        watchState = UNKNOWN;
      }
    } else if (watchStateOwner === watchOwner && isCurrentRepo(expectedOwner, expectedRepo)) {
      watchState = watchRes.watch_state;
    }
  }

  async function downloadArchive() {
    downloadError = '';
    try {
      downloadingArchive = true;
      await downloadApiFile(
        `/repos/${encodeURIComponent(owner)}/${encodeURIComponent(repo)}/archive/${encodeURIComponent(archiveRef)}.zip`,
        `${repo}-${archiveRef || 'archive'}.zip`
      );
    } catch (e) {
      downloadError = e instanceof Error ? e.message : String(e);
    } finally {
      downloadingArchive = false;
    }
  }

  async function toggleStar() {
    if (!isLoggedIn() || starBusy) return;

    const expectedOwner = owner;
    const expectedRepo = repo;
    const prevStarred = starred;

    if (prevStarred === UNKNOWN) {
      // `PUT /star` toggles whatever the server holds. Guessing the direction
      // from a read that never answered is how a star gets retracted by the
      // click meant to give one — so the click re-reads instead.
      void loadStarState(expectedOwner, expectedRepo);
      return;
    }

    const stateOwner = ++starStateOwner;
    const prevCount = starsLocalCount;
    starBusy = true;

    // Optimistic update
    reactionError = '';
    starred = !prevStarred;
    starsLocalCount = prevCount + Number(!prevStarred) - Number(prevStarred);

    try {
      const res = await repos.star(expectedOwner, expectedRepo);
      if (starStateOwner === stateOwner && isCurrentRepo(expectedOwner, expectedRepo)) {
        starred = res.starred;
        // The server turns over the star it has, which a click that came before
        // the first answer did not know: one that is gone now was counted.
        starsLocalCount = prevCount + (res.starred ? 1 : -1);
      }
    } catch (e) {
      // Revert on error
      if (starStateOwner === stateOwner && isCurrentRepo(expectedOwner, expectedRepo)) {
        starred = prevStarred;
        starsLocalCount = prevCount;
        reactionError = e instanceof Error ? e.message : String(e);
      }
    } finally {
      if (starStateOwner === stateOwner && isCurrentRepo(expectedOwner, expectedRepo)) {
        starBusy = false;
      }
    }
  }

  async function cycleWatch() {
    if (!isLoggedIn() || watchBusy) return;

    const expectedOwner = owner;
    const expectedRepo = repo;
    const prevState = watchState;

    if (prevState === UNKNOWN) {
      // The cycle is defined relative to the current state; without one, the
      // next step would be invented. Re-read rather than guess.
      void loadWatchState(expectedOwner, expectedRepo);
      return;
    }

    const stateOwner = ++watchStateOwner;
    const states: WatchState[] = ['not_watching', 'watching', 'ignoring'];
    const currentIndex = states.indexOf(prevState);
    const nextState = states[(currentIndex + 1) % states.length];
    watchBusy = true;

    // Optimistic update
    reactionError = '';
    watchState = nextState;

    try {
      if (nextState === 'not_watching') {
        await repos.unwatch(expectedOwner, expectedRepo);
      } else {
        await repos.watch(expectedOwner, expectedRepo, nextState);
      }
    } catch (e) {
      // Revert on error
      if (watchStateOwner === stateOwner && isCurrentRepo(expectedOwner, expectedRepo)) {
        watchState = prevState;
        reactionError = e instanceof Error ? e.message : String(e);
      }
    } finally {
      if (watchStateOwner === stateOwner && isCurrentRepo(expectedOwner, expectedRepo)) {
        watchBusy = false;
      }
    }
  }

  async function handleFork() {
    forkError = '';
    forkSuccess = '';

    if (!isLoggedIn()) {
      forkError = t('repo.fork_login_required');
      return;
    }

    if (isOwnRepo) {
      forkError = t('repo.fork_own_repo');
      return;
    }

    forking = true;

    try {
      const result = await repos.fork(owner, repo);
      const forkOwner = result?.owner?.username || result?.owner_name || result?.owner || getUser()?.username;
      const forkName = result?.name || repo;
      forkSuccess = t('repo.fork_success');
      if (forkOwner) {
        goto(`/${forkOwner}/${forkName}`);
      }
    } catch (e: any) {
      forkError = e?.message || t('repo.fork_failed');
      forking = false;
    }
  }

  function getForkTitle() {
    if (!isLoggedIn()) return t('repo.login_to_fork');
    if (isOwnRepo) return t('repo.fork_own_repo');
    return forking ? t('repo.forking') : t('repo.fork');
  }

  function getWatchLabel() {
    switch (watchState) {
      case 'watching':
        return t('repo.watching');
      case 'ignoring':
        return t('repo.ignoring');
      case UNKNOWN:
        return t('repo.watch_state_unavailable');
      default:
        return t('repo.watch');
    }
  }

  function getStarLabel() {
    if (!isLoggedIn()) return t('repo.login_to_star');
    if (starred === UNKNOWN) return t('repo.star_state_unavailable');
    return starred ? t('repo.unstar') : t('repo.star');
  }

  const tabs = $derived([
    { id: 'code', label: t('repo.tabs.code'), icon: '📁' },
    { id: 'network', label: t('repo.tabs.network'), icon: '⑂' },
    { id: 'issues', label: t('repo.tabs.issues'), icon: '◉' },
    { id: 'pulls', label: t('repo.tabs.pulls'), icon: '⑂' },
    { id: 'wiki', label: t('repo.tabs.wiki'), icon: '📖' },
    { id: 'pipelines', label: t('repo.tabs.pipelines'), icon: '▶' },
    { id: 'releases', label: t('repo.tabs.releases'), icon: '🏷' },
    { id: 'packages', label: t('repo.tabs.packages'), icon: '📦' },
    { id: 'milestones', label: t('repo.tabs.milestones'), icon: '◆' },
    { id: 'board', label: t('repo.tabs.board'), icon: '◫', path: 'boards' },
    { id: 'time_tracking', label: t('repo.tabs.time_tracking'), icon: '⏱' },
    { id: 'commits', label: t('repo.tabs.commits'), icon: '📜' },
    // Settings holds sections for writers (labels, mirror, LFS locks) and
    // for administrators; a reader has none (card_270a0a77fd79).
    ...(canWriteRepo(viewerLevel) ? [{ id: 'settings', label: t('repo.tabs.settings'), icon: '⚙' }] : []),
  ]);

  function tabHref(tab: { id: string; path?: string }) {
    const suffix = tab.id === 'code' ? '' : `/${tab.path || tab.id}`;
    return `/${owner}/${repo}${suffix}`;
  }
</script>

<svelte:window onkeydown={handleCloneKeydown} />

<div class="repo-header">
  <div class="repo-top">
    <div class="repo-name">
      <a href={`/${owner}`}>{owner}</a>
      <span class="separator">/</span>
      <a href={`/${owner}/${repo}`}>{repo}</a>
      <CopyButton value={`${owner}/${repo}`} label={t('repo.copy_name')} />
      {#if accessBadge}
        <span class="access-badge" title={t('repo.access.title')}>
          {accessBadge === 'admin' ? t('repo.access.admin') : accessBadge === 'write' ? t('repo.access.write') : t('repo.access.read')}
        </span>
      {/if}
    </div>

    <div class="repo-actions">
      <button
        class="action-btn btn btn-outline btn-sm"
        class:starred={starred === true}
        class:btn-primary={starred === true}
        class:state-unknown={starred === UNKNOWN}
        class:disabled={!isLoggedIn() || starBusy}
        onclick={toggleStar}
        disabled={!isLoggedIn() || starBusy}
        aria-busy={starBusy}
        title={getStarLabel()}
        aria-label={getStarLabel()}
      >
        <span class="star-icon" aria-hidden="true">{starred === UNKNOWN ? '⚠' : starred ? '⭐' : '☆'}</span>
        <span class="count">{starsLocalCount}</span>
      </button>

      <button
        class="action-btn btn btn-outline btn-sm"
        class:watching={watchState === 'watching' || watchState === 'ignoring'}
        class:ignoring={watchState === 'ignoring'}
        class:state-unknown={watchState === UNKNOWN}
        class:disabled={!isLoggedIn() || watchBusy}
        onclick={cycleWatch}
        disabled={!isLoggedIn() || watchBusy}
        aria-busy={watchBusy}
        title={isLoggedIn() ? getWatchLabel() : t('repo.login_to_watch')}
        aria-label={isLoggedIn() ? getWatchLabel() : t('repo.login_to_watch')}
      >
        <span class="watch-icon" aria-hidden="true">👁</span>
        <span class="label">{getWatchLabel()}</span>
      </button>

      <button
        class="action-btn btn btn-outline btn-sm fork-btn"
        class:loading={forking}
        class:disabled={!isLoggedIn() || isOwnRepo}
        onclick={handleFork}
        disabled={forking || !isLoggedIn()}
        title={getForkTitle()}
        aria-label={getForkTitle()}
      >
        <span class="fork-icon">⚡</span>
        <span class="label">{forking ? t('repo.forking') : t('repo.fork')}</span>
      </button>

      <div class="clone-area" style="position:relative">
        <button
          class="btn-code btn btn-primary btn-sm"
          onclick={handleCloneClick}
          aria-haspopup="true"
          aria-expanded={showClone}
          aria-controls="clone-dropdown"
          aria-label={t('repo.clone_title')}
        >
          <svg class="code-icon" viewBox="0 0 16 16" width="16" height="16" aria-hidden="true"><path d="M5.5 4 1.75 8l3.75 4M10.5 4l3.75 4-3.75 4" /></svg>
          <span class="label">{t('repo.code')}</span>
          <span class="caret" aria-hidden="true">▾</span>
        </button>
        {#if showClone}
          <!-- svelte-ignore a11y_click_events_have_key_events -->
          <!-- svelte-ignore a11y_no_static_element_interactions -->
          <div class="clone-backdrop" onclick={closeClone} role="presentation" tabindex="-1"></div>
          <div
            id="clone-dropdown"
            class="clone-dropdown"
            role="dialog"
            aria-label={t('repo.clone_title')}
            tabindex="-1"
          >
            <div class="clone-header">
              <span class="clone-title">{t('repo.clone_title')}</span>
            </div>

            <!-- Tab bar -->
            <div class="clone-tabs" role="tablist">
              <button
                class="clone-tab"
                class:active={cloneTab === 'http'}
                onclick={() => cloneTab = 'http'}
                role="tab"
                aria-selected={cloneTab === 'http'}
                aria-label={t('repo.clone_https_label')}
              >HTTPS</button>
              <button
                class="clone-tab"
                class:active={cloneTab === 'ssh'}
                onclick={() => cloneTab = 'ssh'}
                role="tab"
                aria-selected={cloneTab === 'ssh'}
                aria-label={t('repo.clone_ssh_label')}
              >SSH</button>
            </div>

            <!-- URL input with copy -->
            <div class="clone-input-row">
              <input
                type="text"
                class="clone-input"
                readonly
                value={cloneTab === 'http' ? httpCloneUrl : sshCloneUrl}
                aria-label={t('repo.clone_url')}
              />
              <button
                class="clone-copy-btn"
                onclick={() => copyUrl(cloneTab === 'http' ? httpCloneUrl : sshCloneUrl)}
                aria-label={t('repo.copy_clone_url')}
                title={t('repo.copy_clone_url')}
              >
                {#if (cloneTab === 'http' && httpCopied) || (cloneTab === 'ssh' && sshCopied)}
                  <span class="copied-check" aria-hidden="true">✓</span>
                {:else}
                  <svg width="16" height="16" viewBox="0 0 16 16" fill="currentColor" aria-hidden="true">
                    <path fill-rule="evenodd" d="M0 6.75C0 5.784.784 5 1.75 5h1.5a.75.75 0 010 1.5h-1.5a.25.25 0 00-.25.25v7.5c0 .138.112.25.25.25h7.5a.25.25 0 00.25-.25v-1.5a.75.75 0 011.5 0v1.5A1.75 1.75 0 019.25 16h-7.5A1.75 1.75 0 010 14.25v-7.5z"></path>
                    <path fill-rule="evenodd" d="M5 1.75C5 .784 5.784 0 6.75 0h7.5C15.216 0 16 .784 16 1.75v7.5A1.75 1.75 0 0114.25 11h-7.5A1.75 1.75 0 015 9.25v-7.5zm1.75-.25a.25.25 0 00-.25.25v7.5c0 .138.112.25.25.25h7.5a.25.25 0 00.25-.25v-7.5a.25.25 0 00-.25-.25h-7.5z"></path>
                  </svg>
                {/if}
              </button>
            </div>

            <!-- Download ZIP -->
            <div class="clone-footer">
              <button
                type="button"
                class="clone-footer-link"
                aria-label={t('repo.download_zip')}
                onclick={downloadArchive}
                disabled={downloadingArchive}
              >
                <svg width="16" height="16" viewBox="0 0 16 16" fill="currentColor" aria-hidden="true">
                  <path fill-rule="evenodd" d="M2.75 14A1.75 1.75 0 011 12.25v-2.5a.75.75 0 011.5 0v2.5c0 .138.112.25.25.25h10.5a.25.25 0 00.25-.25v-2.5a.75.75 0 011.5 0v2.5A1.75 1.75 0 0113.25 14H2.75z"></path>
                  <path fill-rule="evenodd" d="M7.25 1.75A.75.75 0 018.75 1v6.69l1.47-1.47a.75.75 0 111.06 1.06l-2.75 2.75a.75.75 0 01-1.06 0L4.72 7.28a.75.75 0 011.06-1.06l1.47 1.47V1.75z"></path>
                </svg>
                {t('repo.download_zip')}
              </button>
            </div>
          </div>
        {/if}
      </div>
    </div>
  </div>

  {#if downloadError}
    <ErrorBanner message={downloadError} />
  {/if}
  {#if reactionError}
    <ErrorBanner message={reactionError} />
  {/if}
  {#if forkError}
    <ErrorBanner message={forkError} />
  {:else if forkSuccess}
    <div class="success-banner" role="status">{forkSuccess}</div>
  {/if}

  <OverflowTabs
    tabs={tabs.map(tab => ({ ...tab, href: tabHref(tab) }))}
    {activeTab}
    label={t('repo.tabs.navigation')}
    moreLabel={t('repo.tabs.more')}
    moreActiveLabel={t('repo.tabs.more_active', { tab: tabs.find(tab => tab.id === activeTab)?.label ?? '' })}
  />
</div>

<style>
  .repo-header {
    border-bottom: 1px solid var(--border);
    padding-bottom: 0;
    margin-bottom: 24px;
  }

  .repo-top {
    display: flex;
    justify-content: space-between;
    align-items: flex-start;
    flex-wrap: wrap;
    gap: 12px;
  }

  .repo-name {
    font-size: 20px;
    margin-bottom: 12px;
  }
  .repo-name a {
    color: var(--accent);
    font-weight: 600;
  }
  .repo-name :global(.copy-button-wrap) {
    margin-left: 4px;
  }
  .access-badge {
    font-size: 12px;
    font-weight: 500;
    padding: 1px 8px;
    margin-left: 10px;
    border: 1px solid var(--border);
    border-radius: 10px;
    color: var(--text-secondary);
    vertical-align: middle;
  }
  .separator {
    margin: 0 4px;
    color: var(--text-muted);
  }

  .repo-actions {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    align-items: center;
  }

  .action-btn {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    line-height: 1.2;
    white-space: nowrap;
  }

  .action-btn.disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }

  .action-btn.starred {
    background: var(--accent-weak);
    border-color: var(--accent);
    color: var(--accent-weak-text);
  }

  .action-btn.watching {
    background: var(--accent-weak);
    border-color: var(--accent);
    color: var(--accent-weak-text);
  }

  .action-btn.ignoring {
    background: var(--bg-secondary);
    border-color: var(--border);
    color: var(--text-muted);
  }

  /* The state behind this button could not be read. It is deliberately not
     styled like "off": the button still acts, but its click re-reads. */
  .action-btn.state-unknown {
    background: var(--bg-secondary);
    border-style: dashed;
    color: var(--text-muted);
  }

  .fork-btn.loading {
    opacity: 0.8;
    cursor: wait;
  }

  .star-icon,
  .watch-icon,
  .fork-icon {
    font-size: 16px;
  }

  .count {
    min-width: 20px;
    text-align: left;
  }

  .label {
    white-space: nowrap;
  }

  /* Clone dropdown — GitHub style */
  .clone-area {
    position: relative;
  }

  /* Same `btn-sm` box as Star, Watch and Fork beside it; only the colour and
     weight set it apart. */
  .btn-code {
    background: var(--fill-green);
    color: var(--on-fill);
    border-color: var(--fill-green);
    font-weight: 600;
    line-height: 1.2;
    cursor: pointer;
  }
  .btn-code:hover {
    background: var(--fill-green-hover);
  }

  /* GitHub's `<>`: the only arrow on the button is the caret. */
  .code-icon {
    flex-shrink: 0;
    fill: none;
    stroke: currentColor;
    stroke-width: 1.5;
    stroke-linecap: round;
    stroke-linejoin: round;
  }

  .caret {
    font-size: 10px;
    margin-left: 2px;
  }

  .clone-backdrop {
    position: fixed;
    inset: 0;
    z-index: 299;
  }

  .clone-dropdown {
    position: absolute;
    top: 100%;
    right: 0;
    margin-top: 4px;
    background: var(--bg-primary);
    border: 1px solid var(--border);
    border-radius: 6px;
    width: 340px;
    box-shadow: 0 8px 24px rgba(0,0,0,0.15);
    z-index: 300;
  }

  .clone-header {
    padding: 8px 12px;
    border-bottom: 1px solid var(--border);
  }

  .clone-title {
    font-size: 12px;
    font-weight: 600;
    color: var(--text-primary);
  }

  .clone-tabs {
    display: flex;
    border-bottom: 1px solid var(--border);
  }

  .clone-tab {
    flex: 1;
    padding: 8px 12px;
    background: none;
    border: none;
    border-bottom: 2px solid transparent;
    font-size: 12px;
    font-weight: 500;
    color: var(--text-secondary);
    cursor: pointer;
  }
  .clone-tab:hover {
    color: var(--text-primary);
    background: var(--bg-secondary);
  }
  .clone-tab.active {
    color: var(--text-primary);
    font-weight: 600;
    border-bottom-color: var(--accent);
  }

  .clone-input-row {
    display: flex;
    padding: 8px 12px;
    gap: 0;
  }

  .clone-input {
    flex: 1;
    padding: 5px 8px;
    font-size: 12px;
    font-family: ui-monospace, SFMono-Regular, "SF Mono", Menlo, Consolas, monospace;
    line-height: 20px;
    border: 1px solid var(--control-border);
    border-right: none;
    border-radius: 6px 0 0 6px;
    background: var(--bg-secondary);
    color: var(--text-primary);
  }

  .clone-copy-btn {
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 5px 8px;
    background: var(--bg-secondary);
    border: 1px solid var(--control-border);
    border-left: none;
    border-radius: 0 6px 6px 0;
    cursor: pointer;
    color: var(--text-secondary);
    min-width: 32px;
  }
  .clone-copy-btn:hover {
    background: var(--bg-hover);
    color: var(--text-primary);
  }

  .copied-check {
    color: var(--green);
    font-size: 14px;
    font-weight: 700;
  }

  .clone-footer {
    padding: 8px 12px;
    border-top: 1px solid var(--border);
  }

  .clone-footer-link {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 0;
    border: 0;
    background: none;
    font-size: 12px;
    color: var(--accent);
    text-decoration: none;
    cursor: pointer;
  }
  .clone-footer-link:hover {
    text-decoration: underline;
  }
  .clone-footer-link:disabled {
    cursor: wait;
    opacity: 0.65;
  }

  @media (max-width: 600px) {
    .repo-top {
      flex-direction: column;
    }

    .repo-actions {
      width: 100%;
      justify-content: flex-start;
    }

    /* Translated labels can wrap the clone button onto its own row. Keep
       its right-aligned dialog inside the viewport in either position. */
    .clone-area {
      margin-left: auto;
    }

    .clone-dropdown {
      width: min(340px, calc(100vw - 64px));
    }

    .action-btn {
      padding: 5px 10px;
      font-size: 13px;
    }
  }
</style>
