import { createRawSnippet, mount, unmount, type Component } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import RootLayout from '../../routes/+layout.svelte';
import AdminUsersPage from '../../routes/admin/users/+page.svelte';
import NotificationsPage from '../../routes/notifications/+page.svelte';
import AgentsPage from '../../routes/settings/agents/+page.svelte';
import SigningKeysPage from '../../routes/settings/signing-keys/+page.svelte';
import SshKeysPage from '../../routes/settings/ssh-keys/+page.svelte';
import TokensPage from '../../routes/settings/tokens/+page.svelte';
import { adoptConfirmedSession, fetchUser, forgetDeletedAccount, logout } from '../stores/auth.svelte';
import { navigation, setTestPage } from '../test/app';
import * as client from '../test/client';
import { input, renderComponent, settle, type RenderedComponent } from '../test/render';
import { ApiError } from './error';

// What a page read for one person is not for the next. Another tab changes who is
// signed in without this one going anywhere, so the root layout makes the page anew.

const at = '2026-12-27T00:00:00Z';
const person = (id: number, username: string) => ({
	id, username, email: `${username}@example.test`, is_admin: true, display_name: null, has_password: true,
});
const alice = person(1, 'alice');
const bob = person(2, 'bob');

let rendered: RenderedComponent | undefined;

beforeEach(async () => {
	client.resetTestClient();
	await logout();
	client.resetTestClient();
	navigation.goto.mockClear();
	client.instance.get.mockResolvedValue({ maintenance_mode: false, banner_message: null, agents_enabled: true });
	client.connectNotificationWebSocket.mockReturnValue({ disconnect: vi.fn() });
	client.notifications.unreadCount.mockResolvedValue({ unread_count: 0 });
	client.auth.me.mockResolvedValue(alice);
	vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify({ status: 'ok' }), { status: 200 })));
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
	vi.unstubAllGlobals();
});

const main = () => rendered!.container.querySelector('main')!;

/** `page` where the router puts it: inside the root layout. */
async function open(page: Component<any>, path: string) {
	setTestPage(path, {});
	rendered = await renderComponent(RootLayout, {
		children: createRawSnippet(() => ({
			render: () => '<div></div>',
			setup: (target) => {
				const instance = mount(page, { target });
				return () => void unmount(instance);
			},
		})),
	});
	await settle();
}

const key = (title: string) => ({
	id: 1, name: title, title, fingerprint: 'SHA256:x', key_id: 'X', kind: 'ssh', key_type: 'gpg', scopes: 'repo', created_at: at,
	last_used_at: null, expires_at: null, emails: [], public_key: '',
});
const pages: [string, Component<any>, { mockResolvedValue: (answer: any) => unknown }, (title: string) => unknown][] = [
	['/notifications', NotificationsPage, client.notifications.list,
		(title) => ({ data: [{ id: 1, event_type: 'issue', title, body: '', created_at: at, is_read: true }] })],
	['/settings/tokens', TokensPage, client.tokens.list, (title) => [key(title)]],
	['/settings/ssh-keys', SshKeysPage, client.sshKeys.list, (title) => [key(title)]],
	['/settings/signing-keys', SigningKeysPage, client.signingKeys.list, (title) => [key(title)]],
	['/settings/agents', AgentsPage, client.bots.list,
		(title) => [{ id: 1, username: title, display_name: null, is_active: true, created_at: at }]],
	['/admin/users', AdminUsersPage, client.admin.listUsers,
		(title) => ({ data: [{ ...bob, username: title, is_active: true, created_at: at }], pagination: { total_pages: 1 } })],
];

describe.each(pages)('%s', (path, page, read, answer) => {
	beforeEach(async () => {
		read.mockResolvedValue(answer('of-alice'));
		await open(page, path);
		expect(main().textContent).toContain('of-alice');
	});

	it('is read again when somebody else turns out to be signed in', async () => {
		let give!: (answer: unknown) => void;
		read.mockResolvedValue(new Promise((resolve) => { give = resolve; }));
		client.auth.me.mockResolvedValue(bob);
		await fetchUser();
		await settle();
		expect(main().textContent).not.toContain('of-alice');
		give(answer('of-bob'));
		await settle();
		expect(main().textContent).toContain('of-bob');
	});

	it('keeps nothing after a logout', async () => {
		await logout();
		await settle();
		expect(main().textContent).not.toContain('of-alice');
		expect(navigation.goto).toHaveBeenCalledWith('/login');
	});
});

describe('the page on the screen', () => {
	const typed = () => main().querySelector<HTMLInputElement>('.probe')!;

	async function openForm() {
		setTestPage('/somewhere', {});
		rendered = await renderComponent(RootLayout, {
			children: createRawSnippet(() => ({ render: () => '<input class="probe">' })),
		});
		await settle();
		await input(typed(), 'half a thought');
	}

	it('stays for the same person, also after the session ended by itself', async () => {
		await openForm();
		await fetchUser();
		await settle();
		expect(typed().value).toBe('half a thought');
		client.auth.me.mockRejectedValueOnce(new ApiError('who is it?', 401, 'UNAUTHORIZED'));
		await fetchUser();
		await settle();
		expect(typed().value).toBe('half a thought');
		await fetchUser();
		await settle();
		expect(typed().value).toBe('half a thought');
	});

	it('goes when somebody else comes after the session ended', async () => {
		await openForm();
		client.auth.me.mockRejectedValueOnce(new ApiError('who is it?', 401, 'UNAUTHORIZED'));
		await fetchUser();
		client.auth.me.mockResolvedValue(bob);
		await fetchUser();
		await settle();
		expect(typed().value).toBe('');
	});

	it('takes the question for a password along, and the next one is asked again', async () => {
		await openForm();
		const ask = () => client.setSudoPrompt.mock.lastCall![0] as () => Promise<boolean>;
		const first = ask()();
		await settle();
		expect(document.querySelector('[role=dialog]')).not.toBeNull();
		client.auth.me.mockResolvedValue(bob);
		await fetchUser();
		await settle();
		expect(await first).toBe(false);
		expect(document.querySelector('[role=dialog]')).toBeNull();
		void ask()();
		await settle();
		expect(document.querySelector('[role=dialog]')).not.toBeNull();
	});

	it('goes with an account that was deleted', async () => {
		await openForm();
		forgetDeletedAccount();
		await settle();
		expect(typed().value).toBe('');
	});

	it('stays when it is the one that signs somebody in', async () => {
		client.auth.me.mockRejectedValueOnce(new ApiError('who is it?', 401, 'UNAUTHORIZED'));
		await openForm();
		await adoptConfirmedSession('session');
		await settle();
		expect(typed().value).toBe('half a thought');
	});
});
