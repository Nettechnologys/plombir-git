import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import BlobPage from '../../routes/[owner]/[repo]/blob/[...path]/+page.svelte';
import EditFilePage from '../../routes/[owner]/[repo]/edit/[...path]/+page.svelte';
import NewFilePage from '../../routes/[owner]/[repo]/new/+page.svelte';
import { navigation, setTestPage } from '../test/app';
import { repos, resetTestClient } from '../test/client';
import { check, click, element, input, renderComponent, settle, type RenderedComponent } from '../test/render';

// card_843fb75f436b: editing a file while looking at the tag `v1.0` offered
// `v1.0` as the branch to commit to and made a branch of that name; a new
// branch always started from the default one; and a misspelt name was simply
// one more branch.

const SHA = 'c'.repeat(40);
const TAGGED = 'd'.repeat(40);

let rendered: RenderedComponent | undefined;

async function open(page: typeof BlobPage | typeof EditFilePage, route: 'blob' | 'edit', ref: string) {
	setTestPage(`/alice/demo/${route}/notes.md?ref=${ref}`, {
		owner: 'alice',
		repo: 'demo',
		path: 'notes.md',
	});
	rendered = await renderComponent(page);
	await settle();
	return rendered.container;
}

function target(page: ParentNode): HTMLInputElement {
	return element<HTMLInputElement>(page, '#target-branch');
}

async function save(page: ParentNode) {
	await click(element(page, '.form-actions .btn-primary'));
}

beforeEach(() => {
	resetTestClient();
	navigation.goto.mockReset();
	repos.get.mockResolvedValue({
		id: 1,
		name: 'demo',
		default_branch: 'main',
		stars_count: 0,
		is_private: false,
		created_at: '2026-12-26T00:00:00Z',
		viewer_permission: 'write',
	});
	repos.branches.mockResolvedValue([
		{ name: 'main', is_default: true },
		{ name: 'develop', is_default: false },
	]);
	repos.blob.mockResolvedValue({
		path: 'notes.md',
		name: 'notes.md',
		sha: SHA,
		size: 4,
		content: 'old\n',
		encoding: 'utf-8',
		is_binary: false,
	});
	repos.saveContent.mockResolvedValue({});
	repos.deleteContent.mockResolvedValue({});
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
});

describe('the branch an edit is committed to', () => {
	it('is the viewed one, with nothing to confirm', async () => {
		const page = await open(EditFilePage, 'edit', 'develop');
		expect(target(page).value).toBe('develop');
		expect(page.querySelector('#create-branch')).toBeNull();

		await input(element(page, '#file-content'), 'new\n');
		await save(page);
		expect(repos.saveContent).toHaveBeenCalledWith('alice', 'demo', 'notes.md', {
			branch: 'develop',
			content: 'new\n',
			message: 'Update notes.md',
			sha: SHA,
		});
	});

	it.each(['v1.0', TAGGED])('is asked for when %s is viewed', async (ref) => {
		const page = await open(EditFilePage, 'edit', ref);
		expect(target(page).value).toBe('');
		expect(page.querySelector('.warning-message')?.textContent).toContain(ref);
		await input(element(page, '#file-content'), 'new\n');
		await save(page);
		expect(repos.saveContent).not.toHaveBeenCalled();

		await input(target(page), 'hotfix');
		await check(element(page, '#create-branch'), true);
		await save(page);
		expect(repos.saveContent).toHaveBeenCalledWith('alice', 'demo', 'notes.md', {
			branch: 'hotfix',
			from: ref,
			content: 'new\n',
			message: 'Update notes.md',
			sha: SHA,
		});
	});

	it('is not created by a misspelt name', async () => {
		const page = await open(EditFilePage, 'edit', 'develop');
		await input(element(page, '#file-content'), 'new\n');
		await input(target(page), 'develpo');
		await save(page);
		expect(repos.saveContent).not.toHaveBeenCalled();
		expect(page.querySelector('.error-message')?.textContent).toContain('develpo');

		// The tick is for the name it was given to, not for the next one.
		await check(element(page, '#create-branch'), true);
		await input(target(page), 'develpp');
		await save(page);
		expect(repos.saveContent).not.toHaveBeenCalled();
	});

	it('is created from the viewed branch once that is confirmed', async () => {
		setTestPage('/alice/demo/new?path=notes.md&ref=develop', { owner: 'alice', repo: 'demo' });
		rendered = await renderComponent(NewFilePage);
		await settle();
		const page = rendered.container;
		await input(element(page, '#file-content'), 'new\n');
		await input(target(page), 'topic');
		await check(element(page, '#create-branch'), true);
		await save(page);
		expect(repos.saveContent).toHaveBeenCalledWith('alice', 'demo', 'notes.md', {
			branch: 'topic',
			from: 'develop',
			content: 'new\n',
			message: 'Create notes.md',
		});
	});

	it('is left to the server when the branches cannot be read', async () => {
		repos.branches.mockRejectedValue(new Error('HTTP 503'));
		const page = await open(EditFilePage, 'edit', 'develop');
		await input(element(page, '#file-content'), 'new\n');
		await input(target(page), 'topic');
		await save(page);
		expect(repos.saveContent).toHaveBeenCalledOnce();
		expect(repos.saveContent.mock.calls[0][3].from).toBeUndefined();
	});

	it('says that another branch has another version, not that the page is stale', async () => {
		repos.saveContent.mockRejectedValue(new Error('file SHA mismatch: expected c, got d'));
		const page = await open(EditFilePage, 'edit', 'develop');
		await input(element(page, '#file-content'), 'new\n');
		await input(target(page), 'main');
		await save(page);
		expect(page.querySelector('.error-message')?.textContent).toContain('main');
		expect(page.querySelector('.conflict-message')).toBeNull();
	});
});

describe('deleting a file', () => {
	it.each(['v1.0', TAGGED])('needs a branch when %s is viewed', async (ref) => {
		const page = await open(BlobPage, 'blob', ref);
		await click(element(page, '.file-actions .danger'));
		await settle();
		expect(page.querySelector('.delete-panel')?.textContent).toContain(ref);
		expect(page.querySelector('.delete-actions .btn-danger')).toBeNull();
		expect(repos.deleteContent).not.toHaveBeenCalled();
	});

	it('is offered on a branch', async () => {
		const page = await open(BlobPage, 'blob', 'develop');
		await click(element(page, '.file-actions .danger'));
		await settle();
		await click(element(page, '.delete-actions .btn-danger'));
		expect(repos.deleteContent).toHaveBeenCalledOnce();
	});
});
