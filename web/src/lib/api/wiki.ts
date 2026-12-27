import { request } from './_base.svelte';
import { repoPath } from './repoPath';

export const wiki = {
  list: (owner: string, repo: string) =>
    request<any[]>(`${repoPath(owner, repo)}/wiki`),
  get: (owner: string, repo: string, title: string) =>
    request<any>(`${repoPath(owner, repo)}/wiki/${encodeURIComponent(title)}`),
  create: (owner: string, repo: string, title: string, content: string) =>
    request<any>(`${repoPath(owner, repo)}/wiki`, {
      method: 'POST',
      body: JSON.stringify({ title, content }),
    }),
  /** `version` is the one the edit was made of; another one there by now is a `409`. */
  update: (owner: string, repo: string, title: string, content: string, version?: number) =>
    request<any>(`${repoPath(owner, repo)}/wiki/${encodeURIComponent(title)}`, {
      method: 'PATCH',
      body: JSON.stringify({ content, version }),
    }),
  remove: (owner: string, repo: string, title: string) =>
    request<any>(`${repoPath(owner, repo)}/wiki/${encodeURIComponent(title)}`, {
      method: 'DELETE',
    }),
  /** For a page whose title is no segment of an address, see `addressable` in the list. */
  removeByTitle: (owner: string, repo: string, title: string) => {
    const qs = `?${new URLSearchParams({ title }).toString()}`;
    return request<any>(`${repoPath(owner, repo)}/wiki${qs}`, { method: 'DELETE' });
  },
  history: (owner: string, repo: string, title: string) =>
    request<any[]>(`${repoPath(owner, repo)}/wiki/${encodeURIComponent(title)}/history`),
  revision: (owner: string, repo: string, title: string, revId: number) =>
    request<any>(`${repoPath(owner, repo)}/wiki/${encodeURIComponent(title)}/revisions/${revId}`),
  listRevisions: (owner: string, repo: string, title: string) =>
    request<any[]>(`${repoPath(owner, repo)}/wiki/${encodeURIComponent(title)}/history`),
  getRevision: (owner: string, repo: string, title: string, revId: number) =>
    request<any>(`${repoPath(owner, repo)}/wiki/${encodeURIComponent(title)}/revisions/${revId}`),
};

/**
 * Whether a browser can ask for `/wiki/{title}` at all: it resolves `.` and `..`
 * itself, and an empty title is the address of the list. Which titles are allowed
 * is the server's to say: `addressable` in the list.
 */
export function isWikiAddress(title: string): boolean {
  return title !== '' && title !== '.' && title !== '..';
}
