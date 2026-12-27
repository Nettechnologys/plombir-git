import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import RepositoryPage from '../routes/[owner]/[repo]/+page.svelte';
import BlobPage from '../routes/[owner]/[repo]/blob/[...path]/+page.svelte';
import WikiPage from '../routes/[owner]/[repo]/wiki/[title]/+page.svelte';
import { setTestPage } from './test/app';
import { repos, resetTestClient, wiki } from './test/client';
import { button, click, element, renderComponent, settle, type RenderedComponent } from './test/render';

// A README and a Markdown file have headings that can be linked to, as a wiki
// page has (`wikiHeadings.test.ts`).

let rendered: RenderedComponent | undefined;
let revealed: Element[];

beforeEach(() => {
	resetTestClient();
	repos.get.mockResolvedValue({ id: 1, name: 'demo', default_branch: 'main', viewer_permission: 'read' });
	repos.branches.mockResolvedValue([{ name: 'main', is_default: true }]);
	repos.log.mockResolvedValue({ commits: [] });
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

const blobOf = (path: string, content: string) => ({
	path, sha: 'a1', size: content.length, content, encoding: 'utf-8', is_binary: false,
});

const pages = {
	README: async (content: string) => {
		repos.tree.mockResolvedValue({ entries: [{ name: 'README.md', kind: 'blob', size: content.length }] });
		repos.blob.mockResolvedValue(blobOf('README.md', content));
		setTestPage('/alice/demo', { owner: 'alice', repo: 'demo' });
		rendered = await renderComponent(RepositoryPage);
		await settle();
	},
	'Markdown file': async (content: string) => {
		repos.blob.mockResolvedValue(blobOf('docs/guide.md', content));
		setTestPage('/alice/demo/blob/docs/guide.md', { owner: 'alice', repo: 'demo', path: 'docs/guide.md' });
		rendered = await renderComponent(BlobPage);
		await settle();
	},
};

const text = () => element(rendered!.container, '.markdown-body');

async function goTo(hash: string) {
	window.location.hash = hash;
	window.dispatchEvent(new HashChangeEvent('hashchange'));
	await settle();
}

describe.each(Object.entries(pages))('the headings of a %s', (_name, show) => {
	it('are found by the links of the text', async () => {
		await show('- [Install](#install)\n- [Как начать](#как-начать)\n\n# Install\n\n## Как начать');
		expect(revealed).toEqual([]);
		for (const link of Array.from(text().querySelectorAll('a'))) await goTo(link.hash);
		expect(revealed).toEqual(Array.from(text().querySelectorAll('h1, h2')));
	});

	it('are found by the address the page was opened with, and get the focus', async () => {
		window.location.hash = '#use-it';
		await show('# Install\n\n## Use it');
		const use = element(text(), 'h2');
		expect(revealed).toEqual([use]);
		expect(document.activeElement).toBe(use);
	});

	it('are found by the names GitHub gives them, in capitals or not', async () => {
		await show(
			'[a](#Install) [b](#УСТАНОВКА) [c](#-быстрый-старт) [d](#️-settings) [e](#dont-panic) [f](#c--rust) [g](#-1)\n\n'
				+ "## Install\n\n## Установка\n\n## 🚀 Быстрый старт\n\n## ⚙️ Settings\n\n## Don't panic\n\n## C & Rust\n\n"
				+ '## 🚀\n\n## 🔥 ',
		);
		for (const link of Array.from(text().querySelectorAll('a'))) {
			await goTo(link.hash);
			expect(revealed.length, link.textContent!).toBeGreaterThan(0);
		}
		const headings = Array.from(text().querySelectorAll('h2'));
		expect(revealed.slice(0, 6)).toEqual(headings.slice(0, 6));
		revealed = [];
		await goTo('#INSTALL');
		expect(revealed).toEqual([headings[0]]);
	});

	it('never take the id of something on the page, and a link finds nothing else', async () => {
		await show('# confirm-modal-title\n\n# clone-dropdown');
		expect(Array.from(text().querySelectorAll('h1')).map((heading) => heading.id)).toEqual([
			'user-content-confirm-modal-title',
			'user-content-clone-dropdown',
		]);
		text().insertAdjacentHTML('afterend', '<p id="elsewhere"></p>');
		await goTo('#elsewhere');
		expect(revealed).toEqual([]);
	});
});

const pagesOfText = {
	...pages,
	'wiki page': async (content: string) => {
		wiki.list.mockResolvedValue([]);
		wiki.get.mockResolvedValue({ title: 'Home', content, version: 1, updated_at: '2026-12-26T12:00:00Z' });
		setTestPage('/alice/demo/wiki/Home', { owner: 'alice', repo: 'demo', title: 'Home' });
		rendered = await renderComponent(WikiPage);
		await settle();
	},
};

describe.each(Object.entries(pagesOfText))('the places that the text of a %s names', (_name, show) => {
	const place = (name: string) => element(text(), `[id="user-content-${name}"]`);

	it('are found by the links of the text and by the address', async () => {
		await show(
			'[a](#install) [b](#set-up) [c](#part) [d](#ru)\n\n<a name="install"></a>\n\n'
				+ '## <a id="set-up"></a>How to begin\n\n<div id="part">\n\ntext\n\n</div>\n\n'
				+ '<h2 id="ru">Установка</h2>',
		);
		const places = [place('install'), place('set-up'), place('part'), place('установка')];
		for (const link of Array.from(text().querySelectorAll('a[href]'))) {
			await goTo((link as HTMLAnchorElement).hash);
		}
		expect(revealed).toEqual(places);

		await goTo('#install');
		expect(document.activeElement).toBe(places[0]);
		await goTo('#user-content-install');
		await goTo('#ru');
		await goTo('#user-content-ru');
		expect(revealed.slice(4)).toEqual([places[0], places[0], places[3], places[3]]);
	});

	it('go before what a heading was once called, not before what it is called', async () => {
		await show('# Usage\n\n<a name="usage"></a>\n\n## Установка Docker\n\n<a name="docker"></a>');
		await goTo('#usage');
		await goTo('#docker');
		expect(revealed).toEqual([element(text(), 'h1'), place('docker')]);
	});

	it('never take the id of something on the page', async () => {
		await show('<a name="clone-dropdown"></a><a id="confirm-modal-title"></a><p id="L1">x</p>');
		for (const name of ['clone-dropdown', 'confirm-modal-title', 'L1']) {
			expect(text().querySelector(`[id="${name}"], [name="${name}"]`)).toBeNull();
			expect(place(name)).not.toBeNull();
		}
	});
});

it('a link to a heading of another file leads to its page with the heading in the address', async () => {
	await pages.README('[Set up](docs/guide.md#set-up)');
	expect(element(text(), 'a').getAttribute('href')).toBe('/alice/demo/blob/docs/guide.md#set-up');
});

it('whoever comes back from the source of a file stays where they were', async () => {
	window.location.hash = '#install';
	await pages['Markdown file']('# Install');
	expect(revealed).toHaveLength(1);
	await click(button(rendered!.container, 'Raw'));
	expect(rendered!.container.querySelector('.markdown-body')).toBeNull();
	await click(button(rendered!.container, 'Rendered'));
	await settle();
	expect(text().querySelector('h1')).not.toBeNull();
	expect(revealed).toHaveLength(1);
});

it('the next file finds its own heading', async () => {
	window.location.hash = '#install';
	await pages['Markdown file']('# Install');
	repos.blob.mockResolvedValue(blobOf('docs/other.md', '# Other\n\n## Install'));
	setTestPage('/alice/demo/blob/docs/other.md#install', { owner: 'alice', repo: 'demo', path: 'docs/other.md' });
	await settle();
	expect(revealed).toHaveLength(2);
	expect(revealed[1]).toBe(element(text(), 'h2'));
});
