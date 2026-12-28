<script lang="ts">
  import { copyToClipboard } from '#lib/clipboard';
  import { goto, replaceState } from '$app/navigation';
  import { onDestroy, tick } from 'svelte';
  import { page } from '$app/state';
  import RepoHeader from '#lib/components/RepoHeader.svelte';
  import GoToFile from '#lib/components/GoToFile.svelte';
  import { repos } from '#lib/api/client.svelte';
  import type { BlameLine } from '#lib/api/repos';
  import {
    LatestRepositoryResourceRequestFence,
    type RepositoryResourceRequestClaim,
  } from '#lib/asyncStateOwnership';
  import { createT } from '#lib/i18n';
  import { viewerPermission } from '#lib/viewerPermission.svelte';
  import ErrorBanner from '#lib/components/ErrorBanner.svelte';
  import { headingLinks } from '#lib/headingLinks.svelte';
  import { renderDocument } from '#lib/utils/markdown';
  import type { RepositoryLinkTargets } from '#lib/repoReadme';
  import { formatLineHash, parseLineHash, selectLine, type LineRange } from '#lib/lineAnchors';

  const t = createT();
  const MAX_EDITABLE_SIZE = 1024 * 1024;
  // An LFS object at most this large is read and shown as text when it is
  // text; anything larger is offered as a download.
  const MAX_LFS_TEXT_PREVIEW = 512 * 1024;
  const INLINE_IMAGE = /\.(png|jpe?g|gif|webp|avif|bmp|ico)$/i;

  type BlobData = {
    path: string;
    sha: string;
    size: number;
    content: string;
    encoding: string;
    is_binary: boolean;
    lossy?: boolean;
    name?: string;
    lfs?: { oid: string; size: number; available: boolean };
  };

  // What an LFS file shows instead of its pointer text.
  type LfsView =
    | { kind: 'missing' }
    | { kind: 'image'; src: string }
    | { kind: 'loading' }
    | { kind: 'text'; content: string }
    | { kind: 'download' };

  let owner = $derived(page.params.owner!);
  let repo = $derived(page.params.repo!);
  // Editing and deleting a file are `RepoWrite` (card_e1baa94866ed); a reader
  // is offered neither, rather than a button that ends in a 403.
  const permission = viewerPermission(() => owner, () => repo);
  let filePath = $derived(page.params.path!);
  let queryRef = $derived(page.url.searchParams.get('ref') || '');

  let blobData = $state<BlobData | null>(null);
  let lfsView = $state<LfsView | null>(null);
  let downloadError = $state('');
  let ref = $state('');
  let loading = $state(true);
  let error = $state('');
  let viewMode = $state<'rendered' | 'source'>('rendered');
  let copyStatus = $state('');
  let blameVisible = $state(false);
  let blameLoading = $state(false);
  let blameError = $state('');
  let blameLines = $state<BlameLine[]>([]);
  let blameRequest = 0;
  let deleteOpen = $state(false);
  let deleteMessage = $state('');
  let deleteError = $state('');
  let deleting = $state(false);
  // A deletion is a commit, and a tag or a commit id is not something to commit
  // to (card_843fb75f436b).
  let viewsBranch = $state(true);
  const blobRequests = new LatestRepositoryResourceRequestFence<string>();
  let routeGeneration = 0;
  // Nothing is asked of a page that was left: what it derives is gone.
  onDestroy(() => {
    routeGeneration += 1;
  });

  let isMarkdown = $derived(/\.(md|markdown)$/i.test(filePath));
  let lfs = $derived(blobData?.lfs ?? null);
  // An LFS file's committed text is its pointer: never shown or edited as the file.
  let isText = $derived(
    Boolean(blobData && !blobData.lfs && !blobData.is_binary && blobData.encoding === 'utf-8'),
  );
  // A lossy text has U+FFFD where the file's own bytes were: it can be read, but
  // saving it would write the replacement characters over them.
  let canEdit = $derived(
    Boolean(isText && blobData && !blobData.lossy && blobData.size <= MAX_EDITABLE_SIZE),
  );
  // Relative links and images lead from the file's own directory, as on
  // GitHub and Gitea; without that they resolved against this page's URL.
  let renderedMarkdown = $derived(
    renderDocument(
      isMarkdown && isText && blobData?.content ? blobData.content : '', fileLinks(),
    ),
  );
  const headings = headingLinks(
    () => [owner, repo, filePath, queryRef],
    () => renderedMarkdown.places,
  );
  // The text the code view shows: an LFS object's own text, or the blob's.
  let sourceText = $derived(
    lfsView?.kind === 'text' ? lfsView.content : isText && blobData ? blobData.content : null,
  );
  let contentLines = $derived(sourceText === null ? [] : getLineNumbers(sourceText));

  // The file highlighted as one text and cut into lines (card_61e77c8abec1);
  // `null` until the grammar module has loaded, and the lines show plain
  // meanwhile. A result for text that has since changed is dropped.
  let highlightedLines = $state<string[] | null>(null);
  let highlightRequest = 0;
  $effect(() => {
    const text = sourceText;
    const path = filePath;
    const request = ++highlightRequest;
    highlightedLines = null;
    if (text === null || (isMarkdown && viewMode === 'rendered' && lfsView?.kind !== 'text')) return;
    void import('#lib/highlight')
      .then(({ highlightLines, languageForPath }) => {
        if (request === highlightRequest) highlightedLines = highlightLines(text, languageForPath(path));
      })
      .catch(() => {
        // Highlighting is optional: the plain lines stay.
      });
  });

  // `#L10` / `#L10-L20`: the selected lines, read from the URL and written
  // back to it on a click, so the address names what is highlighted.
  let selectedLines = $state<LineRange | null>(null);
  let scrolledToSelection = false;
  $effect(() => {
    selectedLines = parseLineHash(page.url.hash);
  });
  $effect(() => {
    // Once per page: bring the linked line into view when the code arrives.
    if (scrolledToSelection || !selectedLines || contentLines.length === 0) return;
    scrolledToSelection = true;
    const first = selectedLines.start;
    void tick().then(() => {
      document.getElementById(`L${first}`)?.scrollIntoView?.({ block: 'center' });
    });
  });

  function lineSelected(line: number): boolean {
    return selectedLines !== null && line >= selectedLines.start && line <= selectedLines.end;
  }

  function clickLine(event: MouseEvent, line: number) {
    event.preventDefault();
    const next = selectLine(selectedLines, line, event.shiftKey);
    selectedLines = next;
    replaceState(`${page.url.pathname}${page.url.search}${formatLineHash(next)}`, {});
  }

  function buildRepoQuery(nextRef: string, nextPath: string) {
    const params = new URLSearchParams();
    if (nextRef) params.set('ref', nextRef);
    if (nextPath) params.set('path', nextPath);
    const qs = params.toString();
    return qs ? `?${qs}` : '';
  }

  function buildRepoHref(
    nextRef: string,
    nextPath: string,
    routeOwner = owner,
    routeRepo = repo,
  ) {
    return `/${routeOwner}/${routeRepo}${buildRepoQuery(nextRef, nextPath)}`;
  }

  function encodeRepoPath(path: string): string {
    return path.split('/').map(encodeURIComponent).join('/');
  }

  function buildBlobHref(nextRef = ref) {
    const params = new URLSearchParams();
    if (nextRef) params.set('ref', nextRef);
    const qs = params.toString();
    return `/${owner}/${repo}/blob/${encodeRepoPath(filePath)}${qs ? `?${qs}` : ''}`;
  }

  function fileLinks(): RepositoryLinkTargets {
    const slash = filePath.lastIndexOf('/');
    const query = buildRepoQuery(ref, '');
    return {
      directory: slash === -1 ? '' : filePath.slice(0, slash),
      page: (target, isDirectory) =>
        isDirectory ? buildRepoHref(ref, target) : `/${owner}/${repo}/blob/${encodeRepoPath(target)}${query}`,
      image: (target) => repos.rawUrl(owner, repo, target, ref || undefined),
    };
  }

  function buildEditHref() {
    const params = new URLSearchParams();
    if (blobData?.sha) params.set('sha', blobData.sha);
    if (ref) params.set('ref', ref);
    const qs = params.toString();
    return `/${owner}/${repo}/edit/${encodeRepoPath(filePath)}${qs ? `?${qs}` : ''}`;
  }

  function getBreadcrumbs(): { name: string; href: string }[] {
    const parts = filePath.split('/');
    const crumbs: { name: string; href: string }[] = [];
    let accumulated = '';
    for (let i = 0; i < parts.length - 1; i += 1) {
      accumulated = accumulated ? `${accumulated}/${parts[i]}` : parts[i];
      crumbs.push({ name: parts[i], href: buildRepoHref(ref, accumulated) });
    }
    return crumbs;
  }

  let breadcrumbs = $derived(getBreadcrumbs());

  $effect(() => {
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedPath = filePath;
    const expectedRef = queryRef;
    const expectedRoute = ++routeGeneration;

    ref = expectedRef;
    blobData = null;
    lfsView = null;
    downloadError = '';
    loading = true;
    error = '';
    viewMode = 'rendered';
    deleteOpen = false;
    deleteMessage = `Delete ${expectedPath}`;
    deleteError = '';
    deleting = false;
    viewsBranch = true;
    copyStatus = '';
    blameRequest += 1;
    blameVisible = false;
    blameLoading = false;
    blameError = '';
    blameLines = [];
    void loadBlob(expectedOwner, expectedRepo, expectedPath, expectedRef, expectedRoute);
  });

  async function toggleBlame() {
    blameVisible = !blameVisible;
    const request = ++blameRequest;
    if (!blameVisible || blameLines.length > 0) return;
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedPath = filePath;
    const expectedRef = queryRef;
    const expectedRoute = routeGeneration;
    blameLoading = true;
    blameError = '';
    viewMode = 'source';
    try {
      const lines = await repos.blame(expectedOwner, expectedRepo, expectedPath, expectedRef || undefined);
      if (request === blameRequest && isCurrentRoute(expectedOwner, expectedRepo, expectedPath, expectedRef, expectedRoute)) {
        blameLines = lines;
      }
    } catch (error) {
      if (request === blameRequest && isCurrentRoute(expectedOwner, expectedRepo, expectedPath, expectedRef, expectedRoute)) {
        blameError = error instanceof Error ? error.message : String(error);
      }
    } finally {
      if (request === blameRequest && isCurrentRoute(expectedOwner, expectedRepo, expectedPath, expectedRef, expectedRoute)) {
        blameLoading = false;
      }
    }
  }

  function blobResource(path: string, activeRef: string) {
    return `${path}\u0000${activeRef}`;
  }

  function isCurrentRoute(
    expectedOwner: string,
    expectedRepo: string,
    expectedPath: string,
    expectedRef: string,
    expectedRoute: number,
  ) {
    return (
      routeGeneration === expectedRoute &&
      owner === expectedOwner &&
      repo === expectedRepo &&
      filePath === expectedPath &&
      queryRef === expectedRef
    );
  }

  function ownsBlobClaim(
    claim: RepositoryResourceRequestClaim<string>,
    expectedOwner: string,
    expectedRepo: string,
    expectedPath: string,
    expectedRef: string,
    expectedRoute: number,
  ) {
    return (
      blobRequests.owns(claim, owner, repo, blobResource(filePath, queryRef)) &&
      isCurrentRoute(expectedOwner, expectedRepo, expectedPath, expectedRef, expectedRoute)
    );
  }

  async function loadBlob(
    expectedOwner: string,
    expectedRepo: string,
    expectedPath: string,
    expectedRef: string,
    expectedRoute: number,
  ) {
    const claim = blobRequests.begin(
      expectedOwner,
      expectedRepo,
      blobResource(expectedPath, expectedRef),
    );
    try {
      const nextBlob = await repos.blob(
        expectedOwner,
        expectedRepo,
        expectedPath,
        expectedRef || undefined,
      );
      if (
        ownsBlobClaim(
          claim,
          expectedOwner,
          expectedRepo,
          expectedPath,
          expectedRef,
          expectedRoute,
        )
      ) {
        blobData = nextBlob;
        if (nextBlob.lfs) {
          void loadLfsView(
            nextBlob.lfs,
            claim,
            expectedOwner,
            expectedRepo,
            expectedPath,
            expectedRef,
            expectedRoute,
          );
        }
      }
    } catch (e) {
      if (
        ownsBlobClaim(
          claim,
          expectedOwner,
          expectedRepo,
          expectedPath,
          expectedRef,
          expectedRoute,
        )
      ) error = e instanceof Error ? e.message : String(e);
    } finally {
      if (
        ownsBlobClaim(
          claim,
          expectedOwner,
          expectedRepo,
          expectedPath,
          expectedRef,
          expectedRoute,
        )
      ) loading = false;
    }
  }

  /** Decide what an LFS file shows, reading small objects to see if they are text. */
  async function loadLfsView(
    object: { oid: string; size: number; available: boolean },
    claim: RepositoryResourceRequestClaim<string>,
    expectedOwner: string,
    expectedRepo: string,
    expectedPath: string,
    expectedRef: string,
    expectedRoute: number,
  ) {
    const owns = () =>
      ownsBlobClaim(claim, expectedOwner, expectedRepo, expectedPath, expectedRef, expectedRoute);
    if (!object.available) {
      lfsView = { kind: 'missing' };
      return;
    }
    if (INLINE_IMAGE.test(expectedPath)) {
      lfsView = {
        kind: 'image',
        src: repos.rawUrl(expectedOwner, expectedRepo, expectedPath, expectedRef || undefined),
      };
      return;
    }
    if (object.size > MAX_LFS_TEXT_PREVIEW) {
      lfsView = { kind: 'download' };
      return;
    }
    lfsView = { kind: 'loading' };
    try {
      const bytes = new Uint8Array(
        await repos.rawBytes(expectedOwner, expectedRepo, expectedPath, expectedRef || undefined),
      );
      if (!owns()) return;
      const text = bytes.includes(0) ? null : decodeUtf8(bytes);
      lfsView = text === null ? { kind: 'download' } : { kind: 'text', content: text };
    } catch {
      // The download button reports its own failure; a preview that could not
      // be read is no reason to hide the file.
      if (owns()) lfsView = { kind: 'download' };
    }
  }

  function decodeUtf8(bytes: Uint8Array): string | null {
    try {
      return new TextDecoder('utf-8', { fatal: true }).decode(bytes);
    } catch {
      return null;
    }
  }

  async function downloadFile() {
    downloadError = '';
    try {
      await repos.downloadRaw(owner, repo, filePath, ref || undefined);
    } catch (err) {
      downloadError = t('repo.blob.download_failed', {
        message: err instanceof Error ? err.message : String(err),
      });
    }
  }

  function formatFileSize(size: number) {
    if (size < 1024) return size + t('repo.file_size.b');
    if (size < 1024 * 1024) return (size / 1024).toFixed(1) + t('repo.file_size.kb');
    return (size / (1024 * 1024)).toFixed(1) + t('repo.file_size.mb');
  }

  function getLineNumbers(content: string): { num: number; text: string }[] {
    const lines = content.split('\n');
    // The end of the last line does not begin another one.
    if (lines.length > 1 && lines.at(-1) === '') lines.pop();
    return lines.map((line, i) => ({ num: i + 1, text: line }));
  }


  async function copyText(value: string, label: string) {
    try {
      if (!(await copyToClipboard(value))) throw new Error(t('common.copy_failed', 'Copying failed. Select the text and copy it yourself.'));
      copyStatus = label;
      setTimeout(() => {
        copyStatus = '';
      }, 1600);
    } catch (err) {
      copyStatus = err instanceof Error ? err.message : String(err);
    }
  }

  function copyPath() {
    copyText(filePath, t('repo.blob.copied'));
  }

  function copyLink() {
    const href = typeof window === 'undefined'
      ? buildBlobHref()
      : `${window.location.origin}${buildBlobHref()}`;
    copyText(href, t('repo.blob.copied'));
  }

  function isConflictError(message: string): boolean {
    const normalized = message.toLowerCase();
    return normalized.includes('sha mismatch') || normalized.includes('conflict');
  }

  async function toggleDelete() {
    deleteOpen = !deleteOpen;
    const expectedRef = queryRef;
    if (!deleteOpen || !expectedRef) return;
    const expectedRoute = routeGeneration;
    try {
      const branches = await repos.branches(owner, repo);
      if (routeGeneration !== expectedRoute) return;
      viewsBranch = !branches?.length || branches.some((branch) => branch.name === expectedRef);
    } catch {
      // Unknown: the server refuses a deletion on what is not a branch.
    }
  }

  async function deleteFile() {
    if (deleting || !blobData?.sha) return;

    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedPath = filePath;
    const expectedRef = ref;
    const expectedRoute = routeGeneration;
    const expectedSha = blobData.sha;
    const message = deleteMessage.trim() || `Delete ${expectedPath}`;

    deleting = true;
    deleteError = '';
    try {
      await repos.deleteContent(expectedOwner, expectedRepo, expectedPath, {
        branch: expectedRef || undefined,
        message,
        sha: expectedSha,
      });
      if (
        !isCurrentRoute(
          expectedOwner,
          expectedRepo,
          expectedPath,
          expectedRef,
          expectedRoute,
        )
      ) return;
      await goto(buildRepoHref(expectedRef, '', expectedOwner, expectedRepo));
    } catch (err) {
      if (
        !isCurrentRoute(
          expectedOwner,
          expectedRepo,
          expectedPath,
          expectedRef,
          expectedRoute,
        )
      ) return;
      const message = err instanceof Error ? err.message : String(err);
      deleteError = isConflictError(message)
        ? t('repo.blob.delete_conflict')
        : t('repo.blob.delete_failed', { message });
    } finally {
      if (
        isCurrentRoute(
          expectedOwner,
          expectedRepo,
          expectedPath,
          expectedRef,
          expectedRoute,
        )
      ) deleting = false;
    }
  }
</script>

<svelte:head>
  <title>{filePath} · {owner}/{repo} · Plombir Git</title>
</svelte:head>

<div class="page-container">
  <RepoHeader {owner} {repo} activeTab="code" />

  {#if error}
    <ErrorBanner message={error} />
  {/if}

  {#if loading}
    <p class="text-secondary">{t('common.loading')}</p>
  {:else if blobData}
    <div class="blob-toolbar">
      <nav class="blob-breadcrumb" aria-label={t('repo.browser.path', 'Path')}>
        <a href={buildRepoHref(ref, '')} class="crumb-link">{repo}</a>
        {#each breadcrumbs as crumb}
          <span class="crumb-sep" aria-hidden="true">/</span>
          <a href={crumb.href} class="crumb-link">{crumb.name}</a>
        {/each}
        <span class="crumb-sep" aria-hidden="true">/</span>
        <span class="crumb-current" aria-current="page">{filePath.split('/').pop()}</span>
      </nav>
      <div class="blob-go-to-file">
        <GoToFile {owner} {repo} {ref} />
      </div>
    </div>

    <div class="file-header">
      <div class="file-info">
        <span class="file-path">{filePath.split('/').pop()}</span>
      </div>
      <div class="file-meta">
        {#if lfs}
          <span class="lfs-badge" title={t('repo.blob.lfs_title')}>{t('repo.blob.lfs_badge')}</span>
        {/if}
        {#if isText || lfsView?.kind === 'text'}
          <span class="file-lines">{t('repo.lines_count', { count: contentLines.length })}</span>
        {/if}
        <span class="file-size">({formatFileSize(lfs ? lfs.size : blobData.size)})</span>
      </div>
      <div class="file-actions">
        {#if isText && !lfs && blobData.size <= 256 * 1024}
          <button type="button" class="btn-outline btn-sm" onclick={toggleBlame}>
            {blameVisible ? t('repo.blob.hide_blame', 'Hide blame') : t('repo.blob.blame', 'Blame')}
          </button>
        {/if}
        {#if isMarkdown && isText}
          <button
            type="button"
            class="btn-outline btn-sm"
            onclick={() => viewMode = viewMode === 'rendered' ? 'source' : 'rendered'}
          >
            {viewMode === 'rendered' ? t('repo.blob.raw') : t('repo.blob.rendered')}
          </button>
        {/if}
        <button type="button" class="btn-outline btn-sm" onclick={copyPath}>
          {t('repo.blob.copy_path')}
        </button>
        <button type="button" class="btn-outline btn-sm" onclick={copyLink}>
          {t('repo.blob.copy_link')}
        </button>
        {#if !lfs || lfs.available}
          <button type="button" class="btn-outline btn-sm" onclick={downloadFile}>
            {t('repo.blob.download')}
          </button>
        {/if}
        {#if permission.canWrite}
          {#if canEdit}
            <a href={buildEditHref()} class="btn-outline btn-sm">
              {t('repo.edit_file')}
            </a>
          {:else}
            <span class="btn-outline btn-sm disabled" title={t('repo.blob.edit_unavailable')}>
              {t('repo.edit_file')}
            </span>
          {/if}
          <button type="button" class="btn-outline btn-sm danger" onclick={toggleDelete}>
            {t('repo.blob.delete_file')}
          </button>
        {/if}
      </div>
    </div>

    {#if copyStatus}
      <div class="copy-status">{copyStatus}</div>
    {/if}
    {#if downloadError}
      <ErrorBanner message={downloadError} />
    {/if}
    {#if blameLoading}<div class="warning-banner">{t('common.loading')}</div>{/if}
    {#if blameError}<ErrorBanner message={blameError} />{/if}

    {#if lfs}
      <div class="lfs-banner">{t('repo.blob.lfs_stored')}</div>
    {:else if blobData.is_binary}
      <div class="warning-banner">{t('repo.blob.binary_file')}</div>
    {:else if blobData.lossy}
      <div class="warning-banner">{t('repo.blob.not_utf8')}</div>
    {:else if blobData.size > MAX_EDITABLE_SIZE}
      <div class="warning-banner">{t('repo.blob.large_file')}</div>
    {/if}

    {#if deleteOpen && permission.canWrite}
      <div class="delete-panel">
        <div>
          <strong>{t('repo.blob.delete_title')}</strong>
          <p>{filePath}</p>
        </div>
        {#if deleteError}
          <ErrorBanner message={deleteError} />
        {/if}
        {#if viewsBranch}
          <label for="delete-message">{t('repo.blob.delete_message')}</label>
          <input
            id="delete-message"
            bind:value={deleteMessage}
            placeholder={t('repo.blob.delete_placeholder', { path: filePath })}
          />
        {:else}
          <p>{t('repo.blob.delete_needs_branch', { ref })}</p>
        {/if}
        <div class="delete-actions">
          <button type="button" class="btn-outline btn-sm" onclick={() => deleteOpen = false}>
            {t('common.cancel')}
          </button>
          {#if viewsBranch}
            <button type="button" class="btn-danger btn-sm" onclick={deleteFile} disabled={deleting}>
              {deleting ? t('repo.blob.deleting') : t('repo.blob.delete_file')}
            </button>
          {/if}
        </div>
      </div>
    {/if}

    <div class="file-content">
      {#if lfsView?.kind === 'missing'}
        <div class="empty-state lfs-missing">{t('repo.blob.lfs_missing')}</div>
      {:else if lfsView?.kind === 'image'}
        <div class="image-view">
          <img src={lfsView.src} alt={filePath.split('/').pop()} />
        </div>
      {:else if lfsView?.kind === 'loading'}
        <div class="empty-state">{t('common.loading')}</div>
      {:else if lfsView?.kind === 'text'}
        {@render codeTable()}
      {:else if lfsView?.kind === 'download'}
        <div class="empty-state">
          <p>{t('repo.blob.lfs_download_hint')}</p>
          <button type="button" class="btn-outline btn-sm" onclick={downloadFile}>
            {t('repo.blob.download')}
          </button>
        </div>
      {:else if lfs}
        <div class="empty-state">{t('common.loading')}</div>
      {:else if blobData.is_binary}
        <div class="empty-state">{t('repo.blob.binary_file')}</div>
      {:else if isMarkdown && viewMode === 'rendered'}
        <div class="markdown-body" bind:this={headings.content}>
          {@html renderedMarkdown.html || `<p>${t('repo.blob.empty')}</p>`}
        </div>
      {:else if blobData.content}
        {@render codeTable()}
      {:else}
        <div class="empty-state">{t('repo.blob.empty')}</div>
      {/if}
    </div>
  {/if}
</div>

{#snippet codeTable()}
  <div class="code-view">
    <table class="code-table">
      <tbody>
        {#each contentLines as line, index (line.num)}
          <tr class:selected={lineSelected(line.num)}>
            {#if blameVisible}
              <td class="blame-cell">
                {#if blameLines[index]?.line === line.num}
                  <span title={blameLines[index].summary}>{blameLines[index].author}</span>
                  <a href={`/${owner}/${repo}/commits/${blameLines[index].commit}`} title={blameLines[index].summary}>
                    {blameLines[index].commit.slice(0, 7)}
                  </a>
                {/if}
              </td>
            {/if}
            <td class="line-number">
              <a id={`L${line.num}`} href={`#L${line.num}`} onclick={(event) => clickLine(event, line.num)}>{line.num}</a>
            </td>
            <td class="line-content">
              {#if highlightedLines}
                <!-- highlight.js escapes the source; the markup is its own spans. -->
                <code class="hljs-code">{@html highlightedLines[index] || ' '}</code>
              {:else}
                <code class="hljs-code">{line.text || ' '}</code>
              {/if}
            </td>
          </tr>
        {/each}
      </tbody>
    </table>
  </div>
{/snippet}

<style>
  .blame-cell {
    white-space: nowrap;
    color: var(--text-secondary);
    border-right: 1px solid var(--border);
    padding: 0 8px;
    font-size: 11px;
  }

  .blame-cell a { margin-left: 8px; }
  .blob-toolbar {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 8px 16px;
    margin-bottom: 12px;
  }
  .blob-breadcrumb {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 4px;
    min-width: 0;
    font-size: 16px;
    overflow-wrap: anywhere;
  }
  .crumb-current { font-weight: 600; }
  .blob-go-to-file { display: flex; flex: 0 1 320px; min-width: 200px; }

  .crumb-link {
    color: var(--accent);
    text-decoration: none;
  }

  .crumb-link:hover {
    text-decoration: underline;
  }

  .crumb-sep {
    color: var(--text-muted);
  }

  .file-header {
    display: grid;
    grid-template-columns: minmax(160px, 1fr) auto minmax(280px, auto);
    align-items: center;
    gap: 12px;
    padding: 10px 16px;
    background: var(--bg-secondary);
    border: 1px solid var(--border);
    border-bottom: none;
    border-radius: var(--radius) var(--radius) 0 0;
    font-size: 13px;
  }

  .file-info {
    min-width: 0;
  }

  .file-path {
    display: block;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    font-family: var(--font-mono);
    font-weight: 600;
  }

  .file-meta {
    display: flex;
    align-items: center;
    gap: 10px;
    color: var(--text-muted);
    font-size: 12px;
    white-space: nowrap;
  }

  .file-lines {
    color: var(--text-secondary);
  }

  .file-actions {
    display: flex;
    justify-content: flex-end;
    flex-wrap: wrap;
    gap: 6px;
  }

  .btn-outline,
  .btn-danger {
    border-radius: 6px;
    min-height: 32px;
    padding: 5px 10px;
    font-size: 13px;
    text-decoration: none;
    cursor: pointer;
  }

  .btn-outline {
    border: 1px solid var(--border);
    background: var(--bg-primary);
    color: var(--text-primary);
  }

  .btn-outline:hover {
    background: var(--bg-tertiary);
  }

  .btn-outline.disabled {
    opacity: 0.55;
    cursor: not-allowed;
    pointer-events: none;
  }

  .btn-outline.danger {
    color: var(--red);
  }

  .btn-danger {
    border: 1px solid var(--fill-red);
    background: var(--fill-red);
    color: var(--on-fill);
  }

  .btn-danger:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }

  .copy-status,
  .warning-banner,
  .delete-panel {
    border: 1px solid var(--border);
    border-bottom: none;
    background: var(--bg-primary);
    padding: 10px 16px;
    font-size: 13px;
  }

  .copy-status {
    color: var(--text-secondary);
  }

  .warning-banner {
    border-color: var(--warning-border);
    background: var(--warning-bg);
    color: var(--warning-text);
  }

  .delete-panel {
    display: grid;
    gap: 10px;
    border-color: var(--error-border);
    background: var(--danger-bg);
  }

  .delete-panel p {
    margin: 3px 0 0;
    color: var(--text-muted);
    font-family: var(--font-mono);
  }

  .delete-panel label {
    font-size: 13px;
    font-weight: 600;
  }

  .delete-panel input {
    min-height: 36px;
    padding: 7px 10px;
    border: 1px solid var(--control-border);
    border-radius: 6px;
    background: var(--bg-primary);
    color: var(--text-primary);
  }

  .delete-actions {
    display: flex;
    justify-content: flex-end;
    gap: 8px;
  }

  .file-content {
    background: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: 0 0 var(--radius) var(--radius);
    overflow: auto;
  }

  .code-view {
    overflow-x: auto;
  }

  .code-table {
    width: 100%;
    border-collapse: collapse;
    font-size: 13px;
    line-height: 1.6;
  }

  .code-table tr:hover {
    background: var(--neutral-bg);
  }

  .line-number {
    padding: 0 12px 0 16px;
    text-align: right;
    color: var(--text-muted);
    font-size: 12px;
    user-select: none;
    border-right: 1px solid var(--border-light);
    white-space: nowrap;
    vertical-align: top;
    width: 1%;
  }

  .line-content {
    padding: 0 16px;
    white-space: pre;
    font-family: var(--font-mono);
  }

  .line-number a {
    color: inherit;
    text-decoration: none;
  }

  .line-number a:hover {
    color: var(--text-primary);
  }

  tr.selected td {
    background: var(--warning-bg);
  }

  tr.selected .line-number a {
    color: var(--text-primary);
  }

  .hljs-code {
    font-family: inherit;
    font-size: inherit;
    line-height: inherit;
    white-space: pre;
    tab-size: 4;
  }

  .markdown-body {
    padding: 32px;
    line-height: 1.7;
  }

  .markdown-body :global(h1),
  .markdown-body :global(h2),
  .markdown-body :global(h3) {
    margin-top: 24px;
    margin-bottom: 12px;
    border-bottom: 1px solid var(--border);
    padding-bottom: 8px;
  }

  .markdown-body :global(p) {
    margin-bottom: 12px;
  }

  .markdown-body :global(code) {
    background: var(--bg-tertiary);
    padding: 2px 6px;
    border-radius: 3px;
    font-size: 12px;
  }

  .markdown-body :global(pre code) {
    display: block;
    padding: 12px;
    overflow: auto;
  }

  .empty-state {
    padding: 24px;
    color: var(--text-muted);
  }

  .lfs-badge {
    border: 1px solid var(--border);
    border-radius: 999px;
    padding: 1px 8px;
    font-weight: 600;
    color: var(--text-secondary);
  }

  .lfs-banner {
    border: 1px solid var(--border);
    border-bottom: none;
    background: var(--bg-primary);
    padding: 10px 16px;
    font-size: 13px;
    color: var(--text-secondary);
  }

  .image-view {
    padding: 24px;
    text-align: center;
  }

  .image-view img {
    max-width: 100%;
    height: auto;
  }

  @media (max-width: 820px) {
    .file-header {
      grid-template-columns: 1fr;
      align-items: stretch;
    }

    .file-actions {
      justify-content: flex-start;
    }

    .delete-actions {
      justify-content: flex-start;
    }
  }
</style>
