import { afterEach, beforeEach, expect, it, vi } from 'vitest';

import ReleasesPage from '../routes/[owner]/[repo]/releases/+page.svelte';
import { setTestPage } from './test/app';
import { instance, releases, repos, resetTestClient } from './test/client';
import { element, renderComponent, type RenderedComponent } from './test/render';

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
});

async function notes(body: string): Promise<Element> {
	const release = {
		id: 7, tag_name: 'v1', title: 'One', body, is_draft: false, is_prerelease: false,
		created_at: '2026-12-26T12:00:00Z',
	};
	releases.list.mockResolvedValue({ data: [release], pagination: { total_pages: 1 } });
	rendered = await renderComponent(ReleasesPage);
	await vi.waitFor(() => element(rendered!.container, '.release-body'));
	return element(rendered.container, '.release-body');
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
