import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import IssuesPage from '../../routes/[owner]/[repo]/issues/+page.svelte';
import MilestonesPage from '../../routes/[owner]/[repo]/milestones/+page.svelte';
import PullsPage from '../../routes/[owner]/[repo]/pulls/+page.svelte';
import { navigation, pageState, setTestPage } from '../test/app';
import { issues, labels, milestones, pulls, repos, resetTestClient } from '../test/client';
import { click, renderComponent, type RenderedComponent } from '../test/render';

let rendered: RenderedComponent | undefined;
const timestamp = '2026-12-28T00:00:00Z';

beforeEach(() => {
	resetTestClient();
	navigation.goto.mockClear();
	repos.get.mockResolvedValue({ owner_id: 1, default_branch: 'main', viewer_permission: 'read' });
	repos.branches.mockResolvedValue([{ name: 'main', is_default: true }]);
	repos.forks.mockResolvedValue({ data: [], pagination: { total_pages: 1 } });
	repos.starred.mockResolvedValue({ starred: false });
	repos.watchStatus.mockResolvedValue({ watch_state: 'not_watching' });
	labels.list.mockResolvedValue([]);
	issues.list.mockResolvedValue({ data: [], pagination: { page: 1, per_page: 20, total: 0, total_pages: 1 } });
	pulls.list.mockResolvedValue({ data: [], pagination: { page: 1, per_page: 20, total: 0, total_pages: 1 } });
	milestones.get.mockResolvedValue({
		id: 7,
		repo_id: 1,
		title: 'v1.0',
		description: null,
		state: 'open',
		due_date: null,
		open_issues: 3,
		closed_issues: 1,
		created_at: timestamp,
		updated_at: timestamp,
	});
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
});

describe('milestone counters and filtered links', () => {
	it('shows combined open/closed counts, completion progress, and filtered links on the milestones page', async () => {
		milestones.list.mockResolvedValue([
			{
				id: 7,
				repo_id: 1,
				title: 'v1.0',
				description: null,
				state: 'open',
				due_date: null,
				open_issues: 1,
				closed_issues: 3,
				created_at: timestamp,
				updated_at: timestamp,
			},
		]);
		setTestPage('/alice/demo/milestones', { owner: 'alice', repo: 'demo' });
		rendered = await renderComponent(MilestonesPage);

		const text = rendered.container.textContent ?? '';
		expect(text).toContain('75% complete');
		expect(text).toContain('1 open');
		expect(text).toContain('3 closed');

		const hrefs = Array.from(rendered.container.querySelectorAll('.milestone a')).map((a) =>
			a.getAttribute('href'),
		);
		expect(hrefs).toContain('/alice/demo/issues?milestone_id=7');
		expect(hrefs).toContain('/alice/demo/pulls?milestone_id=7');

		const progressbar = rendered.container.querySelector('[role="progressbar"]');
		expect(progressbar?.getAttribute('aria-label')).toBe('v1.0: 75% complete');
		const filterLinks = Array.from(rendered.container.querySelectorAll('a.milestone-filter-link'));
		expect(filterLinks.map((a) => a.getAttribute('aria-label'))).toEqual([
			'Issues for v1.0',
			'Pull requests for v1.0',
		]);
	});

	it('forwards milestone_id on the issues page and keeps it across state tabs and pagination', async () => {
		issues.list.mockResolvedValue({
			data: [{ id: 1, number: 1, title: 'in v1', state: 'open', labels: [], created_at: timestamp }],
			pagination: { page: 1, per_page: 1, total: 2, total_pages: 2 },
		});
		setTestPage('/alice/demo/issues?milestone_id=7', { owner: 'alice', repo: 'demo' });
		rendered = await renderComponent(IssuesPage);

		expect(issues.list).toHaveBeenCalledWith('alice', 'demo', 'open', 1, undefined, undefined, 7);
		expect(rendered.container.textContent).toContain('Milestone: v1.0');
		expect(
			rendered.container.querySelector('nav.pagination a[rel="next"]')?.getAttribute('href'),
		).toBe('/alice/demo/issues?milestone_id=7&page=2');

		await click(rendered.container.querySelectorAll('.filter-btn')[1]);
		expect(pageState.url.search).toBe('?state=closed&milestone_id=7');
		expect(issues.list).toHaveBeenLastCalledWith('alice', 'demo', 'closed', 1, undefined, undefined, 7);
	});

	it('forwards milestone_id on the pull requests page and keeps it across state tabs and pagination', async () => {
		pulls.list.mockResolvedValue({
			data: [{ id: 2, number: 2, title: 'pr in v1', state: 'open', head_branch: 'feat', base_branch: 'main', created_at: timestamp }],
			pagination: { page: 1, per_page: 1, total: 2, total_pages: 2 },
		});
		setTestPage('/alice/demo/pulls?milestone_id=7', { owner: 'alice', repo: 'demo' });
		rendered = await renderComponent(PullsPage);

		expect(pulls.list).toHaveBeenCalledWith('alice', 'demo', 'open', 1, undefined, 7);
		expect(rendered.container.textContent).toContain('Milestone: v1.0');
		expect(
			rendered.container.querySelector('nav.pagination a[rel="next"]')?.getAttribute('href'),
		).toBe('/alice/demo/pulls?milestone_id=7&page=2');

		await click(rendered.container.querySelectorAll('.filter-btn')[1]);
		expect(pageState.url.search).toBe('?state=closed&milestone_id=7');
		expect(pulls.list).toHaveBeenLastCalledWith('alice', 'demo', 'closed', 1, undefined, 7);
	});
});
