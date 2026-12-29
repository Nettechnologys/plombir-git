import { request, qs, type PaginatedResponse } from './_base.svelte';
import type { Attachment } from './attachments';
import type { ReactionSummary } from './reactions';
import { repoPath } from './repoPath';

function parseIssueLabels(labels: string | string[] | undefined | null): string[] {
  if (Array.isArray(labels)) {
    return labels;
  }

  if (!labels || typeof labels !== 'string') {
    return [];
  }

  try {
    const parsed = JSON.parse(labels);
    if (Array.isArray(parsed)) {
      return parsed.filter((value) => typeof value === 'string');
    }
  } catch {
    // Older rows may contain comma-separated label names.
  }

  return labels
    .split(',')
    .map((item) => item.trim())
    .filter(Boolean);
}

function normalizeIssue<T extends { labels?: string | string[] | null }>(issue: T): Omit<T, 'labels'> & { labels: string[] } {
  return {
    ...issue,
    labels: parseIssueLabels(issue.labels),
  };
}

export type IssueTemplate = {
  name: string;
  title: string;
  about: string;
  labels: string[];
  assignees: string[];
  ref: string;
  content: string;
  file_name: string;
};

export type IssueConfig = {
  blank_issues_enabled: boolean;
  contact_links: Array<{ name: string; url: string; about: string }>;
};

export interface Issue {
  id: number;
  repo_id: number;
  number: number;
  title: string;
  body: string | null;
  state: 'open' | 'closed';
  author_id: number;
  author?: string | null;
  /** When the author is a bot account, the person it acts for. */
  author_bot_owner?: string | null;
  /** Who wrote it on the platform it was imported from; `null` when written here. */
  original_author?: string | null;
  /** `github` / `gitlab`, beside `original_author`. */
  original_service?: string | null;
  assignee_id: number | null;
  /** The assignee's username, when the issue is on someone whose account resolves. */
  assignee?: string | null;
  /**
   * Who the issue was assigned to on the platform it was imported from —
   * logins there, not accounts here. Only on the issue itself, never in a list.
   */
  original_assignees?: ImportedPerson[];
  /**
   * Whether the author is a person who can write to the repository, whose
   * text an agent run trusts. Only on the issue itself, never in a list.
   */
  author_can_write?: boolean;
  /** The pull request whose merge closed the issue; absent when nobody's did. */
  closed_by_pull_number?: number;
  milestone_id: number | null;
  labels: string[];
  created_at: string;
  updated_at: string;
  closed_at: string | null;
}

/** A person an imported issue or pull request named on its source. */
export interface ImportedPerson {
  login: string;
  /** `github`, `gitlab`, or `<platform>:<host>` for any other server. */
  service: string;
}

/** A comment as `GET /issues/{number}/comments` lists it. */
export interface IssueComment {
  id: number;
  issue_id: number;
  author_id: number;
  /** Absent on the row an edit answers with; the listing carries it. */
  author?: string | null;
  author_bot_owner?: string | null;
  /** Who wrote it on the platform it was imported from; `null` when written here. */
  original_author?: string | null;
  original_service?: string | null;
  body: string;
  created_at: string;
  /** Later than `created_at` once the comment was edited. */
  updated_at: string;
  /** The files uploaded into it; there is no need to ask for them. */
  attachments: Attachment[];
  reactions: ReactionSummary[];
}

export interface IssueUpdatePayload {
  title?: string;
  body?: string;
  state?: Issue['state'];
  labels?: string[];
  assignee_id?: number | null;
  milestone_id?: number | null;
}

/**
 * Build the label half of an issue-list query.
 *
 * An array asks for the names it holds, one repeated `label` key each, so a
 * label whose own name contains a comma — `release, urgent` is a name the
 * backend creates and stores — addresses exactly itself. A plain string keeps
 * the older `labels=a,b` spelling, where the comma is the separator and such a
 * name cannot be expressed at all.
 */
function labelFilterQuery(labels: string | string[] | undefined): string[] {
  if (!Array.isArray(labels)) {
    return [];
  }
  return labels
    .filter((name) => name !== '')
    .map((name) => `label=${encodeURIComponent(name)}`);
}

export const issues = {
  templates: (owner: string, repo: string) =>
    request<IssueTemplate[]>(`${repoPath(owner, repo)}/issue_templates`),
  templateConfig: (owner: string, repo: string) =>
    request<IssueConfig>(`${repoPath(owner, repo)}/issue_config`),
  list: (
    owner: string,
    repo: string,
    state?: string,
    page?: number,
    perPage?: number,
    labels?: string | string[],
    milestoneId?: number,
  ) => {
    const scalar = qs({
      state,
      page,
      per_page: perPage,
      labels: Array.isArray(labels) ? undefined : labels,
      milestone_id: milestoneId,
    });
    const structural = labelFilterQuery(labels);
    const query = structural.length > 0
      ? `${scalar === '' ? '?' : `${scalar}&`}${structural.join('&')}`
      : scalar;
    return request<PaginatedResponse<Issue>>(`${repoPath(owner, repo)}/issues${query}`)
      .then((response) => ({
        ...response,
        data: response.data.map(normalizeIssue),
      }));
  },
  get: (owner: string, repo: string, number: number) =>
    request<Issue>(`${repoPath(owner, repo)}/issues/${number}`).then(normalizeIssue),
  /**
   * `template` is the `file_name` of the issue template the text started from.
   * Without `labels` the server gives the issue the template's, which takes no
   * write access; choosing `labels` does.
   */
  create: (owner: string, repo: string, title: string, body?: string, labels?: string[], template?: string) =>
    request<Issue>(`${repoPath(owner, repo)}/issues`, {
      method: 'POST',
      body: JSON.stringify({ title, body, labels, template }),
    }).then(normalizeIssue),
  update: (owner: string, repo: string, number: number, data: IssueUpdatePayload) =>
    request<Issue>(`${repoPath(owner, repo)}/issues/${number}`, {
      method: 'PATCH',
      body: JSON.stringify(data),
    }).then(normalizeIssue),
  comments: (owner: string, repo: string, number: number) =>
    request<any[]>(`${repoPath(owner, repo)}/issues/${number}/comments`),
  labels: (owner: string, repo: string, number: number) =>
    request<any[]>(`${repoPath(owner, repo)}/issues/${number}/labels`),
  addComment: (owner: string, repo: string, number: number, body: string) =>
    request<any>(`${repoPath(owner, repo)}/issues/${number}/comments`, {
      method: 'POST',
      body: JSON.stringify({ body }),
    }),
  /**
   * Edit a comment (card_60961272e1ba): its author or a repository
   * administrator, 403 for anyone else. The answer is the comment row — it
   * carries no `author` name, so a caller merges it over the one it shows.
   */
  editComment: (owner: string, repo: string, commentId: number, body: string) =>
    request<IssueComment>(`${repoPath(owner, repo)}/issues/comments/${commentId}`, {
      method: 'PATCH',
      body: JSON.stringify({ body }),
    }),
  /** Same rule as `editComment`; 204. */
  deleteComment: (owner: string, repo: string, commentId: number) =>
    request<void>(`${repoPath(owner, repo)}/issues/comments/${commentId}`, { method: 'DELETE' }),
  /**
   * Delete the issue with its comments and attachments; repository
   * administrators only (403 otherwise), 204. Pull requests have no such
   * route on purpose.
   */
  delete: (owner: string, repo: string, number: number) =>
    request<void>(`${repoPath(owner, repo)}/issues/${number}`, { method: 'DELETE' }),
};
