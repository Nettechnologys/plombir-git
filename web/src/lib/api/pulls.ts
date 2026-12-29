import { request, qs, type PaginatedResponse } from './_base.svelte';
import { formatHeadRef } from '../pullHeadRef';
import { repoPath } from './repoPath';
import { NO_TIMEOUT } from './timeouts';

function parsePullLabels(labels: string | string[] | undefined | null): string[] {
  if (Array.isArray(labels)) {
    return labels.filter((value): value is string => typeof value === 'string');
  }
  if (!labels || typeof labels !== 'string') {
    return [];
  }
  try {
    const parsed = JSON.parse(labels);
    if (Array.isArray(parsed)) {
      return parsed.filter((value): value is string => typeof value === 'string');
    }
  } catch {
    // Fallback for any legacy comma-separated label strings.
  }
  return labels
    .split(',')
    .map((item) => item.trim())
    .filter(Boolean);
}

function normalizePull<T>(pr: T): T {
  if (!pr || typeof pr !== 'object') return pr;
  const record = pr as Record<string, unknown>;
  return {
    ...record,
    labels: parsePullLabels(record.labels as string | string[] | null | undefined),
  } as T;
}

function labelFilterQuery(labels: string | string[] | undefined): string[] {
  if (!Array.isArray(labels)) return [];
  return labels
    .filter((name) => name !== '')
    .map((name) => `label=${encodeURIComponent(name)}`);
}

export type DiffLine = {
  kind: 'meta' | 'context' | 'addition' | 'deletion';
  content: string;
  old_line: number | null;
  new_line: number | null;
};

export type FileDiff = {
  path: string;
  status: string;
  additions: number;
  deletions: number;
  patch: string | null;
  /** Why the patch and its lines were left out. */
  patch_omitted?: DiffTruncation | null;
  lines: DiffLine[];
};

export type DiffTruncation = 'too_many_files' | 'diff_too_large' | 'file_too_large';

/** What a diff answers with besides its commits, whoever asks for it. */
export type DiffContent = {
  /** The first ones by path; see `files_complete`. */
  files_changed: FileDiff[];
  /** `files_changed` counts every file, listed or not; `at_least` says there are still more.
   * `attributes_ignored`: the lines of files marked as binary are counted too. */
  stats: {
    total_additions: number;
    total_deletions: number;
    files_changed: number;
    at_least?: boolean;
    attributes_ignored?: boolean;
  };
  /** A file or a patch was left out. */
  truncated?: boolean;
  truncation_reason?: DiffTruncation | null;
  /** Whether every changed file is listed. */
  files_complete?: boolean;
};

export type PrDiff = DiffContent & {
  /** Only a previously fetched snapshot can be read after source revocation. */
  head_source_unavailable?: boolean;
  base_branch: string;
  head_branch: string;
  /** The commit the changes are read against: where the head left the base. */
  base_sha?: string;
  /**
   * The commit the changes are read from: what a reader of this diff has seen.
   * Approving and merging send it back, and a head that has moved since is
   * `409` with `reason: "head_moved"` (`isHeadMoved`, card_c9e98b4c8bf4).
   */
  head_sha: string;
};

/** One commit of a compare, in the shape `GET /log` already answers with. */
export type CompareCommit = {
  sha: string;
  message: string;
  author: string;
  date: string;
};

/**
 * `GET /repos/{owner}/{name}/compare?base=&head=` — not served by the backend
 * yet (card_87f9b1c97489). `PrDiff` plus the commits reachable from head and not
 * from base, oldest first, so the compare page renders the same diff the pull
 * request will.
 */
export type CompareResult = PrDiff & {
  commits: CompareCommit[];
  total_commits?: number;
  merge_base_sha?: string | null;
};

/** `POST /pulls/{n}/merge` 200: the merge result plus the head-branch report when deletion was asked for. */
export type MergeOutcome = Record<string, unknown> & {
  head_branch_deleted?: boolean;
  head_branch_kept?: string;
};

export type MergeQueueEntry = {
  id: number;
  position: number;
  pr_id: number;
  pr_number: number;
  title: string;
  strategy: string;
  status: 'queued' | 'running';
  enqueued_by_id: number;
  created_at: string;
  /** Why no pipeline checks the merge itself: no CI file names `merge_group`. */
  no_pipeline?: string;
};

export const pulls = {
  template: (owner: string, repo: string) =>
    request<{ content: string; file_name: string } | undefined>(`${repoPath(owner, repo)}/pull_request_template`),
  list: (
    owner: string,
    repo: string,
    state?: string,
    page?: number,
    perPage?: number,
    milestoneId?: number,
    labels?: string | string[],
  ) => {
    const scalar = qs({
      state,
      page,
      per_page: perPage,
      milestone_id: milestoneId,
      labels: Array.isArray(labels) ? undefined : labels,
    });
    const structural = labelFilterQuery(labels);
    const query = structural.length > 0
      ? `${scalar === '' ? '?' : `${scalar}&`}${structural.join('&')}`
      : scalar;
    return request<PaginatedResponse<any>>(`${repoPath(owner, repo)}/pulls${query}`)
      .then((response) => ({
        ...response,
        data: Array.isArray(response?.data) ? response.data.map(normalizePull) : [],
      }));
  },
  get: (owner: string, repo: string, number: number) =>
    request<any>(`${repoPath(owner, repo)}/pulls/${number}`).then(normalizePull),
  /**
   * Open a pull request. `head_owner` names the fork holding `head_branch`
   * (card_87f9b1c97489); it is sent as `head: "<owner>:<branch>"`, the form
   * `CreatePrRequest` resolves to a fork of this repository. Omitted, or equal
   * to `owner`, the head is a branch of this repository and goes out bare.
   */
  create: (
    owner: string,
    repo: string,
    data: {
      title: string;
      body?: string;
      head_branch: string;
      head_owner?: string | null;
      base_branch: string;
      draft?: boolean;
      milestone_id?: number;
      labels?: string[];
    },
  ) => {
    const payload: Record<string, unknown> = {
      title: data.title,
      body: data.body,
      head: formatHeadRef({ owner: data.head_owner ?? null, branch: data.head_branch }, owner),
      base: data.base_branch,
      draft: data.draft ?? false,
    };
    if (data.milestone_id !== undefined) payload.milestone_id = data.milestone_id;
    if (data.labels !== undefined) payload.labels = data.labels;
    return request<any>(`${repoPath(owner, repo)}/pulls`, {
      method: 'POST',
      body: JSON.stringify(payload),
    }).then(normalizePull);
  },
  /**
   * What a pull request from `head` into `base` would contain, before it exists.
   *
   * `head` is a bare branch of this repository or `"<owner>:<branch>"` of one of
   * its forks — the same form `create` sends. The answer is the PR diff shape
   * (`PrDiff`) plus the commits `head` has that `base` does not.
   */
  compare: (owner: string, repo: string, base: string, head: string) =>
    request<CompareResult>(
      `${repoPath(owner, repo)}/compare${qs({ base, head })}`,
    ),
  update: (
    owner: string,
    repo: string,
    number: number,
    data: {
      title?: string;
      body?: string;
      state?: string;
      draft?: boolean;
      milestone_id?: number | null;
      labels?: string[];
    },
  ) =>
    request<any>(`${repoPath(owner, repo)}/pulls/${number}`, {
      method: 'PATCH',
      body: JSON.stringify(data),
    }).then(normalizePull),
  diff: (owner: string, repo: string, number: number) =>
    request<PrDiff>(`${repoPath(owner, repo)}/pulls/${number}/diff`),
  /**
   * Merge. With `deleteHeadBranch` the server deletes the head branch once the
   * merge has landed and reports it beside the merge: `head_branch_deleted`,
   * and when the branch had to stay, the reason in `head_branch_kept`
   * (card_2060696224ff). A kept branch is not a failed merge.
   *
   * `headSha`, here and in the two calls below, is the head the page showed.
   */
  merge: (
    owner: string,
    repo: string,
    number: number,
    strategy: string,
    headSha: string | null,
    opts: { deleteHeadBranch?: boolean } = {},
  ) =>
    request<MergeOutcome>(`${repoPath(owner, repo)}/pulls/${number}/merge`, {
      method: 'POST',
      body: JSON.stringify({ strategy, head_sha: headSha, delete_head_branch: opts.deleteHeadBranch ?? false }),
      timeoutMs: NO_TIMEOUT,
    }),
  /**
   * Delete an open or closed pull request — repository administrators only
   * (card_ee4f318c50f1). A merged one, or one the queue is merging, is `409`.
   */
  delete: (owner: string, repo: string, number: number) =>
    request<void>(`${repoPath(owner, repo)}/pulls/${number}`, { method: 'DELETE' }),
  enableAutoMerge: (owner: string, repo: string, number: number, strategy: string, headSha: string | null) =>
    request<{ status: 'disabled' | 'pending' | 'merged'; reason?: string; merge?: any }>(
      `${repoPath(owner, repo)}/pulls/${number}/auto-merge`,
      { method: 'PUT', body: JSON.stringify({ strategy, head_sha: headSha }), timeoutMs: NO_TIMEOUT },
    ),
  disableAutoMerge: (owner: string, repo: string, number: number) =>
    request<any>(`${repoPath(owner, repo)}/pulls/${number}/auto-merge`, { method: 'DELETE' }),
  mergeQueue: (owner: string, repo: string) =>
    request<MergeQueueEntry[]>(`${repoPath(owner, repo)}/merge-queue`),
  enqueueMerge: (owner: string, repo: string, number: number, strategy: string, headSha: string | null) =>
    request<any>(`${repoPath(owner, repo)}/pulls/${number}/merge-queue`, {
      method: 'PUT',
      body: JSON.stringify({ strategy, head_sha: headSha }),
    }),
  cancelQueuedMerge: (owner: string, repo: string, number: number) =>
    request<void>(`${repoPath(owner, repo)}/pulls/${number}/merge-queue`, { method: 'DELETE' }),
  /**
   * Let a fork PR's head run CI under this repository's secrets.
   *
   * `trigger_pull_request_ci` refuses a fork head until `ci_approved_sha`
   * matches it, because a pipeline runs under the *base* repository's id and is
   * handed that repository's CI secrets. Only somebody with write access can
   * lift that, and until this client existed the only way to do it was `curl`
   * with a token (card_3c0751fbf09d).
   *
   * The server starts the run it unblocks, so the caller should reload the
   * pull request afterwards. The approval is recorded against the head commit
   * and does not survive the next push to the fork. `headSha` is the head the
   * page showed the person: when a push has moved it since, the server answers
   * `409` instead of approving a commit nobody reviewed.
   */
  approveCi: (owner: string, repo: string, number: number, headSha: string) =>
    request<any>(
      `${repoPath(owner, repo)}/pulls/${number}/ci-approval`,
      { method: 'POST', body: JSON.stringify({ head_sha: headSha }) },
    ),
};

export const reviews = {
  list: (owner: string, repo: string, number: number) =>
    request<any[]>(`${repoPath(owner, repo)}/pulls/${number}/reviews`),
  /** `commitId` is the head the page showed; the server would take the current one without it. */
  submit: (owner: string, repo: string, number: number, body: string, verdict: string, commitId: string | null) =>
    request<any>(`${repoPath(owner, repo)}/pulls/${number}/reviews`, {
      method: 'POST',
      body: JSON.stringify({ body, action: verdict, commit_id: commitId }),
    }),
  /**
   * Withdraw a standing review.
   *
   * `current_approvers` reads the `dismissed_at` stamp on the review row
   * and nothing else, so this is the only thing that takes a stale approval
   * back off a protected branch's counter (card_dc0f5d58e5f4). Behind
   * `RepoWrite`; until this client existed the only way to reach it was `curl`
   * with a token (card_1714b4dacad5).
   *
   * The response is the dismissed review itself, carrying `dismissed_at` /
   * `dismissed_by`. The dismissal also writes a `review_dismiss` timeline
   * event, so a caller showing the timeline wants to reload it too.
   */
  dismiss: (owner: string, repo: string, number: number, id: number, message: string) =>
    request<any>(
      `${repoPath(owner, repo)}/pulls/${number}/reviews/${id}/dismiss`,
      { method: 'POST', body: JSON.stringify({ message }) },
    ),
  comments: (owner: string, repo: string, number: number) =>
    request<any[]>(`${repoPath(owner, repo)}/pulls/${number}/comments`),
  timeline: (owner: string, repo: string, number: number) =>
    request<Array<{
      id: string;
      kind: string;
      actor: { id: number; username: string } | null;
      created_at: string;
      body: string | null;
      metadata: Record<string, any>;
    }>>(`${repoPath(owner, repo)}/pulls/${number}/timeline`),
  addComment: (owner: string, repo: string, number: number, data: {
    body: string;
    path: string;
    line?: number;
    start_line?: number;
    side?: 'LEFT' | 'RIGHT';
    start_side?: 'LEFT' | 'RIGHT';
    review_id?: number;
    /** `head_sha` of the diff the line was picked in; a `suggestion` cannot be applied without it. */
    commit_id?: string;
    reply_to_id?: number;
    suggestion?: string;
  }) =>
    request<any>(`${repoPath(owner, repo)}/pulls/${number}/comments`, {
      method: 'POST',
      body: JSON.stringify(data),
    }),
  /**
   * Edit a review comment (card_60961272e1ba): its author or a repository
   * administrator, 403 for anyone else. The answer is the comment row.
   */
  editComment: (owner: string, repo: string, number: number, commentId: number, body: string) =>
    request<any>(`${repoPath(owner, repo)}/pulls/${number}/comments/${commentId}`, {
      method: 'PATCH',
      body: JSON.stringify({ body }),
    }),
  /** Same rule as `editComment`; 204, or 409 when others replied to it. */
  deleteComment: (owner: string, repo: string, number: number, commentId: number) =>
    request<void>(`${repoPath(owner, repo)}/pulls/${number}/comments/${commentId}`, { method: 'DELETE' }),
  setThreadResolved: (owner: string, repo: string, number: number, commentId: number, resolved: boolean) =>
    request<any>(`${repoPath(owner, repo)}/pulls/${number}/comments/${commentId}/resolution`, {
      method: 'PATCH',
      body: JSON.stringify({ resolved }),
    }),
  applySuggestion: (owner: string, repo: string, number: number, commentId: number) =>
    request<any>(`${repoPath(owner, repo)}/pulls/${number}/comments/${commentId}/suggestion/apply`, {
      method: 'POST',
      timeoutMs: NO_TIMEOUT,
    }),
  applySuggestions: (owner: string, repo: string, number: number, commentIds: number[]) =>
    request<{ comments: any[]; commit_sha: string }>(`${repoPath(owner, repo)}/pulls/${number}/suggestions/apply`, {
      method: 'POST',
      body: JSON.stringify({ comment_ids: commentIds }),
      timeoutMs: NO_TIMEOUT,
    }),
  requestedReviewers: (owner: string, repo: string, number: number) =>
    request<Array<{ id: number; reviewer_id: number; username: string; requested_by_id: number; created_at: string }>>(
      `${repoPath(owner, repo)}/pulls/${number}/reviewers`,
    ),
  requestReviewer: (owner: string, repo: string, number: number, username: string) =>
    request<{ id: number; reviewer_id: number; username: string; requested_by_id: number; created_at: string }>(
      `${repoPath(owner, repo)}/pulls/${number}/reviewers`,
      { method: 'POST', body: JSON.stringify({ username }) },
    ),
  removeRequestedReviewer: (owner: string, repo: string, number: number, username: string) =>
    request<void>(`${repoPath(owner, repo)}/pulls/${number}/reviewers/${encodeURIComponent(username)}`, {
      method: 'DELETE',
    }),
};
