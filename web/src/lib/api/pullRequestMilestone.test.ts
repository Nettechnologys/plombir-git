import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import PullRequestPage from '../../routes/[owner]/[repo]/pulls/[number]/+page.svelte';
import { setTestPage } from '../test/app';
import { attachments, milestones, pulls, repos, resetTestClient, reviews } from '../test/client';
import { change, element, renderComponent, settle, type RenderedComponent } from '../test/render';

// card_23c0e793c5fa: a pull request has a milestone, as an issue has. Every
// reader sees which; whoever may write to the repository chooses it.

let rendered: RenderedComponent | undefined;

function pullRequest(milestone_id: number | null) {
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
		milestone_id,
	};
}

/** What `PATCH` answers with: the row, without the name of the author. */
function row(milestone_id: number | null) {
	const { author: _author, ...rest } = pullRequest(milestone_id);
	return rest;
}

async function open(permission: 'write' | 'read', milestone_id: number | null) {
	repos.get.mockResolvedValue({ id: 1, name: 'demo', default_branch: 'main', viewer_permission: permission });
	pulls.get.mockResolvedValue(pullRequest(milestone_id));
	rendered = await renderComponent(PullRequestPage);
	await settle();
	return element<HTMLElement>(rendered.container, '.pr-milestone');
}

beforeEach(() => {
	vi.clearAllMocks();
	resetTestClient();
	setTestPage('/alice/demo/pulls/7', { owner: 'alice', repo: 'demo', number: '7' });
	attachments.list.mockResolvedValue([]);
	pulls.diff.mockResolvedValue(null);
	pulls.mergeQueue.mockResolvedValue([]);
	reviews.list.mockResolvedValue([]);
	reviews.comments.mockResolvedValue([]);
	reviews.timeline.mockResolvedValue([]);
	reviews.requestedReviewers.mockResolvedValue([]);
	milestones.list.mockResolvedValue([
		{ id: 3, title: 'v1.0', state: 'open' },
		{ id: 4, title: 'v0.9', state: 'closed' },
	]);
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
});

describe('the milestone of a pull request', () => {
	it('is chosen, changed and taken away by a writer', async () => {
		const box = await open('write', null);
		const select = element<HTMLSelectElement>(box, 'select');
		expect(select.value).toBe('');

		for (const [picked, sent] of [
			['3', 3],
			['4', 4],
			['', null],
		] as const) {
			pulls.update.mockResolvedValueOnce(row(sent));
			await change(select, picked);
			expect(pulls.update).toHaveBeenLastCalledWith('alice', 'demo', 7, { milestone_id: sent });
			expect(select.value).toBe(picked);
		}
		expect(rendered!.container.querySelector('.pr-meta')?.textContent).toContain('bob');
	});

	it('stays what it was when the change is refused', async () => {
		const box = await open('write', 3);
		const select = element<HTMLSelectElement>(box, 'select');
		expect(select.value).toBe('3');

		pulls.update.mockRejectedValueOnce(new Error('milestone not found'));
		await change(select, '4');

		expect(select.value).toBe('3');
		expect(rendered!.container.textContent).toContain('milestone not found');
	});

	it('is only named to a reader', async () => {
		const box = await open('read', 4);
		expect(box.querySelector('select')).toBeNull();
		expect(box.textContent).toContain('v0.9');
	});

	it('is said to be missing for a reader when there is none', async () => {
		const box = await open('read', null);
		expect(box.querySelector('select')).toBeNull();
		expect(box.textContent).toContain('No milestone');
		expect(milestones.list).not.toHaveBeenCalled();
	});

	it('is not shown as none when the milestones cannot be read', async () => {
		milestones.list.mockRejectedValue(new Error('HTTP 503'));
		const box = await open('write', 3);
		expect(element<HTMLSelectElement>(box, 'select').value).toBe('3');
		expect(box.textContent).toContain('The milestones could not be loaded.');
	});
});
