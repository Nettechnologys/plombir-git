import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import BlobPage from '../../routes/[owner]/[repo]/blob/[...path]/+page.svelte';
import EditFilePage from '../../routes/[owner]/[repo]/edit/[...path]/+page.svelte';
import { navigation, setTestPage } from '../test/app';
import { repos, resetTestClient } from '../test/client';
import { click, element, input, renderComponent, settle, type RenderedComponent } from '../test/render';

// F58: the blob API answers with JSON text, so a CP1251 file arrives with every
// Cyrillic byte replaced by U+FFFD. Both pages took that text for the file, and
// saving it committed the replacement characters over the original bytes.

const NOTICE = 'This file is not UTF-8 text.';

let rendered: RenderedComponent | undefined;

function blob(lossy: boolean) {
	return {
		path: 'readme.txt',
		name: 'readme.txt',
		sha: 'c'.repeat(40),
		size: 30,
		content: '\ufffd\ufffd\ufffd, plain ascii line\n',
		encoding: 'utf-8',
		is_binary: false,
		too_large: false,
		lossy,
	};
}

async function open(page: typeof BlobPage | typeof EditFilePage, route: 'blob' | 'edit') {
	setTestPage(`/alice/demo/${route}/readme.txt?ref=main`, {
		owner: 'alice',
		repo: 'demo',
		path: 'readme.txt',
	});
	rendered = await renderComponent(page);
	await settle();
	return rendered.container;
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
	repos.saveContent.mockResolvedValue({});
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
});

describe('a file that is not UTF-8', () => {
	it('is shown with a warning and without a way into the editor', async () => {
		repos.blob.mockResolvedValue(blob(true));
		const page = await open(BlobPage, 'blob');

		expect(page.querySelector('a[href*="/edit/"]')).toBeNull();
		expect(page.querySelector('.warning-banner')?.textContent).toContain(NOTICE);
		expect(page.querySelector('.code-view')?.textContent).toContain('plain ascii line');
	});

	it('cannot be saved from the editor opened by its URL', async () => {
		repos.blob.mockResolvedValue(blob(true));
		const page = await open(EditFilePage, 'edit');

		expect(page.querySelector('.warning-message')?.textContent).toContain(NOTICE);
		expect(element<HTMLTextAreaElement>(page, '#file-content').disabled).toBe(true);
		const save = element<HTMLButtonElement>(page, '.form-actions .btn-primary');
		expect(save.disabled).toBe(true);
		await click(save);
		expect(repos.saveContent).not.toHaveBeenCalled();
	});

	it('is told apart from UTF-8 text that contains U+FFFD itself', async () => {
		repos.blob.mockResolvedValue(blob(false));
		const view = await open(BlobPage, 'blob');
		expect(view.querySelector('a[href*="/edit/"]')).not.toBeNull();
		expect(view.querySelector('.warning-banner')).toBeNull();
		await rendered?.destroy();

		const page = await open(EditFilePage, 'edit');
		await input(element(page, '#file-content'), 'still \ufffd\n');
		await click(element(page, '.form-actions .btn-primary'));
		expect(repos.saveContent).toHaveBeenCalledWith('alice', 'demo', 'readme.txt', {
			branch: 'main',
			content: 'still \ufffd\n',
			message: 'Update readme.txt',
			sha: 'c'.repeat(40),
		});
	});
});
