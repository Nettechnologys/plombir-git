import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// card_f93aa1122d09: after every action the page of an issue or a pull request
// was replaced by "Loading..." while it read its data again, and with it went
// the focus, the scroll position and what the reader was in the middle of.
vi.mock('#lib/stores/auth.svelte', async (importOriginal) => ({
	...(await importOriginal<typeof import('#lib/stores/auth.svelte')>()),
	isLoggedIn: () => true,
	getUser: () => ({ id: 1, username: 'alice', email: '', is_admin: false, display_name: null }),
}));

import IssuePage from '../../routes/[owner]/[repo]/issues/[number]/+page.svelte';
import PullRequestPage from '../../routes/[owner]/[repo]/pulls/[number]/+page.svelte';
import en from '../i18n/translations/en.json';
import { ApiError } from './error';
import { setTestPage } from '../test/app';
import {
	agentRuns,
	attachments,
	auth,
	collaborators,
	issues,
	labels,
	milestones,
	notifications,
	pulls,
	repos,
	resetTestClient,
	reviews,
} from '../test/client';
import {
	button,
	change,
	click,
	element,
	input,
	renderComponent,
	settle,
	submit,
	type RenderedComponent,
} from '../test/render';

const at = '2026-12-27T00:00:00Z';

function deferred<T>() {
	let resolve!: (value: T) => void;
	let reject!: (reason: unknown) => void;
	const promise = new Promise<T>((yes, no) => {
		resolve = yes;
		reject = no;
	});
	return { promise, resolve, reject };
}

const issue = (number: number, overrides: Record<string, unknown> = {}) => ({
	id: number,
	repo_id: 1,
	number,
	title: `Issue ${number}`,
	body: null,
	state: 'open',
	author_id: 1,
	author: 'alice',
	assignee_id: null,
	assignee: null,
	milestone_id: null,
	labels: [],
	created_at: at,
	updated_at: at,
	closed_at: null,
	...overrides,
});

const pull = (number: number, overrides: Record<string, unknown> = {}) => ({
	id: number,
	number,
	title: `Pull ${number}`,
	body: '',
	state: 'open',
	is_draft: false,
	author: 'alice',
	created_at: at,
	head_branch: 'feature',
	base_branch: 'main',
	head_repo_id: null,
	head_sha: 'head',
	ci_approved_sha: null,
	auto_merge_enabled: false,
	auto_merge_strategy: 'merge',
	...overrides,
});

const comment = (id: number, body = `Comment ${id}`) => ({
	id,
	author_id: 1,
	author: 'alice',
	body,
	created_at: at,
	updated_at: at,
});

let rendered: RenderedComponent | undefined;
let revealed: string[] = [];
const scrolls = Object.getOwnPropertyDescriptor(Element.prototype, 'scrollIntoView');

const shown = () => rendered!.container;
const isLoading = () =>
	Array.from(shown().querySelectorAll('.page-container > p')).some(
		(line) => line.textContent?.trim() === en.common.loading,
	);

function open(kind: 'issues' | 'pulls', number: number) {
	setTestPage(`/alice/demo/${kind}/${number}`, { owner: 'alice', repo: 'demo', number: String(number) });
}

async function goTo(hash: string) {
	window.location.hash = hash;
	await new Promise((done) => setTimeout(done));
	await settle();
}

/** What a browser does to a control that is disabled while it has the focus. */
function loseFocusIfDisabled(control: HTMLButtonElement) {
	expect(control.disabled).toBe(true);
	control.blur();
}

beforeEach(() => {
	vi.clearAllMocks();
	resetTestClient();
	revealed = [];
	Element.prototype.scrollIntoView = function (this: Element) {
		revealed.push(this.id);
	};
	repos.get.mockResolvedValue({ owner_id: 1, default_branch: 'main', viewer_permission: 'write' });
	auth.me.mockResolvedValue({ id: 1, username: 'alice', email: '', is_admin: false, display_name: null });
	repos.starred.mockResolvedValue({ starred: false });
	repos.watchStatus.mockResolvedValue({ watch_state: 'not_watching' });
	repos.listCommitStatuses.mockResolvedValue([]);
	attachments.list.mockResolvedValue([]);
	notifications.subscription.mockResolvedValue({ subscribed: false, reason: null });
	labels.list.mockResolvedValue([]);
	collaborators.list.mockResolvedValue([]);
	milestones.list.mockResolvedValue([{ id: 3, title: 'Next', state: 'open' }]);
	agentRuns.forIssue.mockResolvedValue([]);
	issues.get.mockImplementation(async (_owner: string, _repo: string, number: number) => issue(number));
	issues.comments.mockResolvedValue([comment(11), comment(12)]);
	issues.update.mockResolvedValue({});
	issues.addComment.mockResolvedValue({});
	pulls.get.mockImplementation(async (_owner: string, _repo: string, number: number) => pull(number));
	pulls.diff.mockResolvedValue({ head_sha: 'head', files_changed: [], stats: {} });
	pulls.mergeQueue.mockResolvedValue([]);
	pulls.enableAutoMerge.mockResolvedValue({});
	reviews.list.mockResolvedValue([]);
	reviews.comments.mockResolvedValue([comment(11), comment(12)]);
	reviews.timeline.mockResolvedValue([]);
	reviews.requestedReviewers.mockResolvedValue([]);
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
	document.body.innerHTML = '';
	window.history.replaceState(null, '', window.location.pathname);
	if (scrolls) Object.defineProperty(Element.prototype, 'scrollIntoView', scrolls);
	else delete (Element.prototype as Partial<Element>).scrollIntoView;
});

describe.each([
	{
		kind: 'issues' as const,
		page: IssuePage,
		get: issues.get,
		row: issue,
		title: 'Issue',
		action: en.issues.close_issue,
		field: '.comment-form textarea',
		anchor: 'comment-',
	},
	{
		kind: 'pulls' as const,
		page: PullRequestPage,
		get: pulls.get,
		row: pull,
		title: 'Pull',
		action: en.pulls.merge.enable_auto,
		field: '.reviewer-form input',
		anchor: 'review-comment-',
	},
])('the page of $kind, when it reads its data again', ({ kind, page, get, row, title, action, field, anchor }) => {
	/** Open number 7, type something and set off an action that reads the page again. */
	async function rereading() {
		open(kind, 7);
		rendered = await renderComponent(page);
		await input(element<HTMLInputElement>(shown(), field), 'half a thought');
		const again = deferred<unknown>();
		get.mockImplementationOnce(() => again.promise);
		const control = button(shown(), action);
		control.focus();
		await click(control);
		expect(get).toHaveBeenCalledTimes(2);
		return { again, control };
	}

	it('keeps what is on the screen, the text being typed and the focus', async () => {
		const { again, control } = await rereading();
		const typed = element<HTMLInputElement>(shown(), field);
		expect(isLoading()).toBe(false);
		expect(shown().textContent).toContain(`${title} 7`);
		loseFocusIfDisabled(control);

		again.resolve(row(7, { title: 'Renamed meanwhile' }));
		await settle();
		expect(shown().textContent).toContain('Renamed meanwhile');
		expect(element(shown(), field)).toBe(typed);
		expect(typed.value).toBe('half a thought');
		expect(control.isConnected).toBe(true);
		expect(document.activeElement).toBe(control);
	});

	it('leaves the focus with whoever has moved on meanwhile', async () => {
		const { again, control } = await rereading();
		loseFocusIfDisabled(control);
		const elsewhere = element<HTMLElement>(shown(), 'a[href]');
		elsewhere.focus();
		again.resolve(row(7));
		await settle();
		expect(document.activeElement).toBe(elsewhere);
	});

	it('goes to the comment of the address once, and again when the address changes', async () => {
		window.history.replaceState(null, '', `#${anchor}11`);
		const { again } = await rereading();
		again.resolve(row(7));
		await settle();
		expect(revealed).toEqual([`${anchor}11`]);

		await goTo(`#${anchor}12`);
		expect(revealed).toEqual([`${anchor}11`, `${anchor}12`]);
		expect(document.activeElement?.id).toBe(`${anchor}12`);
	});

	it('says that it could not, and keeps what it has', async () => {
		const { again } = await rereading();
		again.reject(new Error('the server is away'));
		await settle();
		const banner = element(shown(), '.error-banner');
		expect(banner.textContent).toContain('the server is away');
		expect(banner.classList.contains('pinned')).toBe(true);
		expect(shown().textContent).toContain(`${title} 7`);
		expect(element<HTMLInputElement>(shown(), field).value).toBe('half a thought');
		expect(button(shown(), action).disabled).toBe(false);
	});

	it('offers to try again after a failure', async () => {
		const { again } = await rereading();
		again.reject(new ApiError('the server is away', 503));
		await settle();
		await click(button(element(shown(), '.error-banner'), en.common.retry));
		expect(shown().querySelector('.error-banner')).toBeNull();
		expect(get).toHaveBeenCalledTimes(3);
	});

	it.each([
		[401, 'UNAUTHORIZED'],
		[403, 'FORBIDDEN'],
		[404, 'NOT_FOUND'],
	])('takes it away when the server answers %i, and keeps the text', async (status, code) => {
		const { again } = await rereading();
		again.reject(new ApiError('not for you', status, code));
		await settle();
		expect(element(shown(), '.error-banner').textContent).toContain('not for you');
		expect(shown().textContent).not.toContain(`${title} 7`);
		expect(shown().querySelector(field)).toBeNull();

		await click(button(element(shown(), '.error-banner'), en.common.retry));
		expect(shown().textContent).toContain(`${title} 7`);
		expect(element<HTMLInputElement>(shown(), field).value).toBe('half a thought');
	});

	it('shows that another one is loading, and nothing of the last one', async () => {
		const { again } = await rereading();
		const next = deferred<unknown>();
		get.mockImplementationOnce(() => next.promise);
		open(kind, 8);
		await settle();
		expect(isLoading()).toBe(true);
		expect(shown().textContent).not.toContain(`${title} 7`);

		next.resolve(row(8));
		await settle();
		again.resolve(row(7));
		await settle();
		expect(isLoading()).toBe(false);
		expect(shown().textContent).toContain(`${title} 8`);
		expect(shown().textContent).not.toContain(`${title} 7`);
		expect(element<HTMLInputElement>(shown(), field).value).toBe('');
	});

	it('reads the subscription again without taking its button away', async () => {
		const { again } = await rereading();
		const follow = element(shown(), '.btn-subscription');
		notifications.subscription.mockResolvedValue({ subscribed: true, reason: 'comment' });
		again.resolve(row(7));
		await settle();
		expect(element(shown(), '.btn-subscription')).toBe(follow);
		expect(follow.getAttribute('aria-pressed')).toBe('true');
	});
});

describe('the page of an issue', () => {
	const run = { id: 5, status: 'running', active: true, can_cancel: true, iteration: 1, bot: 'bot', created_at: at, pipeline_id: null };

	it('decides nothing on what it is reading again, and gives the focus back', async () => {
		agentRuns.forIssue.mockResolvedValue([run]);
		agentRuns.cancel.mockResolvedValue({ cancelled: true });
		rendered = await renderComponent(IssuePage);
		const again = deferred<unknown>();
		issues.get.mockImplementationOnce(() => again.promise);
		const close = button(shown(), en.issues.close_issue);
		close.focus();
		await click(element(shown(), '.cancel-run'));
		loseFocusIfDisabled(close);
		expect(element<HTMLButtonElement>(shown(), '.save-links').disabled).toBe(true);
		expect(element<HTMLTextAreaElement>(shown(), '.comment-form textarea').disabled).toBe(false);
		again.resolve(issue(7, { state: 'closed' }));
		await settle();
		expect(document.activeElement).toBe(close);
		await click(close);
		expect(issues.update).toHaveBeenLastCalledWith('alice', 'demo', 7, { state: 'open' });
	});

	it.each(['edited', 'deleted'])('does not bring back a comment that was %s while the comments were read', async (change) => {
		repos.get.mockResolvedValue({ owner_id: 1, default_branch: 'main', viewer_permission: 'admin' });
		rendered = await renderComponent(IssuePage);
		issues.update.mockResolvedValue(issue(7));
		const listing = deferred<unknown>();
		issues.comments.mockImplementationOnce(() => listing.promise);
		await click(element(shown(), '.save-links'));

		const now = change === 'edited' ? [comment(11, 'Corrected')] : [];
		issues.comments.mockResolvedValue([...now, comment(12), comment(13)]);
		if (change === 'edited') {
			issues.editComment.mockResolvedValue(comment(11, 'Corrected'));
			await click(element(shown(), '#comment-11 .edit-comment'));
			await input(element<HTMLTextAreaElement>(shown(), '.comment-edit-input'), 'Corrected');
			await click(element(shown(), '.save-comment-edit'));
		} else {
			issues.deleteComment.mockResolvedValue(undefined);
			await click(element(shown(), '#comment-11 .delete-comment'));
			await click(element(document, '.confirm-delete-comment'));
		}
		listing.resolve([comment(11), comment(12)]);
		await settle();
		expect(shown().querySelector('#comment-11 .comment-body')?.textContent?.trim()).toBe(change === 'edited' ? 'Corrected' : undefined);
		// The word of a bot that came with it is not lost either.
		expect(shown().querySelector('#comment-13')).not.toBeNull();
	});

	beforeEach(() => {
		open('issues', 7);
	});

	it('keeps a choice that is not saved yet, and takes what others have changed', async () => {
		collaborators.list.mockResolvedValue([{ user_id: 2, username: 'bob', is_bot: false }]);
		rendered = await renderComponent(IssuePage);
		const [assignee, milestone] = Array.from(shown().querySelectorAll<HTMLSelectElement>('.issue-links select'));
		await change(assignee, '2');
		issues.get.mockResolvedValue(issue(7, { milestone_id: 3 }));
		await click(button(shown(), en.issues.close_issue));
		expect(assignee.isConnected).toBe(true);
		expect([assignee.value, milestone.value]).toEqual(['2', '3']);
	});

	it('goes on from the field once the comment is sent', async () => {
		rendered = await renderComponent(IssuePage);
		const field = element<HTMLTextAreaElement>(shown(), '.comment-form textarea');
		await input(field, 'Done');
		const send = button(shown(), en.issues.comment);
		send.focus();
		const again = deferred<unknown>();
		issues.get.mockImplementationOnce(() => again.promise);
		await submit(element(shown(), '.comment-form'));
		loseFocusIfDisabled(send);
		again.resolve(issue(7));
		await settle();
		expect(field.value).toBe('');
		expect(document.activeElement).toBe(field);
	});

	it('does not bring back the text of a comment that was edited meanwhile', async () => {
		rendered = await renderComponent(IssuePage);
		const listing = deferred<unknown>();
		issues.comments.mockImplementationOnce(() => listing.promise);
		await click(button(shown(), en.issues.close_issue));

		issues.editComment.mockResolvedValue(comment(11, 'Corrected'));
		issues.comments.mockResolvedValue([comment(11, 'Corrected'), comment(12)]);
		await click(element(shown(), '#comment-11 .edit-comment'));
		await input(element<HTMLTextAreaElement>(shown(), '.comment-edit-input'), 'Corrected');
		await click(element(shown(), '.save-comment-edit'));
		listing.resolve([comment(11), comment(12)]);
		await settle();
		expect(element(shown(), '#comment-11 .comment-body').textContent).toContain('Corrected');
		expect(button(shown(), en.issues.close_issue).disabled).toBe(false);
	});

	it('reads its data again after a change that came in between', async () => {
		agentRuns.forIssue.mockResolvedValue([
			{ id: 5, status: 'running', active: true, can_cancel: true, iteration: 1, bot: 'bot', created_at: at, pipeline_id: null },
		]);
		agentRuns.cancel.mockResolvedValue({ cancelled: true });
		rendered = await renderComponent(IssuePage);
		const again = deferred<unknown>();
		issues.get.mockImplementationOnce(() => again.promise);
		await click(element(shown(), '.cancel-run'));

		issues.get.mockResolvedValue(issue(7, { title: 'As saved' }));
		await input(element<HTMLTextAreaElement>(shown(), '.comment-form textarea'), 'Done');
		await submit(element(shown(), '.comment-form'));
		again.resolve(issue(7, { title: 'As it was' }));
		await settle();
		expect(issues.get).toHaveBeenCalledTimes(3);
		expect(shown().textContent).toContain('As saved');
		expect(shown().textContent).not.toContain('As it was');
	});
});

describe('the page of a pull request', () => {
	beforeEach(() => {
		open('pulls', 7);
	});

	async function askBob() {
		await input(element<HTMLInputElement>(shown(), '.reviewer-form input'), 'bob');
		await click(button(shown(), en.pulls.reviewers.request));
	}

	/** Open the page with a part missing, so that it offers to read everything again. */
	async function retrying() {
		pulls.mergeQueue.mockRejectedValueOnce(new Error('away'));
		rendered = await renderComponent(PullRequestPage);
		const again = deferred<unknown>();
		pulls.get.mockImplementationOnce(() => again.promise);
		return { again, retry: () => click(button(shown(), en.common.retry)) };
	}

	it('decides nothing on what it is reading again', async () => {
		const { again, retry } = await retrying();
		const labels = [en.pulls.merge.button, en.pulls.merge.enable_auto, en.pulls.merge.join_queue, en.pulls.convert_draft, en.pulls.threads.resolve];
		const decisions = labels.map((label) => button(shown(), label));
		expect(decisions.map((decision) => decision.disabled)).toEqual([false, false, false, false, false]);
		await retry();
		expect(decisions.map((decision) => decision.disabled)).toEqual([true, true, true, true, true]);
		expect(element<HTMLInputElement>(shown(), '.reviewer-form input').disabled).toBe(false);

		await click(button(shown(), `${en.pulls.tabs.reviews} (0)`));
		await input(element<HTMLTextAreaElement>(shown(), '.review-form textarea'), 'Read it');
		const send = button(shown(), en.pulls.review.submit);
		const verdict = async (value: string) => {
			const radio = element<HTMLInputElement>(shown(), `input[name="verdict"][value="${value}"]`);
			radio.checked = true;
			radio.dispatchEvent(new Event('change', { bubbles: true }));
			await settle();
			return send.disabled;
		};
		expect([await verdict('comment'), await verdict('approve'), await verdict('request_changes')]).toEqual([false, true, true]);
		again.resolve(pull(7));
		await settle();
		expect(send.disabled).toBe(false);
	});

	it('takes the word of the server on what the reader may do', async () => {
		rendered = await renderComponent(PullRequestPage);
		repos.get.mockRejectedValueOnce(new ApiError('away', 503));
		await click(button(shown(), en.pulls.merge.enable_auto));
		expect(shown().querySelector('.btn-merge')).not.toBeNull();
		repos.get.mockResolvedValue({ owner_id: 1, default_branch: 'main', viewer_permission: 'read' });
		await click(button(shown(), en.pulls.merge.enable_auto));
		expect(shown().textContent).toContain('Pull 7');
		expect(shown().querySelector('.btn-merge')).toBeNull();
	});

	it('still offers the new changes when they could not be read', async () => {
		pulls.merge.mockRejectedValue(new ApiError('moved', 409, 'CONFLICT', null, 'head_moved'));
		rendered = await renderComponent(PullRequestPage);
		await click(button(shown(), en.pulls.merge.button));
		pulls.get.mockRejectedValueOnce(new ApiError('the server is away', 503));
		await click(button(shown(), en.pulls.head_moved_reload));
		expect(element(shown(), '.error-banner').textContent).toContain('the server is away');
		await click(button(shown(), en.pulls.head_moved_reload));
		expect(shown().querySelector('.error-banner')).toBeNull();
	});

	it('does not ask about the deletion of one on the page of another', async () => {
		repos.get.mockResolvedValue({ owner_id: 1, default_branch: 'main', viewer_permission: 'admin' });
		rendered = await renderComponent(PullRequestPage);
		await click(element(shown(), '.delete-pr'));
		expect(document.querySelector('[role="dialog"]')).not.toBeNull();
		open('pulls', 8);
		await settle();
		expect(document.querySelector('[role="dialog"]')).toBeNull();
	});

	it('does not bring back the text of a comment that was edited while the comments were read', async () => {
		rendered = await renderComponent(PullRequestPage);
		const listing = deferred<unknown>();
		reviews.comments.mockImplementationOnce(() => listing.promise);
		reviews.setThreadResolved.mockResolvedValue({});
		await click(button(shown(), en.pulls.threads.resolve));

		reviews.editComment.mockResolvedValue(comment(11, 'Corrected'));
		reviews.comments.mockResolvedValue([comment(11, 'Corrected'), comment(12), comment(13)]);
		await click(element(shown(), '#review-comment-11 .edit-comment'));
		await input(element<HTMLTextAreaElement>(shown(), '.comment-edit-input'), 'Corrected');
		await click(element(shown(), '.save-comment-edit'));
		listing.resolve([comment(11), comment(12)]);
		await settle();
		expect(element(shown(), '#review-comment-11').textContent).toContain('Corrected');
		expect(shown().querySelector('#review-comment-13')).not.toBeNull();
	});

	it('reads its data again after a change that came in between', async () => {
		pulls.mergeQueue.mockRejectedValueOnce(new Error('away'));
		rendered = await renderComponent(PullRequestPage);
		const again = deferred<unknown>();
		pulls.get.mockImplementationOnce(() => again.promise);
		await click(button(shown(), en.common.retry));

		reviews.requestReviewer.mockResolvedValue({});
		pulls.get.mockResolvedValue(pull(7, { is_draft: true }));
		await askBob();
		again.resolve(pull(7));
		await settle();
		expect(pulls.get).toHaveBeenCalledTimes(3);
		expect(shown().querySelector('.draft-badge')).not.toBeNull();
		expect(shown().querySelector('.partial-banner')).toBeNull();
	});

	it('keeps saying why a change was refused', async () => {
		pulls.mergeQueue.mockRejectedValueOnce(new Error('away'));
		rendered = await renderComponent(PullRequestPage);
		const again = deferred<unknown>();
		pulls.get.mockImplementationOnce(() => again.promise);
		await click(button(shown(), en.common.retry));
		reviews.requestReviewer.mockRejectedValue(new Error('not now'));
		await askBob();
		expect(pulls.get).toHaveBeenCalledTimes(3);
		expect(element(shown(), '.error-banner').textContent).toContain('not now');
	});

	it('keeps the comments when they alone could not be read again', async () => {
		rendered = await renderComponent(PullRequestPage);
		await click(element(shown(), '#review-comment-11 .edit-comment'));
		const field = element<HTMLTextAreaElement>(shown(), '.comment-edit-input');
		await input(field, 'half a thought');
		reviews.comments.mockRejectedValueOnce(new Error('away'));
		await click(button(shown(), en.pulls.merge.enable_auto));
		expect(element(shown(), '.partial-banner')).toBeTruthy();
		expect(element(shown(), '.comment-edit-input')).toBe(field);
		expect(field.value).toBe('half a thought');
	});

	it('reads the statuses of its commit again, in their place', async () => {
		repos.listCommitStatuses.mockResolvedValue([{ id: 1, context: 'ci', state: 'pending', target_url: 'https://ci.example/1' }]);
		rendered = await renderComponent(PullRequestPage);
		repos.listCommitStatuses.mockClear();
		const status = { id: 1, context: 'ci', target_url: 'https://ci.example/1' };
		const again = deferred<unknown>();
		repos.listCommitStatuses.mockImplementationOnce(() => again.promise);
		await click(button(shown(), en.pulls.merge.enable_auto));
		expect(repos.listCommitStatuses).toHaveBeenCalledOnce();
		const details = element(shown(), '.commit-statuses a');
		again.resolve([{ ...status, state: 'success' }]);
		await settle();
		expect(element(shown(), '.commit-statuses a')).toBe(details);
		expect(shown().querySelector('.commit-statuses .success')).not.toBeNull();
	});
});
