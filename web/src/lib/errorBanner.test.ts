import { afterEach, describe, expect, it } from 'vitest';

import ErrorBanner from './components/ErrorBanner.svelte';
import { renderComponent, type RenderedComponent } from './test/render';
import { readSource, sourceFiles } from './test/styles';

// card_896cba52136d: 46 of the 85 places that show a failure said nothing to a
// screen reader: a red box appeared and the focus stayed where it was. One
// component shows failures now, and it announces them.

let rendered: RenderedComponent | undefined;
afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
});

/** What the page read about a thing, not a failure of what the reader just did. */
const REPORTED = new Set(['task-error', 'attestation-error', 'error-detail']);
/** The same for a class put on by a condition: the word for a mirror's state. */
const REPORTED_WHEN = new Set(['error-state']);

describe('a failure', () => {
	it('is announced when it appears', async () => {
		rendered = await renderComponent(ErrorBanner, { message: 'The branch is protected' });
		const alert = rendered.container.querySelector('[role="alert"]');
		expect(alert?.textContent?.trim()).toBe('The branch is protected');
		expect(alert?.classList.contains('error-banner')).toBe(true);
	});

	it('leaves nothing behind when there is none', async () => {
		rendered = await renderComponent(ErrorBanner, { message: '' });
		expect(rendered.container.querySelector('[role="alert"]')).toBeNull();
	});

	it('is shown by the component, or carries the role itself', () => {
		const silent = sourceFiles(/\.svelte$/).flatMap((file) => {
			if (file === 'lib/components/ErrorBanner.svelte') return [];
			const markup = readSource(file)
				.replace(/<(script|style)[\s\S]*?<\/\1>/g, (block) => block.replace(/[^\n]/g, ' '));
			const line = (index: number) => markup.slice(0, index).split('\n').length;
			const directives = [...markup.matchAll(/<[a-z][\w-]*\s[^<]*?\bclass:(error-[\w-]+)[^<]*?>/g)]
				.filter((tag) => !REPORTED_WHEN.has(tag[1]) && !/\brole="(?:alert|status)"/.test(tag[0]))
				.map((tag) => `${file}:${line(tag.index)} class:${tag[1]}`);
			return directives.concat([...markup.matchAll(/<[a-z][\w-]*\s[^<]*?\bclass="([^"]*)"[^<]*?>/g)].flatMap((tag) => {
				const names = tag[1].replace(/\{[^}]*\}/g, ' ').split(/\s+/);
				const own = names.some((name) => /^error-(?:banner|box|message|state)$/.test(name));
				const other = names.some((name) => /(?:^|-)error$/.test(name) && !REPORTED.has(name));
				if (!own && !(other && !/\brole="(?:alert|status)"/.test(tag[0]))) return [];
				return [`${file}:${line(tag.index)} ${tag[0].replace(/\s+/g, ' ')}`];
			}));
		});
		expect(silent).toEqual([]);
	});
});
