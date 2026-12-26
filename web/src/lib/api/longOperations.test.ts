import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { admin } from './admin';
import { auth } from './auth';
import { bots } from './bots';
import { orgs } from './orgs';
import { repos } from './repos';

// Deleting an account or an organization retires every repository it has, and
// deleting or moving one repository touches all of its storage. The server
// finishes these whoever is waiting, so a page that gives up after 30 seconds
// reports a failure for something that is about to succeed (F41).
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
