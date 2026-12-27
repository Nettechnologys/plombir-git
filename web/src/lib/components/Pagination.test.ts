import { afterEach, describe, expect, it } from 'vitest';

import Pagination from './Pagination.svelte';
import { renderComponent, type RenderedComponent } from '../test/render';

let rendered: RenderedComponent | undefined;

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
});

async function pagination(page: number, totalPages: number | null) {
	rendered = await renderComponent(Pagination, {
		page,
		totalPages,
		label: 'Issues',
		href: (number: number) => `/list?page=${number}`,
	});
	const nav = rendered.container.querySelector('nav');
	const link = (rel: string) => nav?.querySelector(`a[rel="${rel}"]`)?.getAttribute('href') ?? null;
	return { nav, previous: link('prev'), next: link('next') };
}

describe('Pagination', () => {
	it.each([null, 0, 1])('says nothing about a list of one page (%s)', async (totalPages) => {
		expect((await pagination(1, totalPages)).nav).toBeNull();
	});

	it('links both ways from a page in the middle, and says which one it is', async () => {
		const { nav, previous, next } = await pagination(2, 3);

		expect(nav?.getAttribute('aria-label')).toBe('Issues');
		expect(nav?.textContent).toContain('Page 2 of 3');
		expect(previous).toBe('/list?page=1');
		expect(next).toBe('/list?page=3');
	});

	it('links only to pages there are', async () => {
		expect(await pagination(1, 3)).toMatchObject({ previous: null, next: '/list?page=2' });
		await rendered?.destroy();
		expect(await pagination(3, 3)).toMatchObject({ previous: '/list?page=2', next: null });
	});
});
