import { repos, type RepoPermission } from '#lib/api/client.svelte';
import { isGone } from '#lib/api/error';

// Which actions a repository page offers (card_3625a7b89abb). The pages used
// to offer write controls to anyone signed in — and some to anonymous readers —
// because no repository response said what the viewer may do; the click then
// ended in a 403 the reader could do nothing about. `GET /repos/{owner}/{name}`
// now carries `viewer_permission`, and these are the only two questions a page
// asks of it. The server still decides every write on its own route.

export function canWriteRepo(permission: RepoPermission | null | undefined): boolean {
  return permission === 'write' || permission === 'admin';
}

export function isRepoAdmin(permission: RepoPermission | null | undefined): boolean {
  return permission === 'admin';
}

async function readViewerPermission(owner: string, repo: string): Promise<RepoPermission | null> {
  const repository = await repos.get(owner, repo);
  return repository?.viewer_permission ?? null;
}

/**
 * The viewer's level read once more: `known` when the server could not say, and
 * `null` when it says that the repository is not there for the viewer any more.
 */
export async function reloadViewerPermission(
  owner: string,
  repo: string,
  known: RepoPermission | null,
): Promise<RepoPermission | null> {
  try {
    return await readViewerPermission(owner, repo);
  } catch (error) {
    return isGone(error) ? null : known;
  }
}

/**
 * The viewer's level, or `null` for an anonymous reader and for a repository
 * that could not be read — in both cases the page offers no write action
 * rather than one the server may refuse.
 */
export async function loadViewerPermission(owner: string, repo: string): Promise<RepoPermission | null> {
  try {
    return await readViewerPermission(owner, repo);
  } catch {
    return null;
  }
}
