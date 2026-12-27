import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import WikiPage from '../routes/[owner]/[repo]/wiki/[title]/+page.svelte';
import { setTestPage } from './test/app';
import { repos, resetTestClient, wiki } from './test/client';
import { button, click, element, renderComponent, settle, type RenderedComponent } from './test/render';

// The headings of a wiki page can be linked to, and whoever writes the page
// chooses their words. What the page itself finds by an id is never one of them.

let rendered: RenderedComponent | undefined;
let revealed: Element[];

beforeEach(() => {
	resetTestClient();
	repos.get.mockResolvedValue({ default_branch: 'main', viewer_permission: 'write' });
	wiki.list.mockResolvedValue([]);
	revealed = [];
	Element.prototype.scrollIntoView = function (this: Element) {
		revealed.push(this);
	};
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
	window.location.hash = '';
	Reflect.deleteProperty(Element.prototype, 'scrollIntoView');
});

async function show(content: string): Promise<HTMLElement> {
	wiki.get.mockResolvedValue({ title: 'Home', content, version: 1, updated_at: '2026-12-26T12:00:00Z' });
	setTestPage('/alice/demo/wiki/Home', { owner: 'alice', repo: 'demo', title: 'Home' });
	rendered = await renderComponent(WikiPage);
	await settle();
	return element(rendered.container, '.wiki-content');
}

async function goTo(hash: string) {
	window.location.hash = hash;
	window.dispatchEvent(new HashChangeEvent('hashchange'));
	await settle();
}

describe('the headings of a wiki page', () => {
	it('never take the id of something on the page', async () => {
		const shown = await show('# confirm-modal-title\n\n# sudo-password\n\n# clone-dropdown');
		const ids = Array.from(shown.querySelectorAll('h1')).map((heading) => heading.id);
		expect(ids).toEqual([
			'user-content-confirm-modal-title',
			'user-content-sudo-password',
			'user-content-clone-dropdown',
		]);

		await click(button(rendered!.container, 'Delete'));
		const dialog = element(document, '[aria-labelledby="confirm-modal-title"]');
		expect(dialog.contains(document.getElementById('confirm-modal-title'))).toBe(true);
	});

	it('are found by the link to them, when the page opens and later', async () => {
		window.location.hash = '#install';
		const shown = await show('# Install\n\ntext\n\n## Установка\n\n## Use it');
		const [install, russian, use] = Array.from(shown.querySelectorAll('h1, h2'));
		expect(revealed).toEqual([install]);

		await goTo('#use-it');
		await goTo('#user-content-use-it');
		await goTo(`#${encodeURIComponent('установка')}`);
		expect(revealed).toEqual([install, use, use, russian]);
	});

	it('are the only thing such a link finds', async () => {
		const shown = await show('# Install');
		shown.insertAdjacentHTML('afterend', '<p id="elsewhere"></p>');
		await goTo('#elsewhere');
		await goTo('#%');
		expect(revealed).toEqual([]);
	});

	it('are found by the links of the text and by the contents', async () => {
		const shown = await show('[down](#use-it) and [away](#nowhere)\n\n# Use it');
		const links = Array.from(shown.querySelectorAll('a')).map((link) => link.getAttribute('href'));
		expect(links).toEqual(['#user-content-use-it', '#nowhere']);

		await click(button(rendered!.container, 'Use it'));
		expect(revealed).toEqual([element(shown, 'h1')]);
	});

	it('are listed as they are shown, each with an id of its own', async () => {
		const shown = await show(
			'```bash\n# a comment\n```\n\n# Usage\n\nUsage\n=====\n\n## Usage 2\n\n### **Bold** `code`\n\n# ![](x.png)',
		);
		const contents = Array.from(rendered!.container.querySelectorAll('.toc-link'));
		expect(contents.map((entry) => entry.textContent?.trim())).toEqual([
			'Usage', 'Usage', 'Usage 2', 'Bold code',
		]);
		const ids = Array.from(shown.querySelectorAll('h1, h2, h3')).map((heading) => heading.id);
		expect(ids).toEqual([
			'user-content-usage', 'user-content-usage-3', 'user-content-usage-2', 'user-content-bold-code', '',
		]);
	});
});
