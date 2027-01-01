import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// card_d43b552dfba0: every comment asked for its files on its own, 42 requests
// to open an issue with 42 comments. They come with the comments.
const viewer = vi.hoisted(() => ({ user: { id: 1, username: 'alice' } }));

vi.mock('#lib/stores/auth.svelte', async (importOriginal) => ({
	...(await importOriginal<typeof import('#lib/stores/auth.svelte')>()),
	isLoggedIn: () => true,
	getUser: () => ({ ...viewer.user, email: '', is_admin: false, display_name: null }),
}));

import IssuePage from '../../routes/[owner]/[repo]/issues/[number]/+page.svelte';
import PullRequestPage from '../../routes/[owner]/[repo]/pulls/[number]/+page.svelte';
import { setTestPage } from '../test/app';
import { attachments, issues, pulls, repos, resetTestClient, reviews } from '../test/client';
import AttachmentPanelRouteHarness from '../test/AttachmentPanelRouteHarness.svelte';
import { answerConfirm, change, click, element, renderComponent, settle, type RenderedComponent } from '../test/render';

const at = '2026-10-01T10:00:00Z';
const COMMENTS = 42;

const file = (id: number, name = `file-${id}.txt`) => ({
	id,
	uuid: `uuid-${id}`,
	name,
	size: 10,
	content_type: 'text/plain',
	download_count: 0,
	created_at: at,
	browser_download_url: `/files/${id}`,
	sha256: null,
});

const comment = (id: number, overrides: Record<string, unknown> = {}) => ({
	id,
	author_id: 1,
	author: 'alice',
	body: `Comment ${id}`,
	created_at: at,
	updated_at: at,
	attachments: [file(1000 + id)],
	...overrides,
});

const manyComments = () => Array.from({ length: COMMENTS }, (_, index) => comment(index + 1));

let rendered: RenderedComponent | undefined;

const filesOf = (selector: string) =>
	Array.from(element(rendered!.container, selector).querySelectorAll('.attachment-panel li a')).map((link) => link.textContent);

async function choose(selector: string, name: string) {
	const field = element<HTMLInputElement>(rendered!.container, `${selector} input[type="file"]`);
	Object.defineProperty(field, 'files', { value: [new File(['x'], name)], configurable: true });
	// An empty value is the only one a script may give a file field.
	await change(field, '');
}

beforeEach(() => {
	vi.clearAllMocks();
	resetTestClient();
	repos.get.mockResolvedValue({ owner_id: 1, default_branch: 'main', viewer_permission: 'write' });
	repos.starred.mockResolvedValue({ starred: false });
	repos.watchStatus.mockResolvedValue({ watch_state: 'not_watching' });
	repos.listCommitStatuses.mockResolvedValue([]);
	attachments.list.mockResolvedValue([]);
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
	document.body.innerHTML = '';
});

describe('the panel of an issue', () => {
	const open = (number: number) => setTestPage(`/alice/demo/issues/${number}`, { owner: 'alice', repo: 'demo', number: String(number) });
	const files = () => filesOf('.attachment-panel');

	function later<T>() {
		let resolve!: (value: T) => void;
		return { promise: new Promise<T>((done) => (resolve = done)), resolve: (value: T) => resolve(value) };
	}

	beforeEach(() => open(5));

	it('shows no file of the issue it showed before', async () => {
		const late = later<unknown>();
		attachments.list.mockReturnValueOnce(late.promise);
		rendered = await renderComponent(AttachmentPanelRouteHarness);
		attachments.list.mockResolvedValue([file(6)]);
		open(6);
		await settle();
		late.resolve([file(5)]);
		await settle();
		expect(files()).toEqual(['file-6.txt']);
	});

	it('puts a file into no other issue than the one it was uploaded to', async () => {
		const uploaded = later<unknown>();
		attachments.upload.mockReturnValueOnce(uploaded.promise);
		rendered = await renderComponent(AttachmentPanelRouteHarness);
		await choose('.attachment-panel', 'new.txt');
		attachments.list.mockResolvedValue([file(6)]);
		open(6);
		await settle();
		uploaded.resolve(file(7, 'new.txt'));
		await settle();
		expect(files()).toEqual(['file-6.txt']);
	});

	it('reads its files again when an upload overtook the read', async () => {
		const read = later<unknown>();
		attachments.list.mockReturnValueOnce(read.promise);
		rendered = await renderComponent(AttachmentPanelRouteHarness);
		attachments.list.mockResolvedValue([file(5), file(7, 'new.txt')]);
		attachments.upload.mockResolvedValue(file(7, 'new.txt'));
		await choose('.attachment-panel', 'new.txt');
		read.resolve([file(5)]);
		await settle();
		expect(files()).toEqual(['file-5.txt', 'new.txt']);
	});

	it('asks before a file is deleted, and deletes nothing once it shows another issue', async () => {
		attachments.list.mockResolvedValue([file(5)]);
		attachments.remove.mockResolvedValue(undefined);
		rendered = await renderComponent(AttachmentPanelRouteHarness);
		const remove = () => click(element(rendered!.container, '.attachment-panel li button'));
		await remove();
		expect(await answerConfirm(false)).toContain('file-5.txt');
		await remove();
		open(6);
		await settle();
		await answerConfirm();
		expect(attachments.remove).not.toHaveBeenCalled();
		await remove();
		await answerConfirm();
		expect(attachments.remove).toHaveBeenCalledWith('alice', 'demo', 'issues', 6, 5);
		expect(rendered.container.querySelectorAll('.attachment-panel li')).toHaveLength(0);
	});
});

describe('the files of the comments of an issue', () => {
	beforeEach(() => {
		setTestPage('/alice/demo/issues/5', { owner: 'alice', repo: 'demo', number: '5' });
		issues.get.mockResolvedValue({
			id: 50, repo_id: 1, number: 5, title: 'Issue', body: null, state: 'open', author_id: 1, author: 'alice',
			assignee_id: null, milestone_id: null, labels: [], created_at: at, updated_at: at, closed_at: null,
		});
		issues.comments.mockResolvedValue(manyComments());
	});

	it('are shown without a request for each comment', async () => {
		rendered = await renderComponent(IssuePage);

		expect(rendered.container.querySelectorAll('.comment')).toHaveLength(COMMENTS);
		expect(filesOf('#comment-1')).toEqual(['file-1001.txt']);
		expect(filesOf(`#comment-${COMMENTS}`)).toEqual([`file-${1000 + COMMENTS}.txt`]);
		expect(attachments.list.mock.calls).toEqual([['alice', 'demo', 'issues', 5]]);
	});

	it('change where they are shown', async () => {
		rendered = await renderComponent(IssuePage);
		attachments.upload.mockResolvedValue(file(7, 'new.txt'));
		await choose('#comment-2', 'new.txt');
		expect(attachments.upload).toHaveBeenCalledWith('alice', 'demo', 'issues/comments', 2, expect.any(File));
		expect(filesOf('#comment-2')).toEqual(['file-1002.txt', 'new.txt']);
		expect(filesOf('#comment-3')).toEqual(['file-1003.txt']);

		attachments.remove.mockResolvedValue(undefined);
		await click(element(rendered.container, '#comment-2 .attachment-panel li button'));
		await answerConfirm();
		expect(filesOf('#comment-2')).toEqual(['new.txt']);
		expect(issues.comments).toHaveBeenCalledTimes(1);
	});

	it('keep both of two changes that end at once', async () => {
		rendered = await renderComponent(IssuePage);
		let uploaded!: (item: unknown) => void;
		let removed!: (nothing: undefined) => void;
		attachments.upload.mockReturnValue(new Promise((resolve) => (uploaded = resolve)));
		attachments.remove.mockReturnValue(new Promise((resolve) => (removed = resolve)));
		await choose('#comment-2', 'new.txt');
		await click(element(rendered.container, '#comment-2 .attachment-panel li button'));
		await answerConfirm();
		uploaded(file(7, 'new.txt'));
		removed(undefined);
		await settle();
		expect(filesOf('#comment-2')).toEqual(['new.txt']);
	});

	it('stay after a refusal, which is said', async () => {
		rendered = await renderComponent(IssuePage);
		attachments.remove.mockRejectedValue(new Error('refused'));
		await click(element(rendered.container, '#comment-2 .attachment-panel li button'));
		await answerConfirm();
		expect(filesOf('#comment-2')).toEqual(['file-1002.txt']);
		expect(element(rendered.container, '#comment-2').textContent).toContain('refused');
	});

	it('are read again when the change overtook a read of the comments', async () => {
		let answer!: (value: unknown) => void;
		issues.comments.mockResolvedValueOnce([comment(1)]);
		rendered = await renderComponent(IssuePage);
		// Saving the assignee reads the comments again.
		issues.comments.mockReturnValueOnce(new Promise((resolve) => (answer = resolve)));
		issues.comments.mockResolvedValue([comment(1, { attachments: [file(1001), file(7, 'new.txt')] })]);
		issues.update.mockResolvedValue({ ...(await issues.get()) });
		await click(element(rendered.container, '.save-links'));

		attachments.upload.mockResolvedValue(file(7, 'new.txt'));
		await choose('#comment-1', 'new.txt');
		answer([comment(1)]);
		await settle();
		expect(filesOf('#comment-1')).toEqual(['file-1001.txt', 'new.txt']);
	});
});

describe('the files of the comments of a pull request', () => {
	beforeEach(() => {
		setTestPage('/alice/demo/pulls/3', { owner: 'alice', repo: 'demo', number: '3' });
		pulls.get.mockResolvedValue({
			id: 30, number: 3, title: 'Pull', body: '', state: 'open', is_draft: false, author: 'alice', created_at: at,
			head_branch: 'feature', base_branch: 'main', head_repo_id: null, head_sha: 'head', ci_approved_sha: null,
			auto_merge_enabled: false, auto_merge_strategy: 'merge',
		});
		pulls.diff.mockResolvedValue({
			head_sha: 'head', files_changed: [], stats: { files_changed: 0, total_additions: 0, total_deletions: 0 },
		});
		reviews.requestedReviewers.mockResolvedValue([]);
		pulls.mergeQueue.mockResolvedValue([]);
		reviews.list.mockResolvedValue([]);
		reviews.timeline.mockResolvedValue([]);
		const line = { path: 'a.rs', line: 1, side: 'RIGHT', suggestion: null };
		reviews.comments.mockResolvedValue(
			manyComments().map((each) => ({ ...each, ...line, reply_to_id: each.id % 2 === 0 ? each.id - 1 : null })),
		);
	});

	it('are shown without a request for each comment, replies included', async () => {
		rendered = await renderComponent(PullRequestPage);

		const shown = Array.from(rendered.container.querySelectorAll('.review-threads .attachment-panel li a')).map((link) => link.textContent);
		expect(shown).toEqual(manyComments().map((each) => each.attachments[0].name));
		expect(attachments.list.mock.calls).toEqual([['alice', 'demo', 'pulls', 3]]);
	});
});
