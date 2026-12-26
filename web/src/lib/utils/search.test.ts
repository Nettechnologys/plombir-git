import { describe, expect, it } from 'vitest';

import { highlightText } from './search';

const mark = (text: string) => `<mark class="search-highlight">${text}</mark>`;

// card_8bd15249545e: quotes in a query ask for a phrase; they are not part of it.
describe('highlighting what a search asked for', () => {
	it('marks each word', () => {
		expect(highlightText('Crash on login page', 'login crash')).toBe(
			`${mark('Crash')} on ${mark('login')} page`,
		);
	});

	it('marks a quoted phrase as one, and not its words apart', () => {
		expect(highlightText('A page of the login page', '"login page"')).toBe(
			`A page of the ${mark('login page')}`,
		);
	});

	it('marks nothing for a query of quotes alone', () => {
		expect(highlightText('say "hi"', '""')).toBe('say &quot;hi&quot;');
	});
});
