import { describe, expect, it } from 'vitest';

import {
	appRules,
	colorLiterals,
	contrast,
	GLOBAL_SHEET,
	over,
	parseColor,
	readSource,
	resolveVars,
	sourceFiles,
	themeTokens,
	THEMES,
	type Rgba,
	type StyleRule,
	type Theme,
} from './test/styles';

// card_896cba52136d: white on the dark theme's primary button was 2.53:1, on
// its hover 1.95:1, and muted text nowhere reached the 4.5:1 WCAG AA asks of
// text. The ratios below come from the stylesheets themselves, in both themes,
// so a new colour is measured the day it is written.

const TEXT = 4.5;
const CONTROL = 3;

const rules = appRules();
const tokens = Object.fromEntries(THEMES.map((theme) => [theme, themeTokens(rules, theme)])) as Record<
	Theme,
	Map<string, string>
>;

/** What a page paints behind its content; the last one is a hovered row. */
const SURFACES = ['--bg-primary', '--bg-secondary', '--bg-tertiary', '--bg-hover'];
/** Colours that text and icons are written in on any of those. */
const TEXT_TOKENS = [
	'--text-primary', '--text-secondary', '--text-muted', '--accent', '--accent-hover',
	'--green', '--red', '--yellow', '--purple', '--orange',
	'--danger-text', '--success-text', '--warning-text', '--accent-weak-text', '--purple-text',
];
/** A tint, and what is written on it. */
const TINTS: Array<[tint: string, text: string[]]> = [
	['--danger-bg', ['--danger-text', '--text-primary', '--text-secondary']],
	['--error-bg', ['--danger-text', '--text-primary', '--text-secondary']],
	['--success-bg', ['--success-text', '--text-primary', '--text-secondary']],
	['--warning-bg', ['--warning-text', '--text-primary', '--text-secondary']],
	['--accent-weak', ['--accent-weak-text', '--text-primary', '--text-secondary']],
	['--purple-bg', ['--purple-text']],
	['--neutral-bg', ['--text-primary', '--text-secondary']],
];
const FILLS = ['--fill-accent', '--fill-green', '--fill-red', '--fill-orange']
	.flatMap((fill) => [fill, `${fill}-hover`])
	.concat('--fill-yellow');
/** Surfaces that keep one colour in both themes, and the text on them. */
const FIXED: Array<[text: string, surface: string]> = [
	['--hero-text', '--hero-bg'],
	['--hero-text-soft', '--hero-bg'],
	['--hero-text', '--hero-control-bg'],
	['--hero-text', '--hero-control-hover-bg'],
	['--terminal-text', '--terminal-bg'],
	['--mark-text', '--mark-bg'],
	['--qr-text', '--qr-bg'],
];

function color(theme: Theme, value: string): Rgba {
	const [literal, ...rest] = colorsOf(theme, value);
	if (!literal || rest.length > 0) throw new Error(`${value} is not one colour in the ${theme} theme`);
	return literal;
}

function colorsOf(theme: Theme, value: string): Rgba[] {
	const resolved = resolveVars(value, tokens[theme]);
	if (resolved === null) throw new Error(`${value} is not defined in the ${theme} theme`);
	return colorLiterals(resolved).map(parseColor);
}

/** `background` as it is seen: a translucent one over every page surface. */
function painted(theme: Theme, background: string): Rgba[] {
	return colorsOf(theme, background).flatMap((layer) =>
		layer[3] === 1
			? [layer]
			: background.includes('--hero-')
				? colorsOf(theme, 'var(--hero-bg)').map((under) => over(layer, under))
				: SURFACES.map((surface) => over(layer, color(theme, `var(${surface})`))),
	);
}

function worst(theme: Theme, text: string, background: string): number {
	return Math.min(...painted(theme, background).map((under) => contrast(color(theme, text), under)));
}

function failures(pairs: Array<[text: string, background: string]>, floor: number): string[] {
	return THEMES.flatMap((theme) =>
		pairs.flatMap(([text, background]) => {
			const missing = [text, background].filter((name) => !tokens[theme].has(name));
			if (missing.length > 0) return [`${theme}: ${missing.join(', ')} is not defined`];
			const ratio = worst(theme, `var(${text})`, `var(${background})`);
			return ratio >= floor ? [] : [`${theme}: ${text} on ${background} is ${ratio.toFixed(2)}:1, needs ${floor}:1`];
		}),
	);
}

describe('the palette', () => {
	it('is measured the way WCAG does', () => {
		expect(contrast(parseColor('#fff'), parseColor('#000'))).toBeCloseTo(21, 5);
		expect(contrast(parseColor('#fff'), parseColor('#58a6ff'))).toBeCloseTo(2.53, 1);
		expect(over(parseColor('rgba(255, 255, 255, 0.5)'), parseColor('#000'))[0]).toBeCloseTo(127.5, 5);
	});

	it('knows a colour however it is written', () => {
		const written = ['crimson', 'oklch(0.7 0.1 200)', 'hwb(120 10% 20%)', 'color(display-p3 1 0 0)', 'color-mix(in srgb, red 20%, var(--accent))'];
		expect(written.filter((value) => colorLiterals(value).length === 0)).toEqual([]);
		const from = ['var(--red)', 'color-mix(in srgb, var(--green) 45%, transparent)', 'currentColor'];
		expect(from.flatMap((value) => colorLiterals(value.replace(/--[\w-]+/g, '')))).toEqual([]);
	});

	it('keeps every text colour readable on every page surface, hovered rows included', () => {
		const pairs = TEXT_TOKENS.flatMap((text) => SURFACES.map((surface): [string, string] => [text, surface]));
		expect(failures(pairs, TEXT)).toEqual([]);
	});

	it('keeps the text of a tinted message readable', () => {
		const pairs = TINTS.flatMap(([tint, texts]) => texts.map((text): [string, string] => [text, tint]));
		expect(failures(pairs, TEXT)).toEqual([]);
	});

	it('keeps the label of a filled button readable, hovered too', () => {
		expect(failures(FILLS.map((fill) => ['--on-fill', fill]), TEXT)).toEqual([]);
	});

	it('keeps the surfaces that ignore the theme readable', () => {
		expect(failures(FIXED, TEXT)).toEqual([]);
	});

	it('shows the edge of a field and the focus ring', () => {
		const field = SURFACES.slice(0, 3).map((surface): [string, string] => ['--control-border', surface]);
		const ring = SURFACES.map((surface): [string, string] => ['--focus-ring', surface]);
		expect(failures([...field, ...ring, ['--hero-focus-ring', '--hero-bg']], CONTROL)).toEqual([]);
	});
});

const STATE = /:(?:hover|focus-visible|focus-within|focus|active)\b|:not\([^)]*\)/g;
const IGNORED = /^(?:none|transparent|inherit|initial|unset|currentcolor)$/i;
const base = (selector: string) => selector.replace(STATE, '').trim();
const at = (rule: StyleRule) => `${rule.file}:${rule.line} ${rule.selector}`;

function own(rule: StyleRule, ...properties: string[]): string | undefined {
	return rule.declarations.findLast(({ property }) => properties.includes(property))?.value;
}

/** What `rule` paints, or what the rule it adds a state to does. */
function effective(rule: StyleRule, ...properties: string[]): string | undefined {
	const direct = own(rule, ...properties);
	if (direct !== undefined) return direct;
	const key = base(rule.selector);
	const name = key.match(/\.[\w-]+$/)?.[0];
	// The shared `.btn-danger:hover` outranks a page's plain `.btn-danger`.
	if (rule.file !== GLOBAL_SHEET && /:hover/.test(rule.selector) && name !== undefined) {
		const shared = rules.findLast((other) => other.file === GLOBAL_SHEET && other.selector.startsWith(`${name}:hover`));
		const value = shared && own(shared, ...properties);
		if (value !== undefined) return value;
	}
	const inFile = rules.filter((other) => other.file === rule.file && other.selector === key);
	const shared = rules.filter((other) => other.file === GLOBAL_SHEET && other.selector === name);
	for (const candidates of [inFile, shared]) {
		for (const candidate of candidates.toReversed()) {
			const value = own(candidate, ...properties);
			if (value !== undefined) return value;
		}
	}
	return undefined;
}

describe('the rules of every page', () => {
	it('are read at all', () => {
		expect(rules.length).toBeGreaterThan(1500);
		expect(rules.some((rule) => rule.selector === '.btn-primary:hover:not(:disabled)')).toBe(true);
	});

	it('write readable text on what they paint', () => {
		const problems = rules.flatMap((rule) => {
			// WCAG asks nothing of a disabled control.
			if (rule.selector.startsWith(':root') || /:disabled(?!\))|\.disabled\b/.test(rule.selector.replace(/:not\([^)]*\)/g, ''))) return [];
			if (own(rule, 'color', 'background', 'background-color') === undefined) return [];
			const text = effective(rule, 'color');
			if (text === undefined || IGNORED.test(text)) return [];
			const paint = effective(rule, 'background', 'background-color');
			const pair = `${text} on ${paint ?? 'the page'}`;
			return THEMES.flatMap((theme) => {
				// A colour the page computes (a label's own) is not a theme's.
				if (resolveVars(text, tokens[theme]) === null) return [];
				const fixed = FIXED.find(([name]) => text === `var(${name})`);
				let grounds: string[];
				if (paint !== undefined && !IGNORED.test(paint)) {
					if (resolveVars(paint, tokens[theme]) === null) return [];
					grounds = [paint];
				} else grounds = fixed ? [`var(${fixed[1]})`] : SURFACES.map((surface) => `var(${surface})`);
				const ratio = Math.min(...grounds.map((ground) => worst(theme, text, ground)));
				return ratio >= TEXT ? [] : [`${at(rule)}: ${theme}, ${pair} is ${ratio.toFixed(2)}:1`];
			});
		});
		expect(problems).toEqual([]);
	});

	// A page that restyles `.btn-danger` as an outline and forgets the hover
	// gets the shared one: a red label on a red button.
	it('stay readable when the shared stylesheet adds a state to them', () => {
		const states = rules.filter((rule) => rule.file === GLOBAL_SHEET && /^\.[\w-]+:hover/.test(rule.selector));
		expect(states.length).toBeGreaterThan(3);
		const problems = rules.flatMap((rule) => {
			if (rule.file === GLOBAL_SHEET || base(rule.selector) !== rule.selector || own(rule, 'color') === undefined) return [];
			const name = rule.selector.match(/\.[\w-]+$/)?.[0];
			return states.filter((state) => name !== undefined && base(state.selector) === name).flatMap((state) => {
				const hovered = rules.some((other) => other.file === rule.file && /:hover/.test(other.selector)
					&& base(other.selector).endsWith(name!) && own(other, 'background', 'background-color') !== undefined);
				const paint = own(state, 'background', 'background-color');
				if (hovered || paint === undefined || own(state, 'color') !== undefined) return [];
				const text = own(rule, 'color')!;
				return THEMES.flatMap((theme) => {
					const ratio = worst(theme, text, paint);
					return ratio >= TEXT ? [] : [`${at(rule)}: ${theme}, ${text} on the shared hover ${paint} is ${ratio.toFixed(2)}:1`];
				});
			});
		});
		expect(problems).toEqual([]);
	});

	it('take every colour from the palette', () => {
		const painted = /^(?:color|background|background-color|fill|stroke|outline|outline-color|border(?:-\w+)*|--[\w-]+)$/;
		const strays = rules.flatMap((rule) =>
			rule.file === GLOBAL_SHEET && rule.selector.startsWith(':root')
				? []
				: rule.declarations.flatMap(({ property, value }) =>
						// `box-shadow` is a shadow, neither text nor an edge.
						painted.test(property) && colorLiterals(value.replace(/--[\w-]+/g, '')).length > 0
							? [`${at(rule)} { ${property}: ${value} }`]
							: [],
					),
		);
		expect(strays).toEqual([]);
	});

	it('take every colour from the palette in the markup too', () => {
		const strays = sourceFiles(/\.svelte$/).flatMap((file) => {
			const source = readSource(file).replace(/<style[\s\S]*?<\/style>/g, '');
			// `safeHexColor(color, '#888888')` checks a colour a person picked.
			const inline = /\bstyle(?::[\w-]+)?=(?:"[^"]*"|\{`[^`]*`\}|\{[^}]*\})/g;
			return [...source.matchAll(inline)].flatMap(([text]) =>
				colorLiterals(text.replace(/safeHexColor\([^)]*\)/g, '')).length > 0 ? [`${file}: ${text}`] : [],
			);
		});
		expect(strays).toEqual([]);
	});

	// `opacity` mixes text into the page after its colour was chosen, so a token
	// that passes comes out lighter. What cannot be pressed may be faded.
	it('fade nothing a person is meant to read', () => {
		const faded = rules.filter((rule) => {
			const value = own(rule, 'opacity');
			const inactive = /disabled/.test(rule.selector) || own(rule, 'cursor') === 'wait';
			// `from`, `to` and `50%` are steps of an animation.
			const step = /^(?:from|to|[\d.]+%)$/.test(rule.selector);
			return value !== undefined && Number(value) > 0 && Number(value) < 1 && !inactive && !step;
		});
		expect(faded.map((rule) => `${at(rule)}: ${own(rule, 'opacity')}`)).toEqual([]);
	});

	it('draw the edge of a field in the colour that can be seen', () => {
		const field = /(?:^|[\s>])(?:input|select|textarea)(?:[:[.][^\s]*)?$|[.-](?:input|select|textarea)$/;
		const faint = rules.flatMap((rule) =>
			field.test(base(rule.selector))
				? rule.declarations.flatMap(({ property, value }) =>
						/^border(?:-color)?$/.test(property) && /var\(--border(?:-color|-light)?\)/.test(value)
							? [`${at(rule)} { ${property}: ${value} }`]
							: [],
					)
				: [],
		);
		expect(faint).toEqual([]);
	});
});
