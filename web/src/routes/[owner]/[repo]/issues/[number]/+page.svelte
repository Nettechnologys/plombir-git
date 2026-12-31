<script lang="ts">
  import { onDestroy, untrack } from 'svelte';
  import { page } from '$app/state';
  import { goto } from '$app/navigation';
  import ReactionBar from '#lib/components/ReactionBar.svelte';
  import RepoHeader from '#lib/components/RepoHeader.svelte';
  import AttachmentPanel from '#lib/components/AttachmentPanel.svelte';
  import BotBadge from '#lib/components/BotBadge.svelte';
  import ImportedBadge from '#lib/components/ImportedBadge.svelte';
  import ImportedPeople from '#lib/components/ImportedPeople.svelte';
  import LabelChip from '#lib/components/LabelChip.svelte';
  import Modal from '#lib/components/Modal.svelte';
  import ThreadSubscription from '#lib/components/ThreadSubscription.svelte';
  import {
    agentReadsUntrustedAuthor,
    agentRunLogHref,
    agentRuns,
    buildIssueLinksPayload,
    collaborators,
    issues,
    labels,
    milestones,
    repos,
    type AgentRun,
    type Issue,
    type IssueComment,
    type IssueLinksFormState,
    type Milestone,
    type RepoPermission,
  } from '#lib/api/client.svelte';
  import { isGone, isSignedOut } from '#lib/api/error';
  import { LatestRepositoryResourceRequestFence } from '#lib/asyncStateOwnership';
  import { confirmUser, getUser } from '#lib/stores/auth.svelte';
  import ErrorBanner from '#lib/components/ErrorBanner.svelte';
  import { canModifyComment, isEdited } from '#lib/commentState';
  import { canWriteRepo, isRepoAdmin } from '#lib/repoPermission';
  import { createT, formatDate, formatTranslationFallback } from '#lib/i18n';
  import { renderMarkdown as renderMarkdownSafe } from '#lib/utils/markdown';
  import { focusHold } from '#lib/focusHold';
  import { revealHash } from '#lib/htmlUrlTargets';

  const t = createT();

  let owner = $derived(page.params.owner!);
  let repo = $derived(page.params.repo!);
  let number = $derived(parseInt(page.params.number!));
  let issue = $state<Issue | null>(null);
  let commentList = $state<IssueComment[]>([]);
  let milestoneList = $state<Milestone[]>([]);
  let assigneeOptions = $state<Array<{ id: number; label: string }>>([]);
  /** The collaborators that are bots, which may be agents (ADR-0001 D7). */
  let botIds = $state<Set<number>>(new Set());
  // Until a read has answered. What was read before stays on the screen, and an
  // action that takes the place of the read leaves this set: it is still owed.
  let loading = $state(true);
  let reads = $state(0);
  // The comment of the address is gone to once, not after every read.
  let linkIsDue = false;
  let mutationBusy = $state(false);
  let error = $state('');
  let readFailed = $state(false);
  let newComment = $state('');
  let commentField = $state<HTMLTextAreaElement>();
  let linkForm = $state<IssueLinksFormState>({ assigneeId: '', milestoneId: '' });
  let warnUntrustedAuthor = $derived(
    issue !== null &&
      agentReadsUntrustedAuthor(linkForm, issue.assignee_id, botIds, issue.author_can_write),
  );
  const issueRequests = new LatestRepositoryResourceRequestFence<number>();
  // The comments are also read on their own, so they have an order of their own.
  // `readingComments` is, like `loading`, true while a read of them is owed.
  const commentRequests = new LatestRepositoryResourceRequestFence<number>();
  const runRequests = new LatestRepositoryResourceRequestFence<number>();
  let readingComments = false;
  let routeGeneration = 0;
  // Nothing is asked of a page that was left: what it derives is gone.
  onDestroy(() => {
    routeGeneration += 1;
  });
  // The session has ended: who is signed in is asked before the next read.
  let viewerIsUnknown = false;
  const focus = focusHold();

  // Comment edit/delete and issue deletion (card_60961272e1ba): offered to a
  // comment's author and to repository administrators — the two the server
  // lets through — and deleting the issue to administrators only.
  let viewerPermission = $state<RepoPermission | null>(null);
  let viewer = $derived(getUser());
  let isAdmin = $derived(isRepoAdmin(viewerPermission));
  // Editing the issue itself — state, assignee, milestone, attachments — is
  // `RepoWrite`; commenting is `RepoAuthRead`, any signed-in reader
  // (card_270a0a77fd79).
  let canWrite = $derived(canWriteRepo(viewerPermission));
  let editingCommentId = $state<number | null>(null);
  // The one whose editor is shown.
  let editedCommentId = $derived(
    commentList.some((comment) => comment.id === editingCommentId && canModifyComment(comment, viewer, viewerPermission))
      ? editingCommentId
      : null,
  );
  let editDraft = $state('');
  let editBusy = $state(false);
  let editError = $state('');
  let pendingCommentDelete = $state<IssueComment | null>(null);
  let commentDeleteBusy = $state(false);
  let commentDeleteError = $state('');
  let issueDeleteOpen = $state(false);
  let issueDeleteBusy = $state(false);
  let issueDeleteError = $state('');
  // The agent runs of this issue (ADR-0001 D10, card_f07e83bd6bf4): what each
  // is doing, its live log, its pull request or why it failed. Whether the
  // reader may cancel one is the server's `can_cancel`, so the button shows to
  // exactly the people the cancel route lets through.
  let runList = $state<AgentRun[]>([]);
  let cancellingRunId = $state<number | null>(null);
  let runError = $state('');
  let anyRunActive = $derived(runList.some((run) => run.active));

  // A run moves on its own — queued, running, then its end — so the panel
  // asks again while one is under way.
  $effect(() => {
    if (!anyRunActive) return;
    const route = currentRoute();
    const timer = setInterval(() => void loadAgentRuns(route), AGENT_RUN_REFRESH_MS);
    return () => clearInterval(timer);
  });

  $effect(() => {
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedNumber = number;
    routeGeneration += 1;
    issue = null;
    commentList = [];
    milestoneList = [];
    labelColors = new Map();
    assigneeOptions = [];
    botIds = new Set();
    clearDrafts();
    mutationBusy = false;
    viewerPermission = null;
    editBusy = false;
    pendingCommentDelete = null;
    commentDeleteBusy = false;
    commentDeleteError = '';
    issueDeleteOpen = false;
    issueDeleteBusy = false;
    issueDeleteError = '';
    runList = [];
    runsWereActive = false;
    cancellingRunId = null;
    runError = '';
    error = '';
    readFailed = false;
    readingComments = false;
    loading = true;
    linkIsDue = true;
    void loadIssue(expectedOwner, expectedRepo, expectedNumber, routeGeneration);
  });

  // The editor is there as long as the reader may change the comment. While there
  // is nothing on the screen, that is not known.
  $effect(() => {
    if (issue && editingCommentId !== null && editedCommentId === null) closeEditor();
  });

  // What is typed belongs to whoever typed it.
  let viewerId = $derived(viewer?.id ?? null);
  $effect(() => {
    void viewerId;
    clearDrafts();
  });

  function clearDrafts() {
    newComment = '';
    const saved = untrack(() => issue);
    linkForm = { assigneeId: choice(saved?.assignee_id), milestoneId: choice(saved?.milestone_id) };
    closeEditor();
  }

  function closeEditor() {
    editingCommentId = null;
    editDraft = '';
    editError = '';
  }

  type IssueRoute = Readonly<{
    owner: string;
    repo: string;
    number: number;
    generation: number;
  }>;

  function currentRoute(): IssueRoute {
    return { owner, repo, number, generation: routeGeneration };
  }

  function isCurrentRoute(route: IssueRoute) {
    return (
      routeGeneration === route.generation &&
      owner === route.owner &&
      repo === route.repo &&
      number === route.number
    );
  }

  function beginMutation(): IssueRoute | null {
    if (mutationBusy) return null;
    const route = currentRoute();
    issueRequests.begin(route.owner, route.repo, route.number);
    focus.take(() => commentField);
    mutationBusy = true;
    error = '';
    readFailed = false;
    return route;
  }

  function endMutation(route: IssueRoute) {
    if (!isCurrentRoute(route)) return;
    mutationBusy = false;
    readAgainIfOwed(route);
    void focus.giveBack();
  }

  /** A read that is under way may have been answered before the change that was just made. */
  function readAgainIfOwed(route: IssueRoute) {
    if (loading) void loadIssue(route.owner, route.repo, route.number, route.generation);
  }

  /** The same after a change to a comment, which may have overtaken a read of the comments alone. */
  function readCommentsAgainIfOwed(route: IssueRoute) {
    if (!loading && readingComments) void reloadComments(route);
    readAgainIfOwed(route);
  }

  async function reloadIssue() {
    if (await loadIssue()) error = '';
  }

  /** What is on the screen is not there for the reader any more. What they typed is kept. */
  function forgetIssue() {
    issue = null;
    commentList = [];
    viewerPermission = null;
    runList = [];
    pendingCommentDelete = null;
    issueDeleteOpen = false;
  }

  // The issue names its labels; their colours are the repository's label
  // list. A failure here costs the colours, not the page.
  let labelColors = $state(new Map<string, string>());

  async function loadLabelColors(route: IssueRoute) {
    try {
      const list = await labels.list(route.owner, route.repo);
      if (isCurrentRoute(route) && Array.isArray(list)) {
        labelColors = new Map(list.map((label) => [label.name, label.color]));
      }
    } catch {
      // The colours already shown stay.
    }
  }

  const AGENT_RUN_REFRESH_MS = 10_000;

  // A failure here costs the panel, not the page. A run that ended since the
  // last read has had the bot say how it went, so the comments are read again
  // too.
  //
  // `runsWereActive` is a plain variable, not a read of `runList`: this runs
  // inside the page's loading `$effect`, and reading reactive state there
  // would make every answer re-run the effect that asked for it.
  let runsWereActive = false;
  async function loadAgentRuns(route: IssueRoute) {
    const claim = runRequests.begin(route.owner, route.repo, route.number);
    const isNewest = () => runRequests.owns(claim, owner, repo, number) && isCurrentRoute(route);
    try {
      const list = await agentRuns.forIssue(route.owner, route.repo, route.number);
      if (!isNewest()) return;
      const next = Array.isArray(list) ? list : [];
      const nowActive = next.some((run) => run.active);
      const ended = runsWereActive && !nowActive;
      runsWereActive = nowActive;
      runList = next;
      if (ended) void reloadComments(route);
    } catch (e) {
      // The runs already shown stay, and are asked for again while one is under way.
      if (isNewest() && isGone(e)) runList = [];
    }
  }

  async function reloadComments(route: IssueRoute) {
    const claim = commentRequests.begin(route.owner, route.repo, route.number);
    const isNewest = () => commentRequests.owns(claim, owner, repo, number) && isCurrentRoute(route);
    readingComments = true;
    try {
      const list = await issues.comments(route.owner, route.repo, route.number);
      if (isNewest()) commentList = list || [];
    } catch {
      // The comments already shown stay; the next load reads them again.
    } finally {
      if (isNewest()) readingComments = false;
    }
  }

  async function cancelRun(run: AgentRun) {
    if (cancellingRunId !== null) return;
    const route = currentRoute();
    cancellingRunId = run.id;
    runError = '';
    error = '';
    readFailed = false;
    try {
      await agentRuns.cancel(route.owner, route.repo, run.id);
      if (!isCurrentRoute(route)) return;
      await Promise.all([
        loadAgentRuns(route),
        loadIssue(route.owner, route.repo, route.number, route.generation),
      ]);
    } catch (e: any) {
      if (isCurrentRoute(route)) runError = e?.message || t('agent_runs.cancel_failed');
    } finally {
      if (isCurrentRoute(route)) cancellingRunId = null;
    }
  }

  const choice = (id: number | null | undefined) => (id == null ? '' : String(id));

  async function loadIssue(
    expectedOwner = owner,
    expectedRepo = repo,
    expectedNumber = number,
    expectedRoute = routeGeneration,
  ): Promise<boolean> {
    const route = {
      owner: expectedOwner,
      repo: expectedRepo,
      number: expectedNumber,
      generation: expectedRoute,
    };
    if (!isCurrentRoute(route)) return false;
    void loadLabelColors(route);
    void loadAgentRuns(route);
    const claim = issueRequests.begin(expectedOwner, expectedRepo, expectedNumber);
    const commentClaim = commentRequests.begin(expectedOwner, expectedRepo, expectedNumber);
    readingComments = true;
    focus.take();
    loading = true;
    let itself: Promise<Issue> | undefined;
    try {
      if (viewerIsUnknown) {
        await confirmUser();
        if (!issueRequests.owns(claim, owner, repo, number) || !isCurrentRoute(route)) return false;
        viewerIsUnknown = false;
      }
      itself = issues.get(expectedOwner, expectedRepo, expectedNumber);
      const [issueData, commentsData, milestoneData, { repoData, collaboratorData }] = await Promise.all([
        itself,
        issues.comments(expectedOwner, expectedRepo, expectedNumber),
        milestones.list(expectedOwner, expectedRepo),
        // Who has access is told to those who can write, and only they have an
        // assignee to pick; anyone else reads the assignee's name off the issue.
        repos.get(expectedOwner, expectedRepo).then(async (repoData) => ({
          repoData,
          collaboratorData: canWriteRepo(repoData?.viewer_permission)
            ? await collaborators.list(expectedOwner, expectedRepo)
            : [],
        })),
      ]);
      if (!issueRequests.owns(claim, owner, repo, number) || !isCurrentRoute(route)) return false;
      const before = issue;
      issue = issueData;
      reads += 1;
      if (commentRequests.owns(commentClaim, owner, repo, number)) commentList = commentsData || [];
      viewerPermission = repoData?.viewer_permission ?? null;
      milestoneList = milestoneData;
      const kept = (picked: string, was: number | null | undefined, is: number | null) =>
        before && picked !== choice(was) ? picked : choice(is);
      linkForm = {
        assigneeId: kept(linkForm.assigneeId, before?.assignee_id, issueData.assignee_id),
        milestoneId: kept(linkForm.milestoneId, before?.milestone_id, issueData.milestone_id),
      };

      // Everyone this issue can be assigned to, by name. The picker used to
      // label every option but the reader's own account `User #N`, so choosing
      // an assignee meant choosing a number (card_73ce6d28518b). The owner is
      // named by the route itself, the collaborators by the listing that now
      // carries `username`, and an id neither of those explains keeps the
      // numeric label as an honest fallback rather than disappearing.
      const unnamed = (userId: number) => t('issues.unnamed_user', { userId });
      const candidates = new Map<number, string>();
      candidates.set(repoData.owner_id, expectedOwner);
      for (const collaborator of collaboratorData) {
        if (!candidates.has(collaborator.user_id)) {
          candidates.set(collaborator.user_id, collaborator.username ?? unnamed(collaborator.user_id));
        }
      }
      const currentUser = getUser();
      if (currentUser) {
        candidates.set(currentUser.id, currentUser.username);
      }
      if (issueData.assignee_id !== null && !candidates.has(issueData.assignee_id)) {
        // Assigned to someone who is neither the owner nor a collaborator any
        // more: the issue itself carries the name, so the picker shows it
        // rather than the number it used to fall back to.
        candidates.set(issueData.assignee_id, issueData.assignee ?? unnamed(issueData.assignee_id));
      }
      assigneeOptions = Array.from(candidates, ([id, label]) => ({ id, label }));
      botIds = new Set(
        collaboratorData.filter((collaborator) => collaborator.is_bot).map((collaborator) => collaborator.user_id),
      );
      readFailed = false;
      return true;
    } catch (e: any) {
      // Whichever request failed first: the answer about the issue decides.
      const refusal = await Promise.resolve(itself).then(() => null, (reason: unknown) => reason);
      if (isSignedOut(refusal) || isSignedOut(e)) viewerIsUnknown = true;
      if (issueRequests.owns(claim, owner, repo, number) && isCurrentRoute(route)) {
        if (isGone(refusal)) forgetIssue();
        error = e.message;
        readFailed = true;
      }
      return false;
    } finally {
      if (issueRequests.owns(claim, owner, repo, number) && isCurrentRoute(route)) {
        loading = false;
        if (commentRequests.owns(commentClaim, owner, repo, number)) readingComments = false;
        void focus.giveBack();
        // A comment's `html_url` ends in `#comment-<id>`.
        if (issue && linkIsDue) {
          linkIsDue = false;
          void revealHash();
        }
      }
    }
  }

  async function handleComment(e: Event) {
    e.preventDefault();
    const route = beginMutation();
    if (!route) return;
    const body = newComment;
    try {
      await issues.addComment(route.owner, route.repo, route.number, body);
      if (!isCurrentRoute(route)) return;
      newComment = '';
      await loadIssue(route.owner, route.repo, route.number, route.generation);
    } catch (e: any) {
      if (isCurrentRoute(route)) error = e.message;
    } finally {
      endMutation(route);
    }
  }

  async function setIssueState(newState: 'open' | 'closed') {
    if (loading) return;
    const route = beginMutation();
    if (!route) return;
    try {
      await issues.update(route.owner, route.repo, route.number, { state: newState });
      if (!isCurrentRoute(route)) return;
      await loadIssue(route.owner, route.repo, route.number, route.generation);
    } catch (e: any) {
      if (isCurrentRoute(route)) error = e.message;
    } finally {
      endMutation(route);
    }
  }

  async function saveLinks() {
    // It sends both, also the one the reader has not touched.
    if (loading) return;
    const route = beginMutation();
    if (!route) return;
    const payload = buildIssueLinksPayload(linkForm);
    try {
      const nextIssue = await issues.update(route.owner, route.repo, route.number, payload);
      if (!isCurrentRoute(route)) return;
      issue = nextIssue;
      linkForm = { assigneeId: choice(nextIssue.assignee_id), milestoneId: choice(nextIssue.milestone_id) };
      // Assigning a bot may have started its run, and the bot has said so (or
      // why not) already: both show without a reload.
      void loadAgentRuns(route);
      void reloadComments(route);
    } catch (e: any) {
      if (isCurrentRoute(route)) error = e.message;
    } finally {
      endMutation(route);
    }
  }

  function startEdit(comment: IssueComment) {
    editingCommentId = comment.id;
    editDraft = comment.body;
    editError = '';
  }

  function cancelEdit() {
    if (!editBusy) closeEditor();
  }

  async function saveEdit(comment: IssueComment) {
    const body = editDraft;
    if (!body.trim() || editBusy) return;
    const route = currentRoute();
    editBusy = true;
    editError = '';
    commentRequests.begin(route.owner, route.repo, route.number);
    try {
      const updated = await issues.editComment(route.owner, route.repo, comment.id, body);
      if (!isCurrentRoute(route)) return;
      // The answer is the bare row: keep the author name the listing gave.
      commentList = commentList.map((candidate) =>
        candidate.id === comment.id ? { ...candidate, ...updated } : candidate,
      );
      editingCommentId = null;
      editDraft = '';
    } catch (e: any) {
      if (isCurrentRoute(route)) editError = e?.message || t('comments.edit_failed');
    } finally {
      if (isCurrentRoute(route)) {
        editBusy = false;
        readCommentsAgainIfOwed(route);
      }
    }
  }

  /**
   * Announce a change to a part of a comment that has a control of its own, and
   * return what to call when it is over: with what the change makes of the
   * comment there is by then, or with nothing after a refusal. Not with the part
   * itself: another change may have been made to it meanwhile, also from the
   * same comment shown in another place.
   */
  function changeComment(commentId: number) {
    const route = currentRoute();
    commentRequests.begin(route.owner, route.repo, route.number);
    return (update?: (now: IssueComment) => Partial<IssueComment>) => {
      if (!isCurrentRoute(route)) return;
      if (update) {
        commentList = commentList.map((candidate) =>
          candidate.id === commentId ? { ...candidate, ...update(candidate) } : candidate,
        );
      }
      readCommentsAgainIfOwed(route);
    };
  }

  function askDeleteComment(comment: IssueComment) {
    pendingCommentDelete = comment;
    commentDeleteError = '';
  }

  function closeDeleteComment() {
    if (commentDeleteBusy) return;
    pendingCommentDelete = null;
    commentDeleteError = '';
  }

  async function confirmDeleteComment() {
    const comment = pendingCommentDelete;
    if (!comment || commentDeleteBusy) return;
    const route = currentRoute();
    commentDeleteBusy = true;
    commentDeleteError = '';
    commentRequests.begin(route.owner, route.repo, route.number);
    try {
      await issues.deleteComment(route.owner, route.repo, comment.id);
      if (!isCurrentRoute(route)) return;
      commentList = commentList.filter((candidate) => candidate.id !== comment.id);
      if (editingCommentId === comment.id) editingCommentId = null;
      pendingCommentDelete = null;
    } catch (e: any) {
      if (isCurrentRoute(route)) commentDeleteError = e?.message || t('comments.delete_failed');
    } finally {
      if (isCurrentRoute(route)) {
        commentDeleteBusy = false;
        readCommentsAgainIfOwed(route);
      }
    }
  }

  function closeDeleteIssue() {
    if (issueDeleteBusy) return;
    issueDeleteOpen = false;
    issueDeleteError = '';
  }

  async function confirmDeleteIssue() {
    if (issueDeleteBusy || loading) return;
    const route = currentRoute();
    issueDeleteBusy = true;
    issueDeleteError = '';
    try {
      await issues.delete(route.owner, route.repo, route.number);
      if (!isCurrentRoute(route)) return;
      issueDeleteOpen = false;
      await goto(`/${route.owner}/${route.repo}/issues`);
    } catch (e: any) {
      if (isCurrentRoute(route)) issueDeleteError = e?.message || t('issues.delete.failed');
    } finally {
      if (isCurrentRoute(route)) issueDeleteBusy = false;
    }
  }

  function renderMarkdown(content: string | null | undefined): string {
    if (!content) return '';
    return renderMarkdownSafe(content);
  }
</script>

<svelte:window onhashchange={() => void revealHash()} />

<svelte:head>
  <title>{issue?.title || `${t('issues.title')} #${number}`} · {owner}/{repo} · Plombir Git</title>
</svelte:head>

<div class="page-container">
  <RepoHeader {owner} {repo} activeTab="issues" starsCount={0} />

  {#if error}
    <ErrorBanner pinned>
      {error}
      {#if readFailed}
        <button type="button" class="btn btn-sm btn-outline" onclick={reloadIssue} disabled={loading}>{t('common.retry')}</button>
      {/if}
    </ErrorBanner>
  {/if}

  {#if issue}
    <div class="issue-detail">
      <div class="issue-header">
        <div class="issue-title-row">
          <h1>{issue.title}</h1>
          <span class="issue-number">#{issue.number}</span>
        </div>
        <div class="issue-meta">
          <span class="state-badge" class:open={issue.state === 'open'} class:closed={issue.state === 'closed'}>
            {t(`issues.state.${issue.state}`, undefined, formatTranslationFallback(issue.state))}
          </span>
          <span class="text-secondary">
            {t('issues.opened_by', { date: formatDate(issue.created_at), author: issue.author || t('common.unknown') })}<BotBadge owner={issue.author_bot_owner} /><ImportedBadge login={issue.original_author} service={issue.original_service} />
          </span>
          {#if issue.closed_by_pull_number}
            <span class="text-secondary closed-in">
              {t('issues.closed_in')} <a href={`/${owner}/${repo}/pulls/${issue.closed_by_pull_number}`}>#{issue.closed_by_pull_number}</a>
            </span>
          {/if}
          {#if issue.labels?.length}
            {#each issue.labels as label}
              <LabelChip name={label} color={labelColors.get(label)} />
            {/each}
          {/if}
        </div>
      </div>

      <ThreadSubscription {owner} {repo} kind="issues" {number} {reads} />

      <section class="issue-links">
        <h2>{t('issues.links')}</h2>
        <div class="issue-links-grid">
          <label>
            {t('issues.assignee')}
            <select bind:value={linkForm.assigneeId} disabled={mutationBusy || !canWrite}>
              <option value="">{t('issues.unassigned')}</option>
              {#each assigneeOptions as assignee (assignee.id)}
                <option value={String(assignee.id)}>{assignee.label}</option>
              {/each}
            </select>
          </label>
          <label>
            {t('issues.milestone')}
            <select bind:value={linkForm.milestoneId} disabled={mutationBusy || !canWrite}>
              <option value="">{t('issues.no_milestone')}</option>
              {#each milestoneList as milestone (milestone.id)}
                <option value={String(milestone.id)}>{milestone.title} · {t(`milestones.${milestone.state}`, undefined, formatTranslationFallback(milestone.state))}</option>
              {/each}
            </select>
          </label>
          {#if warnUntrustedAuthor}
            <p class="agent-untrusted-author" role="note">{t('issues.agent_untrusted_author')}</p>
          {/if}
          {#if canWrite}
            <button class="btn-primary save-links" type="button" onclick={saveLinks} disabled={mutationBusy || loading}>
              {mutationBusy ? t('common.loading') : t('issues.save_links')}
            </button>
          {/if}
        </div>
        <ImportedPeople people={issue.original_assignees} role="assignees" />
      </section>

      {#if runList.length > 0}
        <section class="agent-runs" aria-label={t('agent_runs.title')}>
          <h2>{t('agent_runs.title')}</h2>
          {#if runError}
            <ErrorBanner class="agent-run-error" message={runError} />
          {/if}
          <ul>
            {#each runList as run (run.id)}
              <li class="agent-run" data-run={run.id} data-status={run.status}>
                <span class="agent-run-status status-{run.status}">
                  {t(`agent_runs.status.${run.status}`, undefined, formatTranslationFallback(run.status))}
                </span>
                <span class="agent-run-who">
                  {#if run.iteration > 1}
                    {t('agent_runs.iteration_by', {
                      bot: run.bot ?? t('common.unknown'),
                      iteration: run.iteration,
                      date: formatDate(run.created_at),
                    })}
                  {:else}
                    {t('agent_runs.run_by', { bot: run.bot ?? t('common.unknown'), date: formatDate(run.created_at) })}
                  {/if}
                </span>
                {#if run.pipeline_id !== null}
                  <a class="agent-run-log" href={agentRunLogHref(`${owner}/${repo}`, run.pipeline_id)}>
                    {run.active ? t('agent_runs.live_log') : t('agent_runs.log')}
                  </a>
                {/if}
                {#if run.status === 'succeeded' && run.pull_request_number !== null}
                  <a class="agent-run-pr" href={`/${owner}/${repo}/pulls/${run.pull_request_number}`}>
                    {t('agent_runs.pull_request', { number: run.pull_request_number })}
                  </a>
                {/if}
                {#if run.question && run.issue_number !== null}
                  {#if run.question.comment_id !== null}
                    <a class="agent-run-question" href={`/${owner}/${repo}/issues/${run.issue_number}#comment-${run.question.comment_id}`}>
                      {run.question.waiting ? t('agent_runs.question_waiting') : t('agent_runs.question')}
                    </a>
                  {:else}
                    <span class="agent-run-question">{t('agent_runs.question_deleted')}</span>
                  {/if}
                {/if}
                {#if run.created_issues?.length}
                  <span class="agent-run-created-issues">
                    {#each run.created_issues as created (created.number)}
                      <a class="agent-run-created-issue" href={`/${owner}/${repo}/issues/${created.number}`}>
                        {t('agent_runs.issue', { number: created.number })}
                      </a>
                    {/each}
                  </span>
                {/if}
                {#if run.failure_reason && run.status !== 'succeeded'}
                  <span class="agent-run-reason">{run.failure_reason}</span>
                {/if}
                {#if run.can_cancel && run.active}
                  <button
                    type="button"
                    class="btn-secondary cancel-run"
                    onclick={() => cancelRun(run)}
                    disabled={cancellingRunId !== null}
                  >
                    {cancellingRunId === run.id ? t('agent_runs.cancelling') : t('agent_runs.cancel')}
                  </button>
                {/if}
              </li>
            {/each}
          </ul>
        </section>
      {/if}

      {#if issue.body}
        <div class="issue-body">
          <div class="comment-header">
            {t('issues.commented', { author: issue.author || t('common.unknown'), date: formatDate(issue.created_at) })}<BotBadge owner={issue.author_bot_owner} /><ImportedBadge login={issue.original_author} service={issue.original_service} />
          </div>
          <div class="comment-body markdown-body">{@html renderMarkdown(issue.body)}</div>
        </div>
      {/if}

      <AttachmentPanel {owner} {repo} target="issues" targetId={number} {canWrite} />

      <!-- Comments -->
      {#each commentList as comment (comment.id)}
        <div class="comment" id="comment-{comment.id}" data-comment={comment.id}>
          <div class="comment-header">
            <span>
              {t('issues.commented', { author: comment.author || t('common.unknown'), date: formatDate(comment.created_at) })}<BotBadge owner={comment.author_bot_owner} /><ImportedBadge login={comment.original_author} service={comment.original_service} />
              {#if isEdited(comment)}
                <span class="edited-marker" title={formatDate(comment.updated_at)}>{t('comments.edited')}</span>
              {/if}
            </span>
            {#if canModifyComment(comment, viewer, viewerPermission) && editedCommentId !== comment.id}
              <span class="comment-actions">
                <button type="button" class="btn-link edit-comment" onclick={() => startEdit(comment)} disabled={editBusy}>{t('common.edit')}</button>
                <button type="button" class="btn-link danger delete-comment" onclick={() => askDeleteComment(comment)}>{t('common.delete')}</button>
              </span>
            {/if}
          </div>
          {#if editedCommentId === comment.id}
            <div class="comment-edit">
              <textarea class="comment-edit-input" bind:value={editDraft} rows="4" disabled={editBusy} aria-label={t('comments.edit_label')}></textarea>
              {#if editError}
                <ErrorBanner class="comment-edit-error" message={editError} />
              {/if}
              <div class="form-actions">
                <button type="button" class="btn-primary save-comment-edit" onclick={() => saveEdit(comment)} disabled={editBusy || !editDraft.trim()}>
                  {editBusy ? t('common.saving') : t('common.save')}
                </button>
                <button type="button" class="btn-close cancel-comment-edit" onclick={cancelEdit} disabled={editBusy}>{t('common.cancel')}</button>
              </div>
            </div>
          {:else}
            <div class="comment-body markdown-body">{@html renderMarkdown(comment.body)}</div>
          {/if}
          <ReactionBar {owner} {repo} target="issues/comments" commentId={comment.id} given={comment.reactions ?? []} viewer={viewer?.username ?? null} change={() => changeComment(comment.id)} />
          <AttachmentPanel {owner} {repo} target="issues/comments" targetId={comment.id} {canWrite} attached={comment.attachments} change={() => changeComment(comment.id)} />
        </div>
      {/each}

      <!-- Add comment -->
      <!-- A writer is signed in by definition — the server reports `write` only
           to an authenticated caller — so either fact opens the form. -->
      {#if viewer || canWrite}
        <form onsubmit={handleComment} class="comment-form">
          <textarea bind:this={commentField} bind:value={newComment} rows="4" placeholder={t('issues.comment_placeholder')} disabled={mutationBusy}></textarea>
          <div class="form-actions">
            <button type="submit" class="btn-primary" disabled={mutationBusy || !newComment.trim()}>{t('issues.comment')}</button>
            {#if canWrite}
              <button type="button" class="btn-close" onclick={() => setIssueState(issue?.state === 'open' ? 'closed' : 'open')} disabled={mutationBusy || loading}>
                {issue.state === 'open' ? t('issues.close_issue') : t('issues.reopen_issue')}
              </button>
            {/if}
          </div>
        </form>
      {/if}

      {#if isAdmin}
        <section class="issue-danger">
          <h2>{t('issues.delete.title')}</h2>
          <p class="text-secondary">{t('issues.delete.desc')}</p>
          <button type="button" class="btn-danger delete-issue" onclick={() => { issueDeleteOpen = true; issueDeleteError = ''; }}>
            {t('issues.delete.button')}
          </button>
        </section>
      {/if}
    </div>
  {:else if loading}
    <p class="text-secondary">{t('common.loading')}</p>
  {/if}
</div>

{#if pendingCommentDelete}
  <Modal onclose={closeDeleteComment} labelledby="delete-comment-title">
    <h2 id="delete-comment-title">{t('comments.delete_title')}</h2>
    <p>{t('comments.delete_confirm')}</p>
    {#if commentDeleteError}
      <ErrorBanner class="comment-delete-error" message={commentDeleteError} />
    {/if}
    <div class="form-actions">
      <button type="button" class="btn-danger confirm-delete-comment" onclick={confirmDeleteComment} disabled={commentDeleteBusy}>
        {commentDeleteBusy ? t('common.deleting') : t('common.delete')}
      </button>
      <button type="button" class="btn-close" onclick={closeDeleteComment} disabled={commentDeleteBusy} data-autofocus>{t('common.cancel')}</button>
    </div>
  </Modal>
{/if}

{#if issueDeleteOpen && issue}
  <Modal onclose={closeDeleteIssue} labelledby="delete-issue-title">
    <h2 id="delete-issue-title">{t('issues.delete.confirm_title', { number: issue.number })}</h2>
    <p>{t('issues.delete.confirm_body')}</p>
    {#if issueDeleteError}
      <ErrorBanner class="issue-delete-error" message={issueDeleteError} />
    {/if}
    <div class="form-actions">
      <button type="button" class="btn-danger confirm-delete-issue" onclick={confirmDeleteIssue} disabled={issueDeleteBusy || loading}>
        {issueDeleteBusy ? t('common.deleting') : t('issues.delete.button')}
      </button>
      <button type="button" class="btn-close" onclick={closeDeleteIssue} disabled={issueDeleteBusy} data-autofocus>{t('common.cancel')}</button>
    </div>
  </Modal>
{/if}

<style>
.issue-detail { max-width: 800px; }

  .issue-header { margin-bottom: 24px; }

  .issue-title-row {
    display: flex;
    align-items: baseline;
    gap: 8px;
  }
  h1 { font-size: 24px; }
  .issue-number { color: var(--text-muted); font-size: 18px; }

  .issue-meta {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 4px 8px;
    margin-top: 8px;
    font-size: 13px;
  }

  .state-badge {
    padding: 2px 10px;
    border-radius: 12px;
    font-size: 12px;
    font-weight: 600;
  }
  .state-badge.open { background: var(--success-bg); color: var(--success-text); }
  .state-badge.closed { background: var(--danger-bg); color: var(--danger-text); }

  .issue-links {
    border: 1px solid var(--border);
    border-radius: var(--radius);
    padding: 14px 16px;
    margin-bottom: 16px;
  }
  .issue-links h2 { margin: 0 0 10px; font-size: 15px; }
  .agent-runs {
    border: 1px solid var(--border);
    border-radius: var(--radius);
    padding: 14px 16px;
    margin-bottom: 16px;
  }
  .agent-runs h2 { margin: 0 0 10px; font-size: 15px; }
  .agent-runs ul { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; gap: 8px; }
  .agent-run { display: flex; flex-wrap: wrap; align-items: center; gap: 10px; font-size: 13px; }
  .agent-run-status {
    border-radius: 999px;
    padding: 2px 8px;
    font-size: 12px;
    font-weight: 600;
    background: var(--bg-secondary);
  }
  .agent-run-status.status-succeeded { color: var(--success-text); }
  .agent-run-status.status-asked { color: var(--warning-text); }
  .agent-run-status.status-failed,
  .agent-run-status.status-timed_out { color: var(--danger-text); }
  .agent-run-who { color: var(--text-secondary); }
  .agent-run-reason { color: var(--danger-text); flex-basis: 100%; }
  .agent-run .cancel-run { margin-left: auto; }
  .issue-links-grid { display: grid; grid-template-columns: 1fr 1fr auto; gap: 10px; align-items: end; }
  .issue-links label { display: flex; flex-direction: column; gap: 5px; font-size: 12px; color: var(--text-secondary); }
  .issue-links select {
    min-width: 0;
    border: 1px solid var(--control-border);
    border-radius: var(--radius);
    background: var(--bg-primary);
    color: var(--text-primary);
    padding: 6px 8px;
  }
  .save-links { white-space: nowrap; }

  .issue-body, .comment {
    border: 1px solid var(--border);
    border-radius: var(--radius);
    overflow: hidden;
    margin-bottom: 12px;
  }

  .comment-header {
    padding: 8px 16px;
    background: var(--bg-tertiary);
    font-size: 13px;
    color: var(--text-secondary);
  }

  .comment-body {
    padding: 16px;
    font-size: 14px;
    line-height: 1.6;
  }

  .comment-body :global(p) {
    margin: 0 0 12px;
  }

  .comment-body :global(p:last-child) {
    margin-bottom: 0;
  }

  .comment-body :global(ul),
  .comment-body :global(ol) {
    padding-left: 24px;
    margin: 8px 0 12px;
  }

  .comment-body :global(pre) {
    overflow-x: auto;
    background: var(--bg-primary);
    border: 1px solid var(--border);
    border-radius: var(--radius);
    padding: 12px;
  }

  .comment-body :global(code) {
    font-family: var(--font-mono);
    font-size: 12px;
  }

  .comment-form {
    margin-top: 16px;
  }

  textarea {
    width: 100%;
    font-family: var(--font-mono);
    font-size: 13px;
    resize: vertical;
    margin-bottom: 8px;
  }

  .form-actions {
    display: flex;
    gap: 8px;
  }

  .btn-primary {
    padding: 6px 16px;
    background: var(--fill-green);
    color: var(--on-fill);
    border: none;
    border-radius: var(--radius);
    font-size: 14px;
    font-weight: 600;
    cursor: pointer;
  }
  .btn-primary:hover { background: var(--fill-green-hover); }
  .btn-primary:disabled { opacity: 0.5; }

  .btn-close {
    padding: 6px 16px;
    background: none;
    color: var(--text-primary);
    border: 1px solid var(--border);
    border-radius: var(--radius);
    font-size: 14px;
    cursor: pointer;
  }
  .btn-close:hover:not(:disabled) { background: var(--bg-hover); }
  .btn-close:disabled { opacity: 0.5; cursor: not-allowed; }

  .comment-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    flex-wrap: wrap;
  }
  .edited-marker { margin-left: 6px; color: var(--text-muted); font-size: 12px; }
  .comment-actions { display: inline-flex; gap: 8px; }
  .btn-link {
    padding: 0;
    border: none;
    background: none;
    color: var(--accent);
    font-size: 12px;
    cursor: pointer;
  }
  .btn-link.danger { color: var(--red); }
  .btn-link:disabled { opacity: 0.5; cursor: not-allowed; }
  .comment-edit { padding: 12px 16px; }
  .comment-edit textarea {
    width: 100%;
    box-sizing: border-box;
    padding: 8px;
    border: 1px solid var(--control-border);
    border-radius: var(--radius);
    background: var(--bg-primary);
    color: var(--text-primary);
    font-family: inherit;
  }
  .issue-danger {
    margin-top: 32px;
    padding: 16px;
    border: 1px solid var(--red);
    border-radius: var(--radius);
  }
  .issue-danger h2 { font-size: 16px; margin: 0 0 8px; color: var(--red); }
  .issue-danger p { margin: 0 0 12px; font-size: 13px; }
  .btn-danger {
    padding: 6px 16px;
    background: none;
    color: var(--red);
    border: 1px solid var(--red);
    border-radius: var(--radius);
    font-size: 14px;
    cursor: pointer;
  }
  .btn-danger:disabled { opacity: 0.5; cursor: not-allowed; }

  @media (max-width: 700px) {
    .issue-links-grid { grid-template-columns: 1fr; }
  }
</style>
