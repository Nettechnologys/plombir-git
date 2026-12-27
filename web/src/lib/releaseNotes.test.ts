import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import ReleasesPage from '../routes/[owner]/[repo]/releases/+page.svelte';
import en from './i18n/translations/en.json';
import { setTestPage } from './test/app';
import { instance, releases, repos, resetTestClient } from './test/client';
import { click, element, renderComponent, settle, type RenderedComponent } from './test/render';

// card_f8c746de6a6f: the notes of a release were shown as they were typed, and
// only the first 200 characters of them. Nobody without write access could read
// the rest.

let rendered: RenderedComponent | undefined;

beforeEach(() => {
	resetTestClient();
	repos.get.mockResolvedValue({ default_branch: 'main', viewer_permission: 'read' });
	instance.get.mockResolvedValue({ attestation_enabled: false });
	releases.listAssets.mockResolvedValue([]);
	setTestPage('/alice/demo/releases', { owner: 'alice', repo: 'demo' });
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
	vi.restoreAllMocks();
	vi.unstubAllGlobals();
});

async function notes(body: string): Promise<Element> {
	const release = {
		id: 7, tag_name: 'v1', title: 'One', body, is_draft: false, is_prerelease: false,
		created_at: '2026-12-26T12:00:00Z',
	};
	releases.list.mockResolvedValue({ data: [release], pagination: { total_pages: 1 } });
	rendered = await renderComponent(ReleasesPage);
	await vi.waitFor(() => element(rendered!.container, '.release-body .markdown-body'));
	return element(rendered.container, '.release-body .markdown-body');
}

it('are shown as Markdown', async () => {
	const shown = await notes('## What is new\n\n- The price is **12**.\n- [x] stock');
	expect(element(shown, 'h2').textContent).toBe('What is new');
	expect(element(shown, 'li strong').textContent).toBe('12');
	expect(element<HTMLInputElement>(shown, 'li input').checked).toBe(true);
	expect(shown.textContent).not.toMatch(/[#*[\]]/);
});

it('are shown to their end to whoever can read the repository', async () => {
	const lines = Array.from({ length: 100 }, (_, line) => `- change number ${line}`);
	const shown = await notes(lines.join('\n'));
	expect(shown.querySelectorAll('li')).toHaveLength(lines.length);
	expect(shown.textContent).toContain('change number 99');
	expect(shown.textContent).not.toContain('...');
});

it('hold nothing that runs', async () => {
	const shown = await notes(
		'[x](javascript:alert\\(1\\)) <a href="javascript:alert(1)" onclick="alert(1)">y</a>\n\n'
			+ '<input type="text" onfocus="alert(1)" autofocus><script>alert(1)</script>',
	);
	const attributes = Array.from(shown.querySelectorAll('*')).flatMap((node) => node.getAttributeNames());
	expect(attributes.filter((name) => name !== 'class' && name !== 'rel')).toEqual([]);
	expect(shown.querySelector('script, input')).toBeNull();
});

// card_954b3857ec27: notes of hundreds of lines pushed the files of the release
// and every other release many screens away.
describe('that are long', () => {
	const resized = new Set<() => void>();
	let height = 0;

	beforeEach(() => {
		resized.clear();
		vi.stubGlobal('ResizeObserver', class {
			constructor(private readonly callback: () => void) { resized.add(callback); }
			observe() {}
			disconnect() { resized.delete(this.callback); }
		});
		// There is no layout here: this is what the browser would measure.
		vi.spyOn(HTMLElement.prototype, 'offsetHeight', 'get').mockImplementation(() => height);
	});

	const box = () => element(rendered!.container, '.release-body .folded-text');
	const toggle = () => rendered!.container.querySelector<HTMLButtonElement>('.release-body .btn-link');

	it('begin folded, for a reader too, and open and fold again', async () => {
		height = 4000;
		await notes('long');
		expect(box().classList).toContain('folded');
		expect(toggle()!.textContent?.trim()).toBe(en.common.show_all);
		const about = document.getElementById(toggle()!.getAttribute('aria-describedby')!);
		expect(about?.textContent).toBe('One');

		expect(toggle()!.getAttribute('aria-expanded')).toBe('false');
		await click(toggle()!);
		expect(toggle()!.getAttribute('aria-expanded')).toBe('true');
		expect(box().classList).not.toContain('folded');
		expect(toggle()!.textContent?.trim()).toBe(en.common.show_less);

		const back = vi.fn();
		box().scrollIntoView = back;
		vi.spyOn(box(), 'getBoundingClientRect').mockReturnValue({ top: -3000 } as DOMRect);
		await click(toggle()!);
		expect(box().classList).toContain('folded');
		expect(back).toHaveBeenCalledOnce();
	});

	it('are not folded when they fit, and are once a picture has made them long', async () => {
		height = 340;
		await notes('short');
		expect(box().classList).not.toContain('folded');
		expect(toggle()).toBeNull();

		height = 900;
		for (const tell of resized) tell();
		await settle();
		expect(box().classList).toContain('folded');
		expect(toggle()).not.toBeNull();
	});

	it('open when what is folded away is looked for', async () => {
		height = 4000;
		await notes('long');
		const scrolled = vi.spyOn(window, 'scrollBy').mockImplementation(() => {});
		box().scrollTop = 700;
		box().dispatchEvent(new Event('scroll'));
		await settle();
		expect(box().classList).not.toContain('folded');
		expect(scrolled).toHaveBeenCalledWith(0, 700);
	});

	it('are whole on the page of that one release', async () => {
		height = 4000;
		const release = {
			id: 7, tag_name: 'v1', title: 'One', body: 'long', is_draft: false, is_prerelease: false,
			created_at: '2026-12-26T12:00:00Z',
		};
		releases.get.mockResolvedValue(release);
		setTestPage('/alice/demo/releases?release=7', { owner: 'alice', repo: 'demo' });
		rendered = await renderComponent(ReleasesPage);
		await vi.waitFor(() => box());
		expect(box().classList).not.toContain('folded');
		expect(toggle()).toBeNull();
	});
});
