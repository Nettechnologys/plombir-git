<script lang="ts">
  import { page } from '$app/state';
  import RepoHeader from '#lib/components/RepoHeader.svelte';
  import { ApiError, wiki } from '#lib/api/client.svelte';
  import { isWikiAddress } from '#lib/api/wiki';
  import { viewerPermission } from '#lib/viewerPermission.svelte';
  import { LatestRepositoryResourceRequestFence } from '#lib/asyncStateOwnership';
  import { createT, formatDate } from '#lib/i18n';
  import { reveal, revealHash } from '#lib/htmlUrlTargets';
  import { findHeading, renderMarkdown, withHeadingIds, type TextHeading } from '#lib/utils/markdown';
  import ConfirmModal from '#lib/components/ConfirmModal.svelte';
  import { createConfirmer } from '#lib/confirm.svelte';
  import ErrorBanner from '#lib/components/ErrorBanner.svelte';

  const t = createT();
  const confirmer = createConfirmer();

  let owner = $derived(page.params.owner!);
  let repo = $derived(page.params.repo!);
  let title = $derived(page.params.title!);
  let wikiPage = $state<any>(null);
  let allPages = $state<any[]>([]);
  let loading = $state(true);
  let error = $state('');
  let editing = $state(false);
  let editContent = $state('');
  // The version the edit is made of, and the page as somebody else left it since.
  let editVersion = $state<number | undefined>(undefined);
  let conflict = $state<any>(null);
  let renderedHtml = $state('');
  let toc = $state<TextHeading[]>([]);
  let shownContent = $state<HTMLElement>();
  // The address names a heading and the text was not there to look in.
  let linkIsDue = false;
  // History
  let showHistory = $state(false);
  let revisions = $state<any[]>([]);
  let historyLoading = $state(false);
  let viewingRevision = $state<any | null>(null);
  let requestedRevisionId = $state<number | null>(null);
  let pageMutationBusy = $state(false);
  // Editing, restoring and deleting a page is behind `RepoWrite`
  // (card_3625a7b89abb); a reader keeps the page, its contents and its history.
  const permission = viewerPermission(() => owner, () => repo);
  let canWrite = $derived(permission.canWrite);
  let showsText = $derived(!showHistory && !(editing && canWrite));
  const pageRequests = new LatestRepositoryResourceRequestFence<string>();
  const historyRequests = new LatestRepositoryResourceRequestFence<string>();
  const revisionRequests = new LatestRepositoryResourceRequestFence<string>();
  let routeGeneration = 0;

  $effect(() => {
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedTitle = title;
    routeGeneration += 1;
    historyRequests.begin(expectedOwner, expectedRepo, expectedTitle);
    revisionRequests.begin(expectedOwner, expectedRepo, expectedTitle);
    wikiPage = null;
    allPages = [];
    loading = true;
    error = '';
    editing = false;
    editContent = '';
    editVersion = undefined;
    conflict = null;
    renderedHtml = '';
    toc = [];
    showHistory = false;
    revisions = [];
    historyLoading = false;
    viewingRevision = null;
    requestedRevisionId = null;
    pageMutationBusy = false;
    linkIsDue = true;
    void loadPage(expectedOwner, expectedRepo, expectedTitle);
  });

  $effect(() => {
    if (shownContent && linkIsDue) void revealLinkedHeading();
  });

  /** The heading the address names. The words of a page find nothing outside it. */
  function revealLinkedHeading() {
    linkIsDue = !shownContent;
    return revealHash((id) => findHeading(shownContent, toc, id));
  }

  function isCurrentRoute(
    expectedOwner: string,
    expectedRepo: string,
    expectedTitle: string,
    expectedRoute: number,
  ): boolean {
    return routeGeneration === expectedRoute
      && owner === expectedOwner
      && repo === expectedRepo
      && title === expectedTitle;
  }

  async function loadPage(expectedOwner: string, expectedRepo: string, expectedTitle: string) {
    const claim = pageRequests.begin(expectedOwner, expectedRepo, expectedTitle);
    try {
      loading = true;
      error = '';
      const [pageData, pages] = await Promise.all([
        wiki.get(expectedOwner, expectedRepo, expectedTitle),
        wiki.list(expectedOwner, expectedRepo),
      ]);
      if (!pageRequests.owns(claim, owner, repo, title)) return;
      wikiPage = pageData;
      allPages = pages;
      renderContent(pageData.content);
    } catch (e: any) {
      if (pageRequests.owns(claim, owner, repo, title)) error = e.message;
    } finally {
      if (pageRequests.owns(claim, owner, repo, title)) loading = false;
    }
  }

  function renderContent(content: string) {
    const { html, headings } = withHeadingIds(renderMarkdown(content));
    renderedHtml = html;
    toc = headings;
  }

  async function handleSave() {
    if (pageMutationBusy) return;
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedTitle = title;
    const expectedRoute = routeGeneration;
    const content = editContent;
    const version = editVersion;
    pageMutationBusy = true;
    error = '';
    pageRequests.begin(expectedOwner, expectedRepo, expectedTitle);
    try {
      await wiki.update(expectedOwner, expectedRepo, expectedTitle, content, version);
      if (!isCurrentRoute(expectedOwner, expectedRepo, expectedTitle, expectedRoute)) return;
      editing = false;
      conflict = null;
      await loadPage(expectedOwner, expectedRepo, expectedTitle);
    } catch (e: any) {
      if (!isCurrentRoute(expectedOwner, expectedRepo, expectedTitle, expectedRoute)) return;
      if (e instanceof ApiError && e.status === 409) {
        await showConflict(expectedOwner, expectedRepo, expectedTitle, expectedRoute);
      } else {
        error = e.message;
      }
    } finally {
      if (isCurrentRoute(expectedOwner, expectedRepo, expectedTitle, expectedRoute)) pageMutationBusy = false;
    }
  }

  /** The page changed since the edit began: show what is there, keep what was typed. */
  async function showConflict(
    expectedOwner: string,
    expectedRepo: string,
    expectedTitle: string,
    expectedRoute: number,
  ) {
    try {
      const current = await wiki.get(expectedOwner, expectedRepo, expectedTitle);
      if (!isCurrentRoute(expectedOwner, expectedRepo, expectedTitle, expectedRoute)) return;
      conflict = current;
      wikiPage = current;
      renderContent(current.content);
      // Saving again replaces this version, and no later one.
      editVersion = current.version;
    } catch (e: any) {
      if (!isCurrentRoute(expectedOwner, expectedRepo, expectedTitle, expectedRoute)) return;
      // What an earlier refusal showed is not what is there either.
      conflict = null;
      error = e.message;
    }
  }

  async function handleDelete() {
    if (!(await confirmer.ask({
      title: t('wiki.delete'),
      message: t('wiki.delete_confirm'),
      confirmLabel: t('wiki.delete'),
    }))) return;
    if (pageMutationBusy) return;
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedTitle = title;
    const expectedRoute = routeGeneration;
    pageMutationBusy = true;
    pageRequests.begin(expectedOwner, expectedRepo, expectedTitle);
    try {
      await wiki.remove(expectedOwner, expectedRepo, expectedTitle);
      if (!isCurrentRoute(expectedOwner, expectedRepo, expectedTitle, expectedRoute)) return;
      window.location.href = `/${expectedOwner}/${expectedRepo}/wiki`;
    } catch (e: any) {
      if (isCurrentRoute(expectedOwner, expectedRepo, expectedTitle, expectedRoute)) error = e.message;
    } finally {
      if (isCurrentRoute(expectedOwner, expectedRepo, expectedTitle, expectedRoute)) pageMutationBusy = false;
    }
  }

  function startEditing() {
    editContent = wikiPage?.content || '';
    editVersion = wikiPage?.version;
    conflict = null;
    editing = true;
  }

  function scrollToHeading(id: string) {
    const heading = findHeading(shownContent, toc, id);
    if (heading) reveal(heading, { behavior: 'smooth' });
  }

  async function toggleHistory() {
    showHistory = !showHistory;
    viewingRevision = null;
    requestedRevisionId = null;
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedTitle = title;
    if (!showHistory) {
      historyRequests.begin(expectedOwner, expectedRepo, expectedTitle);
      revisionRequests.begin(expectedOwner, expectedRepo, expectedTitle);
      historyLoading = false;
      return;
    }
    if (showHistory && revisions.length === 0) {
      const claim = historyRequests.begin(expectedOwner, expectedRepo, expectedTitle);
      historyLoading = true;
      try {
        const next = await wiki.history(expectedOwner, expectedRepo, expectedTitle);
        if (historyRequests.owns(claim, owner, repo, title) && showHistory) revisions = next;
      } catch (e: any) {
        if (historyRequests.owns(claim, owner, repo, title) && showHistory) {
          revisions = [];
          error = e.message || String(e);
        }
      } finally {
        if (historyRequests.owns(claim, owner, repo, title)) historyLoading = false;
      }
    }
  }

  async function viewRevision(rev: any) {
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedTitle = title;
    const revisionIdentity = `${expectedTitle}:${rev.id}`;
    if (viewingRevision?.id === rev.id || requestedRevisionId === rev.id) {
      revisionRequests.begin(expectedOwner, expectedRepo, revisionIdentity);
      viewingRevision = null;
      requestedRevisionId = null;
      return;
    }
    const claim = revisionRequests.begin(expectedOwner, expectedRepo, revisionIdentity);
    requestedRevisionId = rev.id;
    viewingRevision = null;
    try {
      const full = await wiki.revision(expectedOwner, expectedRepo, expectedTitle, rev.id);
      if (revisionRequests.owns(claim, owner, repo, `${title}:${rev.id}`) && requestedRevisionId === rev.id) {
        viewingRevision = full;
      }
    } catch {
      if (revisionRequests.owns(claim, owner, repo, `${title}:${rev.id}`) && requestedRevisionId === rev.id) {
        viewingRevision = rev;
      }
    }
  }

  async function restoreRevision(rev: any) {
    if (!(await confirmer.ask({
      title: t('wiki.restore_version'),
      message: t('wiki.restore_confirm', { version: rev.version }),
      confirmLabel: t('wiki.restore_version'),
      tone: 'primary',
    }))) return;
    if (pageMutationBusy) return;
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedTitle = title;
    const expectedRoute = routeGeneration;
    const content = viewingRevision?.content ?? rev.content;
    pageMutationBusy = true;
    pageRequests.begin(expectedOwner, expectedRepo, expectedTitle);
    try {
      await wiki.update(expectedOwner, expectedRepo, expectedTitle, content, wikiPage?.version);
      if (!isCurrentRoute(expectedOwner, expectedRepo, expectedTitle, expectedRoute)) return;
      showHistory = false;
      revisions = [];
      viewingRevision = null;
      requestedRevisionId = null;
      await loadPage(expectedOwner, expectedRepo, expectedTitle);
    } catch (e: any) {
      if (!isCurrentRoute(expectedOwner, expectedRepo, expectedTitle, expectedRoute)) return;
      error = e.message;
      if (e instanceof ApiError && e.status === 409) {
        await showConflict(expectedOwner, expectedRepo, expectedTitle, expectedRoute);
      }
    } finally {
      if (isCurrentRoute(expectedOwner, expectedRepo, expectedTitle, expectedRoute)) pageMutationBusy = false;
    }
  }
</script>

<svelte:window onhashchange={revealLinkedHeading} />

<svelte:head>
  <title>{title} · {t('wiki.repo_wiki', { repo: `${owner}/${repo}` })} · Plombir Git</title>
</svelte:head>

<div class="page-container">
  <RepoHeader {owner} {repo} activeTab="wiki" />

  {#if error}
    <ErrorBanner message={error} />
  {/if}

  {#if loading}
    <p class="text-secondary">{t('common.loading')}</p>
  {:else if wikiPage}
    <div class="wiki-layout">
      <!-- Sidebar -->
      <aside class="wiki-sidebar">
        <div class="sidebar-section">
          <h3>{t('wiki.pages')}</h3>
          <nav class="page-nav">
            {#each allPages.filter((p) => isWikiAddress(p.title)) as p}
              <a href={`/${owner}/${repo}/wiki/${encodeURIComponent(p.title)}`} class="page-link" class:active={p.title === title}>
                <span class="page-icon">📄</span>
                <span>{p.title}</span>
              </a>
            {/each}
          </nav>
        </div>

        {#if showsText && toc.length > 0}
          <div class="sidebar-section">
            <h3>{t('wiki.toc', 'Table of Contents')}</h3>
            <nav class="toc-nav">
              {#each toc as heading}
                <button
                  class="toc-link"
                  style="padding-left: {heading.level * 12}px"
                  onclick={() => scrollToHeading(heading.id)}
                >
                  {heading.text}
                </button>
              {/each}
            </nav>
          </div>
        {/if}
      </aside>

      <!-- Main content -->
      <div class="wiki-main">
        <div class="wiki-header">
          <h1>{title}</h1>
          <div class="header-actions">
            {#if wikiPage.updated_at}
              <span class="text-secondary text-sm">{t('wiki.last_edited', { date: formatDate(wikiPage.updated_at) })}</span>
            {/if}
            <button class="btn-outline" onclick={toggleHistory} class:active={showHistory} disabled={pageMutationBusy}>{t('wiki.history')}</button>
            {#if canWrite}
              <button class="btn-outline" onclick={startEditing} disabled={pageMutationBusy}>{t('wiki.edit')}</button>
              <button class="btn-outline btn-danger" onclick={handleDelete} disabled={pageMutationBusy}>{t('wiki.delete', 'Delete')}</button>
            {/if}
          </div>
        </div>

        {#if showHistory}
          <div class="history-panel">
            <h3>{t('wiki.revision_history')}</h3>
            {#if historyLoading}
              <p class="text-secondary">{t('wiki.loading_revisions')}</p>
            {:else if revisions.length === 0}
              <p class="text-secondary">{t('wiki.no_revisions_hint')}</p>
            {:else}
              <div class="revision-list">
                {#each revisions as rev}
                  <div class="revision-item" class:expanded={viewingRevision?.id === rev.id}>
                    <button class="revision-header" onclick={() => viewRevision(rev)}>
                      <span class="rev-version">v{rev.version}</span>
                      <span class="rev-msg">{rev.message || t('wiki.noMessage')}</span>
                      <span class="rev-date">{formatDate(rev.created_at)}</span>
                      <span class="rev-arrow">{viewingRevision?.id === rev.id ? '▲' : '▼'}</span>
                    </button>
                    {#if viewingRevision?.id === rev.id}
                      <div class="revision-content">
                        <pre class="rev-preview">{viewingRevision.content}</pre>
                        {#if canWrite}
                          <button class="btn-primary btn-sm" onclick={() => restoreRevision(rev)} disabled={pageMutationBusy}>
                            {t('wiki.restore_version')}
                          </button>
                        {/if}
                      </div>
                    {/if}
                  </div>
                {/each}
              </div>
            {/if}
          </div>
        {:else if editing && canWrite}
          <div class="edit-area">
            {#if conflict}
              <div class="conflict" role="alert">
                <p>{t('wiki.conflict')}</p>
                <details open>
                  <summary>{t('wiki.conflict_theirs')}</summary>
                  <pre class="rev-preview">{conflict.content}</pre>
                </details>
              </div>
            {/if}
            <textarea bind:value={editContent} rows="20"></textarea>
            <div class="form-actions">
              <button class="btn-primary" onclick={handleSave} disabled={pageMutationBusy}>{conflict ? t('wiki.save_over') : t('wiki.save')}</button>
              <button class="btn-secondary" onclick={() => editing = false}>{t('wiki.cancel')}</button>
            </div>
          </div>
        {:else}
          <div class="wiki-content markdown-body" bind:this={shownContent}>
            {@html renderedHtml}
          </div>
        {/if}

        <div class="wiki-footer">
          <a href={`/${owner}/${repo}/wiki`} class="back-link">← {t('wiki.back', 'Back to Wiki')}</a>
        </div>
      </div>
    </div>
  {:else}
    <div class="empty"><p>{t('wiki.not_found', 'Page not found')}</p></div>
  {/if}
</div>

<ConfirmModal {confirmer} />

<style>
.empty { text-align: center; padding: 48px; color: var(--text-secondary); }

  /* ── Layout ── */
  .wiki-layout {
    display: grid;
    grid-template-columns: 240px 1fr;
    gap: 24px;
    align-items: start;
  }
  @media (max-width: 900px) { .wiki-layout { grid-template-columns: 1fr; } }

  /* ── Sidebar ── */
  .wiki-sidebar {
    position: sticky;
    top: calc(var(--nav-height) + 8px);
  }
  /* In one column with the text it would stay over it. */
  @media (max-width: 900px) { .wiki-sidebar { position: static; } }
  .sidebar-section {
    background: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius);
    padding: 12px;
    margin-bottom: 12px;
  }
  .sidebar-section h3 {
    font-size: 12px;
    text-transform: uppercase;
    letter-spacing: 0.5px;
    color: var(--text-muted);
    margin: 0 0 8px;
    padding-bottom: 6px;
    border-bottom: 1px solid var(--border-light);
  }

  .page-nav { display: flex; flex-direction: column; gap: 2px; max-height: 300px; overflow-y: auto; }
  .page-link {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 4px 8px;
    border-radius: 4px;
    font-size: 13px;
    text-decoration: none;
    color: var(--text-primary);
  }
  .page-link:hover { background: var(--bg-hover); }
  .page-link.active { background: var(--bg-tertiary); font-weight: 600; }
  .page-icon { font-size: 12px; }

  .toc-nav { display: flex; flex-direction: column; gap: 2px; max-height: 400px; overflow-y: auto; }
  .toc-link {
    display: block;
    padding: 3px 8px;
    border-radius: 3px;
    font-size: 12px;
    color: var(--text-secondary);
    cursor: pointer;
    text-align: left;
    background: none;
    border: none;
    width: 100%;
  }
  .toc-link:hover { color: var(--accent); background: var(--bg-hover); }

  /* ── Main ── */
  .wiki-main {
    background: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius);
    padding: 24px;
    min-height: 400px;
  }

  .wiki-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    flex-wrap: wrap;
    gap: 12px;
    margin-bottom: 20px;
    border-bottom: 1px solid var(--border);
    padding-bottom: 12px;
  }
  h1 { font-size: 24px; margin: 0; }
  .header-actions { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
  .text-sm { font-size: 12px; }

  .btn-outline {
    padding: 5px 12px; background: none; border: 1px solid var(--border);
    border-radius: var(--radius); color: var(--text-primary); font-size: 13px; cursor: pointer;
  }
  .btn-outline:hover { background: var(--bg-hover); }
  .btn-danger { background: none; border-color: var(--red-dim); color: var(--red); }
  .btn-danger:hover { background: var(--danger-bg); color: var(--danger-text); }

  .btn-primary {
    padding: 6px 16px; background: var(--fill-accent); color: var(--on-fill);
    border: none; border-radius: var(--radius); font-size: 13px; cursor: pointer;
  }
  .btn-secondary {
    padding: 6px 16px; background: var(--bg-tertiary); color: var(--text-primary);
    border: 1px solid var(--border); border-radius: var(--radius); font-size: 13px; cursor: pointer;
  }

  .edit-area { margin-top: 8px; }
  textarea {
    width: 100%; padding: 12px; border: 1px solid var(--control-border);
    border-radius: var(--radius); font-size: 13px; font-family: var(--font-mono);
    background: var(--bg-primary); color: var(--text-primary);
    resize: vertical; box-sizing: border-box;
  }
  .conflict {
    padding: 12px; margin-bottom: 12px; font-size: 13px;
    border: 1px solid var(--yellow); border-radius: var(--radius);
  }
  .conflict p { margin: 0 0 8px; }
  .form-actions { display: flex; gap: 8px; margin-top: 12px; }

  /* ── Markdown Content ── */
  :global(.wiki-main .markdown-body) {
    line-height: 1.7;
    font-size: 15px;
    color: var(--text-primary);
    overflow-x: auto;
  }
  :global(.wiki-main .markdown-body h1), :global(.wiki-main .markdown-body h2), :global(.wiki-main .markdown-body h3),
  :global(.wiki-main .markdown-body h4), :global(.wiki-main .markdown-body h5), :global(.wiki-main .markdown-body h6) {
    margin: 1.2em 0 0.6em;
    color: var(--text-primary);
    scroll-margin-top: 24px;
  }
  :global(.wiki-main .markdown-body h1) { font-size: 1.8em; border-bottom: 1px solid var(--border-light); padding-bottom: 6px; }
  :global(.wiki-main .markdown-body h2) { font-size: 1.5em; border-bottom: 1px solid var(--border-light); padding-bottom: 4px; }
  :global(.wiki-main .markdown-body h3) { font-size: 1.25em; }
  :global(.wiki-main .markdown-body p) { margin: 0 0 12px; }
  :global(.wiki-main .markdown-body a) { color: var(--accent); }
  :global(.wiki-main .markdown-body code) {
    background: var(--bg-tertiary); padding: 2px 6px; border-radius: 3px;
    font-size: 13px; font-family: var(--font-mono);
  }
  :global(.wiki-main .markdown-body pre) {
    background: var(--terminal-bg); color: var(--terminal-text); padding: 14px; border-radius: 6px;
    overflow-x: auto; font-size: 13px; line-height: 1.5;
  }
  :global(.wiki-main .markdown-body pre code) { background: none; padding: 0; }
  :global(.wiki-main .markdown-body blockquote) {
    border-left: 4px solid var(--accent); padding: 4px 16px; margin: 12px 0;
    color: var(--text-secondary); background: var(--bg-primary); border-radius: 0 4px 4px 0;
  }
  :global(.wiki-main .markdown-body table) { border-collapse: collapse; width: 100%; margin: 12px 0; }
  :global(.wiki-main .markdown-body th), :global(.wiki-main .markdown-body td) {
    border: 1px solid var(--border); padding: 8px 12px; text-align: left; font-size: 14px;
  }
  :global(.wiki-main .markdown-body th) { background: var(--bg-tertiary); font-weight: 600; }
  :global(.wiki-main .markdown-body ul), :global(.wiki-main .markdown-body ol) { padding-left: 24px; margin: 8px 0; }
  :global(.wiki-main .markdown-body li) { margin: 4px 0; }
  :global(.wiki-main .markdown-body img) { max-width: 100%; border-radius: 4px; }
  :global(.wiki-main .markdown-body hr) { border: none; border-top: 1px solid var(--border); margin: 24px 0; }

  .wiki-footer { margin-top: 32px; padding-top: 16px; border-top: 1px solid var(--border-light); }
  .back-link { color: var(--accent); text-decoration: none; font-size: 14px; }
  .back-link:hover { text-decoration: underline; }

  .btn-outline.active { background: var(--bg-tertiary); border-color: var(--accent); color: var(--accent); }

  /* ── History panel ── */
  .history-panel { margin-top: 8px; }
  .history-panel h3 { font-size: 16px; font-weight: 600; margin: 0 0 16px; }
  .revision-list { display: flex; flex-direction: column; gap: 6px; }
  .revision-item { border: 1px solid var(--border); border-radius: var(--radius); overflow: hidden; }
  .revision-item.expanded { border-color: var(--accent); }
  .revision-header {
    display: flex; align-items: center; gap: 12px; padding: 10px 14px;
    background: var(--bg-primary); border: none; width: 100%; text-align: left; cursor: pointer;
  }
  .revision-header:hover { background: var(--bg-secondary); }
  .rev-version { font-size: 12px; font-weight: 700; color: var(--accent); min-width: 30px; }
  .rev-msg { flex: 1; font-size: 13px; color: var(--text-primary); }
  .rev-date { font-size: 12px; color: var(--text-muted); white-space: nowrap; }
  .rev-arrow { font-size: 10px; color: var(--text-muted); }
  .revision-content { padding: 12px 14px; border-top: 1px solid var(--border); background: var(--bg-secondary); }
  .rev-preview {
    font-size: 12px; font-family: var(--font-mono); color: var(--text-secondary);
    max-height: 200px; overflow-y: auto; white-space: pre-wrap; word-break: break-all;
    background: var(--bg-primary); border: 1px solid var(--border); border-radius: var(--radius);
    padding: 10px; margin-bottom: 10px;
  }
  .btn-sm { padding: 4px 10px; font-size: 12px; }
</style>
