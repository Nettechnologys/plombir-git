import { afterEach, beforeEach, expect, it } from 'vitest';

import PullRequestPage from '../../routes/[owner]/[repo]/pulls/[number]/+page.svelte';
import { setTestPage } from '../test/app';
import {
	attachments as routeAttachments,
	pulls as routePulls,
	reviews as routeReviews,
	resetTestClient,
} from '../test/client';
import { renderComponent, type RenderedComponent } from '../test/render';

let rendered: RenderedComponent | undefined;

const WHY = '.plombir-git-ci.yml is not started by merge_group: its `on:` names only push';

function queued(no_pipeline?: string) {
	return {
		id: 1,
		position: 1,
		pr_id: 17,
		pr_number: 7,
		title: 'Queued',
		strategy: 'merge',
		status: 'queued' as const,
		enqueued_by_id: 1,
		created_at: '2026-09-01T10:00:00Z',
		...(no_pipeline === undefined ? {} : { no_pipeline }),
	};
}

beforeEach(() => {
	resetTestClient();
	setTestPage('/alice/demo/pulls/7', { owner: 'alice', repo: 'demo', number: '7' });
	routePulls.get.mockResolvedValue({
		id: 17,
		number: 7,
		title: 'Queued',
		body: '',
		state: 'open',
		is_draft: false,
		author: 'contributor',
		created_at: '2026-09-01T10:00:00Z',
		head_branch: 'feature',
		base_branch: 'main',
		head_repo_id: null,
		head_sha: 'head-sha',
		ci_approved_sha: null,
		auto_merge_enabled: false,
		auto_merge_strategy: 'merge',
	});
	routePulls.diff.mockResolvedValue({
		base_branch: 'main',
		head_branch: 'feature',
		files_changed: [],
		stats: { total_additions: 0, total_deletions: 0, files_changed: 0 },
	});
	routeAttachments.list.mockResolvedValue([]);
	routeReviews.list.mockResolvedValue([]);
	routeReviews.comments.mockResolvedValue([]);
	routeReviews.timeline.mockResolvedValue([]);
	routeReviews.requestedReviewers.mockResolvedValue([]);
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
});

// card_d14d47db1b34: a CI file that names its events may leave the merge queue out,
// and the merge then goes by the checks of the pull request alone.
it('says why nothing checks the merge of a queued pull request', async () => {
	routePulls.mergeQueue.mockResolvedValue([queued(WHY)]);
	rendered = await renderComponent(PullRequestPage);
	const note = rendered.container.querySelector('.queue-unchecked');
	expect(note?.textContent).toBe(`No pipeline checks the merged result: ${WHY}`);
});

it('says nothing of it when a pipeline does', async () => {
	routePulls.mergeQueue.mockResolvedValue([queued()]);
	rendered = await renderComponent(PullRequestPage);
	expect(rendered.container.textContent).toContain('Position 1 in the merge queue');
	expect(rendered.container.querySelector('.queue-unchecked')).toBeNull();
});
