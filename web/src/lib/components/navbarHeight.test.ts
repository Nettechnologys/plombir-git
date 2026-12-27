import { afterEach, describe, expect, it, vi } from 'vitest';

import Navbar from './Navbar.svelte';
import { renderComponent, type RenderedComponent } from '../test/render';
import { appRules, readSource } from '../test/styles';

// The navigation stays at the top of the window. What a link scrolled to began
// under it, so the first lines of a comment or a heading were not to be seen.
let rendered: RenderedComponent | undefined;
afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
	vi.unstubAllGlobals();
	vi.restoreAllMocks();
});

const height = () => document.documentElement.style.getPropertyValue('--nav-height');

describe('the height of the navigation', () => {
	it('is told to the page, also when it changes, and taken back', async () => {
		let resized = () => {};
		vi.stubGlobal('ResizeObserver', class {
			constructor(callback: () => void) { resized = callback; }
			observe() {}
			disconnect() {}
		});
		const measured = vi.spyOn(HTMLElement.prototype, 'offsetHeight', 'get').mockReturnValue(63);
		rendered = await renderComponent(Navbar);
		expect(height()).toBe('63px');
		measured.mockReturnValue(104);
		resized();
		expect(height()).toBe('104px');
		await rendered.destroy();
		rendered = undefined;
		expect(height()).toBe('');
	});

	it('is left free above whatever the page scrolls to', () => {
		expect(readSource('lib/app.css')).toMatch(/html \{[^}]*scroll-padding-top: calc\(var\(--nav-height\)/);
	});

	it('is left free above whatever stays in view', () => {
		const underIt = appRules().filter(({ selector, declarations }) =>
			selector !== '.navbar'
			&& declarations.some(({ property, value }) => property === 'position' && value === 'sticky')
			&& !declarations.some(({ property, value }) => property === 'top' && value.includes('var(--nav-height)')));
		expect(underIt.map(({ file, selector }) => `${file} ${selector}`)).toEqual([]);
	});

	// In one column with the text it would stay over it.
	it.each(['.wiki-sidebar', '.issue-sidebar'])('does not keep %s in view on a narrow screen', (sidebar) => {
		const positions = appRules()
			.filter(({ selector }) => selector === sidebar)
			.flatMap(({ declarations }) => declarations)
			.filter(({ property }) => property === 'position');
		expect(positions.map(({ value }) => value)).toEqual(['sticky', 'static']);
	});
});
