import { describe, expect, it } from 'vitest';

import {
	contrast,
	GLOBAL_SHEET,
	parseColor,
	parseRules,
	readSource,
	resolveVars,
	sourceFiles,
	THEMES,
	themeTokens,
	withoutCssComments,
	type StyleRule,
} from './test/styles';

// card_4e8b775e00a4: a browser prints the colour of a text and not what is
// behind it, so a page of the dark theme came out near-white on white paper.

const sheet = withoutCssComments(readSource(GLOBAL_SHEET));
const print = parseRules(sheet.slice(sheet.indexOf('@media print')), GLOBAL_SHEET);
const screen = parseRules(sheet.slice(0, sheet.indexOf('@media print')), GLOBAL_SHEET);
const of = (rules: StyleRule[], selector: string) =>
	rules.filter((rule) => rule.selector === selector).flatMap((rule) => rule.declarations);
const PAPER = parseColor('#fff');

describe('a page on paper', () => {
	it('has the light palette, the dark theme too', () => {
		const light = of(screen, ":root[data-theme='light']");
		expect(light.length).toBeGreaterThan(40);
		expect(of(print, ":root:not([data-theme='light'])")).toEqual(light);
	});

	it.each(THEMES)('can be read without its backgrounds, %s', (theme) => {
		const tokens = themeTokens(screen, theme);
		for (const selector of [":root:not([data-theme='light'])", ':root:root']) {
			if (theme === 'light' && selector.includes(':not(')) continue;
			for (const { property, value } of of(print, selector)) tokens.set(property, value);
		}
		const texts = [
			'--text-primary', '--text-secondary', '--text-muted', '--accent', '--green', '--red', '--yellow',
			'--purple', '--orange', '--danger-text', '--success-text', '--warning-text', '--purple-text',
			'--accent-weak-text', '--on-fill', '--hero-text', '--hero-text-soft', '--terminal-text', '--mark-text',
			...[...tokens.keys()].filter((name) => name.startsWith('--syntax-')),
		];
		const faint = texts.filter((name) => contrast(parseColor(resolveVars(`var(${name})`, tokens)!), PAPER) < 4.5);
		expect(faint).toEqual([]);
	});

	// A class renamed in a page would come back onto the sheet unnoticed.
	it('leaves out things that there are', () => {
		const markup = sourceFiles(/\.svelte$/).map(readSource).join('\n').replace(/<style[\s\S]*?<\/style>/g, '');
		const named = print.flatMap(({ selector }) => [...selector.matchAll(/\.([a-z][\w-]*)/g)].map(([, name]) => name));
		expect(named.length).toBeGreaterThan(20);
		expect(named.filter((name) => !new RegExp(`["'\`\\s]${name}["'\`\\s]`).test(markup))).toEqual([]);
	});
});
