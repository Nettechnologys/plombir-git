import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// card_499ba4060d86: a merge that the server was interrupted in ends by itself,
// except where nobody can tell what became of it. Then a person decides, and the
// page has to say so and offer the two answers.
vi.mock('#lib/stores/auth.svelte', async (importOriginal) => ({
	...(await importOriginal<typeof import('#lib/stores/auth.svelte')>()),
	isLoggedIn: () => true,
	getUser: () => ({ id: 1, username: 'alice', email: '', is_admin: false, display_name: null }),
}));

import PullRequestPage from '../../routes/[owner]/[repo]/pulls/[number]/+page.svelte';
import en from '../i18n/translations/en.json';
import ru from '../i18n/translations/ru.json';
import zhCN from '../i18n/translations/zh-CN.json';
import { setTestPage } from '../test/app';
import { attachments, pulls, repos, resetTestClient, reviews } from '../test/client';
import { click, element, renderComponent, settle, type RenderedComponent } from '../test/render';

let rendered: RenderedComponent | undefined;

function pullRequest(overrides: Record<string, unknown> = {}) {
	return {
		id: 17,
		number: 7,
		title: 'Change a line',
		body: '',
		state: 'merging',
		is_draft: false,
		author: 'bob',
		created_at: '2026-12-26T10:00:00Z',
		head_branch: 'feature',
		base_branch: 'main',
		head_repo_id: null,
		head_sha: 'head',
		ci_approved_sha: null,
		auto_merge_enabled: false,
		auto_merge_strategy: null,
		...overrides,
	};
}

async function open(overrides: Record<string, unknown>, permission = 'write') {
	repos.get.mockResolvedValue({ default_branch: 'main', viewer_permission: permission });
	pulls.get.mockResolvedValue(pullRequest(overrides));
	rendered = await renderComponent(PullRequestPage);
	await settle();
	return element(rendered.container, '.merge-unfinished');
}

beforeEach(() => {
	vi.clearAllMocks();
	resetTestClient();
	setTestPage('/alice/demo/pulls/7', { owner: 'alice', repo: 'demo', number: '7' });
	pulls.diff.mockResolvedValue({ head_sha: 'head', files_changed: [], stats: {} });
	pulls.mergeQueue.mockResolvedValue([]);
	repos.starred.mockResolvedValue({ starred: false });
	repos.watchStatus.mockResolvedValue({ watch_state: 'not_watching' });
	attachments.list.mockResolvedValue([]);
	reviews.list.mockResolvedValue([]);
	reviews.comments.mockResolvedValue([]);
	reviews.timeline.mockResolvedValue([]);
	reviews.requestedReviewers.mockResolvedValue([]);
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
});

describe('a pull request that is being merged', () => {
	it('is left to the server while it can end by itself', async () => {
		const box = await open({});
		expect(box.textContent).toContain(en.pulls.unfinished.under_way);
		expect(box.querySelector('button')).toBeNull();
		expect(element(rendered!.container, '.state-badge').textContent).toContain(en.pulls.state.merging);
	});

	it.each([
		['.merge-reopen', 'open'],
		['.merge-close', 'closed'],
	])('is decided by a writer when nobody can tell: %s', async (selector, state) => {
		const box = await open({ merge_undecided: true });
		expect(box.textContent).toContain(en.pulls.unfinished.undecided);
		pulls.get.mockResolvedValue(pullRequest({ state }));
		await click(element(box, selector));
		await settle();

		expect(pulls.update).toHaveBeenCalledExactlyOnceWith('alice', 'demo', 7, { state });
		expect(rendered!.container.querySelector('.merge-unfinished')).toBeNull();
	});

	it('is explained to a reader, who cannot decide', async () => {
		const box = await open({ merge_undecided: true }, 'read');
		expect(box.textContent).toContain(en.pulls.unfinished.undecided);
		expect(box.querySelector('button')).toBeNull();
	});

	it('is shown anew when it turns out to have been merged after all', async () => {
		const box = await open({ merge_undecided: true });
		pulls.update.mockRejectedValue(new Error('this pull request was merged already'));
		pulls.get.mockResolvedValue(pullRequest({ state: 'merged' }));
		await click(element(box, '.merge-reopen'));
		await settle();

		expect(rendered!.container.querySelector('.merge-unfinished')).toBeNull();
		expect(element(rendered!.container, '.error-banner').textContent).toContain('was merged already');
	});

	it('has its texts in all catalogs', () => {
		for (const catalog of [en, ru, zhCN]) {
			expect(Object.keys(catalog.pulls.unfinished)).toEqual(Object.keys(en.pulls.unfinished));
			expect(catalog.pulls.state).toHaveProperty('merging');
		}
	});
});
