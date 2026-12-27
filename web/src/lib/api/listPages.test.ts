import type { Component } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import BoardsPage from '../../routes/[owner]/[repo]/boards/+page.svelte';
import IssuesPage from '../../routes/[owner]/[repo]/issues/+page.svelte';
import PipelinesPage from '../../routes/[owner]/[repo]/pipelines/+page.svelte';
import PullsPage from '../../routes/[owner]/[repo]/pulls/+page.svelte';
import TimeTrackingPage from '../../routes/[owner]/[repo]/time_tracking/+page.svelte';
import OwnerPage from '../../routes/[owner]/+page.svelte';
import DashboardPage from '../../routes/dashboard/+page.svelte';
import NotificationsPage from '../../routes/notifications/+page.svelte';
import OrganizationPage from '../../routes/orgs/[name]/+page.svelte';
import { fetchUser, logout } from '../stores/auth.svelte';
import { navigation, pageState, setTestPage } from '../test/app';
import {
	artifacts,
	auth,
	boards,
	connectNotificationWebSocket,
	issues,
	notifications,
	orgs,
	pipelines,
	pulls,
	repos,
	resetTestClient,
	timeTracking,
} from '../test/client';
import {
	button,
	check,
	click,
	element,
	input,
	renderComponent,
	settle,
	type RenderedComponent,
} from '../test/render';

// card_cab33d49859e: these lists asked for the first page and showed nothing of
// there being more, so a row past it could not be reached at all.

const timestamp = '2026-12-26T00:00:00Z';
const repoParams = { owner: 'alice', repo: 'demo' };

const row = (id: number, name: string) => ({
	id,
	number: id,
	name,
	title: name,
	run_name: name,
	status: 'success',
	state: 'open',
	event_type: 'issue',
	body: '',
	is_read: false,
	labels: [],
	created_at: timestamp,
	updated_at: timestamp,
});

/** Three pages of one row each; the page is the argument at `position`. */
const pages = (position: number, total = 3) =>
	(...args: unknown[]) => {
		const page = (args[position] as number | undefined) ?? 1;
		return Promise.resolve({
			data: page <= total ? [row(page, `row-${page}`)] : [],
			pagination: {
				page,
				per_page: 1,
				total,
				total_pages: total,
				has_next: page < total,
				has_prev: page > 1,
			},
		});
	};

type List = {
	name: string;
	component: Component<any>;
	path: string;
	params: Record<string, string>;
	list: ReturnType<typeof vi.fn>;
	/** Where the call of `list` has the number of the page. */
	position: number;
};

const lists: List[] = [
	{ name: 'issues', component: IssuesPage, path: '/alice/demo/issues', params: repoParams, list: issues.list, position: 3 },
	{ name: 'pull requests', component: PullsPage, path: '/alice/demo/pulls', params: repoParams, list: pulls.list, position: 3 },
	{ name: 'pipelines', component: PipelinesPage, path: '/alice/demo/pipelines', params: repoParams, list: pipelines.list, position: 2 },
	{ name: 'issues to log time on', component: TimeTrackingPage, path: '/alice/demo/time_tracking', params: repoParams, list: issues.list, position: 3 },
	{ name: 'repositories of an owner', component: OwnerPage, path: '/alice', params: { owner: 'alice' }, list: repos.list, position: 1 },
	{ name: 'your repositories', component: DashboardPage, path: '/dashboard', params: {}, list: repos.list, position: 1 },
	{ name: 'repositories of an organization', component: OrganizationPage, path: '/orgs/acme', params: { name: 'acme' }, list: repos.list, position: 1 },
	{ name: 'notifications', component: NotificationsPage, path: '/notifications', params: {}, list: notifications.list, position: 2 },
];

let rendered: RenderedComponent | undefined;

beforeEach(async () => {
	resetTestClient();
	navigation.goto.mockClear();
	auth.me.mockResolvedValue({ id: 1, username: 'alice', email: 'alice@example.com', is_admin: false, display_name: 'Alice' });
	connectNotificationWebSocket.mockReturnValue({ disconnect: vi.fn() });
	repos.get.mockResolvedValue({ owner_id: 1, default_branch: 'main', viewer_permission: 'write' });
	repos.branches.mockResolvedValue([{ name: 'main', is_default: true }]);
	repos.starred.mockResolvedValue({ starred: false });
	repos.watchStatus.mockResolvedValue({ watch_state: 'not_watching' });
	repos.collaborations?.mockResolvedValue({ data: [], pagination: { total: 0 } });
	issues.templates.mockResolvedValue([]);
	issues.templateConfig.mockResolvedValue({ blank_issues_enabled: true, contact_links: [] });
	pipelines.get.mockImplementation((_owner: string, _repo: string, id: number) =>
		Promise.resolve({ pipeline: { ...row(id, `row-${id}`), commit_sha: 'abcdef0123456789', ref_name: 'main' }, stages: [] }));
	for (const kind of ['gitignores', 'licenses', 'readmes', 'labels']) repos.templates[kind].mockResolvedValue({ data: [] });
	artifacts.list.mockResolvedValue([]);
	pipelines.workflowDispatchSchema.mockResolvedValue({ inputs: [] });
	timeTracking.list.mockResolvedValue({ data: [], pagination: { total_pages: 1 } });
	timeTracking.total.mockResolvedValue({ total_minutes: 0, total_formatted: '0m' });
	notifications.unreadCount.mockResolvedValue({ unread_count: 3 });
	orgs.get.mockResolvedValue({ id: 1, name: 'acme', display_name: 'Acme', visibility: 'public', owner_id: 1, created_at: timestamp });
	orgs.list.mockResolvedValue([]);
	orgs.listMembers.mockResolvedValue([]);
	orgs.listTeams.mockResolvedValue([]);
	await fetchUser();
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
	await logout();
});

const text = () => rendered!.container.textContent ?? '';
const link = (rel: string) =>
	rendered!.container.querySelector(`nav.pagination a[rel="${rel}"]`)?.getAttribute('href') ?? null;

/** What a click on a link does in the app. */
async function follow(rel: string): Promise<void> {
	await navigation.goto(link(rel)!);
	await settle();
}

describe('the pages of a list', () => {
	it.each(lists)('reaches a row of the second page: $name', async ({ component, path, params, list, position }) => {
		list.mockImplementation(pages(position));
		setTestPage(path, params);
		rendered = await renderComponent(component);
		expect(text()).toContain('row-1');
		expect(link('prev')).toBeNull();

		await follow('next');

		expect(pageState.url.pathname + pageState.url.search).toBe(`${path}?page=2`);
		expect(text()).toContain('row-2');
		expect(link('prev')).toBe(path);
		expect(link('next')).toBe(`${path}?page=3`);
	});

	it.each(lists)('opens on the page the address names: $name', async ({ component, path, params, list, position }) => {
		list.mockImplementation(pages(position));
		setTestPage(`${path}?page=2`, params);
		rendered = await renderComponent(component);

		expect(text()).toContain('row-2');
		expect(list).toHaveBeenCalledOnce();
	});

	it.each(lists)('leaves a page that is gone for the last one: $name', async ({ component, path, params, list, position }) => {
		list.mockImplementation(pages(position, 2));
		setTestPage(`${path}?page=9`, params);
		rendered = await renderComponent(component);

		expect(pageState.url.search).toBe('?page=2');
		expect(text()).toContain('row-2');
	});

	it.each(lists)('says no page number over the rows of another page when the next one fails: $name', async ({ component, path, params, list, position }) => {
		list.mockImplementation(pages(position));
		setTestPage(path, params);
		rendered = await renderComponent(component);
		list.mockRejectedValue(new Error('the list is out of reach'));

		await follow('next');

		expect(text()).toContain('the list is out of reach');
		expect(rendered.container.querySelector('nav.pagination')).toBeNull();
	});

	it.each(lists.slice(0, 2))('goes back to the first page with another filter: $name', async ({ component, path, params, list, position }) => {
		list.mockImplementation(pages(position));
		setTestPage(`${path}?page=2`, params);
		rendered = await renderComponent(component);

		await click(rendered.container.querySelectorAll('.filter-btn')[1]);

		expect(pageState.url.search).toBe('?state=closed');
		expect(list).toHaveBeenLastCalledWith('alice', 'demo', 'closed', 1);
		expect(link('next')).toBe(`${path}?state=closed&page=2`);
	});

	it('keeps the unread filter of the notifications on the next page', async () => {
		notifications.list.mockImplementation(pages(2));
		setTestPage('/notifications?page=2', {});
		rendered = await renderComponent(NotificationsPage);

		await check(element(rendered.container, 'input[type="checkbox"]'), true);
		expect(pageState.url.search).toBe('?unread=1');
		await follow('next');

		expect(pageState.url.search).toBe('?unread=1&page=2');
		expect(notifications.list).toHaveBeenLastCalledWith(1, true, 2);
	});

	it('leaves the open pipeline open while its list turns the page', async () => {
		pipelines.list.mockImplementation(pages(2));
		setTestPage('/alice/demo/pipelines', repoParams);
		rendered = await renderComponent(PipelinesPage);

		await follow('next');

		expect(element(rendered.container, '.pipeline-detail').textContent).toContain('#1');
		expect(pipelines.get).toHaveBeenCalledOnce();
	});

	it('keeps the pipeline a link names when the page of the link is gone', async () => {
		pipelines.list.mockImplementation(pages(2, 2));
		setTestPage('/alice/demo/pipelines?page=9&pipeline=42', repoParams);
		rendered = await renderComponent(PipelinesPage);

		expect(pageState.url.searchParams.get('page')).toBe('2');
		expect(pipelines.get).toHaveBeenCalledOnce();
		expect(pipelines.get).toHaveBeenCalledWith('alice', 'demo', 42);
		expect(link('prev')).toBe('/alice/demo/pipelines?pipeline=42');
	});

	it('says that the pipelines did not come, whatever else of the page did', async () => {
		pipelines.list.mockRejectedValue(new Error('the list is out of reach'));
		setTestPage('/alice/demo/pipelines', repoParams);
		let branchesCome!: (value: unknown) => void;
		repos.branches.mockReturnValue(new Promise((resolve) => { branchesCome = resolve; }));
		rendered = await renderComponent(PipelinesPage);
		expect(text()).toContain('the list is out of reach');

		branchesCome([{ name: 'main', is_default: true }]);
		await settle();

		expect(pipelines.workflowDispatchSchema).toHaveBeenCalled();
		expect(text()).toContain('the list is out of reach');
	});

	it('starts the repositories of an organization over after a new one', async () => {
		repos.list.mockImplementation(pages(1));
		repos.create.mockResolvedValue({ id: 9, name: 'fresh' });
		orgs.get.mockResolvedValue({ id: 1, name: 'acme', display_name: 'Acme', visibility: 'public', owner_id: 1, created_at: timestamp, viewer_can_create_repositories: true });
		setTestPage('/orgs/acme?page=2', { name: 'acme' });
		rendered = await renderComponent(OrganizationPage);

		await input(element(rendered.container, '.repositories-section .create-form input[type="text"]'), 'fresh');
		await click(element(rendered.container, '.repositories-section .create-form button'));

		expect(repos.create).toHaveBeenCalledOnce();
		expect(pageState.url.search).toBe('');
		expect(text()).toContain('row-1');
	});

	it('counts every repository of an organization, not the ones on the page', async () => {
		repos.list.mockImplementation(pages(1));
		setTestPage('/orgs/acme', { name: 'acme' });
		rendered = await renderComponent(OrganizationPage);

		expect(text()).toContain('Repositories (3)');
	});

	it('offers a card the issues past the first hundred', async () => {
		const board = { id: 1, name: 'Board', description: null };
		boards.list.mockResolvedValue([board]);
		boards.get.mockResolvedValue({
			board,
			columns: [{
				column: { id: 2, board_id: 1, name: 'Todo', position: 0 },
				cards: [{ id: 3, column_id: 2, issue_id: null, note: 'A card', position: 0, issue: null }],
			}],
		});
		issues.list.mockImplementation(pages(3, 2));
		setTestPage('/alice/demo/boards', repoParams);
		rendered = await renderComponent(BoardsPage);
		await click(element(rendered.container, '.card-actions button[title="Edit"]'));
		const options = () => element(document.body, '#board-card-edit-title').parentElement!.querySelector('select')!.textContent;
		expect(options()).toContain('row-1');

		await click(button(document.body, 'Load more issues'));

		expect(issues.list).toHaveBeenLastCalledWith('alice', 'demo', undefined, 2, 100);
		expect(options()).toContain('row-1');
		expect(options()).toContain('row-2');
		expect(() => button(document.body, 'Load more issues')).toThrow();
	});
});
