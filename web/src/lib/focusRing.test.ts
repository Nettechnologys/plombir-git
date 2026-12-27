import { describe, expect, it } from 'vitest';

import { appRules, GLOBAL_SHEET, readSource, sourceFiles, type StyleRule } from './test/styles';

// card_896cba52136d: `input { outline: none }` took the focus ring off every
// checkbox and radio button of the app, and the glow meant to replace it was
// 1.26:1. One rule draws the ring now. A component may move it inwards through
// `--focus-offset` where its container would cut it off, and nothing else.

const rules = appRules();
const at = (rule: StyleRule) => `${rule.file}:${rule.line} ${rule.selector}`;
const outlines = rules.flatMap((rule) =>
	rule.declarations
		.filter(({ property }) => /^outline(?:-\w+)?$/.test(property))
		.map(({ property, value }) => ({ rule, property, value })),
);

describe('keyboard focus', () => {
	it('is drawn by one rule, in the ring colour, on whatever takes focus', () => {
		const rings = outlines.filter(({ property }) => property === 'outline');
		expect(rings.map(({ rule, value }) => `${rule.file} ${rule.selector} { ${value} }`)).toEqual([
			`${GLOBAL_SHEET} :focus-visible { 2px solid var(--focus-ring) }`,
		]);
	});

	it('is taken away by no rule', () => {
		const elsewhere = outlines.filter(({ rule }) => rule.file !== GLOBAL_SHEET || rule.selector !== ':focus-visible');
		expect(elsewhere.map(({ rule, property, value }) => `${at(rule)} { ${property}: ${value} }`)).toEqual([]);
	});

	it('keeps its colour, but on the hero, which has one of its own', () => {
		const changed = rules.flatMap((rule) =>
			rule.selector.startsWith(':root')
				? []
				: rule.declarations.filter(({ property }) => property === '--focus-ring').map(({ value }) => `${rule.file} ${value}`),
		);
		expect(changed).toEqual(['routes/+page.svelte var(--hero-focus-ring)']);
		const inline = sourceFiles(/\.svelte$/).filter((file) => /--focus-ring/.test(readSource(file).replace(/<style[\s\S]*?<\/style>/g, '')));
		expect(inline).toEqual([]);
	});

	it('is taken away by no inline style', () => {
		const hidden = sourceFiles(/\.(?:svelte|ts|html)$/)
			.filter((file) => !file.endsWith('.test.ts'))
			.filter((file) => /outline\s*[:=]\s*['"`]?\s*(?:none|0)\b/.test(readSource(file).replace(/<style[\s\S]*?<\/style>/g, '')));
		expect(hidden).toEqual([]);
	});
});
