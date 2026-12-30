<script lang="ts">
  import { onDestroy } from 'svelte';
  import { page } from '$app/state';
  import { goto } from '$app/navigation';
  import ReactionBar from '#lib/components/ReactionBar.svelte';
  import RepoHeader from '#lib/components/RepoHeader.svelte';
  import AttachmentPanel from '#lib/components/AttachmentPanel.svelte';
  import BotBadge from '#lib/components/BotBadge.svelte';
  import CommitStatuses from '#lib/components/CommitStatuses.svelte';
  import DiffTruncationNote from '#lib/components/DiffTruncationNote.svelte';
  import ImportedBadge from '#lib/components/ImportedBadge.svelte';
  import ImportedPeople from '#lib/components/ImportedPeople.svelte';
  import Modal from '#lib/components/Modal.svelte';
  import PullRequestLabels from '#lib/components/PullRequestLabels.svelte';
  import PullRequestMilestone from '#lib/components/PullRequestMilestone.svelte';
  import ThreadSubscription from '#lib/components/ThreadSubscription.svelte';
  import { pulls, reviews } from '#lib/api/client.svelte';
  import { confirmUser, getUser } from '#lib/stores/auth.svelte';
  import { canModifyComment, isEdited } from '#lib/commentState';
  import { viewerPermission } from '#lib/viewerPermission.svelte';
  import ErrorBanner from '#lib/components/ErrorBanner.svelte';
  import { LatestRepositoryResourceRequestFence } from '#lib/asyncStateOwnership';
  import { optionalSection, sectionOr } from '#lib/optionalSection';
  import { isGone, isHeadMoved, isSignedOut } from '#lib/api/error';
  import { hasLineCounts, omittedPatchNote } from '#lib/diffOmission';
  import type { DiffLine, MergeQueueEntry, PrDiff } from '#lib/api/pulls';
  import { createT, formatDate, formatTranslationFallback } from '#lib/i18n';
  import { focusHold } from '#lib/focusHold';
  import { revealHash } from '#lib/htmlUrlTargets';
  import { headLabel } from '#lib/pullHeadRef';
  import { renderMarkdown } from '#lib/utils/markdown';

  const t = createT();

  let owner = $derived(page.params.owner!);
  let repo = $derived(page.params.repo!);
  let number = $derived(parseInt(page.params.number!));
  let pr = $state<any>(null);
  let diffData = $state<PrDiff | null>(null);
  // Which optional sections of this page did not load. A read that failed is
  // not an empty answer: `pulls.diff` refusing with a 5xx used to land in
  // `diffData = null`, and the Diff tab drew that as `repo.browser.no_diff` —
  // "this pull request changes nothing", which is a claim about the branch,
  // made out of a git layer that never answered (card_c84bb28a36e1). The five
  // list slots below it read the same way: "no reviews yet" and "the review
  // list could not be read" are different facts about a pull request, and only
  // one of them is something the reader can act on.
  let unavailableSections = $state<string[]>([]);
  // The commit the reader has in front of them, sent with every approval and
  // merge. The diff and the pull request arrive in two answers, and a push
  // between them makes them differ: what was read is the diff
  // (card_c9e98b4c8bf4). While it is not there nothing was seen, and nothing is
  // approved or merged: `pr.head_sha` would be a commit nobody looked at.
  let seenHead = $derived<string | null>(diffData?.head_sha ?? null);
  let headMoved = $state(false);
  let readFailed = $state(false);
  let diffUnavailable = $derived(unavailableSections.includes('diff'));
  let unavailableLabels = $derived(
    unavailableSections
      .map((section) => t(`pulls.unavailable.section.${section}`, undefined, formatTranslationFallback(section)))
      .join(', '),
  );
  let reviewList = $state<any[]>([]);
  let reviewComments = $state<any[]>([]);
  let timeline = $state<any[]>([]);
  let requestedReviewers = $state<Array<{ id: number; reviewer_id: number; username: string; requested_by_id: number; created_at: string }>>([]);
  let mergeQueue = $state<MergeQueueEntry[]>([]);
  // Until a read has answered. What was read before stays on the screen, and an
  // action that takes the place of the read leaves this set: it is still owed.
  let loading = $state(true);
  let reads = $state(0);
  // The comment of the address is gone to once, not after every read.
  let linkIsDue = false;
  let mutationBusy = $state(false);
  let error = $state('');
  let activeTab = $state('conversation');
  let mergeStrategy = $state('merge');
  let merging = $state(false);
  let settlingMerge = $state(false);
  // Off by default: deleting someone's branch is opt-in per merge. The server
  // reports the outcome beside the merge — a kept branch is not a failed merge
  // (card_2060696224ff).
  let deleteHeadBranch = $state(false);
  let headBranchOutcome = $state<{ deleted: boolean; branch: string; reason: string } | null>(null);
  let managingAutoMerge = $state(false);
  let managingMergeQueue = $state(false);
  let autoMergeReason = $state('');
  let reviewBody = $state('');
  let reviewField = $state<HTMLTextAreaElement>();
  let reviewVerdict = $state('comment');
  let reviewerUsername = $state('');
  let managingReviewer = $state(false);
  let updatingDraft = $state(false);
  let resolvingCommentId = $state<number | null>(null);
  let commentTarget = $state<{ key: string; path: string; line: number; side: 'LEFT' | 'RIGHT'; commitId?: string } | null>(null);
  let inlineCommentBody = $state('');
  let submittingInlineComment = $state(false);
  let suggestingChange = $state(false);
  let suggestedContent = $state('');
  let suggestionLineCount = $state(1);
  let applyingSuggestionId = $state<number | null>(null);
  let selectedSuggestionIds = $state<number[]>([]);
  let applyingSuggestions = $state(false);
  let rootComments = $derived(reviewComments.filter((comment) => !comment.reply_to_id));
  let applicableSuggestions = $derived(rootComments.filter((comment) =>
    comment.suggestion !== null && comment.suggestion !== undefined &&
    !comment.suggestion_applied_at && comment.commit_named && comment.commit_id === pr?.head_sha
  ));
  let queuedEntry = $derived(mergeQueue.find((entry) => entry.pr_number === number));
  let dismissTargetId = $state<number | null>(null);
  let dismissMessage = $state('');
  let dismissingReviewId = $state<number | null>(null);
  // Reviews keyed by id so a timeline entry can find the row its verdict lives
  // on. The timeline says *what happened*; whether that verdict still counts is
  // a property of the review row (`dismissed_at`), which is what the merge gate
  // reads (card_dc0f5d58e5f4).
  let reviewById = $derived(new Map<number, any>(reviewList.map((review) => [review.id, review])));
  let approvingCi = $state(false);
  const pullRequests = new LatestRepositoryResourceRequestFence<number>();
  // The comments are also read on their own, so they have an order of their own.
  // `readingComments` is, like `loading`, true while a read of them is owed.
  const commentRequests = new LatestRepositoryResourceRequestFence<number>();
  let readingComments = false;
  const focus = focusHold();
  let routeGeneration = 0;
  // Nothing is asked of a page that was left: what it derives is gone.
  onDestroy(() => {
    routeGeneration += 1;
  });
  // The session has ended: who is signed in is asked before the next read.
  let viewerIsUnknown = false;
  // Review comment edit/delete (card_60961272e1ba): offered to the comment's
  // author and to repository administrators, the two the server lets through.
  // The pull request itself is deleted by an administrator, unless it is
  // merged (card_ee4f318c50f1).
  const permission = viewerPermission(() => owner, () => repo);
  let prDeleteOpen = $state(false);
  let prDeleteBusy = $state(false);
  let prDeleteError = $state('');
  let viewer = $derived(getUser());
  // Reviews and review comments are `RepoAuthRead`: any signed-in reader may
  // leave one. Everything else that changes the pull request — draft state,
  // reviewers, CI approval, merging, dismissing, resolving, applying a
  // suggestion — is `RepoWrite` on the server, and offered only to a writer
  // (card_270a0a77fd79).
  let signedIn = $derived(Boolean(viewer));
  let editingCommentId = $state<number | null>(null);
  // The one whose editor is shown.
  let editedCommentId = $derived(
    reviewComments.some((comment) => comment.id === editingCommentId && canModifyComment(comment, viewer, permission.current))
      ? editingCommentId
      : null,
  );
  let editDraft = $state('');
  let editBusy = $state(false);
  let editError = $state('');
  let pendingCommentDelete = $state<any | null>(null);
  let commentDeleteBusy = $state(false);
  let commentDeleteError = $state('');
  // A pipeline runs under the *base* repository's id and is handed that
  // repository's CI secrets, so `trigger_pull_request_ci` refuses a fork head
  // until a maintainer has vouched for this exact commit. Both halves matter:
  // `head_repo_id` is what makes it a fork, and the SHA comparison is what
  // makes the approval expire on the next push to the fork — an approval that
  // outlived the diff it was given for would be worth nothing
  // (card_3c0751fbf09d).
  // CI waits for a person's approval of the head on three kinds of pull request:
  // one from a fork, one an import brought from outside into a branch here
  // (`head_is_external`), and one whose head an agent run wrote
  // (`agent_written`, ADR-0001 D4). All get the button; the server decides
  // which heads it holds.
  let headIsFork = $derived(pr?.head_repo_id !== null && pr?.head_repo_id !== undefined);
  let headName = $derived(pr ? headLabel(pr, (branch) => t('pulls.branch_of_a_fork', { branch })) : '');
  let headIsImported = $derived(pr?.head_is_external === true);
  let ciHoldText = $derived(
    headIsFork
      ? { held: t('pulls.fork_ci.held'), explanation: t('pulls.fork_ci.explanation') }
      : headIsImported
        ? { held: t('pulls.fork_ci.imported_held'), explanation: t('pulls.fork_ci.imported_explanation') }
        : { held: t('pulls.fork_ci.agent_held'), explanation: t('pulls.fork_ci.agent_explanation') }
  );
  let hasApprovableForkHead = $derived(
    pr?.state === 'open' &&
    (headIsFork || headIsImported || pr?.agent_written === true) &&
    !!pr?.head_sha
  );
  let ciHeldForFork = $derived(hasApprovableForkHead && pr?.ci_approved_sha !== pr?.head_sha);

  $effect(() => {
    const expectedOwner = owner;
    const expectedRepo = repo;
    const expectedNumber = number;
    routeGeneration += 1;
    pr = null;
    diffData = null;
    unavailableSections = [];
    reviewList = [];
    reviewComments = [];
    timeline = [];
    requestedReviewers = [];
    mergeQueue = [];
    selectedSuggestionIds = [];
    activeTab = 'conversation';
    mergeStrategy = 'merge';
    deleteHeadBranch = false;
    headBranchOutcome = null;
    autoMergeReason = '';
    clearDrafts();
    mutationBusy = false;
    updatingDraft = false;
    approvingCi = false;
    managingReviewer = false;
    resolvingCommentId = null;
    submittingInlineComment = false;
    applyingSuggestionId = null;
    applyingSuggestions = false;
    merging = false;
    settlingMerge = false;
    managingAutoMerge = false;
    managingMergeQueue = false;
    dismissingReviewId = null;
    editBusy = false;
    pendingCommentDelete = null;
    commentDeleteBusy = false;
    commentDeleteError = '';
    prDeleteOpen = false;
    prDeleteBusy = false;
    prDeleteError = '';
    error = '';
    headMoved = false;
    readFailed = false;
    readingComments = false;
    loading = true;
    linkIsDue = true;
    void loadPR(expectedOwner, expectedRepo, expectedNumber, routeGeneration);
  });

  // The editor is there as long as the reader may change the comment. While there
  // is nothing on the screen, that is not known.
  $effect(() => {
    if (pr && editingCommentId !== null && editedCommentId === null) closeEditor();
  });

  // What is typed belongs to whoever typed it.
  let viewerId = $derived(viewer?.id ?? null);
  $effect(() => {
    void viewerId;
    clearDrafts();
  });

  function clearDrafts() {
    reviewBody = '';
    reviewVerdict = 'comment';
    reviewerUsername = '';
    commentTarget = null;
    inlineCommentBody = '';
    suggestingChange = false;
    suggestedContent = '';
    suggestionLineCount = 1;
    dismissTargetId = null;
    dismissMessage = '';
    closeEditor();
  }

  function closeEditor() {
    editingCommentId = null;
    editDraft = '';
    editError = '';
  }

  function startEdit(comment: any) {
    editingCommentId = comment.id;
    editDraft = comment.body ?? '';
    editError = '';
  }

  function cancelEdit() {
    if (!editBusy) closeEditor();
  }

  async function saveEdit(comment: any) {
    const body = editDraft;
    if (!body.trim() || editBusy) return;
    const route = currentRoute();
    editBusy = true;
    editError = '';
    commentRequests.begin(route.owner, route.repo, route.number);
    try {
      const updated = await reviews.editComment(route.owner, route.repo, route.number, comment.id, body);
      if (!isCurrentRoute(route)) return;
      reviewComments = reviewComments.map((candidate) =>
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
    return (update?: (now: any) => Partial<any>) => {
      if (!isCurrentRoute(route)) return;
      if (update) {
        reviewComments = reviewComments.map((candidate) =>
          candidate.id === commentId ? { ...candidate, ...update(candidate) } : candidate,
        );
      }
      readCommentsAgainIfOwed(route);
    };
  }

  function askDeleteComment(comment: any) {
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
      await reviews.deleteComment(route.owner, route.repo, route.number, comment.id);
      if (!isCurrentRoute(route)) return;
      reviewComments = reviewComments.filter((candidate) => candidate.id !== comment.id);
      selectedSuggestionIds = selectedSuggestionIds.filter((id) => id !== comment.id);
      if (editingCommentId === comment.id) editingCommentId = null;
      pendingCommentDelete = null;
    } catch (e: any) {
      // 409: others replied to it — the server says so, and the dialog shows it.
      if (isCurrentRoute(route)) commentDeleteError = e?.message || t('comments.delete_failed');
    } finally {
      if (isCurrentRoute(route)) {
        commentDeleteBusy = false;
        readCommentsAgainIfOwed(route);
      }
    }
  }

  function closeDeletePr() {
    if (prDeleteBusy) return;
    prDeleteOpen = false;
    prDeleteError = '';
  }

  async function confirmDeletePr() {
    if (prDeleteBusy || loading) return;
    const route = currentRoute();
    prDeleteBusy = true;
    prDeleteError = '';
    try {
      await pulls.delete(route.owner, route.repo, route.number);
      if (!isCurrentRoute(route)) return;
      prDeleteOpen = false;
      await goto(`/${route.owner}/${route.repo}/pulls`);
    } catch (e: any) {
      // 409: merged meanwhile, or being merged by the queue — the server says which.
      if (isCurrentRoute(route)) prDeleteError = e?.message || t('pulls.delete.failed');
    } finally {
      if (isCurrentRoute(route)) prDeleteBusy = false;
    }
  }

  type PullRoute = Readonly<{
    owner: string;
    repo: string;
    number: number;
    generation: number;
  }>;

  function currentRoute(): PullRoute {
    return { owner, repo, number, generation: routeGeneration };
  }

  function isCurrentRoute(route: PullRoute) {
    return (
      routeGeneration === route.generation &&
      owner === route.owner &&
      repo === route.repo &&
      number === route.number
    );
  }

  /** A mutation that stands on what the page shows, so not while that is being read again. */
  async function runOnWhatIsShown(...mutation: Parameters<typeof runMutation>) {
    if (!loading) await runMutation(...mutation);
  }

  async function runMutation(
    work: (route: PullRoute) => Promise<void>,
    setOperationBusy?: (busy: boolean) => void,
  ) {
    if (mutationBusy) return;
    const route = currentRoute();
    pullRequests.begin(route.owner, route.repo, route.number);
    focus.take(() => reviewField);
    mutationBusy = true;
    setOperationBusy?.(true);
    error = '';
    headMoved = false;
    readFailed = false;
    try {
      await work(route);
    } catch (e: any) {
      if (isCurrentRoute(route)) {
        headMoved = isHeadMoved(e);
        error = headMoved ? t('pulls.head_moved') : e.message;
      }
    } finally {
      if (isCurrentRoute(route)) {
        setOperationBusy?.(false);
        mutationBusy = false;
        readAgainIfOwed(route);
        void focus.giveBack();
      }
    }
  }

  /** A read that is under way may have been answered before the change that was just made. */
  function readAgainIfOwed(route: PullRoute) {
    if (loading) void loadPR(route.owner, route.repo, route.number, route.generation);
  }

  /** The same after a change to a comment, which may have overtaken a read of the comments alone. */
  function readCommentsAgainIfOwed(route: PullRoute) {
    // A failure leaves the comments that are shown.
    if (!loading && readingComments) void reloadComments(route).catch(() => {});
    readAgainIfOwed(route);
  }

  async function reloadComments(route: PullRoute) {
    const claim = commentRequests.begin(route.owner, route.repo, route.number);
    const isNewest = () => commentRequests.owns(claim, owner, repo, number) && isCurrentRoute(route);
    readingComments = true;
    try {
      const list = await reviews.comments(route.owner, route.repo, route.number);
      if (isNewest()) reviewComments = list;
    } finally {
      if (isNewest()) readingComments = false;
    }
  }

  async function reloadPR() {
    if (!(await loadPR(owner, repo, number, routeGeneration))) return;
    error = '';
    headMoved = false;
  }

  /** What is on the screen is not there for the reader any more. What they typed is kept. */
  function forgetPR() {
    pr = null;
    diffData = null;
    reviewList = [];
    reviewComments = [];
    timeline = [];
    requestedReviewers = [];
    mergeQueue = [];
    unavailableSections = [];
    headMoved = false;
    pendingCommentDelete = null;
    prDeleteOpen = false;
  }

  async function loadPR(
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
    const claim = pullRequests.begin(expectedOwner, expectedRepo, expectedNumber);
    const commentClaim = commentRequests.begin(expectedOwner, expectedRepo, expectedNumber);
    readingComments = true;
    focus.take();
    loading = true;
    try {
      if (viewerIsUnknown) {
        await confirmUser();
        if (!pullRequests.owns(claim, owner, repo, number) || !isCurrentRoute(route)) return false;
        viewerIsUnknown = false;
      }
      const [prData, diffResult, reviewResult, commentsResult, timelineResult, reviewersResult, queueResult] = await Promise.all([
        pulls.get(expectedOwner, expectedRepo, expectedNumber),
        optionalSection(pulls.diff(expectedOwner, expectedRepo, expectedNumber), 'the diff of this pull request'),
        optionalSection(reviews.list(expectedOwner, expectedRepo, expectedNumber), 'the reviews of this pull request'),
        optionalSection(reviews.comments(expectedOwner, expectedRepo, expectedNumber), 'the review comments of this pull request'),
        optionalSection(reviews.timeline(expectedOwner, expectedRepo, expectedNumber), 'the timeline of this pull request'),
        optionalSection(reviews.requestedReviewers(expectedOwner, expectedRepo, expectedNumber), 'the requested reviewers of this pull request'),
        optionalSection(pulls.mergeQueue(expectedOwner, expectedRepo), 'the merge queue of this repository'),
        // The first answer is the one the page has asked for by itself.
        linkIsDue ? undefined : permission.refresh(),
      ]);
      if (!pullRequests.owns(claim, owner, repo, number) || !isCurrentRoute(route)) return false;
      const missing: string[] = [];
      pr = prData;
      reads += 1;
      // A list that could not be read again stays as it was, and is named as one
      // that is missing. The diff does not: it is what an approval stands on.
      diffData = sectionOr(diffResult, 'diff', null, missing);
      reviewList = sectionOr(reviewResult, 'reviews', reviewList, missing) || [];
      const commentsRead = sectionOr(commentsResult, 'comments', reviewComments, missing) || [];
      if (commentRequests.owns(commentClaim, owner, repo, number)) reviewComments = commentsRead;
      timeline = sectionOr(timelineResult, 'timeline', timeline, missing) || [];
      selectedSuggestionIds = selectedSuggestionIds.filter((id) =>
        reviewComments.some((comment) => comment.id === id && !comment.suggestion_applied_at && comment.commit_named && comment.commit_id === prData.head_sha)
      );
      requestedReviewers = sectionOr(reviewersResult, 'reviewers', requestedReviewers, missing) || [];
      mergeQueue = sectionOr(queueResult, 'merge_queue', mergeQueue, missing) || [];
      unavailableSections = missing;
      readFailed = false;
      return true;
    } catch (e: any) {
      if (isSignedOut(e)) viewerIsUnknown = true;
      if (pullRequests.owns(claim, owner, repo, number) && isCurrentRoute(route)) {
        // Only the pull request itself can fail here, the rest is optional.
        if (isGone(e)) forgetPR();
        error = e.message;
        readFailed = true;
      }
      return false;
    } finally {
      if (pullRequests.owns(claim, owner, repo, number) && isCurrentRoute(route)) {
        loading = false;
        if (commentRequests.owns(commentClaim, owner, repo, number)) readingComments = false;
        void focus.giveBack();
        // A review comment's `html_url` ends in `#review-comment-<id>`.
        if (pr && linkIsDue) {
          linkIsDue = false;
          void revealHash();
        }
      }
    }
  }

  async function setDraft(nextDraft: boolean) {
    await runOnWhatIsShown(
      async (route) => {
        const next = await pulls.update(route.owner, route.repo, route.number, { draft: nextDraft });
        // It answers with the row, without who wrote it.
        if (isCurrentRoute(route)) pr = { ...pr, ...next };
      },
      (busy) => updatingDraft = busy,
    );
  }

  async function setMilestone(milestoneId: number | null) {
    await runOnWhatIsShown(async (route) => {
      const next = await pulls.update(route.owner, route.repo, route.number, { milestone_id: milestoneId });
      if (isCurrentRoute(route)) pr = { ...pr, ...next };
    });
  }

  async function setLabels(nextLabels: string[]): Promise<boolean> {
    let saved = false;
    await runOnWhatIsShown(async (route) => {
      const next = await pulls.update(route.owner, route.repo, route.number, { labels: nextLabels });
      if (isCurrentRoute(route)) {
        pr = { ...pr, ...next };
        saved = true;
      }
    });
    return saved;
  }

  async function approveForkCi() {
    // A push since is the server's 409, not an approval of a commit the person
    // has not seen.
    const reviewedHead = seenHead;
    if (!reviewedHead) return;
    await runOnWhatIsShown(
      async (route) => {
        await pulls.approveCi(route.owner, route.repo, route.number, reviewedHead);
        if (!isCurrentRoute(route)) return;
        // The server starts the run this unblocks, so re-read the PR: the banner
        // has to disappear on the same interaction that made it stale.
        await loadPR(route.owner, route.repo, route.number, route.generation);
      },
      (busy) => approvingCi = busy,
    );
  }

  async function requestReviewer() {
    if (!reviewerUsername.trim()) return;
    const username = reviewerUsername.trim();
    await runMutation(
      async (route) => {
        await reviews.requestReviewer(route.owner, route.repo, route.number, username);
        if (!isCurrentRoute(route)) return;
        const nextReviewers = await reviews.requestedReviewers(route.owner, route.repo, route.number);
        if (!isCurrentRoute(route)) return;
        reviewerUsername = '';
        requestedReviewers = nextReviewers;
      },
      (busy) => managingReviewer = busy,
    );
  }

  async function removeReviewer(username: string) {
    await runMutation(
      async (route) => {
        await reviews.removeRequestedReviewer(route.owner, route.repo, route.number, username);
        if (isCurrentRoute(route)) {
          requestedReviewers = requestedReviewers.filter((reviewer) => reviewer.username !== username);
        }
      },
      (busy) => managingReviewer = busy,
    );
  }

  async function setThreadResolved(comment: any, resolved: boolean) {
    await runOnWhatIsShown(
      async (route) => {
        await reviews.setThreadResolved(route.owner, route.repo, route.number, comment.id, resolved);
        if (!isCurrentRoute(route)) return;
        await reloadComments(route);
      },
      (busy) => resolvingCommentId = busy ? comment.id : null,
    );
  }

  function repliesFor(rootId: number) {
    return reviewComments.filter((comment) => comment.reply_to_id === rootId);
  }

  function commentLocation(path: string, line: DiffLine, index: number) {
    if (line.kind === 'deletion' && line.old_line != null) {
      return { key: `${path}:${index}`, path, line: line.old_line, side: 'LEFT' as const };
    }
    if ((line.kind === 'addition' || line.kind === 'context') && line.new_line != null) {
      return { key: `${path}:${index}`, path, line: line.new_line, side: 'RIGHT' as const };
    }
    return null;
  }

  function commentsForLine(path: string, line: number, side: 'LEFT' | 'RIGHT') {
    return rootComments.filter((comment) =>
      comment.path === path && comment.line === line && (!comment.side || comment.side === side)
    );
  }

  function startInlineComment(target: { key: string; path: string; line: number; side: 'LEFT' | 'RIGHT' }, content: string) {
    // The line is a number in the file of this commit. A reload while the
    // comment is being written may bring another one, where it is another line.
    commentTarget = { ...target, commitId: diffData?.head_sha };
    inlineCommentBody = '';
    suggestingChange = false;
    suggestedContent = content;
    suggestionLineCount = 1;
  }

  async function submitInlineComment() {
    if (!commentTarget || !inlineCommentBody.trim()) return;
    const target = commentTarget;
    const body = inlineCommentBody.trim();
    const isSuggestion = suggestingChange;
    const suggestion = suggestedContent;
    const rangeLength = Math.min(100, Math.max(1, Number(suggestionLineCount) || 1));
    await runMutation(
      async (route) => {
        await reviews.addComment(route.owner, route.repo, route.number, {
          path: target.path,
          line: isSuggestion ? target.line + rangeLength - 1 : target.line,
          start_line: isSuggestion ? target.line : undefined,
          side: target.side,
          commit_id: target.commitId,
          start_side: isSuggestion ? target.side : undefined,
          body,
          suggestion: isSuggestion ? suggestion : undefined,
        });
        if (!isCurrentRoute(route)) return;
        await reloadComments(route);
        if (!isCurrentRoute(route)) return;
        commentTarget = null;
        inlineCommentBody = '';
        suggestingChange = false;
        suggestedContent = '';
        suggestionLineCount = 1;
      },
      (busy) => submittingInlineComment = busy,
    );
  }

  async function applySuggestion(comment: any) {
    await runOnWhatIsShown(
      async (route) => {
        await reviews.applySuggestion(route.owner, route.repo, route.number, comment.id);
        if (isCurrentRoute(route)) {
          await loadPR(route.owner, route.repo, route.number, route.generation);
        }
      },
      (busy) => applyingSuggestionId = busy ? comment.id : null,
    );
  }

  function toggleSuggestionSelection(commentId: number) {
    selectedSuggestionIds = selectedSuggestionIds.includes(commentId)
      ? selectedSuggestionIds.filter((id) => id !== commentId)
      : [...selectedSuggestionIds, commentId];
  }

  async function applySelectedSuggestions() {
    if (selectedSuggestionIds.length === 0) return;
    const suggestionIds = [...selectedSuggestionIds];
    await runOnWhatIsShown(
      async (route) => {
        await reviews.applySuggestions(route.owner, route.repo, route.number, suggestionIds);
        if (!isCurrentRoute(route)) return;
        selectedSuggestionIds = [];
        await loadPR(route.owner, route.repo, route.number, route.generation);
      },
      (busy) => applyingSuggestions = busy,
    );
  }

  async function handleMerge() {
    const strategy = mergeStrategy;
    const deleteBranch = deleteHeadBranch;
    const branch = headName;
    const head = seenHead;
    if (!head) return;
    await runOnWhatIsShown(
      async (route) => {
        const outcome = await pulls.merge(route.owner, route.repo, route.number, strategy, head, {
          deleteHeadBranch: deleteBranch,
        });
        if (!isCurrentRoute(route)) return;
        headBranchOutcome = deleteBranch
          ? {
              deleted: outcome?.head_branch_deleted === true,
              branch,
              reason: outcome?.head_branch_kept ?? '',
            }
          : null;
        await loadPR(route.owner, route.repo, route.number, route.generation);
      },
      (busy) => merging = busy,
    );
  }

  /**
   * Say what became of a merge the server was interrupted in and cannot tell
   * about. It refuses while somebody is at work on the merge, and may find by now
   * that it took place, so the pull request is read again either way.
   */
  async function settleMerge(state: 'open' | 'closed') {
    await runOnWhatIsShown(
      async (route) => {
        let refusal: unknown = null;
        try {
          await pulls.update(route.owner, route.repo, route.number, { state });
        } catch (e) {
          refusal = e;
        }
        if (isCurrentRoute(route)) {
          await loadPR(route.owner, route.repo, route.number, route.generation);
        }
        if (refusal) throw refusal;
      },
      (busy) => settlingMerge = busy,
    );
  }

  async function enableAutoMerge() {
    const strategy = mergeStrategy;
    const head = seenHead;
    if (!head) return;
    await runOnWhatIsShown(
      async (route) => {
        const outcome = await pulls.enableAutoMerge(route.owner, route.repo, route.number, strategy, head);
        if (!isCurrentRoute(route)) return;
        autoMergeReason = outcome.reason || '';
        await loadPR(route.owner, route.repo, route.number, route.generation);
      },
      (busy) => managingAutoMerge = busy,
    );
  }

  async function disableAutoMerge() {
    await runOnWhatIsShown(
      async (route) => {
        const next = await pulls.disableAutoMerge(route.owner, route.repo, route.number);
        if (!isCurrentRoute(route)) return;
        pr = { ...pr, ...next };
        autoMergeReason = '';
      },
      (busy) => managingAutoMerge = busy,
    );
  }

  async function enqueueMerge() {
    const strategy = mergeStrategy;
    const head = seenHead;
    if (!head) return;
    await runOnWhatIsShown(
      async (route) => {
        await pulls.enqueueMerge(route.owner, route.repo, route.number, strategy, head);
        if (isCurrentRoute(route)) {
          await loadPR(route.owner, route.repo, route.number, route.generation);
        }
      },
      (busy) => managingMergeQueue = busy,
    );
  }

  async function cancelQueuedMerge() {
    await runOnWhatIsShown(
      async (route) => {
        await pulls.cancelQueuedMerge(route.owner, route.repo, route.number);
        if (isCurrentRoute(route)) {
          await loadPR(route.owner, route.repo, route.number, route.generation);
        }
      },
      (busy) => managingMergeQueue = busy,
    );
  }

  function startDismissal(reviewId: number) {
    dismissTargetId = reviewId;
    dismissMessage = '';
  }

  function cancelDismissal() {
    dismissTargetId = null;
    dismissMessage = '';
  }

  /**
   * Withdraw a review that is still counting toward branch protection.
   *
   * Reloads the whole pull request afterwards rather than patching the one row:
   * the dismissal also writes a `review_dismiss` timeline event and changes
   * what the merge box is allowed to do, and those three views must not
   * disagree about whether the approval still stands.
   */
  async function dismissReview(reviewId: number) {
    const message = dismissMessage.trim();
    await runOnWhatIsShown(
      async (route) => {
        await reviews.dismiss(route.owner, route.repo, route.number, reviewId, message);
        if (!isCurrentRoute(route)) return;
        cancelDismissal();
        await loadPR(route.owner, route.repo, route.number, route.generation);
      },
      (busy) => dismissingReviewId = busy ? reviewId : null,
    );
  }

  async function handleSubmitReview() {
    const body = reviewBody;
    const verdict = reviewVerdict;
    const head = seenHead;
    if (verdict === 'approve' && !head) return;
    if (verdict !== 'comment' && loading) return;
    await runMutation(async (route) => {
      await reviews.submit(route.owner, route.repo, route.number, body, verdict, head);
      if (!isCurrentRoute(route)) return;
      reviewBody = '';
      reviewVerdict = 'comment';
      await loadPR(route.owner, route.repo, route.number, route.generation);
    });
  }


  // A translated sentence split at `{author}`, so the author's name keeps its
  // own markup (and bot badge) wherever the language puts the name.
  function aroundAuthor(sentence: string): [string, string] {
    const [before, after = ''] = sentence.split('{author}');
    return [before, after];
  }
</script>

<svelte:window onhashchange={() => void revealHash()} />

<svelte:head>
  <title>{t('pulls.page_title', { number })} · {owner}/{repo} · Plombir Git</title>
</svelte:head>

<div class="page-container">
  <RepoHeader {owner} {repo} activeTab="pulls" starsCount={0} />

  {#if error}
    <ErrorBanner class={headMoved ? 'head-moved' : ''} pinned>
      {error}
      {#if headMoved}
        <button class="btn btn-sm btn-outline" onclick={reloadPR} disabled={loading}>{t('pulls.head_moved_reload')}</button>
      {:else if readFailed}
        <button class="btn btn-sm btn-outline" onclick={reloadPR} disabled={loading}>{t('common.retry')}</button>
      {/if}
    </ErrorBanner>
  {/if}

  {#if pr}
    <div class="pr-detail">
      <!--
        The parts of the page that did not answer, named. Without this the only
        trace of a failed side request was the shape of an empty section, which
        reads as a fact about the pull request instead of as a missing answer
        (card_c84bb28a36e1).
      -->
      {#if unavailableSections.length > 0}
        <div class="partial-banner" role="status">
          <span>{t('pulls.unavailable.notice')} {unavailableLabels}</span>
          <button class="btn-link" onclick={reloadPR} disabled={loading}>{t('common.retry')}</button>
        </div>
      {/if}

      <!-- Header -->
      <div class="pr-header">
        <h1>{pr.title}</h1>
        <div class="pr-meta">
          <span class="state-badge" class:open={pr.state === 'open'} class:closed={pr.state === 'closed'} class:merged={pr.state === 'merged'}>
            {t(`pulls.state.${pr.state}`, undefined, formatTranslationFallback(pr.state))}
          </span>
          {#if pr.is_draft}<span class="draft-badge">{t('pulls.draft')}</span>{/if}
          <span class="text-secondary">
            {aroundAuthor(t('pulls.opened_by_author', { date: formatDate(pr.created_at) }))[0]}<strong>{pr.author || t('common.unknown')}</strong><BotBadge owner={pr.author_bot_owner} /><ImportedBadge login={pr.original_author} service={pr.original_service} />{aroundAuthor(t('pulls.opened_by_author', { date: formatDate(pr.created_at) }))[1]}
          </span>
          <span class="branch-pair">
            <span class="branch-label">{headName}</span>
            →
            <span class="branch-label">{pr.base_branch}</span>
          </span>
          {#if pr.state === 'open' && permission.canWrite}
            <button class="btn-link" onclick={() => setDraft(!pr.is_draft)} disabled={mutationBusy || loading || updatingDraft}>
              {pr.is_draft ? t('pulls.mark_ready') : t('pulls.convert_draft')}
            </button>
          {/if}
        </div>
      </div>

      {#if pr.body}
        <div class="pr-body">
          <div class="comment-header">
            {aroundAuthor(t('pulls.author_commented'))[0]}<strong>{pr.author || t('common.unknown')}</strong><BotBadge owner={pr.author_bot_owner} /><ImportedBadge login={pr.original_author} service={pr.original_service} />{aroundAuthor(t('pulls.author_commented'))[1]}
          </div>
          <div class="comment-body markdown-body">{@html renderMarkdown(pr.body)}</div>
        </div>
      {/if}

      <AttachmentPanel {owner} {repo} target="pulls" targetId={number} canWrite={permission.canWrite} />

      <!-- Tabs -->
      <div class="pr-tabs">
        <button class="tab" class:active={activeTab === 'conversation'} onclick={() => activeTab = 'conversation'}>
          {t('pulls.tabs.conversation')}
        </button>
        <button class="tab" class:active={activeTab === 'diff'} onclick={() => activeTab = 'diff'}>
          {t('pulls.tabs.changes')}
        </button>
        <button class="tab" class:active={activeTab === 'review'} onclick={() => activeTab = 'review'}>
          {t('pulls.tabs.reviews')} ({reviewList.length})
        </button>
      </div>

      <!-- Conversation tab -->
      {#if activeTab === 'conversation'}
        <div class="conversation">
          <ThreadSubscription {owner} {repo} kind="pulls" {number} {reads} />
          <PullRequestMilestone
            {owner}
            {repo}
            milestoneId={pr.milestone_id ?? null}
            canWrite={permission.canWrite}
            disabled={mutationBusy || loading}
            {reads}
            choose={setMilestone}
          />
          <PullRequestLabels
            {owner}
            {repo}
            prLabels={Array.isArray(pr.labels) ? pr.labels : []}
            canWrite={permission.canWrite}
            disabled={mutationBusy || loading}
            {reads}
            save={setLabels}
          />
          <section class="reviewers-box">
            <h3>{t('pulls.reviewers.title')}</h3>
            {#if requestedReviewers.length === 0}
              <p class="text-secondary">{t('pulls.reviewers.empty')}</p>
            {:else}
              <div class="reviewer-list">
                {#each requestedReviewers as reviewer (reviewer.id)}
                  <span class="reviewer-chip">
                    @{reviewer.username}
                    {#if permission.canWrite}
                      <button
                        class="remove-reviewer"
                        aria-label={t('pulls.reviewers.remove', { username: reviewer.username })}
                        disabled={mutationBusy || managingReviewer}
                        onclick={() => removeReviewer(reviewer.username)}
                      >×</button>
                    {/if}
                  </span>
                {/each}
              </div>
            {/if}
            <ImportedPeople people={pr.original_reviewers} role="reviewers" />
            <ImportedPeople people={pr.original_assignees} role="assignees" />
            {#if permission.canWrite}
              <div class="reviewer-form">
                <input bind:value={reviewerUsername} placeholder={t('pulls.reviewers.placeholder')} disabled={mutationBusy} />
                <button class="btn-secondary" onclick={requestReviewer} disabled={mutationBusy || managingReviewer || !reviewerUsername.trim()}>
                  {t('pulls.reviewers.request')}
                </button>
              </div>
            {/if}
          </section>

          {#if pr.state === 'open' && permission.canWrite && !seenHead}
            {@render changesNotLoaded()}
          {/if}

          <!-- Fork CI approval -->
          {#if ciHeldForFork}
            <div class="ci-held">
              <div>
                <strong>{ciHoldText.held}</strong>
                <span>{ciHoldText.explanation}</span>
              </div>
              {#if permission.canWrite}
                <button class="btn-secondary ci-approve" onclick={approveForkCi} disabled={mutationBusy || loading || approvingCi || !seenHead}>
                  {approvingCi ? t('pulls.fork_ci.approving') : t('pulls.fork_ci.approve')}
                </button>
              {/if}
            </div>
          {:else if hasApprovableForkHead && permission.canWrite}
            <div class="ci-reapproval">
              <p>{t('pulls.fork_ci.reapprove_explanation')}</p>
              <button type="button" class="btn btn-outline ci-reapprove" onclick={approveForkCi} disabled={mutationBusy || loading || approvingCi || !seenHead}>
                {approvingCi ? t('pulls.fork_ci.approving') : t('pulls.fork_ci.reapprove')}
              </button>
            </div>
          {/if}

          {#if headBranchOutcome}
            <div class="head-branch-outcome" class:kept={!headBranchOutcome.deleted} role="status">
              {#if headBranchOutcome.deleted}
                {t('pulls.merge.head_branch_deleted', { branch: headBranchOutcome.branch })}
              {:else}
                {t('pulls.merge.head_branch_kept', {
                  branch: headBranchOutcome.branch,
                  reason: headBranchOutcome.reason || t('pulls.merge.head_branch_kept_unknown'),
                })}
              {/if}
            </div>
          {/if}

          {#if pr.head_sha}<CommitStatuses {owner} {repo} sha={pr.head_sha} {reads} />{/if}

          <!-- Merge box -->
          {#if pr.state === 'merging'}
            <div class="merge-unfinished" role="status">
              <strong>{pr.merge_undecided ? t('pulls.unfinished.undecided_title') : t('pulls.unfinished.under_way_title')}</strong>
              <p>{pr.merge_undecided ? t('pulls.unfinished.undecided') : t('pulls.unfinished.under_way')}</p>
              {#if pr.merge_undecided && permission.canWrite}
                <div class="merge-row">
                  <button type="button" class="btn-secondary merge-close" onclick={() => settleMerge('closed')} disabled={mutationBusy || loading || settlingMerge}>
                    {t('pulls.unfinished.close')}
                  </button>
                  <button type="button" class="btn-secondary merge-reopen" onclick={() => settleMerge('open')} disabled={mutationBusy || loading || settlingMerge}>
                    {t('pulls.unfinished.reopen')}
                  </button>
                </div>
              {/if}
            </div>
          {/if}
          {#if pr.state === 'open'}
            <div class="merge-box">
              {#if pr.is_draft}
                <div class="draft-notice">{t('pulls.merge.draft_blocked')}</div>
              {:else if queuedEntry}
                <div class="auto-merge-pending">
                  <div>
                    <strong>{t('pulls.merge.queue_position', { position: queuedEntry.position })}</strong>
                    <span>{t('pulls.merge.queue_waiting', { strategy: queuedEntry.strategy })}</span>
                    {#if queuedEntry.no_pipeline}<small class="queue-unchecked">{t('pulls.merge.queue_unchecked', { reason: queuedEntry.no_pipeline })}</small>{/if}
                  </div>
                  {#if permission.canWrite}
                    <button class="btn-secondary" onclick={cancelQueuedMerge} disabled={mutationBusy || loading || managingMergeQueue || queuedEntry.status === 'running'}>
                      {t('pulls.merge.leave_queue')}
                    </button>
                  {/if}
                </div>
              {:else if pr.auto_merge_enabled}
                <div class="auto-merge-pending">
                  <div>
                    <strong>{t('pulls.merge.auto_enabled')}</strong>
                    <span>{t('pulls.merge.auto_waiting', { strategy: pr.auto_merge_strategy })}</span>
                    {#if autoMergeReason}<small>{autoMergeReason}</small>{/if}
                  </div>
                  {#if permission.canWrite}
                    <button class="btn-secondary" onclick={disableAutoMerge} disabled={mutationBusy || loading || managingAutoMerge}>
                      {t('pulls.merge.disable_auto')}
                    </button>
                  {/if}
                </div>
              {:else if permission.canWrite}
                <div class="merge-row">
                  <select bind:value={mergeStrategy} class="merge-select" disabled={mutationBusy}>
                    <option value="merge">{t('pulls.merge.strategy.merge')}</option>
                    <option value="squash">{t('pulls.merge.strategy.squash')}</option>
                    <option value="rebase">{t('pulls.merge.strategy.rebase')}</option>
                  </select>
                  <button class="btn-merge" onclick={handleMerge} disabled={mutationBusy || loading || merging || !seenHead}>
                    {merging ? t('pulls.merge.merging') : t('pulls.merge.button')}
                  </button>
                  <button class="btn-secondary" onclick={enableAutoMerge} disabled={mutationBusy || loading || managingAutoMerge || !seenHead}>
                    {managingAutoMerge ? t('pulls.merge.enabling_auto') : t('pulls.merge.enable_auto')}
                  </button>
                  <button class="btn-secondary" onclick={enqueueMerge} disabled={mutationBusy || loading || managingMergeQueue || !seenHead}>
                    {managingMergeQueue ? t('pulls.merge.joining_queue') : t('pulls.merge.join_queue')}
                  </button>
                </div>
                <label class="delete-head-option">
                  <input type="checkbox" class="delete-head-branch" bind:checked={deleteHeadBranch} disabled={mutationBusy || merging} />
                  <span>{t('pulls.merge.delete_head_branch', { branch: headName })}</span>
                </label>
              {/if}
            </div>
            {#if mergeQueue.length > 0}
              <div class="queue-summary">
                <strong>{t('pulls.merge.queue_title')}</strong>
                {#each mergeQueue.slice(0, 5) as entry (entry.id)}
                  <span>{t('pulls.merge.queue_entry', { position: entry.position, number: entry.pr_number, title: entry.title })}</span>
                {/each}
              </div>
            {/if}
          {/if}

          {#if timeline.length > 0}
            <section class="timeline">
              <h3>{t('pulls.timeline.title')}</h3>
              {#each timeline as event (event.id)}
                <!--
                  The review row behind a verdict entry, when this entry is one.
                  Only `approve` / `request_changes` are folded into
                  `count_current_approvals`, so only those two can be standing
                  or withdrawn; a `comment` review has no verdict to take back.
                -->
                {@const verdict = event.kind === 'review_approve' || event.kind === 'review_request_changes'
                  ? reviewById.get(event.metadata?.review_id)
                  : undefined}
                <article class="timeline-event">
                  <span class="timeline-dot"></span>
                  <div>
                    <div class="timeline-summary">
                      <strong>{event.actor?.username || t('pulls.timeline.system')}</strong><BotBadge owner={event.actor?.bot_owner} /><ImportedBadge login={event.original_author?.login} service={event.original_author?.service} />
                      <span>{t(`pulls.timeline.${event.kind}`, event.metadata || {}, formatTranslationFallback(event.kind))}</span>
                      {#if verdict?.dismissed_at}
                        <span class="withdrawn-badge">{t('pulls.review.withdrawn')}</span>
                      {/if}
                      <time>{formatDate(event.created_at)}</time>
                    </div>
                    {#if event.metadata?.path}
                      <code>{event.metadata.path}{event.metadata.line ? `:${event.metadata.start_line && event.metadata.start_line !== event.metadata.line ? `${event.metadata.start_line}-${event.metadata.line}` : event.metadata.line}` : ''}</code>
                    {/if}
                    {#if event.body}<div class="timeline-body markdown-body">{@html renderMarkdown(event.body)}</div>{/if}
                    {#if verdict && !verdict.dismissed_at && pr.state === 'open' && permission.canWrite}
                      {#if dismissTargetId === verdict.id}
                        <div class="dismiss-form">
                          <input bind:value={dismissMessage} placeholder={t('pulls.review.dismiss_placeholder')} disabled={mutationBusy} />
                          <button
                            class="btn-secondary"
                            disabled={mutationBusy || loading || dismissingReviewId === verdict.id || !dismissMessage.trim()}
                            onclick={() => dismissReview(verdict.id)}
                          >
                            {dismissingReviewId === verdict.id ? t('pulls.review.dismissing') : t('pulls.review.dismiss_confirm')}
                          </button>
                          <button class="btn-link" onclick={cancelDismissal}>{t('pulls.review.dismiss_cancel')}</button>
                        </div>
                      {:else}
                        <button class="btn-link dismiss-review" onclick={() => startDismissal(verdict.id)}>
                          {t('pulls.review.dismiss')}
                        </button>
                      {/if}
                    {/if}
                  </div>
                </article>
              {/each}
            </section>
          {/if}

          {#if applicableSuggestions.length > 1 && permission.canWrite}
            <div class="suggestion-batch-bar">
              <span>{t('pulls.suggestion.batch_selected', { count: selectedSuggestionIds.length })}</span>
              <button
                class="btn-primary"
                disabled={mutationBusy || loading || applyingSuggestions || selectedSuggestionIds.length === 0}
                onclick={applySelectedSuggestions}
              >
                {applyingSuggestions ? t('pulls.suggestion.applying_selected') : t('pulls.suggestion.apply_selected')}
              </button>
            </div>
          {/if}

          {#if rootComments.length > 0}
            <section class="review-threads">
              <h3>{t('pulls.threads.title')}</h3>
              {#each rootComments as comment (comment.id)}
                <article class="thread" class:resolved={Boolean(comment.resolved_at)}>
                  <header>
                    <code>{comment.path}{comment.line ? `:${comment.start_line && comment.start_line !== comment.line ? `${comment.start_line}-${comment.line}` : comment.line}` : ''}</code>
                    <span>{comment.resolved_at ? t('pulls.threads.resolved') : t('pulls.threads.open')}</span>
                  </header>
                  {@render reviewComment(comment, false)}
                  <AttachmentPanel {owner} {repo} target="pulls/comments" targetId={comment.id} canWrite={permission.canWrite} attached={comment.attachments} change={() => changeComment(comment.id)} />
                  {#if comment.suggestion !== null && comment.suggestion !== undefined}
                    <div class="suggestion-block">
                      {#if !comment.suggestion_applied_at && comment.commit_named && comment.commit_id === pr.head_sha && permission.canWrite}
                        <label class="suggestion-select">
                          <input
                            type="checkbox"
                            checked={selectedSuggestionIds.includes(comment.id)}
                            onchange={() => toggleSuggestionSelection(comment.id)}
                            disabled={mutationBusy}
                          />
                          {t('pulls.suggestion.select')}
                        </label>
                      {/if}
                      {#if comment.suggestion === ''}
                        <em>{t('pulls.suggestion.delete_range')}</em>
                      {:else}
                        <code>{comment.suggestion}</code>
                      {/if}
                      {#if comment.suggestion_applied_at}
                        <span>{t('pulls.suggestion.applied')}</span>
                      {:else if !comment.commit_named}
                        <small>{t('pulls.suggestion.make_again')}</small>
                      {:else if permission.canWrite}
                        <button class="btn-secondary" disabled={mutationBusy || loading || applyingSuggestionId === comment.id} onclick={() => applySuggestion(comment)}>
                          {t('pulls.suggestion.apply')}
                        </button>
                      {/if}
                    </div>
                  {/if}
                  {#each repliesFor(comment.id) as reply (reply.id)}
                    {@render reviewComment(reply, true)}
                    <AttachmentPanel {owner} {repo} target="pulls/comments" targetId={reply.id} canWrite={permission.canWrite} attached={reply.attachments} change={() => changeComment(reply.id)} />
                  {/each}
                  {#if permission.canWrite}
                    <footer>
                      <button
                        class="btn-secondary"
                        disabled={mutationBusy || loading || resolvingCommentId === comment.id}
                        onclick={() => setThreadResolved(comment, !comment.resolved_at)}
                      >
                        {comment.resolved_at ? t('pulls.threads.reopen') : t('pulls.threads.resolve')}
                      </button>
                    </footer>
                  {/if}
                </article>
              {/each}
            </section>
          {/if}
        </div>
      {/if}

      <!-- Diff tab -->
      {#if activeTab === 'diff'}
        <div class="diff-view">
          {#if diffData?.head_source_unavailable}
            <p role="status">{t('pulls.head_source_unavailable')}</p>
          {/if}
          {#if diffData && diffData.files_changed.length > 0}
            <div class="diff-summary">
              <strong>{t('pulls.files_changed', { count: diffData.stats.files_changed })}</strong>
              <span class="addition-text">+{diffData.stats.total_additions}</span>
              <span class="deletion-text">−{diffData.stats.total_deletions}</span>
            </div>
            <DiffTruncationNote diff={diffData} />
            {#each diffData.files_changed as file (file.path)}
              {@const omitted = omittedPatchNote(file, t)}
              <section class="diff-file">
                <header class="diff-file-header">
                  <code>{file.path}</code>
                  {#if hasLineCounts(file)}<span><span class="addition-text">+{file.additions}</span> <span class="deletion-text">−{file.deletions}</span></span>{/if}
                </header>
                {#if omitted}<p class="patch-omitted">{omitted}</p>{/if}
                <div class="diff-lines">
                  {#each file.lines as line, index (`${file.path}:${index}`)}
                    {@const target = commentLocation(file.path, line, index)}
                    {@const lineComments = target ? commentsForLine(file.path, target.line, target.side) : []}
                    <div class="diff-line" class:addition={line.kind === 'addition'} class:deletion={line.kind === 'deletion'} class:meta={line.kind === 'meta'}>
                      <span class="comment-gutter">
                        {#if target && signedIn}
                          <button class="add-line-comment" title={t('pulls.diff.add_comment')} aria-label={t('pulls.diff.add_comment_on', { line: target.line, file: target.path })} onclick={() => startInlineComment(target, line.content)} disabled={mutationBusy}>+</button>
                        {/if}
                      </span>
                      <span class="line-number">{line.old_line ?? ''}</span>
                      <span class="line-number">{line.new_line ?? ''}</span>
                      <code>{line.content || ' '}</code>
                    </div>
                    {#each lineComments as comment (comment.id)}
                      <div class="inline-thread" class:resolved={Boolean(comment.resolved_at)} data-inline-comment={comment.id}>
                        {@render commentAuthor(comment)}
                        <div class="markdown-body">{@html renderMarkdown(comment.body)}</div>{#if isEdited(comment)}<span class="edited-marker">{t('comments.edited')}</span>{/if}
                        {@render commentReactions(comment)}
                        {#if comment.suggestion !== null && comment.suggestion !== undefined}
                          <div class="suggestion-block">
                            {#if comment.suggestion === ''}
                              <em>{t('pulls.suggestion.delete_range')}</em>
                            {:else}
                              <code>{comment.suggestion}</code>
                            {/if}
                            {#if comment.suggestion_applied_at}
                              <span>{t('pulls.suggestion.applied')}</span>
                            {:else if !comment.commit_named}
                              <small>{t('pulls.suggestion.make_again')}</small>
                            {:else if permission.canWrite}
                              <button class="btn-secondary" disabled={mutationBusy || loading || applyingSuggestionId === comment.id} onclick={() => applySuggestion(comment)}>
                                {t('pulls.suggestion.apply')}
                              </button>
                            {/if}
                          </div>
                        {/if}
                        {#each repliesFor(comment.id) as reply (reply.id)}
                          <div class="inline-reply" data-inline-comment={reply.id}>{@render commentAuthor(reply)}<div class="markdown-body">{@html renderMarkdown(reply.body)}</div>{#if isEdited(reply)}<span class="edited-marker">{t('comments.edited')}</span>{/if}{@render commentReactions(reply)}</div>
                        {/each}
                        {#if permission.canWrite}
                          <button class="btn-link" disabled={mutationBusy || loading || resolvingCommentId === comment.id} onclick={() => setThreadResolved(comment, !comment.resolved_at)}>
                            {comment.resolved_at ? t('pulls.threads.reopen') : t('pulls.threads.resolve')}
                          </button>
                        {/if}
                      </div>
                    {/each}
                    {#if target && commentTarget?.key === target.key}
                      <div class="inline-comment-form">
                        <textarea bind:value={inlineCommentBody} rows="3" placeholder={t('pulls.diff.comment_placeholder')} disabled={mutationBusy}></textarea>
                        {#if target.side === 'RIGHT'}
                          <label class="suggestion-toggle"><input type="checkbox" bind:checked={suggestingChange} disabled={mutationBusy} /> {t('pulls.suggestion.propose')}</label>
                          {#if suggestingChange}
                            <label class="range-control">
                              {t('pulls.suggestion.line_count')}
                              <input type="number" min="1" max="100" bind:value={suggestionLineCount} disabled={mutationBusy} />
                            </label>
                            <textarea bind:value={suggestedContent} rows="4" placeholder={t('pulls.suggestion.placeholder')} disabled={mutationBusy}></textarea>
                          {/if}
                        {/if}
                        <div>
                          <button class="btn-primary" disabled={mutationBusy || submittingInlineComment || !inlineCommentBody.trim()} onclick={submitInlineComment}>{t('pulls.diff.submit_comment')}</button>
                          <button class="btn-secondary" disabled={submittingInlineComment} onclick={() => commentTarget = null}>{t('common.cancel')}</button>
                        </div>
                      </div>
                    {/if}
                  {/each}
                </div>
              </section>
            {/each}
          {:else if diffUnavailable}
            <div class="diff-unavailable">
              <p>{t('pulls.diff.unavailable')}</p>
              <button class="btn-secondary" onclick={reloadPR} disabled={loading}>{t('common.retry')}</button>
            </div>
          {:else}
            <p class="text-secondary">{t('repo.browser.no_diff')}</p>
          {/if}
        </div>
      {/if}

      <!-- Review tab -->
      {#if activeTab === 'review' && signedIn}
        <div class="review-form">
          <h3>{t('pulls.review.title')}</h3>
          <div class="verdict-select">
            <label class="radio-label">
              <input type="radio" name="verdict" value="comment" bind:group={reviewVerdict} disabled={mutationBusy} />
              {t('pulls.review.verdict_comment')}
            </label>
            <label class="radio-label">
              <input type="radio" name="verdict" value="approve" bind:group={reviewVerdict} disabled={mutationBusy} />
              {t('pulls.review.verdict_approve')}
            </label>
            <label class="radio-label">
              <input type="radio" name="verdict" value="request_changes" bind:group={reviewVerdict} disabled={mutationBusy} />
              {t('pulls.review.verdict_changes')}
            </label>
          </div>
          {#if reviewVerdict === 'approve' && !seenHead}
            {@render changesNotLoaded()}
          {/if}
          <textarea bind:this={reviewField} bind:value={reviewBody} rows="4" placeholder={t('pulls.review.placeholder')} disabled={mutationBusy}></textarea>
          <button class="btn-primary" onclick={handleSubmitReview} disabled={mutationBusy || !reviewBody.trim() || (reviewVerdict !== 'comment' && loading) || (reviewVerdict === 'approve' && !seenHead)}>
            {t('pulls.review.submit')}
          </button>
        </div>
      {/if}

      {#if permission.isAdmin && pr.state !== 'merged' && pr.state !== 'merging'}
        <section class="pr-danger">
          <h2>{t('pulls.delete.title')}</h2>
          <p class="text-secondary">{t('pulls.delete.desc')}</p>
          <button type="button" class="btn-danger delete-pr" onclick={() => { prDeleteOpen = true; prDeleteError = ''; }}>
            {t('pulls.delete.button')}
          </button>
        </section>
      {/if}
    </div>
  {:else if loading}
    <p class="text-secondary">{t('common.loading')}</p>
  {/if}
</div>

<!-- Who wrote a review comment, and for a bot on whose behalf: an agent's
     reply in a thread must not read as its owner's own (card_691280137be7). -->
{#snippet commentAuthor(comment: any)}
  <div class="comment-author"><strong>{comment.author || t('common.unknown')}</strong><BotBadge owner={comment.author_bot_owner} /></div>
{/snippet}

{#snippet changesNotLoaded()}
  <div class="changes-not-loaded" role="status">
    <span>{t('pulls.changes_not_loaded')}</span>
    <button type="button" class="btn-secondary" onclick={reloadPR} disabled={loading}>{t('pulls.changes_load')}</button>
  </div>
{/snippet}

{#snippet reviewComment(comment: any, isReply: boolean)}
  <div class="thread-comment" class:reply={isReply} id="review-comment-{comment.id}" data-review-comment={comment.id}>
    {#if editedCommentId === comment.id}
      <textarea class="comment-edit-input" bind:value={editDraft} rows="3" disabled={editBusy} aria-label={t('comments.edit_label')}></textarea>
      {#if editError}
        <ErrorBanner class="comment-edit-error" message={editError} />
      {/if}
      <div class="comment-edit-actions">
        <button class="btn-primary save-comment-edit" onclick={() => saveEdit(comment)} disabled={editBusy || !editDraft.trim()}>
          {editBusy ? t('common.saving') : t('common.save')}
        </button>
        <button class="btn-secondary cancel-comment-edit" onclick={cancelEdit} disabled={editBusy}>{t('common.cancel')}</button>
      </div>
    {:else}
      {@render commentAuthor(comment)}
      <div class="thread-comment-body markdown-body">{@html renderMarkdown(comment.body)}</div>
      <div class="thread-comment-meta">
        {#if isEdited(comment)}
          <span class="edited-marker">{t('comments.edited')}</span>
        {/if}
        {#if canModifyComment(comment, viewer, permission.current)}
          <button class="btn-link edit-comment" onclick={() => startEdit(comment)} disabled={editBusy}>{t('common.edit')}</button>
          <button class="btn-link danger delete-comment" onclick={() => askDeleteComment(comment)}>{t('common.delete')}</button>
        {/if}
      </div>
    {/if}
    {@render commentReactions(comment)}
  </div>
{/snippet}

{#snippet commentReactions(comment: any)}
  <ReactionBar {owner} {repo} target="pulls/comments" commentId={comment.id} given={comment.reactions ?? []} viewer={viewer?.username ?? null} change={() => changeComment(comment.id)} />
{/snippet}

{#if pendingCommentDelete}
  <Modal onclose={closeDeleteComment} labelledby="delete-review-comment-title">
    <h2 id="delete-review-comment-title">{t('comments.delete_title')}</h2>
    <p>{t('comments.delete_confirm')}</p>
    {#if commentDeleteError}
      <ErrorBanner class="comment-delete-error" message={commentDeleteError} />
    {/if}
    <div class="comment-edit-actions">
      <button class="btn-danger confirm-delete-comment" onclick={confirmDeleteComment} disabled={commentDeleteBusy}>
        {commentDeleteBusy ? t('common.deleting') : t('common.delete')}
      </button>
      <button class="btn-secondary" onclick={closeDeleteComment} disabled={commentDeleteBusy} data-autofocus>{t('common.cancel')}</button>
    </div>
  </Modal>
{/if}

{#if prDeleteOpen && pr}
  <Modal onclose={closeDeletePr} labelledby="delete-pr-title">
    <h2 id="delete-pr-title">{t('pulls.delete.confirm_title', { number: pr.number })}</h2>
    <p>{t('pulls.delete.confirm_body')}</p>
    {#if prDeleteError}
      <ErrorBanner class="pr-delete-error" message={prDeleteError} />
    {/if}
    <div class="comment-edit-actions">
      <button class="btn-danger confirm-delete-pr" onclick={confirmDeletePr} disabled={prDeleteBusy || loading}>
        {prDeleteBusy ? t('common.deleting') : t('pulls.delete.button')}
      </button>
      <button class="btn-secondary" onclick={closeDeletePr} disabled={prDeleteBusy} data-autofocus>{t('common.cancel')}</button>
    </div>
  </Modal>
{/if}

<style>
  .pr-detail { max-width: 1200px; }
  .pr-danger {
    margin-top: 32px;
    padding: 16px;
    border: 1px solid var(--red);
    border-radius: var(--radius);
  }
  .pr-danger h2 { font-size: 16px; margin: 0 0 8px; }

  .partial-banner {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
    margin-bottom: 16px;
    padding: 8px 12px;
    border: 1px solid var(--yellow);
    border-radius: var(--radius);
    background: var(--bg-secondary);
    font-size: 13px;
  }

  .diff-unavailable {
    display: flex;
    align-items: center;
    gap: 12px;
    flex-wrap: wrap;
    padding: 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
  }

  .pr-header { margin-bottom: 20px; }
  h1 { font-size: 24px; }
  .pr-meta { display: flex; align-items: center; gap: 8px; margin-top: 8px; font-size: 13px; }

  .state-badge {
    padding: 2px 10px;
    border-radius: 12px;
    font-size: 12px;
    font-weight: 600;
  }
  .state-badge.open { background: var(--success-bg); color: var(--success-text); }
  .state-badge.closed { background: var(--danger-bg); color: var(--danger-text); }
  .state-badge.merged { background: var(--purple-bg); color: var(--purple-text); }
  .draft-badge { padding: 2px 8px; border: 1px solid var(--border); border-radius: 12px; color: var(--text-secondary); font-size: 12px; font-weight: 600; }
  .btn-link { padding: 0; border: none; background: none; color: var(--accent); cursor: pointer; }
  .btn-link:disabled, .btn-danger:disabled, .add-line-comment:disabled, .remove-reviewer:disabled { opacity: 0.5; cursor: not-allowed; }

  .branch-pair {
    display: flex;
    align-items: center;
    gap: 6px;
  }
  .branch-label {
    padding: 2px 8px;
    border: 1px solid var(--border);
    border-radius: 4px;
    font-family: var(--font-mono);
    font-size: 12px;
    color: var(--accent);
  }

  .pr-body {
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
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .comment-body {
    padding: 16px;
    font-size: 14px;
    line-height: 1.6;
    white-space: pre-wrap;
  }

  .pr-tabs {
    display: flex;
    gap: 0;
    border-bottom: 1px solid var(--border);
    margin-bottom: 16px;
  }

  .tab {
    padding: 8px 16px;
    background: none;
    border: none;
    border-bottom: 2px solid transparent;
    color: var(--text-secondary);
    font-size: 14px;
    cursor: pointer;
  }
  .tab.active { color: var(--text-primary); font-weight: 600; border-bottom-color: var(--orange); }

  .merge-box {
    background: var(--bg-secondary);
    border: 1px solid var(--green-dim);
    border-radius: var(--radius);
    padding: 16px;
    margin-bottom: 16px;
  }

  .reviewers-box, .review-threads { margin-bottom: 16px; padding: 16px; border: 1px solid var(--border); border-radius: var(--radius); }
  .reviewer-list { display: flex; flex-wrap: wrap; gap: 8px; margin-bottom: 12px; }
  .reviewer-chip { display: inline-flex; align-items: center; gap: 5px; padding: 3px 8px; border-radius: 12px; background: var(--bg-tertiary); font-size: 13px; }
  .reviewer-chip button { padding: 0; border: none; background: none; color: var(--text-secondary); cursor: pointer; }
  .reviewer-form { display: flex; gap: 8px; margin-top: 12px; }
  .reviewer-form input { flex: 1; min-width: 0; }
  .draft-notice { color: var(--text-secondary); }
  .auto-merge-pending { display: flex; align-items: center; justify-content: space-between; gap: 16px; }
  .auto-merge-pending > div { display: flex; flex-direction: column; gap: 4px; }
  .auto-merge-pending small { color: var(--text-secondary); }
  .queue-summary { display: flex; flex-direction: column; gap: 4px; margin: -8px 0 16px; padding: 10px 16px; border: 1px solid var(--border); border-radius: var(--radius); color: var(--text-secondary); font-size: 12px; }
  .merge-unfinished { margin: 16px 0; padding: 12px 16px; border: 1px solid var(--warning); border-radius: var(--radius); background: var(--bg-tertiary); }
  .merge-unfinished p { margin: 8px 0; color: var(--text-secondary); }
  .changes-not-loaded { display: flex; align-items: center; justify-content: space-between; gap: 16px; margin: 16px 0; padding: 12px 16px; border: 1px solid var(--warning); border-radius: var(--radius); background: var(--bg-tertiary); }
  .ci-held { display: flex; align-items: center; justify-content: space-between; gap: 16px; margin: 16px 0; padding: 12px 16px; border: 1px solid var(--warning); border-radius: var(--radius); background: var(--bg-tertiary); }
  .ci-held > div { display: flex; flex-direction: column; gap: 4px; }
  .ci-held span { color: var(--text-secondary); font-size: 12px; }
  .ci-reapproval { margin: 16px 0; }
  .ci-reapproval p { color: var(--text-secondary); font-size: 13px; margin-bottom: 8px; }
  .ci-reapprove { max-width: 100%; white-space: normal; overflow-wrap: anywhere; }
  .thread { margin-top: 12px; overflow: hidden; border: 1px solid var(--border); border-radius: var(--radius); }
  .thread.resolved { background: var(--bg-secondary); color: var(--text-secondary); }
  .thread header, .thread footer { display: flex; justify-content: space-between; align-items: center; padding: 8px 12px; background: var(--bg-tertiary); font-size: 12px; }
  .thread-comment { padding: 12px; white-space: pre-wrap; }
  .thread-comment.reply { margin-left: 24px; border-top: 1px solid var(--border); }

  .merge-row {
    display: flex;
    gap: 8px;
  }

  .delete-head-option { display: flex; align-items: center; gap: 6px; margin-top: 10px; font-size: 13px; }
  .delete-head-option input { width: auto; }
  .head-branch-outcome { padding: 8px 12px; margin: 12px 0; border: 1px solid var(--border); border-radius: var(--radius); background: var(--bg-secondary); font-size: 13px; }
  .head-branch-outcome.kept { border-color: var(--yellow); }

  .merge-select {
    padding: 6px 10px;
    font-size: 13px;
  }

  .btn-merge {
    padding: 6px 16px;
    background: var(--fill-green);
    color: var(--on-fill);
    border: none;
    border-radius: var(--radius);
    font-size: 14px;
    font-weight: 600;
    cursor: pointer;
  }
  .btn-merge:hover { background: var(--fill-green-hover); }
  .btn-merge:disabled { opacity: 0.5; }

  .diff-view {
    display: flex;
    flex-direction: column;
    gap: 16px;
  }

  .diff-summary { display: flex; gap: 10px; align-items: center; }
  .addition-text { color: var(--green); }
  .deletion-text { color: var(--red); }
  .diff-file { border: 1px solid var(--border); border-radius: var(--radius); overflow: hidden; }
  .diff-file-header { display: flex; justify-content: space-between; padding: 10px 12px; background: var(--bg-tertiary); border-bottom: 1px solid var(--border); font-size: 13px; }
  .patch-omitted { margin: 0; padding: 10px 12px; color: var(--text-secondary); font-size: 13px; }
  .diff-lines { overflow-x: auto; }
  .diff-line {
    display: grid;
    grid-template-columns: 28px 48px 48px minmax(max-content, 1fr);
    min-height: 22px;
    font-size: 12px;
    line-height: 22px;
    background: var(--bg-primary);
  }
  .diff-line.addition { background: var(--success-bg); }
  .diff-line.deletion { background: var(--danger-bg); }
  .diff-line.meta { background: var(--accent-weak); color: var(--text-secondary); }
  .diff-line > code { padding: 0 10px; white-space: pre; border-left: 1px solid var(--border); }
  .line-number { padding: 0 6px; color: var(--text-secondary); text-align: right; user-select: none; border-left: 1px solid var(--border); }
  .comment-gutter { display: flex; align-items: center; justify-content: center; }
  .comment-gutter button { --focus-offset: 0px; width: 20px; height: 20px; padding: 0; border: 0; border-radius: 4px; background: transparent; color: transparent; cursor: pointer; }
  /* Nothing hovers on a touch screen, and the keyboard brings focus alone. */
  @media (hover: none) {
    .comment-gutter button { width: 24px; height: 24px; color: var(--accent); }
  }
  .diff-line:hover .comment-gutter button,
  .comment-gutter button:focus-visible { color: var(--on-fill); background: var(--fill-accent-hover); }
  .inline-comment-form, .inline-thread { margin: 8px 12px 8px 124px; padding: 12px; border: 1px solid var(--border); border-radius: var(--radius); background: var(--bg-secondary); }
  .inline-comment-form textarea { margin-bottom: 8px; }
  .inline-comment-form > div { display: flex; gap: 8px; }
  .inline-thread.resolved { background: var(--bg-tertiary); color: var(--text-secondary); }
  .inline-reply { margin: 8px 0 8px 16px; padding-top: 8px; border-top: 1px solid var(--border); }
  .suggestion-toggle { display: flex; align-items: center; gap: 6px; margin-bottom: 8px; font-size: 13px; }
  .suggestion-batch-bar { display: flex; align-items: center; justify-content: space-between; gap: 12px; margin-bottom: 16px; padding: 12px 16px; border: 1px solid var(--accent); border-radius: var(--radius); background: var(--accent-weak); }
  .suggestion-select { display: flex; align-items: center; gap: 6px; font-size: 12px; color: var(--text-secondary); }
  .timeline { margin-bottom: 16px; padding: 16px; border: 1px solid var(--border); border-radius: var(--radius); }
  .timeline-event { display: grid; grid-template-columns: 14px 1fr; gap: 10px; padding: 10px 0; border-top: 1px solid var(--border); }
  .timeline-event:first-of-type { border-top: none; }
  .timeline-dot { width: 9px; height: 9px; margin-top: 6px; border-radius: 50%; background: var(--accent); }
  .timeline-summary { display: flex; flex-wrap: wrap; gap: 5px; align-items: baseline; }
  .timeline-summary time { margin-left: auto; color: var(--text-secondary); font-size: 12px; }
  .timeline-event code { display: inline-block; margin-top: 5px; }
  .timeline-body { margin-top: 7px; color: var(--text-secondary); }
  /* Bodies and comments are Markdown, rendered and sanitized by renderMarkdown —
     the same treatment an issue gets, so a description written once reads alike in both. */
  .markdown-body { white-space: normal; overflow-wrap: anywhere; }
  .markdown-body :global(p) { margin: 0 0 12px; }
  .markdown-body :global(p:last-child) { margin-bottom: 0; }
  .markdown-body :global(ul), .markdown-body :global(ol) { padding-left: 24px; margin: 8px 0 12px; }
  .markdown-body :global(pre) { overflow-x: auto; background: var(--bg-primary); border: 1px solid var(--border); border-radius: var(--radius); padding: 12px; }
  .markdown-body :global(code) { font-family: var(--font-mono); font-size: 12px; }
  .withdrawn-badge { padding: 1px 7px; border: 1px solid var(--border); border-radius: 12px; color: var(--text-secondary); font-size: 11px; font-weight: 600; }
  .dismiss-review { margin-top: 6px; font-size: 13px; }
  .dismiss-form { display: flex; flex-wrap: wrap; gap: 8px; align-items: center; margin-top: 8px; }
  .dismiss-form input { flex: 1; min-width: 180px; }
  .range-control { display: flex; align-items: center; gap: 8px; margin-bottom: 8px; font-size: 13px; }
  .range-control input { width: 72px; }
  .suggestion-block { display: flex; flex-direction: column; gap: 8px; margin: 8px 12px; padding: 10px; border: 1px solid var(--green-dim); border-radius: var(--radius); background: var(--success-bg); }
  .suggestion-block code { white-space: pre-wrap; }
  .suggestion-block button { align-self: flex-start; }

  .review-form {
    background: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius-lg);
    padding: 24px;
  }

  h3 { font-size: 16px; margin-bottom: 12px; }

  .verdict-select {
    display: flex;
    gap: 16px;
    margin-bottom: 12px;
  }

  .radio-label {
    display: flex;
    align-items: center;
    gap: 4px;
    font-size: 14px;
    cursor: pointer;
  }

  textarea {
    width: 100%;
    font-family: var(--font-mono);
    font-size: 13px;
    resize: vertical;
    margin-bottom: 12px;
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
  .thread-comment-meta { display: flex; align-items: center; gap: 8px; margin-top: 4px; font-size: 12px; }
  .edited-marker { color: var(--text-muted); font-size: 12px; }
  .comment-author { margin-bottom: 4px; font-size: 13px; }
  .comment-edit-input { width: 100%; box-sizing: border-box; padding: 8px; border: 1px solid var(--control-border); border-radius: var(--radius); background: var(--bg-primary); color: var(--text-primary); font-family: inherit; }
  .comment-edit-actions { display: flex; gap: 8px; margin-top: 8px; }
  .btn-link.danger { color: var(--red); }

  /* Phone widths (card_c30077df5603): rows of controls wrap, the tab bar
     scrolls, and replies keep most of the width. The diff already scrolls. */
  @media (max-width: 700px) {
    .pr-meta,
    .merge-row,
    .reviewer-form,
    .dismiss-form { flex-wrap: wrap; }
    .pr-tabs { overflow-x: auto; }
    .thread-comment.reply { margin-left: 12px; }
    .dismiss-form input { min-width: 0; }
  }
</style>
