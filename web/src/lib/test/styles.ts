// The stylesheets as they are checked out, read into rules a test can ask
// about, and the arithmetic of WCAG 2.1 contrast. Used by the tests that keep
// the palette readable; the app never imports it.

// @ts-expect-error Node declarations are intentionally absent from the app.
import { readFileSync, readdirSync } from 'node:fs';
// @ts-expect-error Node declarations are intentionally absent from the app.
import { join, relative } from 'node:path';

declare const process: { cwd(): string };

const src = join(process.cwd(), 'src');

export type Theme = 'dark' | 'light';
export const THEMES: readonly Theme[] = ['dark', 'light'];

export type Declaration = { property: string; value: string };
/** One selector of one rule: `.a, .b { … }` reads as two. */
export type StyleRule = { file: string; line: number; selector: string; declarations: Declaration[] };
export type Rgba = [red: number, green: number, blue: number, alpha: number];

export const GLOBAL_SHEET = 'lib/app.css';

export function sourceFiles(pattern: RegExp, dir: string = src): string[] {
	return readdirSync(dir, { withFileTypes: true }).flatMap((entry: any) =>
		entry.isDirectory()
			? sourceFiles(pattern, join(dir, entry.name))
			: pattern.test(entry.name)
				? [relative(src, join(dir, entry.name))]
				: [],
	);
}

export function readSource(file: string): string {
	return readFileSync(join(src, file), 'utf8');
}

/** Blank `/* … *​/` and keep every newline, so line numbers stay true. */
export function withoutCssComments(css: string): string {
	return css.replace(/\/\*[\s\S]*?\*\//g, (comment) => comment.replace(/[^\n]/g, ' '));
}

/** Split at `separator` where no parenthesis or quote is open. */
function splitTopLevel(text: string, separator: string): string[] {
	const parts: string[] = [];
	let depth = 0;
	let quote = '';
	let start = 0;
	for (let index = 0; index < text.length; index += 1) {
		const char = text[index];
		if (quote) {
			if (char === quote) quote = '';
		} else if (char === '"' || char === "'") quote = char;
		else if (char === '(' || char === '[') depth += 1;
		else if (char === ')' || char === ']') depth -= 1;
		else if (char === separator && depth === 0) {
			parts.push(text.slice(start, index));
			start = index + 1;
		}
	}
	parts.push(text.slice(start));
	return parts.map((part) => part.trim()).filter(Boolean);
}

/** The rules of `css`, those inside `@media` and the like included. */
export function parseRules(css: string, file: string, firstLine = 1): StyleRule[] {
	const text = withoutCssComments(css);
	const rules: StyleRule[] = [];
	const read = (from: number, to: number) => {
		let start = from;
		for (let index = from; index < to; index += 1) {
			if (text[index] === ';') {
				start = index + 1;
				continue;
			}
			if (text[index] !== '{') continue;
			let depth = 1;
			let end = index + 1;
			while (end < to && depth > 0) {
				if (text[end] === '{') depth += 1;
				else if (text[end] === '}') depth -= 1;
				end += 1;
			}
			const head = text.slice(start, index);
			const prelude = head.trim();
			if (prelude.startsWith('@')) {
				if (!/^@(-\w+-)?keyframes\b/.test(prelude)) read(index + 1, end - 1);
			} else {
				const line = firstLine + text.slice(0, start + head.length - head.trimStart().length).split('\n').length - 1;
				const declarations = splitTopLevel(text.slice(index + 1, end - 1), ';').map((entry) => {
					const colon = entry.indexOf(':');
					return { property: entry.slice(0, colon).trim(), value: entry.slice(colon + 1).trim().replace(/\s+/g, ' ') };
				});
				for (const selector of splitTopLevel(prelude, ',')) {
					rules.push({ file, line, selector: selector.replace(/\s+/g, ' '), declarations });
				}
			}
			index = end - 1;
			start = end;
		}
	};
	read(0, text.length);
	return rules;
}

/** Every rule of the app: `app.css` first, then each component's `<style>`. */
export function appRules(): StyleRule[] {
	const rules = parseRules(readSource(GLOBAL_SHEET), GLOBAL_SHEET);
	for (const file of sourceFiles(/\.svelte$/)) {
		const source = readSource(file);
		for (const style of source.matchAll(/<style[^>]*>([\s\S]*?)<\/style>/g)) {
			const start = style.index + style[0].indexOf('>') + 1;
			rules.push(...parseRules(style[1], file, source.slice(0, start).split('\n').length));
		}
	}
	return rules;
}

/** The custom properties of one theme: `:root`, and the light overrides on it. */
export function themeTokens(rules: StyleRule[], theme: Theme): Map<string, string> {
	const tokens = new Map<string, string>();
	const roots = theme === 'light' ? [':root', ":root[data-theme='light']"] : [':root'];
	for (const root of roots) {
		for (const rule of rules) {
			if (rule.file !== GLOBAL_SHEET || rule.selector !== root) continue;
			for (const { property, value } of rule.declarations) {
				if (property.startsWith('--')) tokens.set(property, value);
			}
		}
	}
	return tokens;
}

/** `value` with every `var()` replaced; `null` when one is not a theme token. */
export function resolveVars(value: string, tokens: Map<string, string>, depth = 0): string | null {
	if (depth > 12) return null;
	let missing = false;
	const resolved = value.replace(/var\(\s*(--[\w-]+)\s*(?:,[^()]*(?:\([^()]*\))?[^()]*)?\)/g, (_, name) => {
		const token = tokens.get(name);
		if (token === undefined) missing = true;
		return token ?? '';
	});
	if (missing) return null;
	return resolved.includes('var(') ? resolveVars(resolved, tokens, depth + 1) : resolved;
}

/** Every name CSS has for a colour. */
const NAMED_COLORS =
	'aliceblue|antiquewhite|aqua|aquamarine|azure|beige|bisque|black|blanchedalmond|blue|blueviolet|brown|burlywood|' +
	'cadetblue|chartreuse|chocolate|coral|cornflowerblue|cornsilk|crimson|cyan|darkblue|darkcyan|darkgoldenrod|' +
	'darkgr[ae]y|darkgreen|darkkhaki|darkmagenta|darkolivegreen|darkorange|darkorchid|darkred|darksalmon|' +
	'darkseagreen|darkslateblue|darkslategr[ae]y|darkturquoise|darkviolet|deeppink|deepskyblue|dimgr[ae]y|dodgerblue|' +
	'firebrick|floralwhite|forestgreen|fuchsia|gainsboro|ghostwhite|gold|goldenrod|gr[ae]y|green|greenyellow|honeydew|' +
	'hotpink|indianred|indigo|ivory|khaki|lavender|lavenderblush|lawngreen|lemonchiffon|lightblue|lightcoral|lightcyan|' +
	'lightgoldenrodyellow|lightgr[ae]y|lightgreen|lightpink|lightsalmon|lightseagreen|lightskyblue|lightslategr[ae]y|' +
	'lightsteelblue|lightyellow|lime|limegreen|linen|magenta|maroon|mediumaquamarine|mediumblue|mediumorchid|' +
	'mediumpurple|mediumseagreen|mediumslateblue|mediumspringgreen|mediumturquoise|mediumvioletred|midnightblue|' +
	'mintcream|mistyrose|moccasin|navajowhite|navy|oldlace|olive|olivedrab|orange|orangered|orchid|palegoldenrod|' +
	'palegreen|paleturquoise|palevioletred|papayawhip|peachpuff|peru|pink|plum|powderblue|purple|rebeccapurple|red|' +
	'rosybrown|royalblue|saddlebrown|salmon|sandybrown|seagreen|seashell|sienna|silver|skyblue|slateblue|slategr[ae]y|' +
	'snow|springgreen|steelblue|tan|teal|thistle|tomato|turquoise|violet|wheat|white|whitesmoke|yellow|yellowgreen';

/** `color-mix()` is not here: what it mixes is, unless it comes from a token. */
const COLOR_LITERAL = new RegExp(
	`#[0-9a-f]{3,8}\\b|\\b(?:rgba?|hsla?|hwb|lab|lch|oklab|oklch|color)\\([^()]*\\)|(?<![\\w-])(?:${NAMED_COLORS})(?![\\w-])`,
	'gi',
);

/** The colours written out in `value`, after its `var()`s are resolved. */
export function colorLiterals(value: string): string[] {
	return value.match(COLOR_LITERAL) ?? [];
}

export function parseColor(literal: string): Rgba {
	const text = literal.trim().toLowerCase();
	if (text === 'white') return [255, 255, 255, 1];
	if (text === 'black') return [0, 0, 0, 1];
	if (text.startsWith('#')) {
		const short = text.length <= 5;
		const digits = short ? [...text.slice(1)].map((digit) => digit + digit).join('') : text.slice(1);
		const [red, green, blue, alpha = 255] = digits.match(/../g)!.map((pair) => parseInt(pair, 16));
		return [red, green, blue, alpha / 255];
	}
	if (text.startsWith('rgb')) {
		const parts = text.match(/[\d.]+/g)!.map(Number);
		return [parts[0], parts[1], parts[2], parts[3] ?? 1];
	}
	throw new Error(`Not a colour this test can read: ${literal}`);
}

/** `top` painted over an opaque `bottom`. */
export function over(top: Rgba, bottom: Rgba): Rgba {
	const mix = (index: 0 | 1 | 2) => top[index] * top[3] + bottom[index] * (1 - top[3]);
	return [mix(0), mix(1), mix(2), 1];
}

function luminance([red, green, blue]: Rgba): number {
	const linear = (channel: number) => {
		const share = channel / 255;
		return share <= 0.04045 ? share / 12.92 : ((share + 0.055) / 1.055) ** 2.4;
	};
	return 0.2126 * linear(red) + 0.7152 * linear(green) + 0.0722 * linear(blue);
}

/** WCAG 2.1 contrast ratio of two opaque colours, 1 to 21. */
export function contrast(first: Rgba, second: Rgba): number {
	const [low, high] = [luminance(first), luminance(second)].sort((a, b) => a - b);
	return (high + 0.05) / (low + 0.05);
}
