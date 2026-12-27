import { describe, expect, it } from 'vitest';

import { appRules, GLOBAL_SHEET, readSource } from '../test/styles';

// The pages of an issue and of a pull request disable what decides on them while
// they read their data again. A button that looks the same then seems broken.
describe.each(['issues', 'pulls'])('a button that can be disabled on the page of %s', (kind) => {
	const page = `routes/[owner]/[repo]/${kind}/[number]/+page.svelte`;

	it('looks disabled', () => {
		const rules = appRules().filter(({ file, selector }) => (file === page || file === GLOBAL_SHEET) && selector.includes(':disabled') && !selector.includes(':not(:disabled)'));
		const buttons = [...readSource(page).matchAll(/<button\b(?:[^>{]|\{[^}]*\}|=>)*>/g)].map(([tag]) => tag).filter((tag) => tag.includes('disabled={'));
		expect(buttons.length).toBeGreaterThan(5);
		const alike = buttons
			.map((tag) => /class="([^"]*)"/.exec(tag)?.[1].split(' ') ?? [])
			.filter((classes) => !classes.some((name) => rules.some(({ selector }) => new RegExp(`\\.${name}(?![\\w-])`).test(selector))))
			.map((classes) => classes.join(' '));
		expect([...new Set(alike)]).toEqual([]);
	});
});
