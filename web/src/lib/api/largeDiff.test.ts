import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// card_9eb4da06959c: the server leaves out what is too large. A reviewer who is not
// told takes the part they see for the whole change.
vi.mock('#lib/stores/auth.svelte', async (importOriginal) => ({
	...(await importOriginal<typeof import('#lib/stores/auth.svelte')>()),
	isLoggedIn: () => true,
	getUser: () => ({ id: 1, username: 'alice', email: '', is_admin: false, display_name: null }),
}));

import DiffFileList from '../components/DiffFileList.svelte';
import PullRequestPage from '../../routes/[owner]/[repo]/pulls/[number]/+page.svelte';
import en from '../i18n/translations/en.json';
import { setTestPage } from '../test/app';
import { attachments, pulls, repos, resetTestClient, reviews } from '../test/client';
import { click, renderComponent, settle, type RenderedComponent } from '../test/render';

let rendered: RenderedComponent | undefined;

function file(path: string, overrides: Record<string, unknown> = {}) {
	return {
		path,
		status: 'added',
		additions: 1,
		deletions: 0,
		patch: null,
		patch_omitted: null,
		lines: [{ kind: 'addition' as const, content: `text of ${path}`, old_line: null, new_line: 1 }],
		...overrides,
	};
}

const omitted = (reason: string) => ({ additions: 0, patch_omitted: reason, lines: [] });

function diff(overrides: Record<string, unknown> = {}) {
	return {
		base_branch: 'main',
		head_branch: 'feature',
		base_sha: 'base',
		head_sha: 'head',
		files_changed: [
			file('a.txt'),
			file('large.txt', omitted('file_too_large')),
			file('late.txt', omitted('diff_too_large')),
		],
		stats: { total_additions: 1, total_deletions: 0, files_changed: 3 },
		truncated: true,
		truncation_reason: 'diff_too_large',
		files_complete: true,
		...overrides,
	};
}

async function openPullRequest(answer: unknown): Promise<HTMLElement> {
	pulls.diff.mockResolvedValue(answer);
	rendered = await renderComponent(PullRequestPage);
	await settle();
	const tab = Array.from(rendered.container.querySelectorAll('button')).find((button) =>
		button.textContent?.trim().startsWith(en.pulls.tabs.changes),
	);
	await click(tab!);
	return rendered.container;
}

async function openList(answer: unknown): Promise<HTMLElement> {
	rendered = await renderComponent(DiffFileList, { diff: answer });
	return rendered.container;
}

beforeEach(() => {
	vi.clearAllMocks();
	resetTestClient();
	setTestPage('/alice/demo/pulls/7', { owner: 'alice', repo: 'demo', number: '7' });
	repos.get.mockResolvedValue({ default_branch: 'main', viewer_permission: 'write' });
	repos.starred.mockResolvedValue({ starred: false });
	repos.watchStatus.mockResolvedValue({ watch_state: 'not_watching' });
	pulls.get.mockResolvedValue({
		id: 17,
		number: 7,
		title: 'Add large files',
		body: '',
		state: 'open',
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
	});
	pulls.mergeQueue.mockResolvedValue([]);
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

describe.each([
	['the pull request page', openPullRequest],
	['the list of a commit and a comparison', openList],
])('a large diff on %s', (_where, open) => {
	it('names each file whose patch was left out, without counts nobody made', async () => {
		const container = await open(diff());

		expect(container.querySelector('.diff-truncated')?.textContent).toContain(
			en.pulls.compare.patches_left_out,
		);
		const [shown, large, late] = Array.from(container.querySelectorAll('.diff-file'));
		expect(shown.textContent).toContain('text of a.txt');
		expect(shown.textContent).toContain('+1');
		expect(large.textContent).toContain(en.pulls.compare.file_too_large);
		expect(large.textContent).not.toContain('+0');
		expect(late.textContent).toContain(en.pulls.compare.diff_too_large);
	});

	it('says how many files are not listed', async () => {
		const container = await open(
			diff({
				files_changed: [file('a.txt')],
				stats: { total_additions: 1, total_deletions: 0, files_changed: 1200 },
				truncation_reason: 'too_many_files',
				files_complete: false,
			}),
		);

		const note = container.querySelector('.diff-truncated')?.textContent;
		expect(note).toContain('first 1 of 1200');
	});

	it('says that there are more changed files than were counted', async () => {
		const container = await open(
			diff({
				files_changed: [file('a.txt')],
				stats: { total_additions: 0, total_deletions: 0, files_changed: 200000, at_least: true },
				truncation_reason: 'too_many_files',
				files_complete: false,
			}),
		);

		expect(container.querySelector('.diff-truncated')?.textContent).toContain('first 1 of 200000+');
	});

	it('says that the lines were counted without .gitattributes', async () => {
		const container = await open(
			diff({
				files_changed: [file('a.txt')],
				stats: { total_additions: 1, total_deletions: 0, files_changed: 1, attributes_ignored: true },
				truncated: false,
				truncation_reason: null,
			}),
		);

		expect(container.querySelector('.attributes-ignored')?.textContent).toBe(
			en.pulls.compare.attributes_ignored,
		);
	});

	it('says nothing about a diff that is all there', async () => {
		const container = await open(
			diff({ files_changed: [file('a.txt')], truncated: false, truncation_reason: null }),
		);

		expect(container.querySelector('.diff-file')).not.toBeNull();
		expect(container.querySelector('.diff-truncated')).toBeNull();
	});
});
