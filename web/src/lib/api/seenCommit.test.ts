import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// card_c9e98b4c8bf4, card_c16a1fbbb39b: what a person approves, merges or
// comments on is the commit the page showed them. The calls go through the REAL
// client over this transport, so each assertion reads the request as it leaves
// the browser.
const base = vi.hoisted(() => ({
	downloadApiFile: vi.fn(),
	getToken: vi.fn(() => 'test-token'),
	request: vi.fn(),
	qs: vi.fn(() => ''),
	withApiBase: vi.fn((path: string) => `/api/v1${path}`),
}));

vi.mock('./_base.svelte', () => base);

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
import {
	attachments as routeAttachments,
	pulls as routePulls,
	repos as routeRepos,
	resetTestClient,
	reviews as routeReviews,
} from '../test/client';
import { check, click, element, input, renderComponent, settle, type RenderedComponent } from '../test/render';
import { ApiError } from './error';
import { pulls, reviews } from './pulls';

const PULL = '/repos/alice/demo/pulls/7';

let rendered: RenderedComponent | undefined;

function pullRequest(head: string) {
	return {
		id: 17,
		number: 7,
		title: 'Change a line',
		body: '',
		state: 'open',
		is_draft: false,
		author: 'contributor',
		created_at: '2026-12-26T10:00:00Z',
		head_branch: 'feature',
		base_branch: 'main',
		head_repo_id: 91,
		head_sha: head,
		ci_approved_sha: null,
		auto_merge_enabled: false,
		auto_merge_strategy: 'merge',
	};
}

function diff(head: string) {
	return {
		base_branch: 'main',
		head_branch: 'feature',
		head_sha: head,
		files_changed: [
			{
				path: 'a.txt',
				status: 'modified',
				additions: 1,
				deletions: 0,
				lines: [{ kind: 'addition', old_line: null, new_line: 1, content: 'one' }],
			},
		],
		stats: { total_additions: 1, total_deletions: 0, files_changed: 1 },
	};
}

function button(text: string): HTMLButtonElement {
	const found = Array.from(rendered!.container.querySelectorAll('button')).find((candidate) =>
		candidate.textContent?.trim().startsWith(text),
	);
	if (!found) throw new Error(`no button "${text}"`);
	return found;
}

function sent(path: string): Record<string, unknown> {
	const call = base.request.mock.calls.find(([url, init]) => url === `${PULL}${path}` && init?.body);
	if (!call) throw new Error(`nothing was sent to ${path}`);
	return JSON.parse(call[1].body);
}

async function submitReview(verdict: string) {
	await click(button(en.pulls.tabs.reviews));
	await check(element(rendered!.container, `input[name="verdict"][value="${verdict}"]`), true);
	await input(element<HTMLTextAreaElement>(rendered!.container, '.review-form textarea'), 'Read it');
	await click(button(en.pulls.review.submit));
}

beforeEach(() => {
	vi.clearAllMocks();
	resetTestClient();
	base.request.mockReset();
	base.request.mockResolvedValue({});
	setTestPage('/alice/demo/pulls/7', { owner: 'alice', repo: 'demo', number: '7' });
	routeRepos.get.mockResolvedValue({ default_branch: 'main', viewer_permission: 'write' });
	routeRepos.starred.mockResolvedValue({ starred: false });
	routeRepos.watchStatus.mockResolvedValue({ watch_state: 'not_watching' });
	// A push landed between the two answers the page is made of.
	routePulls.get.mockResolvedValue(pullRequest('pushed-since'));
	routePulls.diff.mockResolvedValue(diff('shown'));
	routePulls.mergeQueue.mockResolvedValue([]);
	routePulls.merge.mockImplementation(pulls.merge);
	routePulls.enableAutoMerge.mockImplementation(pulls.enableAutoMerge);
	routePulls.enqueueMerge.mockImplementation(pulls.enqueueMerge);
	routePulls.approveCi.mockImplementation(pulls.approveCi);
	routeAttachments.list.mockResolvedValue([]);
	routeReviews.list.mockResolvedValue([]);
	routeReviews.comments.mockResolvedValue([]);
	routeReviews.timeline.mockResolvedValue([]);
	routeReviews.requestedReviewers.mockResolvedValue([]);
	routeReviews.submit.mockImplementation(reviews.submit);
	routeReviews.addComment.mockImplementation(reviews.addComment);
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
	document.body.innerHTML = '';
});

describe('the commit a person has seen', () => {
	it.each([
		['/merge', en.pulls.merge.button],
		['/auto-merge', en.pulls.merge.enable_auto],
		['/merge-queue', en.pulls.merge.join_queue],
		['/ci-approval', en.pulls.fork_ci.approve],
	])('is the one of the diff, and goes with %s', async (path, label) => {
		rendered = await renderComponent(PullRequestPage);
		await click(button(label));
		expect(sent(path).head_sha).toBe('shown');
	});

	it('goes with an approval', async () => {
		rendered = await renderComponent(PullRequestPage);
		await submitReview('approve');
		expect(sent('/reviews')).toEqual({ body: 'Read it', action: 'approve', commit_id: 'shown' });
	});

	it('stays with a suggestion that was begun before the page was reloaded', async () => {
		rendered = await renderComponent(PullRequestPage);
		await click(button(en.pulls.tabs.changes));
		await click(element(rendered.container, '.comment-gutter button'));
		const form = element(rendered.container, '.inline-comment-form');
		await input(element<HTMLTextAreaElement>(form, 'textarea'), 'Say two');
		await check(element(form, '.suggestion-toggle input'), true);

		// Any refusal over a moved head offers the reload; this one is a merge's.
		routePulls.merge.mockRejectedValue(new ApiError('moved', 409, 'CONFLICT', null, 'head_moved'));
		await click(button(en.pulls.tabs.conversation));
		await click(button(en.pulls.merge.button));
		routePulls.diff.mockResolvedValue(diff('pushed-since'));
		await click(button(en.pulls.head_moved_reload));
		await settle();

		await click(button(en.pulls.tabs.changes));
		await click(button(en.pulls.diff.submit_comment));
		expect(sent('/comments')).toMatchObject({ line: 1, suggestion: 'one', commit_id: 'shown' });
	});
});

// The pull request and its diff arrive in two answers. Its row names a commit
// also when the diff did not come, and nobody has seen that one.
describe('changes that did not load', () => {
	const CONSENTS = [
		['/merge', en.pulls.merge.button],
		['/auto-merge', en.pulls.merge.enable_auto],
		['/merge-queue', en.pulls.merge.join_queue],
		['/ci-approval', en.pulls.fork_ci.approve],
	];
	const consentsSent = () => base.request.mock.calls.filter(([, init]) => init?.body);

	it.each(CONSENTS)('are not consented to with %s until they are there', async (path, label) => {
		routePulls.diff.mockRejectedValueOnce(new ApiError('boom', 500)).mockResolvedValue(diff('pushed-since'));
		rendered = await renderComponent(PullRequestPage);
		expect(button(label).disabled).toBe(true);
		await click(button(label));
		expect(consentsSent()).toEqual([]);
		expect(rendered.container.textContent).toContain(en.pulls.changes_not_loaded);

		await click(button(en.pulls.changes_load));
		await settle();
		expect(rendered.container.textContent).not.toContain(en.pulls.changes_not_loaded);
		await click(button(label));
		expect(sent(path).head_sha).toBe('pushed-since');
	});

	it('take the consent away from the ones shown before, and leave the review', async () => {
		const moved = new ApiError('moved', 409, 'CONFLICT', null, 'head_moved');
		routeReviews.submit.mockRejectedValueOnce(moved);
		routePulls.diff
			.mockResolvedValueOnce(diff('shown'))
			.mockRejectedValueOnce(new ApiError('boom', 500))
			.mockResolvedValue(diff('pushed-since'));
		rendered = await renderComponent(PullRequestPage);
		await submitReview('approve');
		await click(button(en.pulls.head_moved_reload));
		await settle();

		const submit = button(en.pulls.review.submit);
		expect(submit.disabled).toBe(true);
		await click(submit);
		expect(consentsSent()).toEqual([]);

		await click(button(en.pulls.changes_load));
		await settle();
		expect(element<HTMLTextAreaElement>(rendered.container, '.review-form textarea').value).toBe('Read it');
		await click(button(en.pulls.review.submit));
		expect(sent('/reviews')).toEqual({ body: 'Read it', action: 'approve', commit_id: 'pushed-since' });
	});

	it('do not keep anybody from writing a review that approves nothing', async () => {
		routePulls.diff.mockRejectedValue(new ApiError('boom', 500));
		rendered = await renderComponent(PullRequestPage);
		await submitReview('comment');
		expect(sent('/reviews')).toMatchObject({ body: 'Read it', action: 'comment' });
	});
});

// Earlier servers wrote the head of the moment into a suggestion whose author
// had not said which commit its lines are of.
describe('a suggestion', () => {
	const comment = (commit_named: boolean) => ({
		id: 31,
		review_id: 1,
		author: 'bob',
		path: 'a.txt',
		line: 1,
		side: 'RIGHT',
		body: 'Say two',
		suggestion: 'two',
		commit_id: 'pushed-since',
		commit_named,
		reply_to_id: null,
		created_at: '2026-12-26T10:00:00Z',
		updated_at: '2026-12-26T10:00:00Z',
	});

	it.each([true, false])('is applied only when its commit was named: %s', async (named) => {
		routeReviews.comments.mockResolvedValue([comment(named)]);
		rendered = await renderComponent(PullRequestPage);
		for (const tab of [en.pulls.tabs.conversation, en.pulls.tabs.changes]) {
			await click(button(tab));
			const block = element(rendered.container, '.suggestion-block');
			expect(block.textContent).toContain('two');
			expect(block.textContent?.includes(en.pulls.suggestion.apply)).toBe(named);
			expect(block.textContent?.includes(en.pulls.suggestion.make_again)).toBe(!named);
		}
		await click(button(en.pulls.tabs.conversation));
		expect(rendered.container.querySelector('.suggestion-select') !== null).toBe(named);
	});

	it('explains itself in all catalogs', () => {
		for (const catalog of [en, ru, zhCN]) expect(catalog.pulls.suggestion).toHaveProperty('make_again');
	});
});

describe('a head that has moved', () => {
	const moved = new ApiError('the pull request has new commits', 409, 'CONFLICT', null, 'head_moved');

	it('is explained, and the new changes can be loaded', async () => {
		routePulls.merge.mockRejectedValue(moved);
		rendered = await renderComponent(PullRequestPage);
		await click(button(en.pulls.merge.button));

		expect(element(rendered.container, '.error-banner').textContent).toContain(en.pulls.head_moved);
		expect(routePulls.get).toHaveBeenCalledTimes(1);
		routePulls.diff.mockResolvedValue(diff('pushed-since'));
		await click(button(en.pulls.head_moved_reload));
		await settle();

		expect(rendered.container.querySelector('.error-banner')).toBeNull();
		routePulls.merge.mockImplementation(pulls.merge);
		await click(button(en.pulls.merge.button));
		expect(sent('/merge').head_sha).toBe('pushed-since');
	});

	it('keeps the review that was written', async () => {
		routeReviews.submit.mockRejectedValue(moved);
		rendered = await renderComponent(PullRequestPage);
		await submitReview('approve');
		await click(button(en.pulls.head_moved_reload));
		await settle();
		expect(element<HTMLTextAreaElement>(rendered.container, '.review-form textarea').value).toBe('Read it');
	});

	it('is not what any other conflict says', async () => {
		routePulls.merge.mockRejectedValue(new ApiError('The queue is merging it', 409, 'CONFLICT'));
		rendered = await renderComponent(PullRequestPage);
		await click(button(en.pulls.merge.button));
		const banner = element(rendered.container, '.error-banner');
		expect(banner.textContent).toContain('The queue is merging it');
		expect(banner.querySelector('button')).toBeNull();
	});

	it.each(['head_moved', 'head_moved_reload', 'changes_not_loaded', 'changes_load'])('has a text in all catalogs: pulls.%s', (key) => {
		for (const catalog of [en, ru, zhCN]) expect(catalog.pulls).toHaveProperty(key);
	});
});
