import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { admin } from './admin';
import { auth } from './auth';
import { bots } from './bots';
import { orgs } from './orgs';
import { packages } from './packages';
import { pulls, reviews } from './pulls';
import { repos } from './repos';

// Deleting an account or an organization retires every repository it has, and
// deleting or moving one repository touches all of its storage. The server
// finishes these whoever is waiting, so a page that gives up after 30 seconds
// reports a failure for something that is about to succeed (F41). So do a fork,
// a merge and an upload, each as long as the repository or the file is large
// (card_130cae04006e).
describe('operations that take as long as the storage they touch', () => {
	const fetchMock = vi.fn();

	beforeEach(() => {
		vi.stubGlobal('fetch', fetchMock);
		fetchMock.mockImplementation(async () => new Response('{}', { status: 200 }));
	});

	afterEach(() => {
		vi.unstubAllGlobals();
		vi.clearAllMocks();
	});

	it.each([
		['deleting your own account', () => auth.deleteAccount({ password: 'x' })],
		['deleting an account as an administrator', () => admin.deleteUser(7)],
		['deleting an organization as an administrator', () => admin.deleteOrg('acme')],
		['deleting an organization', () => orgs.delete('acme')],
		['deleting a bot', () => bots.delete('robot')],
		['deleting a repository', () => repos.delete('alice', 'site')],
		['transferring a repository', () => repos.transfer('alice', 'site', 'acme')],
		['forking a repository', () => repos.fork('alice', 'site')],
		['merging a pull request', () => pulls.merge('alice', 'site', 7, 'merge', 'abc')],
		['a merge that may go through at once', () => pulls.enableAutoMerge('alice', 'site', 7, 'merge', 'abc')],
		['applying a suggestion', () => reviews.applySuggestion('alice', 'site', 7, 3)],
		['applying several suggestions', () => reviews.applySuggestions('alice', 'site', 7, [3, 4])],
		['publishing a package', () => packages.publish('alice', 'site', 'generic', new Blob(['x']), { name: 'blob', version: '1.0.0' })],
	])('%s is waited for without a time limit', async (_name, send) => {
		await send();

		expect(fetchMock).toHaveBeenCalledOnce();
		expect(fetchMock.mock.calls[0][1].signal).toBeUndefined();
	});

	it('an ordinary request keeps its limit', async () => {
		await orgs.get('acme');

		expect(fetchMock.mock.calls[0][1].signal).toBeInstanceOf(AbortSignal);
	});
});
