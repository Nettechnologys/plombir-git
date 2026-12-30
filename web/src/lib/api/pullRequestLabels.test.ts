import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import PullsPage from '../../routes/[owner]/[repo]/pulls/+page.svelte';
import PullRequestPage from '../../routes/[owner]/[repo]/pulls/[number]/+page.svelte';
import { fetchUser, logout } from '../stores/auth.svelte';
import { navigation, setTestPage } from '../test/app';
import {
	attachments,
	auth,
	connectNotificationWebSocket,
	labels,
	milestones,
	pulls,
	repos,
	resetTestClient,
	reviews,
} from '../test/client';
import {
	button,
	change,
	check,
	click,
	element,
	input,
	renderComponent,
	settle,
	type RenderedComponent,
} from '../test/render';

// card_0c40fd9712de: pull request labels on the detail page and PR list page.

const repoLabels = [
	{ id: 1, name: 'bug', color: '#d73a4a', description: 'Defect' },
	{ id: 2, name: 'urgent', color: '#e99695', description: null },
];

let rendered: RenderedComponent | undefined;

function pullRequest(prLabels: string[]) {
	return {
		id: 17,
		number: 7,
		title: 'Ship it',
		body: '',
		state: 'open',
		is_draft: false,
		author: 'bob',
		created_at: '2026-10-01T00:00:00Z',
		head_branch: 'feature',
		base_branch: 'main',
		head_repo_id: null,
		head_sha: 'head',
		ci_approved_sha: null,
		auto_merge_enabled: false,
		auto_merge_strategy: 'merge',
		milestone_id: null,
		labels: prLabels,
	};
}

beforeEach(async () => {
	vi.clearAllMocks();
	resetTestClient();
	navigation.goto.mockClear();
	connectNotificationWebSocket.mockReturnValue({ disconnect: vi.fn() });
	auth.me.mockResolvedValue({
		id: 1,
		username: 'alice',
		email: 'alice@example.com',
		is_admin: false,
		display_name: 'Alice',
	});
	attachments.list.mockResolvedValue([]);
	labels.list.mockResolvedValue(repoLabels);
	milestones.list.mockResolvedValue([]);
	pulls.diff.mockResolvedValue(null);
	pulls.mergeQueue.mockResolvedValue([]);
	reviews.list.mockResolvedValue([]);
	reviews.comments.mockResolvedValue([]);
	reviews.timeline.mockResolvedValue([]);
	reviews.requestedReviewers.mockResolvedValue([]);
	repos.branches.mockResolvedValue([
		{ name: 'main', is_default: true },
		{ name: 'feature', is_default: false },
	]);
	repos.forks.mockResolvedValue({ data: [], pagination: { total_pages: 1 } });
	repos.starred.mockResolvedValue({ starred: false });
	repos.watchStatus.mockResolvedValue({ watch_state: 'not_watching' });
	await fetchUser();
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
	await logout();
});

describe('pull request labels on the detail page', () => {
	async function openDetail(permission: 'write' | 'read', initialLabels: string[]) {
		setTestPage('/alice/demo/pulls/7', { owner: 'alice', repo: 'demo', number: '7' });
		repos.get.mockResolvedValue({
			id: 1,
			name: 'demo',
			default_branch: 'main',
			viewer_permission: permission,
		});
		pulls.get.mockResolvedValue(pullRequest(initialLabels));
		rendered = await renderComponent(PullRequestPage);
		await settle();
		return element<HTMLElement>(rendered.container, '.pr-labels');
	}

	it('lets a writer edit, replace, and clear labels with keyboard-friendly controls', async () => {
		const box = await openDetail('write', ['bug']);
		expect(box.textContent).toContain('bug');

		await click(button(box, 'Edit'));
		const checkboxes = Array.from(box.querySelectorAll<HTMLInputElement>('input[type="checkbox"]'));
		expect(checkboxes.map((cb) => cb.checked)).toEqual([true, false]);

		// Add `urgent` and save.
		pulls.update.mockResolvedValueOnce(pullRequest(['bug', 'urgent']));
		await check(checkboxes[1], true);
		await click(button(box, 'Save'));
		expect(pulls.update).toHaveBeenLastCalledWith('alice', 'demo', 7, {
			labels: ['bug', 'urgent'],
		});
		expect(box.textContent).toContain('bug');
		expect(box.textContent).toContain('urgent');

		// Clear all labels -> sends empty list.
		await click(button(box, 'Edit'));
		const editBoxes = Array.from(box.querySelectorAll<HTMLInputElement>('input[type="checkbox"]'));
		pulls.update.mockResolvedValueOnce(pullRequest([]));
		await check(editBoxes[0], false);
		await check(editBoxes[1], false);
		await click(button(box, 'Save'));
		expect(pulls.update).toHaveBeenLastCalledWith('alice', 'demo', 7, { labels: [] });
		expect(box.textContent).toContain('No labels');
	});

	it('closes the picker on Escape without sending a request', async () => {
		const box = await openDetail('write', ['bug']);
		await click(button(box, 'Edit'));
		expect(box.querySelector('.pr-labels-picker')).not.toBeNull();

		window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }));
		await settle();

		expect(box.querySelector('.pr-labels-picker')).toBeNull();
		expect(pulls.update).not.toHaveBeenCalled();
	});

	it('shows the error and keeps previous labels when update is refused', async () => {
		const box = await openDetail('write', ['bug']);
		await click(button(box, 'Edit'));
		const checkboxes = Array.from(box.querySelectorAll<HTMLInputElement>('input[type="checkbox"]'));
		await check(checkboxes[1], true);

		pulls.update.mockRejectedValueOnce(new Error('label not found'));
		await click(button(box, 'Save'));

		expect(rendered!.container.textContent).toContain('label not found');
		expect(box.querySelector('.pr-labels-picker')).not.toBeNull();
		await click(button(box, 'Cancel'));
		expect(box.textContent).toContain('bug');
		expect(box.textContent).not.toContain('urgent');
	});

	it('renders labels read-only for readers with no edit button', async () => {
		const box = await openDetail('read', ['bug']);
		expect(box.textContent).toContain('bug');
		expect(box.querySelector('.btn-edit-labels')).toBeNull();
	});
});

describe('pull request labels on the list page', () => {
	function paged(items: ReturnType<typeof pullRequest>[]) {
		return {
			data: items,
			pagination: {
				page: 1,
				per_page: 20,
				total: items.length,
				total_pages: 1,
				has_next: false,
				has_prev: false,
			},
		};
	}

	async function openList(permission: 'write' | 'read', path = '/alice/demo/pulls') {
		setTestPage(path, { owner: 'alice', repo: 'demo' });
		repos.get.mockResolvedValue({
			id: 1,
			name: 'demo',
			default_branch: 'main',
			viewer_permission: permission,
		});
		pulls.list.mockResolvedValue(paged([pullRequest(['bug'])]));
		rendered = await renderComponent(PullsPage);
		await settle();
	}

	it('displays label chips and filters by ?label= while preserving state tabs', async () => {
		await openList('write');
		expect(rendered!.container.querySelector('.label-chip')?.textContent).toContain('bug');

		const filterSelect = element<HTMLSelectElement>(rendered!.container, '.label-filter-select');
		await change(filterSelect, 'bug');

		expect(pulls.list).toHaveBeenLastCalledWith(
			'alice',
			'demo',
			'open',
			1,
			undefined,
			undefined,
			['bug'],
		);
		expect(rendered!.container.textContent).toContain('Label: bug');

		// Switching to Closed preserves the active label filter.
		await click(button(rendered!.container, 'Closed'));
		expect(pulls.list).toHaveBeenLastCalledWith(
			'alice',
			'demo',
			'closed',
			1,
			undefined,
			undefined,
			['bug'],
		);

		// Clearing link drops `label` while keeping `state=closed`.
		const clearLink = element<HTMLAnchorElement>(rendered!.container, '.label-filter-banner a');
		expect(clearLink.getAttribute('href')).toBe('/alice/demo/pulls?state=closed');
	});

	it('lets a writer attach labels when creating a pull request and hides the picker from readers', async () => {
		await openList('write');
		await click(button(rendered!.container, 'New Pull Request'));
		const selects = rendered!.container.querySelectorAll<HTMLSelectElement>('.branch-row select');
		await change(selects[0], 'feature');
		const titleInput = element<HTMLInputElement>(
			rendered!.container,
			'.create-form input[type="text"]',
		);
		await input(titleInput, 'Fix crash');
		const labelBoxes = Array.from(
			rendered!.container.querySelectorAll<HTMLInputElement>(
				'.create-labels-picker input[type="checkbox"]',
			),
		);
		expect(labelBoxes.length).toBe(2);
		await check(labelBoxes[0], true);

		pulls.create.mockResolvedValueOnce(pullRequest(['bug']));
		const form = element<HTMLFormElement>(rendered!.container, '.create-form form');
		form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));
		await settle();
		expect(pulls.create).toHaveBeenCalledWith(
			'alice',
			'demo',
			expect.objectContaining({
				title: 'Fix crash',
				head_branch: 'feature',
				base_branch: 'main',
				labels: ['bug'],
			}),
		);

		// Readers do not see the label picker in the create form.
		await rendered!.destroy();
		rendered = undefined;
		await openList('read');
		await click(button(rendered!.container, 'New Pull Request'));
		expect(rendered!.container.querySelector('.create-labels-picker')).toBeNull();
	});
});
