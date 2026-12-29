import { beforeEach, describe, expect, it } from 'vitest';

import { navigation } from '../test/app';
import { filterValue, leftForLastPage, listHref, pageNumber, positiveIntParam } from './listAddress';

const url = (query: string) => new URL(query, 'https://plombir-git.test/alice/demo/issues');

describe('the page of a list in the address', () => {
	beforeEach(() => navigation.goto.mockClear());

	it.each([
		['', 1],
		['?page=1', 1],
		['?page=12', 12],
		['?page=0', 1],
		['?page=-3', 1],
		['?page=2.5', 1],
		['?page=1e3', 1],
		['?page=next', 1],
		['?page=99999999999999999999', 1],
	])('reads %j as page %i', (query, page) => {
		expect(pageNumber(url(query))).toBe(page);
	});

	it('reads a filter it knows, and takes the first for any other', () => {
		expect(filterValue(url('?state=closed'), 'state', ['open', 'closed'])).toBe('closed');
		expect(filterValue(url('?state=lost'), 'state', ['open', 'closed'])).toBe('open');
		expect(filterValue(url(''), 'state', ['open', 'closed'])).toBe('open');
	});

	it('reads a positive integer query parameter and ignores malformed values', () => {
		expect(positiveIntParam(url('?milestone_id=42'), 'milestone_id')).toBe(42);
		expect(positiveIntParam(url('?milestone_id=0'), 'milestone_id')).toBeUndefined();
		expect(positiveIntParam(url('?milestone_id=-5'), 'milestone_id')).toBeUndefined();
		expect(positiveIntParam(url('?milestone_id=abc'), 'milestone_id')).toBeUndefined();
		expect(positiveIntParam(url(''), 'milestone_id')).toBeUndefined();
	});

	it('leaves out what is the default', () => {
		expect(listHref('/alice')).toBe('/alice');
		expect(listHref('/alice', 1, { state: undefined })).toBe('/alice');
		expect(listHref('/alice', 3)).toBe('/alice?page=3');
		expect(listHref('/alice', 3, { state: 'closed' })).toBe('/alice?state=closed&page=3');
	});

	it('leaves a page past the last one for the last', async () => {
		const href = (page: number) => listHref('/alice', page);

		expect(await leftForLastPage(4, { pagination: { total_pages: 3 } }, href)).toBe(true);
		expect(navigation.goto).toHaveBeenCalledWith('/alice?page=3', expect.objectContaining({ replace: true }));
		expect(await leftForLastPage(2, { pagination: { total_pages: 0 } }, href)).toBe(true);
		expect(navigation.goto).toHaveBeenLastCalledWith('/alice', expect.anything());

		navigation.goto.mockClear();
		expect(await leftForLastPage(3, { pagination: { total_pages: 3 } }, href)).toBe(false);
		expect(await leftForLastPage(1, { pagination: { total_pages: 0 } }, href)).toBe(false);
		expect(await leftForLastPage(1, undefined, href)).toBe(false);
		expect(navigation.goto).not.toHaveBeenCalled();
	});
});
