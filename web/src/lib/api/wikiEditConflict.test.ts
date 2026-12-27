import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import WikiIndexPage from '../../routes/[owner]/[repo]/wiki/+page.svelte';
import WikiPage from '../../routes/[owner]/[repo]/wiki/[title]/+page.svelte';
import { setTestPage } from '../test/app';
import { ApiError, repos, resetTestClient, wiki } from '../test/client';
import {
	answerConfirm,
	button,
	click,
	element,
	input,
	renderComponent,
	settle,
	type RenderedComponent,
} from '../test/render';

const updated_at = '2026-12-26T12:00:00Z';

let rendered: RenderedComponent | undefined;

beforeEach(() => {
	resetTestClient();
	repos.get.mockResolvedValue({ viewer_permission: 'write' });
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
});

function text(): HTMLTextAreaElement {
	return element<HTMLTextAreaElement>(rendered!.container, '.edit-area textarea');
}

describe('an edit of a wiki page somebody else changed meanwhile', () => {
	beforeEach(async () => {
		wiki.list.mockResolvedValue([]);
		wiki.get
			.mockResolvedValueOnce({ title: 'Home', content: 'as I read it', version: 3, updated_at })
			.mockResolvedValue({ title: 'Home', content: 'as they left it', version: 4, updated_at });
		wiki.update.mockRejectedValueOnce(new ApiError('the page was changed', 409));
		setTestPage('/alice/demo/wiki/Home', { owner: 'alice', repo: 'demo', title: 'Home' });
		rendered = await renderComponent(WikiPage);

		await click(button(rendered.container, 'Edit'));
		await input(text(), 'as I want it');
		await click(button(rendered.container, 'Save'));
		await settle();
	});

	it('is sent with the version it was made of, and keeps its text', () => {
		expect(wiki.update).toHaveBeenCalledExactlyOnceWith('alice', 'demo', 'Home', 'as I want it', 3);
		expect(text().value).toBe('as I want it');
		expect(element(rendered!.container, '.conflict').textContent).toContain('as they left it');
	});

	it('replaces the other one only when the person says so, and only that one', async () => {
		wiki.update.mockResolvedValueOnce({});
		await click(button(rendered!.container, 'Save over the new version'));
		await settle();

		expect(wiki.update).toHaveBeenLastCalledWith('alice', 'demo', 'Home', 'as I want it', 4);
		expect(rendered!.container.querySelector('.edit-area')).toBeNull();
	});

	it('leaves the page as they left it when it is given up', async () => {
		await click(button(rendered!.container, 'Cancel'));
		await settle();

		expect(wiki.update).toHaveBeenCalledOnce();
		expect(element(rendered!.container, '.wiki-content').textContent).toContain('as they left it');
	});
});

describe('a restored version of a wiki page somebody else changed meanwhile', () => {
	it('is refused once, and then replaces what the person sees', async () => {
		wiki.list.mockResolvedValue([]);
		wiki.get
			.mockResolvedValueOnce({ title: 'Home', content: 'as I read it', version: 3, updated_at })
			.mockResolvedValue({ title: 'Home', content: 'as they left it', version: 4, updated_at });
		wiki.history.mockResolvedValue([{ id: 1, version: 1, content: 'the first', created_at: updated_at }]);
		wiki.revision.mockResolvedValue({ id: 1, version: 1, content: 'the first' });
		wiki.update.mockRejectedValueOnce(new ApiError('the page was changed', 409)).mockResolvedValue({});
		setTestPage('/alice/demo/wiki/Home', { owner: 'alice', repo: 'demo', title: 'Home' });
		rendered = await renderComponent(WikiPage);
		await click(button(rendered.container, 'History'));
		await click(element(rendered.container, '.revision-header'));

		await click(button(rendered.container, 'Restore this version'));
		await answerConfirm(true);
		await settle();
		expect(wiki.update).toHaveBeenLastCalledWith('alice', 'demo', 'Home', 'the first', 3);
		expect(element(rendered.container, '.error-banner').textContent).toContain('the page was changed');

		await click(button(rendered.container, 'Restore this version'));
		await answerConfirm(true);
		await settle();
		expect(wiki.update).toHaveBeenLastCalledWith('alice', 'demo', 'Home', 'the first', 4);
	});
});

describe('an old wiki page whose title is no address', () => {
	it('is not a link in the list and can be deleted there', async () => {
		wiki.list.mockResolvedValue([
			{ title: 'Home', addressable: true, updated_at },
			{ title: '..', addressable: false, updated_at },
			{ title: '', addressable: false, updated_at },
		]);
		wiki.removeByTitle.mockResolvedValue({});
		setTestPage('/alice/demo/wiki', { owner: 'alice', repo: 'demo' });
		rendered = await renderComponent(WikiIndexPage);

		const links = [...rendered.container.querySelectorAll('a.wiki-item')];
		expect(links.map((link) => link.getAttribute('href'))).toEqual(['/alice/demo/wiki/Home']);

		const unreachable = rendered.container.querySelectorAll('.wiki-item.unreachable');
		expect(unreachable).toHaveLength(2);
		await click(button(unreachable[0], 'Delete'));
		await answerConfirm(true);
		await settle();

		expect(wiki.removeByTitle).toHaveBeenCalledExactlyOnceWith('alice', 'demo', '..');
		const left = rendered.container.querySelectorAll('.wiki-item.unreachable');
		expect([...left].map((row) => row.textContent)).toEqual([expect.stringContaining('(no title)')]);
	});

	it('can be deleted also where a browser can still try to open it', async () => {
		const titles = ['a/b', 'a\nb', '\u200b'];
		wiki.list.mockResolvedValue(titles.map((title) => ({ title, addressable: false, updated_at })));
		wiki.removeByTitle.mockResolvedValue({});
		setTestPage('/alice/demo/wiki', { owner: 'alice', repo: 'demo' });
		rendered = await renderComponent(WikiIndexPage);

		const rows = [...rendered.container.querySelectorAll('.wiki-item.unreachable')];
		expect(rows.map((row) => row.querySelector('a')?.getAttribute('href'))).toEqual([
			'/alice/demo/wiki/a%2Fb',
			'/alice/demo/wiki/a%0Ab',
			'/alice/demo/wiki/%E2%80%8B',
		]);
		expect(rows[2].textContent).toContain('(no title)');
		for (const title of titles) {
			await click(button(element(rendered.container, '.wiki-item.unreachable'), 'Delete'));
			await answerConfirm(true);
			await settle();
			expect(wiki.removeByTitle).toHaveBeenLastCalledWith('alice', 'demo', title);
		}
		expect(rendered.container.querySelector('.wiki-item')).toBeNull();
	});
});
