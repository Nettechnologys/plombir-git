import type { Component } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// card_a3c31342670a: a page that read its data again after an action, or because
// the reader turned a page, put "Loading..." where its rows were. The focus and
// the scroll position went with them, and on four pages so did what was typed.
vi.mock('#lib/stores/auth.svelte', async (importOriginal) => ({
	...(await importOriginal<typeof import('#lib/stores/auth.svelte')>()),
	isAdmin: () => true,
	isAuthReady: () => true,
	isLoggedIn: () => true,
	getUser: () => viewer,
}));
const viewer = vi.hoisted(() => ({ id: 1, username: 'alice', email: '', is_admin: true, display_name: null }));

import ScopedWebhooks from '../components/ScopedWebhooks.svelte';
import AuditPage from '../../routes/admin/audit/+page.svelte';
import AdminOrgsPage from '../../routes/admin/orgs/+page.svelte';
import RunnersPage from '../../routes/admin/runners/+page.svelte';
import UsersPage from '../../routes/admin/users/+page.svelte';
import ImportsPage from '../../routes/imports/+page.svelte';
import NotificationsPage from '../../routes/notifications/+page.svelte';
import AgentsPage from '../../routes/settings/agents/+page.svelte';
import SecurityPage from '../../routes/settings/security/+page.svelte';
import SigningKeysPage from '../../routes/settings/signing-keys/+page.svelte';
import SshKeysPage from '../../routes/settings/ssh-keys/+page.svelte';
import TokensPage from '../../routes/settings/tokens/+page.svelte';
import IssuesPage from '../../routes/[owner]/[repo]/issues/+page.svelte';
import MilestonesPage from '../../routes/[owner]/[repo]/milestones/+page.svelte';
import PackagesPage from '../../routes/[owner]/[repo]/packages/+page.svelte';
import PackagePage from '../../routes/[owner]/[repo]/packages/[format]/[...name]/+page.svelte';
import PipelinesPage from '../../routes/[owner]/[repo]/pipelines/+page.svelte';
import PullsPage from '../../routes/[owner]/[repo]/pulls/+page.svelte';
import ReleasesPage from '../../routes/[owner]/[repo]/releases/+page.svelte';
import BranchesPage from '../../routes/[owner]/[repo]/settings/branches/+page.svelte';
import CollaboratorsPage from '../../routes/[owner]/[repo]/settings/collaborators/+page.svelte';
import DeployKeysPage from '../../routes/[owner]/[repo]/settings/deploy-keys/+page.svelte';
import LabelsPage from '../../routes/[owner]/[repo]/settings/labels/+page.svelte';
import MirrorPage from '../../routes/[owner]/[repo]/settings/mirror/+page.svelte';
import PushMirrorsPage from '../../routes/[owner]/[repo]/settings/push-mirrors/+page.svelte';
import WebhooksPage from '../../routes/[owner]/[repo]/settings/webhooks/+page.svelte';
import TimeTrackingPage from '../../routes/[owner]/[repo]/time_tracking/+page.svelte';
import WikiPage from '../../routes/[owner]/[repo]/wiki/[title]/+page.svelte';
import en from '../i18n/translations/en.json';
import { setTestPage } from '../test/app';
import * as client from '../test/client';
import {
	answerConfirm,
	button,
	change,
	check,
	click,
	element,
	input,
	renderComponent,
	settle,
	submit,
	type RenderedComponent,
} from '../test/render';

const at = '2026-12-27T00:00:00Z';
const pages = (total_pages: number) => ({ page: 1, per_page: 20, total: 40, total_pages });

function deferred<T>() {
	let resolve!: (value: T) => void;
	let reject!: (reason: unknown) => void;
	const promise = new Promise<T>((yes, no) => {
		resolve = yes;
		reject = no;
	});
	return { promise, resolve, reject };
}

let rendered: RenderedComponent | undefined;
const shown = () => rendered!.container;
const field = <T extends HTMLElement = HTMLInputElement>(selector: string) => element<T>(shown(), selector);

beforeEach(() => {
	client.resetTestClient();
	client.repos.get.mockResolvedValue({ owner_id: 1, default_branch: 'main', viewer_permission: 'admin' });
	client.repos.starred.mockResolvedValue({ starred: false });
	client.repos.watchStatus.mockResolvedValue({ watch_state: 'not_watching' });
	client.repos.branches.mockResolvedValue([]);
	client.repos.forks.mockResolvedValue({ data: [] });
	client.labels.list.mockResolvedValue([]);
	client.instance.get.mockResolvedValue({ attestation_enabled: false, agents_enabled: true });
	client.connectNotificationWebSocket.mockReturnValue({ disconnect: vi.fn() });
	client.auth.me.mockResolvedValue({ ...viewer, has_password: true });
	client.auth.listSsoLinks.mockResolvedValue([]);
	client.auth.listSsoProviders.mockResolvedValue([]);
	client.packages.listOciImages.mockResolvedValue({ images: [], next: null });
	client.releases.listAssets.mockResolvedValue([]);
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
	document.body.innerHTML = '';
});

/** The line that used to stand where the rows were. A button may say the same of itself. */
const loadingLine = (row: Element) =>
	Array.from((row.closest('section') ?? shown()).querySelectorAll('p, div')).find(
		(line) => line.childElementCount === 0 && line.textContent?.trim() === en.common.loading,
	);

type Case = {
	name: string;
	page: Component<any>;
	path: string;
	params?: Record<string, string>;
	/** What the page reads, and what it is answered. */
	read: () => { mockResolvedValue: (answer: unknown) => void; mockImplementationOnce: (answer: () => unknown) => void };
	answer: unknown;
	/** Something the answer put on the page. */
	row: string;
	prepare?: () => void;
	/** Sets off the second read. */
	act: () => Promise<unknown>;
};

const repoParams = { owner: 'alice', repo: 'demo' };
const user = { id: 5, username: 'bob', email: 'b@example.test', is_admin: false, is_active: true, auth_provider: 'local', login_attempts: 0, created_at: at };
const pushMirror = { id: 3, url: 'https://example.test/m.git', enabled: true, sync_on_commit: true, force: false, last_success_at: null, pending_since: null, last_sync_error: null };

const cases: Case[] = [
	{
		name: 'notifications, when an event arrives',
		page: NotificationsPage,
		path: '/notifications',
		read: () => client.notifications.list,
		answer: { data: [{ id: 1, event_type: 'issue', title: 'One', body: '', created_at: at, is_read: true }] },
		row: '.notif-item',
		prepare: () => client.notifications.unreadCount.mockResolvedValue({ unread_count: 0 }),
		act: async () => client.connectNotificationWebSocket.mock.calls[0][0]({ event_type: 'push' }),
	},
	{
		name: 'access tokens',
		page: TokensPage,
		path: '/settings/tokens',
		read: () => client.tokens.list,
		answer: [{ id: 1, name: 'ci', scopes: 'repo', created_at: at }],
		row: 'tbody tr',
		prepare: () => client.tokens.create.mockResolvedValue({ token: 'x' }),
		act: async () => {
			await input(field('.create-form input'), 'next');
			await submit(field<HTMLFormElement>('.create-form'));
		},
	},
	{
		name: 'SSH keys',
		page: SshKeysPage,
		path: '/settings/ssh-keys',
		read: () => client.sshKeys.list,
		answer: [{ id: 1, title: 'laptop', fingerprint: 'f', created_at: at }],
		row: '.key-card',
		act: async () => {
			await input(field('#ssh-key-title'), 'next');
			await input(field('#ssh-public-key'), 'ssh-ed25519 A');
			await submit(field<HTMLFormElement>('.create-form'));
		},
	},
	{
		name: 'signing keys',
		page: SigningKeysPage,
		path: '/settings/signing-keys',
		read: () => client.signingKeys.list,
		answer: [{ id: 1, title: 'laptop', kind: 'ssh', fingerprint: 'f', created_at: at }],
		row: '.key-card',
		act: async () => {
			await input(field('#signing-title'), 'next');
			await input(field('#signing-public-key'), 'ssh-ed25519 A');
			await submit(field<HTMLFormElement>('.create-form'));
		},
	},
	{
		name: 'passkeys, when multi-factor sign-in is turned off',
		page: SecurityPage,
		path: '/settings/security',
		read: () => client.mfa.backup,
		answer: { mfa_enabled: true, total: 8, unused: 8, replacement_count: 8 },
		row: '.passkey-list li',
		prepare: () => client.passkeys.list.mockResolvedValue([{ id: 1, name: 'key', created_at: at }]),
		act: async () => {
			await click(button(shown(), en.account_security.mfa.disable));
			await answerConfirm();
		},
	},
	{
		name: 'imports',
		page: ImportsPage,
		path: '/imports',
		read: () => client.imports.list,
		answer: [{ id: 1, platform: 'git', source_url: 'https://example.test/a.git', target_owner: 'alice', target_name: 'a', status: 'done', progress: 100, created_at: at }],
		row: 'tbody tr',
		act: () => click(button(shown(), en.imports.refresh)),
	},
	{
		name: 'the users of the instance, page by page',
		page: UsersPage,
		path: '/admin/users',
		read: () => client.admin.listUsers,
		answer: { data: [user], pagination: pages(2) },
		row: 'tbody tr',
		act: () => click(button(shown(), en.common.next_arrow)),
	},
	{
		name: 'the runners of the instance, page by page',
		page: RunnersPage,
		path: '/admin/runners',
		read: () => client.runners.list,
		answer: { data: [{ id: 1, name: 'r', labels: [], status: 'online' }], pagination: pages(2) },
		row: 'tbody tr',
		act: () => click(button(shown(), en.common.next)),
	},
	{
		name: 'the organizations of the instance, page by page',
		page: AdminOrgsPage,
		path: '/admin/orgs',
		read: () => client.admin.listOrgs,
		answer: { data: [{ id: 1, name: 'acme', visibility: 'public', owner_id: 1, has_person_owner: true, created_at: at }], pagination: pages(2) },
		row: 'tbody tr',
		act: () => click(button(shown(), en.common.next_arrow)),
	},
	{
		name: 'the audit log, page by page',
		page: AuditPage,
		path: '/admin/audit',
		read: () => client.admin.listAuditLogs,
		answer: { logs: [{ id: 1, action: 'user.login', username: 'bob', created_at: at }], total: 40, per_page: 20 },
		row: 'tbody tr',
		act: () => click(button(shown(), en.common.next_arrow)),
	},
	{
		name: 'issues, filter by filter',
		page: IssuesPage,
		path: '/alice/demo/issues',
		params: repoParams,
		read: () => client.issues.list,
		answer: { data: [{ id: 1, number: 1, title: 'One', state: 'open', created_at: at }], pagination: pages(1) },
		row: '.issue-item',
		act: () => click(button(shown(), en.issues.tabs.closed)),
	},
	{
		name: 'pull requests, filter by filter',
		page: PullsPage,
		path: '/alice/demo/pulls',
		params: repoParams,
		read: () => client.pulls.list,
		answer: { data: [{ id: 1, number: 1, title: 'One', state: 'open', head_branch: 'a', base_branch: 'b', created_at: at }], pagination: pages(1) },
		row: 'a[href="/alice/demo/pulls/1"]',
		act: () => click(shown().querySelectorAll('.filter-btn')[1]),
	},
	{
		name: 'milestones',
		page: MilestonesPage,
		path: '/alice/demo/milestones',
		params: repoParams,
		read: () => client.milestones.list,
		answer: [{ id: 1, title: 'Next', state: 'open', description: '', due_date: null }],
		row: '.milestone',
		act: () => click(button(shown(), en.milestones.close)),
	},
	{
		name: 'releases, page by page',
		page: ReleasesPage,
		path: '/alice/demo/releases',
		params: repoParams,
		read: () => client.releases.list,
		answer: { data: [{ id: 1, tag_name: 'v1', title: 'One', created_at: at }], pagination: pages(2) },
		row: '.release-card',
		act: () => click(button(shown(), en.common.next)),
	},
	{
		name: 'packages, search by search',
		page: PackagesPage,
		path: '/alice/demo/packages',
		params: repoParams,
		read: () => client.packages.list,
		answer: { data: [{ format: 'npm', name: 'a', latest_version: '1' }], pagination: pages(1), failedRegistryTypes: [] },
		row: '.package-card',
		act: () => click(button(shown(), en.common.search)),
	},
	{
		name: 'the versions of a package',
		page: PackagePage,
		path: '/alice/demo/packages/npm/a',
		params: { ...repoParams, format: 'npm', name: 'a' },
		read: () => client.packages.getVersions,
		answer: { versions: [{ version: '1' }, { version: '2' }] },
		row: '.version-card:last-child',
		prepare: () => client.packages.get.mockResolvedValue({ name: 'a', latest_version: '2' }),
		act: async () => {
			await click(element(shown(), '.version-card .danger-btn'));
			await click(element(shown(), '.delete-confirm .danger-btn'));
		},
	},
	{
		name: 'a wiki page that was saved',
		page: WikiPage,
		path: '/alice/demo/wiki/Home',
		params: { ...repoParams, title: 'Home' },
		read: () => client.wiki.get,
		answer: { title: 'Home', content: 'text', version: 1, updated_at: at },
		row: '.wiki-sidebar',
		prepare: () => client.wiki.list.mockResolvedValue([]),
		act: async () => {
			await click(button(shown(), en.wiki.edit));
			await click(button(shown(), en.wiki.save));
		},
	},
	{
		name: 'branch rules',
		page: BranchesPage,
		path: '/alice/demo/settings/branches',
		params: repoParams,
		read: () => client.branchProtections.list,
		answer: [{ id: 1, branch_name: 'main', required_approvals: 1, required_status_checks: '[]', require_pr: true, updated_at: at }],
		row: 'tbody tr',
		act: () => submit(field<HTMLFormElement>('.rule-form')),
	},
	{
		name: 'labels',
		page: LabelsPage,
		path: '/alice/demo/settings/labels',
		params: repoParams,
		read: () => client.labels.list,
		answer: [{ id: 1, name: 'bug', color: '#ff0000' }],
		row: '.label-card',
		act: async () => {
			await click(element(shown(), '.page-header button'));
			await input(field('#label-name'), 'next');
			await click(button(shown(), en.settings.create_label));
		},
	},
	{
		name: 'deploy keys',
		page: DeployKeysPage,
		path: '/alice/demo/settings/deploy-keys',
		params: repoParams,
		read: () => client.deployKeys.list,
		answer: [{ id: 1, title: 'ci', fingerprint: 'f', read_only: true }],
		row: '.key-list article',
		act: async () => {
			await input(field('#deploy-key-title'), 'next');
			await input(field('#deploy-public-key'), 'ssh-ed25519 A');
			await submit(field<HTMLFormElement>('form'));
		},
	},
	{
		name: 'the webhooks of a repository',
		page: WebhooksPage,
		path: '/alice/demo/settings/webhooks',
		params: repoParams,
		read: () => client.webhooks.list,
		answer: [{ id: 1, url: 'https://example.test/h', content_type: 'json', active: true, events: 'push' }],
		row: '.hook-item',
		act: () => check(field('.hook-actions input'), false),
	},
	{
		name: 'push mirrors',
		page: PushMirrorsPage,
		path: '/alice/demo/settings/push-mirrors',
		params: repoParams,
		read: () => client.pushMirrors.list,
		answer: [pushMirror],
		row: '.mirror',
		act: () => click(button(shown(), en.settings.push_mirrors.disable)),
	},
	{
		name: 'collaborators',
		page: CollaboratorsPage,
		path: '/alice/demo/settings/collaborators',
		params: repoParams,
		read: () => client.collaborators.list,
		answer: [{ id: 1, user_id: 5, username: 'bob', permission: 'read', created_at: at }],
		row: 'tbody tr',
		act: () => click(button(element(shown(), 'tbody'), en.common.save)),
	},
];

describe('rows stay on the screen while they are read again', () => {
	it.each(cases)('$name', async ({ page, path, params, read, answer, row, prepare, act }) => {
		setTestPage(path, params ?? {});
		prepare?.();
		read().mockResolvedValue(answer);
		rendered = await renderComponent(page);
		const before = element(shown(), row);

		const again = deferred<unknown>();
		read().mockImplementationOnce(() => again.promise);
		await act();
		await settle();
		expect(before.isConnected).toBe(true);
		expect(loadingLine(before)).toBeUndefined();

		again.resolve(answer);
		await settle();
		expect(before.isConnected).toBe(true);
	});

	it.each([
		{ page: UsersPage, path: '/admin/users', read: () => client.admin.listUsers, answer: { data: [user], pagination: pages(2) }, row: 'tbody tr', next: en.common.next_arrow, params: {} },
		{ page: ReleasesPage, path: '/alice/demo/releases', read: () => client.releases.list, answer: { data: [{ id: 1, tag_name: 'v1', title: 'One', created_at: at }], pagination: pages(2) }, row: '.release-card', next: en.common.next, params: repoParams },
	])('and go when the page that was asked for cannot be read: $path', async ({ page, path, params, read, answer, row, next }) => {
		setTestPage(path, params as Record<string, string>);
		read().mockResolvedValue(answer);
		rendered = await renderComponent(page);
		read().mockRejectedValueOnce(new Error('down'));
		await click(button(shown(), next));
		await settle();

		expect(shown().querySelector(row)).toBeNull();
		expect(element(shown(), '[role="alert"]').textContent).toContain('down');
	});

	it('gives the focus back to the button of the row', async () => {
		setTestPage('/alice/demo/settings/push-mirrors', repoParams);
		client.pushMirrors.list.mockResolvedValue([pushMirror]);
		const change = deferred<unknown>();
		client.pushMirrors.update.mockImplementationOnce(() => change.promise);
		rendered = await renderComponent(PushMirrorsPage);
		const control = button(shown(), en.settings.push_mirrors.disable);
		control.focus();
		await click(control);
		// What a browser does to a control that is disabled while it has the focus.
		expect(control.disabled).toBe(true);
		control.blur();
		change.resolve({});
		await settle();
		expect(document.activeElement).toBe(control);
	});
});

describe('what is typed and not saved outlives an action beside it', () => {
	it('the profile of an agent, when another one is created', async () => {
		setTestPage('/settings/agents', {});
		const bot = (id: number, username: string) => ({ id, username, display_name: null, is_active: true, created_at: at });
		client.bots.list.mockImplementation(async () => [bot(2, 'one')]);
		client.bots.listTokens.mockResolvedValue([]);
		client.bots.getAgentProfile.mockImplementation(async () => ({ enabled: true, preset: 'claude_code', image: null, timeout_secs: 1800, agents_enabled: true }));
		client.bots.create.mockResolvedValue(bot(3, 'two'));
		rendered = await renderComponent(AgentsPage);
		await click(element(shown(), '.manage-tokens'));
		await input(field('.profile-form input[placeholder]'), 'registry/agent:2');

		client.bots.list.mockImplementation(async () => [bot(2, 'one'), bot(3, 'two')]);
		await input(field('.create-form input'), 'two');
		await submit(field<HTMLFormElement>('.create-form'));

		expect(shown().textContent).toContain('@two');
		expect(field('.profile-form input[placeholder]').value).toBe('registry/agent:2');
		expect(client.bots.getAgentProfile).toHaveBeenCalledTimes(1);
	});

	it('the form of a mirror, when it is told to sync', async () => {
		setTestPage('/alice/demo/settings/mirror', repoParams);
		const mirror = { id: 7, url: 'https://example.test/a.git', username: 'bot', has_credentials: true, sync_interval_seconds: 86_400, status: 'idle', last_sync_at: null, next_sync_at: null, last_sync_error: null };
		client.mirrors.get.mockResolvedValueOnce(mirror);
		client.mirrors.get.mockResolvedValue({ ...mirror, username: 'renamed', status: 'error', last_sync_error: 'refused' });
		client.mirrors.sync.mockResolvedValue({});
		rendered = await renderComponent(MirrorPage);
		await input(field('#mirror-url'), 'https://example.test/b.git');
		await input(field('#mirror-password'), 'secret');
		await input(field('#mirror-interval'), '6');
		await click(button(shown(), en.settings.mirror.sync_now));

		expect(shown().textContent).toContain('refused');
		expect(field('#mirror-url').value).toBe('https://example.test/b.git');
		expect(field('#mirror-password').value).toBe('secret');
		expect(field('#mirror-interval').value).toBe('6');
		// Nobody was editing this one.
		expect(field('#mirror-username').value).toBe('renamed');
	});

	it('the right chosen for a collaborator, when another one is saved', async () => {
		setTestPage('/alice/demo/settings/collaborators', repoParams);
		const row = (id: number, username: string, permission = 'read') => ({ id, user_id: id, username, permission, created_at: at });
		client.collaborators.list.mockImplementation(async () => [row(1, 'bob'), row(2, 'carol')]);
		rendered = await renderComponent(CollaboratorsPage);
		const rights = () => Array.from(shown().querySelectorAll<HTMLSelectElement>('tbody select'));
		await change(rights()[0], 'admin');
		await change(rights()[1], 'write');
		client.collaborators.list.mockImplementation(async () => [row(1, 'bob'), row(2, 'carol', 'write')]);
		await click(button(shown().querySelectorAll('tbody tr')[1], en.common.save));

		expect(client.collaborators.updatePermission).toHaveBeenCalledWith('alice', 'demo', 2, 'write');
		expect(rights().map((right) => right.value)).toEqual(['admin', 'write']);
		await click(button(shown().querySelectorAll('tbody tr')[0], en.common.save));
		expect(client.collaborators.updatePermission).toHaveBeenLastCalledWith('alice', 'demo', 1, 'admin');
	});

	it('the events ticked for a webhook, when another one is saved', async () => {
		const hook = (id: number, events: string) => ({ id, url: `https://example.test/${id}`, content_type: 'json', active: true, events });
		client.systemWebhooks.list.mockImplementation(async () => [hook(1, 'push'), hook(2, 'push')]);
		rendered = await renderComponent(ScopedWebhooks, { scope: 'system' });
		const box = (at: number, event: string) =>
			Array.from(shown().querySelectorAll('article')[at].querySelectorAll('label'))
				.find((label) => label.textContent?.trim() === event)!
				.querySelector('input')!;
		await check(box(0, 'issue.opened'), true);
		await check(box(1, 'issue.closed'), true);
		client.systemWebhooks.list.mockImplementation(async () => [hook(1, 'push'), hook(2, 'push,issue.closed')]);
		await click(button(shown().querySelectorAll('article')[1], en.settings.webhooks.save_events));

		expect(client.systemWebhooks.update).toHaveBeenCalledWith(2, { events: ['push', 'issue.closed'] });
		expect(box(0, 'issue.opened').checked).toBe(true);
		expect(box(1, 'issue.closed').checked).toBe(true);
	});
});

describe('why a list could not be read', () => {
	it('does not stand in for the notifications that are being read instead', async () => {
		setTestPage('/notifications', {});
		client.notifications.unreadCount.mockResolvedValue({ unread_count: 0 });
		client.notifications.list.mockRejectedValueOnce(new Error('the server is away'));
		rendered = await renderComponent(NotificationsPage);
		await settle();
		expect(field('.error-banner').textContent).toContain('the server is away');

		client.notifications.list.mockReturnValueOnce(deferred().promise);
		await check(field('.filter input'), true);
		await settle();
		expect(client.notifications.list).toHaveBeenCalledTimes(2);
		expect(shown().querySelector('.error-banner')).toBeNull();
		expect(shown().textContent).toContain(en.common.loading);
	});

	it('is not said any more of a pipeline that was read since', async () => {
		vi.useFakeTimers({ toFake: ['setInterval', 'clearInterval'] });
		try {
			setTestPage('/alice/demo/pipelines', repoParams);
			const pipeline = { id: 1, status: 'running', commit_sha: 'abcdef1', commit_message: 'One', ref_name: 'main', started_at: at, finished_at: null };
			client.artifacts.list.mockResolvedValue([]);
			client.pipelines.list.mockResolvedValue({ data: [pipeline], pagination: pages(1) });
			client.pipelines.get.mockResolvedValueOnce({ pipeline, stages: [] });
			client.pipelines.get.mockRejectedValueOnce(new Error('the server is away'));
			client.pipelines.get.mockResolvedValue({ pipeline, stages: [] });
			rendered = await renderComponent(PipelinesPage);
			await settle();
			await vi.advanceTimersByTimeAsync(5000);
			await settle();
			expect(field('.error-banner').textContent).toContain('the server is away');
			await vi.advanceTimersByTimeAsync(5000);
			await settle();
			expect(client.pipelines.get).toHaveBeenCalledTimes(3);
			expect(shown().querySelector('.error-banner')).toBeNull();
		} finally {
			vi.useRealTimers();
		}
	});

	it('is not said any more of the next page of logged time', async () => {
		setTestPage('/alice/demo/time_tracking', repoParams);
		client.issues.list.mockResolvedValue({ data: [{ id: 1, number: 7, title: 'Tracked', state: 'open', labels: [], created_at: at }], pagination: pages(1) });
		client.timeTracking.total.mockResolvedValue({ total_minutes: 0, total_formatted: '0m' });
		const entry = { id: 1, user_id: 1, username: 'alice', duration_minutes: 60, duration_formatted: '1h', description: 'work', created_at: at };
		client.timeTracking.list.mockResolvedValueOnce({ data: [entry], pagination: pages(3) });
		client.timeTracking.list.mockRejectedValueOnce(new Error('the server is away'));
		client.timeTracking.list.mockResolvedValue({ data: [entry], pagination: pages(3) });
		rendered = await renderComponent(TimeTrackingPage);
		await click(field('.issue-item'));
		await settle();
		await click(button(shown(), en.common.next));
		await settle();
		expect(field('.error-banner').textContent).toContain('the server is away');
		await click(button(shown(), en.common.next));
		await settle();
		expect(client.timeTracking.list).toHaveBeenCalledTimes(3);
		expect(shown().querySelector('.error-banner')).toBeNull();
	});

	it('is not said any more of the tokens of another agent', async () => {
		setTestPage('/settings/agents', {});
		const bot = (id: number) => ({ id, username: `bot-${id}`, display_name: null, is_active: true, created_at: at });
		client.bots.list.mockResolvedValue([bot(1), bot(2)]);
		client.bots.getAgentProfile.mockResolvedValue(null);
		client.bots.listTokens.mockRejectedValueOnce(new Error('the server is away'));
		client.bots.listTokens.mockResolvedValue([]);
		rendered = await renderComponent(AgentsPage);
		await settle();
		const [one, two] = Array.from(shown().querySelectorAll('.manage-tokens'));
		await click(one);
		await settle();
		expect(field('.error-banner').textContent).toContain('the server is away');
		await click(two);
		await settle();
		expect(shown().querySelector('.error-banner')).toBeNull();
	});
});
