import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// What is typed on the page of an issue or a pull request belongs to whoever
// typed it. The session may end while the page stays open and somebody else sign
// in next to it, so the store is the real one here: it learns who that is.
import IssuePage from '../../routes/[owner]/[repo]/issues/[number]/+page.svelte';
import PullRequestPage from '../../routes/[owner]/[repo]/pulls/[number]/+page.svelte';
import en from '../i18n/translations/en.json';
import { fetchUser } from '../stores/auth.svelte';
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
import { button, change, click, element, input, renderComponent, settle, type RenderedComponent } from '../test/render';
import { ApiError } from './error';

const at = '2026-12-27T00:00:00Z';
const alice = { id: 1, username: 'alice', email: '', is_admin: false, display_name: null };
const bob = { ...alice, id: 2, username: 'bob' };

const row = (number: number) => ({
	id: number, repo_id: 1, number, title: `Number ${number}`, body: '', state: 'open', is_draft: false,
	author_id: 1, author: 'alice', assignee_id: null, assignee: null, milestone_id: null, labels: [],
	created_at: at, updated_at: at, closed_at: null, head_branch: 'feature', base_branch: 'main', head_sha: 'head',
});
const comment = (id: number, author: typeof alice) => ({
	id, author_id: author.id, author: author.username, body: `Comment ${id}`, path: 'a.txt', line: 1, created_at: at, updated_at: at,
});

function deferred<T>() {
	let resolve!: (value: T) => void;
	let reject!: (reason: unknown) => void;
	const promise = new Promise<T>((yes, no) => { resolve = yes; reject = no; });
	return { promise, resolve, reject };
}

let rendered: RenderedComponent | undefined;
const shown = () => rendered!.container;
const retry = () => click(button(element(shown(), '.error-banner'), en.common.retry));

/** Who the server says is signed in, from now on. */
const signedInAs = (person: typeof alice | null) =>
	person ? auth.me.mockResolvedValue(person) : auth.me.mockRejectedValue(new ApiError('sign in', 401, 'UNAUTHORIZED'));
const permission = (level: string | null) =>
	repos.get.mockResolvedValue({ owner_id: 1, default_branch: 'main', viewer_permission: level });

beforeEach(async () => {
	vi.clearAllMocks();
	resetTestClient();
	permission('write');
	repos.starred.mockResolvedValue({ starred: false });
	repos.watchStatus.mockResolvedValue({ watch_state: 'not_watching' });
	repos.listCommitStatuses.mockResolvedValue([]);
	attachments.list.mockResolvedValue([]);
	notifications.subscription.mockResolvedValue({ subscribed: false, reason: null });
	labels.list.mockResolvedValue([]);
	collaborators.list.mockResolvedValue([]);
	milestones.list.mockResolvedValue([{ id: 3, title: 'Next', state: 'open' }]);
	agentRuns.forIssue.mockResolvedValue([]);
	issues.get.mockImplementation(async (_owner: string, _repo: string, number: number) => row(number));
	issues.comments.mockResolvedValue([comment(11, alice), comment(12, bob)]);
	issues.update.mockResolvedValue(row(7));
	pulls.get.mockImplementation(async (_owner: string, _repo: string, number: number) => row(number));
	pulls.diff.mockResolvedValue({ head_sha: 'head', files_changed: [], stats: {} });
	pulls.mergeQueue.mockResolvedValue([]);
	pulls.enableAutoMerge.mockResolvedValue({});
	reviews.list.mockResolvedValue([]);
	reviews.comments.mockResolvedValue([comment(11, alice), comment(12, bob)]);
	reviews.timeline.mockResolvedValue([]);
	reviews.requestedReviewers.mockResolvedValue([]);
	reviews.setThreadResolved.mockResolvedValue({});
	signedInAs(alice);
	await fetchUser();
	auth.me.mockClear();
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
	document.body.innerHTML = '';
});

describe.each([
	{
		kind: 'issues',
		page: IssuePage,
		api: issues,
		act: en.issues.close_issue,
		field: '.comment-form textarea',
		tab: null,
		anchor: '#comment-',
		readComments: () => click(element(shown(), '.save-links')),
	},
	{
		kind: 'pulls',
		page: PullRequestPage,
		api: { get: pulls.get, comments: reviews.comments, editComment: reviews.editComment, deleteComment: reviews.deleteComment },
		act: en.pulls.merge.enable_auto,
		field: '.review-form textarea',
		tab: 3,
		anchor: '#review-comment-',
		readComments: () => click(button(shown(), en.pulls.threads.resolve)),
	},
])('on the page of $kind', ({ kind, page, api, act, field, tab, anchor, readComments }) => {
	const toTab = (which: number) => (tab ? click(element(shown(), `.pr-tabs button:nth-child(${which})`)) : Promise.resolve());
	const typed = async () => {
		await toTab(3);
		const value = shown().querySelector<HTMLTextAreaElement>(field)?.value;
		await toTab(1);
		return value;
	};
	const type = async (text: string) => {
		await toTab(3);
		await input(element<HTMLTextAreaElement>(shown(), field), text);
		await toTab(1);
	};
	const readAgain = () => click(button(shown(), act));
	const edit = async (id: number, text: string) => {
		await click(element(shown(), `${anchor}${id} .edit-comment`));
		await input(element<HTMLTextAreaElement>(shown(), '.comment-edit-input'), text);
	};

	beforeEach(async () => {
		setTestPage(`/alice/demo/${kind}/7`, { owner: 'alice', repo: 'demo', number: '7' });
	});

	describe('after the session has ended', () => {
		beforeEach(async () => {
			rendered = await renderComponent(page);
			await type('half a thought');
			api.get.mockRejectedValueOnce(new ApiError('sign in', 401, 'UNAUTHORIZED', null, 'session_revoked'));
			await readAgain();
			expect(shown().textContent).not.toContain('Number 7');
		});

		it('gives the text back to whoever typed it', async () => {
			await retry();
			expect(shown().textContent).toContain('Number 7');
			expect(auth.me).toHaveBeenCalledOnce();
			expect(await typed()).toBe('half a thought');
		});

		it('does not give it to somebody else', async () => {
			signedInAs(bob);
			await retry();
			expect(shown().textContent).toContain('Number 7');
			expect(await typed()).toBe('');
		});

		it('does not show it to nobody, and has none for the next one', async () => {
			signedInAs(null);
			permission(null);
			await retry();
			expect(shown().textContent).toContain('Number 7');
			expect(await typed()).toBeUndefined();
			signedInAs(alice);
			await fetchUser();
			await settle();
			expect(await typed()).toBe('');
		});

		it('waits until it is known who that is', async () => {
			auth.me.mockRejectedValueOnce(new ApiError('the server is away', 503));
			await retry();
			expect(element(shown(), '.error-banner').textContent).toContain('the server is away');
			expect(shown().textContent).not.toContain('Number 7');
			await retry();
			expect(await typed()).toBe('half a thought');
		});
	});

	it('drops the text when somebody else signs in on the open page', async () => {
		rendered = await renderComponent(page);
		await type('half a thought');
		await fetchUser();
		await settle();
		expect(await typed()).toBe('half a thought');
		signedInAs(bob);
		await fetchUser();
		await settle();
		expect(await typed()).toBe('');
	});

	it('closes the editor of a comment that the reader may not change any more', async () => {
		permission('admin');
		rendered = await renderComponent(page);
		await edit(12, 'Put better');
		permission('write');
		await readAgain();
		expect(shown().querySelector('.comment-edit-input')).toBeNull();
		permission('admin');
		await readAgain();
		expect(shown().querySelector('.comment-edit-input')).toBeNull();
		await click(element(shown(), `${anchor}12 .edit-comment`));
		expect(element<HTMLTextAreaElement>(shown(), '.comment-edit-input').value).toBe('Comment 12');
	});

	it('leaves the editor open through a read, and through access that was lost and came back', async () => {
		rendered = await renderComponent(page);
		await edit(11, 'Put better');
		await readAgain();
		expect(element<HTMLTextAreaElement>(shown(), '.comment-edit-input').value).toBe('Put better');
		api.get.mockRejectedValueOnce(new ApiError('not found', 404, 'NOT_FOUND'));
		await readAgain();
		expect(shown().querySelector('.comment-edit-input')).toBeNull();
		await retry();
		expect(element<HTMLTextAreaElement>(shown(), '.comment-edit-input').value).toBe('Put better');
	});

	it.each([401, 403, 404])('stays through a %i that is not the answer of the server', async (status) => {
		rendered = await renderComponent(page);
		await edit(11, 'Put better');
		api.get.mockRejectedValueOnce(new ApiError(`HTTP ${status} [server: nginx]`, status));
		await readAgain();
		expect(shown().textContent).toContain('[server: nginx]');
		expect(element<HTMLTextAreaElement>(shown(), '.comment-edit-input').value).toBe('Put better');
	});

	describe.each(['edited', 'deleted'])('while a comment is being %s', (what) => {
		/** Start the change; the answer is still to come. */
		async function start() {
			const answer = deferred<unknown>();
			if (what === 'edited') {
				api.editComment.mockImplementationOnce(() => answer.promise);
				await edit(11, 'Put better');
				await click(element(shown(), '.save-comment-edit'));
			} else {
				api.deleteComment.mockImplementationOnce(() => answer.promise);
				await click(element(shown(), `${anchor}11 .delete-comment`));
				await click(element(document, '.confirm-delete-comment'));
			}
			return answer;
		}

		it('takes no list that was asked for before, and asks again even if it fails', async () => {
			permission('admin');
			rendered = await renderComponent(page);
			const before = deferred<unknown>();
			api.comments.mockImplementationOnce(() => before.promise);
			await readComments();
			const answer = await start();
			before.resolve([comment(11, alice)]);
			await settle();
			expect(shown().querySelector(`${anchor}12`)).not.toBeNull();

			api.comments.mockResolvedValue([comment(11, alice), comment(12, bob), comment(13, bob)]);
			answer.reject(new Error('the connection was lost'));
			await settle();
			expect(shown().querySelector(`${anchor}13`)).not.toBeNull();
		});

		it('takes none with the rest of the page either', async () => {
			permission('admin');
			rendered = await renderComponent(page);
			const before = deferred<unknown>();
			api.comments.mockImplementationOnce(() => before.promise);
			await readAgain();
			const answer = await start();
			before.resolve([comment(11, alice)]);
			await settle();
			expect(shown().querySelector(`${anchor}12`)).not.toBeNull();

			api.comments.mockResolvedValue([comment(11, alice), comment(12, bob), comment(13, bob)]);
			answer.reject(new Error('the connection was lost'));
			await settle();
			expect(shown().querySelector(`${anchor}13`)).not.toBeNull();
		});
	});
});

it('drops the choice of an assignee and a milestone with the rest', async () => {
	setTestPage('/alice/demo/issues/7', { owner: 'alice', repo: 'demo', number: '7' });
	rendered = await renderComponent(IssuePage);
	const milestone = shown().querySelectorAll<HTMLSelectElement>('.issue-links select')[1];
	await change(milestone, '3');
	signedInAs(bob);
	await fetchUser();
	await settle();
	expect(milestone.value).toBe('');
});
