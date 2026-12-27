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

	it('keep their words in any script, and the links that were made without', async () => {
		const shown = await show(
			'[one](#1) [docker](#docker) [new](#настройка-docker)\n\n'
				+ '## Шаг 1: Установка\n\n## Установка Docker\n\n## Настройка Docker\n\n## Docker\n\n## Café',
		);
		const [step, install, setUp, docker, cafe] = Array.from(shown.querySelectorAll('h2'));
		expect([step, install, setUp, docker, cafe].map((heading) => heading.id)).toEqual([
			'user-content-шаг-1-установка',
			'user-content-установка-docker',
			'user-content-настройка-docker',
			'user-content-docker-3',
			'user-content-café',
		]);
		const links = Array.from(shown.querySelectorAll('a')).map((link) => decodeURIComponent(link.hash));
		expect(links).toEqual([`#${step.id}`, `#${install.id}`, `#${setUp.id}`]);

		await goTo('#1');
		await goTo('#docker');
		await goTo('#user-content-docker-2');
		await goTo('#docker-3');
		await goTo('#caf');
		await goTo(`#${encodeURIComponent('установка-docker')}`);
		expect(revealed).toEqual([step, install, setUp, docker, cafe, install]);
	});

	it('never take the name that already leads to another', async () => {
		const shown = await show('# Установка\n\n# Установка\n\n# Установка 2');
		const [, second, third] = Array.from(shown.querySelectorAll('h1'));
		expect(third.id).toBe('user-content-установка-2-2');

		await goTo(`#${encodeURIComponent('установка-2')}`);
		await goTo('#2');
		expect(revealed).toEqual([second, third]);
	});

	it('get the focus, so that a keyboard goes on from there', async () => {
		window.location.hash = '#install';
		const shown = await show('# Install\n\n[text](/a)\n\n# Use it');
		const [install, use] = Array.from(shown.querySelectorAll('h1'));
		expect(document.activeElement).toBe(install);

		await goTo('#use-it');
		expect(document.activeElement).toBe(use);

		const entry = button(rendered!.container, 'Install');
		entry.focus();
		await click(entry);
		expect(document.activeElement).toBe(install);
		// By a script only: the heading is no stop for the Tab key.
		expect(install.tabIndex).toBe(-1);
	});

	it('are listed only beside the text they are in', async () => {
		wiki.history.mockResolvedValue([]);
		await show('# Install');
		const listed = () => rendered!.container.querySelectorAll('.toc-link').length;
		expect(listed()).toBe(1);

		await click(button(rendered!.container, 'History'));
		await settle();
		expect(listed()).toBe(0);
		await click(button(rendered!.container, 'History'));
		expect(listed()).toBe(1);

		await click(button(rendered!.container, 'Edit'));
		expect(listed()).toBe(0);
		await click(button(rendered!.container, 'Cancel'));
		expect(listed()).toBe(1);
	});

	it('are found once the text is back, if it was not there when the address changed', async () => {
		await show('# Install');
		await click(button(rendered!.container, 'Edit'));
		await goTo('#install');
		expect(revealed).toEqual([]);

		await click(button(rendered!.container, 'Cancel'));
		await settle();
		expect(revealed).toEqual([element(rendered!.container, '.wiki-content h1')]);

		await click(button(rendered!.container, 'Edit'));
		await click(button(rendered!.container, 'Cancel'));
		await settle();
		expect(revealed).toHaveLength(1);
	});

	it('do not take the focus out of a dialog that is open', async () => {
		await show('# Install');
		await click(button(rendered!.container, 'Delete'));
		const dialog = element<HTMLElement>(document, '[role="dialog"]');
		await goTo('#install');
		expect(revealed).toEqual([]);
		expect(dialog.contains(document.activeElement)).toBe(true);

		document.activeElement!.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
		await settle();
		expect(document.querySelector('[role="dialog"]')).toBeNull();
		await click(button(rendered!.container, 'Install'));
		expect(document.activeElement).toBe(element(rendered!.container, '.wiki-content h1'));
	});

	it('are found by the links of the text also when one is called like the id of another', async () => {
		const shown = await show('[one](#foo) [two](#user-content-foo)\n\n# foo\n\n# user-content-foo');
		const [one, two] = Array.from(shown.querySelectorAll('h1'));
		for (const link of Array.from(shown.querySelectorAll('a'))) await goTo(link.hash);
		// The link that was there before ids had a prefix.
		await goTo('#user-content-foo');
		expect(revealed).toEqual([one, two, two]);
	});

	it('keep the marks of their letters, however those are written', async () => {
		const shown = await show(
			'[down](#cafe\u0301)\n\n# Cafe\u0301\n\n# नमस्ते\n\n# ⚙️ Setup\n\n# 1️⃣ First',
		);
		const [cafe, namaste, setUp, first] = Array.from(shown.querySelectorAll('h1'));
		expect([cafe, namaste, setUp, first].map((heading) => heading.id)).toEqual([
			'user-content-caf\u00e9',
			'user-content-नमस्ते',
			'user-content-setup',
			'user-content-1-first',
		]);
		expect(decodeURIComponent(element<HTMLAnchorElement>(shown, 'a').hash)).toBe(`#${cafe.id}`);

		await goTo(`#${encodeURIComponent('cafe\u0301')}`);
		await goTo('#cafe');
		await goTo(`#${encodeURIComponent('नमस-त')}`);
		expect(revealed).toEqual([cafe, cafe, namaste]);
	});
});
