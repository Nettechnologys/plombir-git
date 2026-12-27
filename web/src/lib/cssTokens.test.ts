import { describe, expect, it } from 'vitest';
// This test reads the checked-out stylesheets and components.
// @ts-expect-error Node declarations are intentionally absent from the app.
import { readFileSync, readdirSync } from 'node:fs';
// @ts-expect-error Node declarations are intentionally absent from the app.
import { join, relative } from 'node:path';

declare const process: { cwd(): string };

// card_770a114fdafe: about twenty custom properties were used and never
// defined. Ten had no fallback and resolved to nothing — a starred button
// lost its background — and the rest fell back to light-theme colours: an
// error banner on #fee with the app's near-white text, unreadable. Every
// `var(--name)` a page uses has to be defined somewhere in the app, fallback
// or not.

const src = join(process.cwd(), 'src');

function styleSources(dir: string): string[] {
	return readdirSync(dir, { withFileTypes: true }).flatMap((entry: any) =>
		entry.isDirectory()
			? styleSources(join(dir, entry.name))
			: /\.(svelte|css|html)$/.test(entry.name)
				? [join(dir, entry.name)]
				: [],
	);
}

function scan() {
	const defined = new Set<string>();
	const used: Array<{ name: string; at: string }> = [];
	for (const file of styleSources(src)) {
		const text = readFileSync(file, 'utf8');
		for (const match of text.matchAll(/(--[\w-]+)\s*:/g)) defined.add(match[1]);
		// `style:--name={…}` and `style="--name: …"` define one inline.
		for (const match of text.matchAll(/style:(--[\w-]+)/g)) defined.add(match[1]);
		for (const match of text.matchAll(/var\(\s*(--[\w-]+)/g)) {
			const line = text.slice(0, match.index).split('\n').length;
			used.push({ name: match[1], at: `${relative(src, file)}:${line}` });
		}
	}
	return { defined, used };
}

describe('CSS custom properties', () => {
	it('are scanned at all', () => {
		const { defined, used } = scan();
		expect(defined.has('--bg-primary')).toBe(true);
		expect(used.length).toBeGreaterThan(500);
	});

	it('are all defined wherever a page uses one', () => {
		const { defined, used } = scan();
		const undefinedUses = used.filter((use) => !defined.has(use.name)).map((use) => `${use.at} ${use.name}`);
		expect(undefinedUses).toEqual([]);
	});

	it('include color-scheme: dark, so native controls are not light', () => {
		const css = readFileSync(join(src, 'lib/app.css'), 'utf8');
		const root = css.slice(css.indexOf(':root {'), css.indexOf('}', css.indexOf(':root {')));
		expect(root).toContain('color-scheme: dark;');
	});
});

// What a walk through the pages in a browser showed: each of these looked
// broken without anything failing.
describe('Code', () => {
	it('is set in the one list of fonts there is', () => {
		const own = readdirSync(src, { recursive: true, encoding: 'utf8' })
			.filter((path: string) => path.endsWith('.svelte'))
			.filter((path: string) => /font-family:(?!\s*(var\(|inherit))[^;]*monospace/.test(readFileSync(join(src, path), 'utf8')));
		expect(own).toEqual([]);
	});
});

describe('Page styles', () => {
	const read = (path: string) => readFileSync(join(src, path), 'utf8');
	/** The declarations of every rule whose selector list has `selector`. */
	const declarations = (css: string, selector: string) =>
		[...css.replace(/^[\s\S]*<style>/, '').matchAll(/([^{}]+)\{([^{}]*)\}/g)]
			.filter(([, selectors]) =>
				selectors.replace(/\/\*[\s\S]*?\*\//g, '').split(',').some((one) => one.trim() === selector),
			)
			.map(([, , body]) => body)
			.join('');
	const pull = 'routes/[owner]/[repo]/pulls/[number]/+page.svelte';

	it('put the sign-in and reset cards in the middle of the page', () => {
		const css = read('lib/app.css');
		for (const page of ['main > .login-page', 'main > .reset-page']) {
			// `align-items` and `justify-content` say nothing to a block.
			expect(declarations(css, page), page).toMatch(/display:\s*flex/);
		}
	});

	it('keep the cards of signing in within a narrow screen', () => {
		for (const page of ['login', 'register', 'forgot-password', 'verify-email']) {
			// Centered, a card wider than the screen loses its left edge for good.
			expect(declarations(read(`routes/${page}/+page.svelte`), '.login-card'), page).toMatch(/width: min\(\d+px, 100%\)/);
		}
	});

	it('show that a button with a variant class alone is disabled', () => {
		expect(read('lib/app.css')).toMatch(
			/:where\(\.btn-primary, \.btn-secondary, \.btn-outline, \.btn-danger\):where\(:disabled\) \{[^}]*opacity:/,
		);
	});

	it('give a button with a variant class alone the look of a button', () => {
		const shared = read('lib/app.css').match(/:where\(\.btn-primary, \.btn-secondary, \.btn-outline, \.btn-danger\) \{([^}]*)\}/)?.[1];
		for (const property of ['padding', 'border', 'border-radius', 'font-size']) {
			expect(shared, property).toMatch(new RegExp(`(^|\\s)${property}:`));
		}
		expect(read('lib/app.css')).toMatch(/:where\(\.btn-secondary\) \{[^}]*background:[^}]*color:/);
	});

	it('show how to comment on a line without a mouse over it', () => {
		const css = read(pull);
		expect(declarations(css, '.comment-gutter button:focus-visible')).toMatch(/color: var\(--on-fill\)/);
		expect(css).toMatch(/@media \(hover: none\) \{\s*\.comment-gutter button \{ width: 24px; height: 24px; color: var\(--accent\); \}/);
		// The lines scroll, which cuts off a ring drawn around the first and the last.
		expect(declarations(css, '.comment-gutter button')).toMatch(/--focus-offset: 0px/);
	});

	it('keep the branches of a new pull request inside its form', () => {
		const css = read('routes/[owner]/[repo]/pulls/+page.svelte');
		expect(declarations(css, '.branch-row')).toMatch(/flex-wrap:\s*wrap/);
		// A list is as wide as its longest branch, unless it is told otherwise.
		expect(declarations(css, '.branch-row select')).toMatch(/max-width: 100%/);
	});

	it('count one changed file in words that fit one', () => {
		const en = JSON.parse(read('lib/i18n/translations/en.json'));
		expect(en.pulls.files_changed).toBe(en.pulls.compare.files_changed);
	});
});
