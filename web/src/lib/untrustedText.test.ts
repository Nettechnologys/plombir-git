import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
// Reads the checked-out sources, as `nativeDialogs.test.ts` does.
// @ts-expect-error Node declarations are intentionally absent from the app.
import { readFileSync, readdirSync } from 'node:fs';
// @ts-expect-error Node declarations are intentionally absent from the app.
import { join, relative } from 'node:path';

import PipelinesPage from '../routes/[owner]/[repo]/pipelines/+page.svelte';
import ReleasesPage from '../routes/[owner]/[repo]/releases/+page.svelte';
import WikiPage from '../routes/[owner]/[repo]/wiki/[title]/+page.svelte';
import { setTestPage } from './test/app';
import {
	artifacts,
	connectJobLogWebSocket,
	instance,
	pipelines,
	releases,
	repos,
	resetTestClient,
	wiki,
} from './test/client';
import { openModalFrom } from './test/modalContract';
import { click, element, renderComponent, type RenderedComponent } from './test/render';
import { highlightText } from './utils/search';

declare const process: { cwd(): string };

// Text somebody else wrote is shown as text. Whatever looks like markup in it
// stays what the reader sees, and never becomes a part of the page.

const TEXT = '<img src=x onerror=alert(1)> "quoted" <script>alert(1)</script>';
const timestamp = '2026-12-26T12:00:00Z';

let rendered: RenderedComponent | undefined;

beforeEach(() => {
	resetTestClient();
	repos.get.mockResolvedValue({ default_branch: 'main', viewer_permission: 'read' });
	repos.branches.mockResolvedValue([]);
	repos.starred.mockResolvedValue({ starred: false });
	repos.watchStatus.mockResolvedValue({ watch_state: 'not_watching' });
	instance.get.mockResolvedValue({ attestation_enabled: false });
	wiki.list.mockResolvedValue([]);
	artifacts.list.mockResolvedValue([]);
	connectJobLogWebSocket.mockReturnValue({ close: vi.fn() });
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
});

/** What a page must not have got out of a text: elements and attributes that run. */
function active(root: ParentNode): string[] {
	return Array.from(root.querySelectorAll('*')).flatMap((node) => [
		...(node.matches('script, iframe, object, embed, img[src="x"]') ? [node.outerHTML] : []),
		...node
			.getAttributeNames()
			.filter((name) => name.startsWith('on'))
			.map((name) => `${node.localName} ${name}`),
	]);
}

describe('text somebody else wrote', () => {
	it('is highlighted by the search as text', () => {
		for (const query of ['img', '<img', 'onerror=alert(1)>', '"<script>"', 'src=x "quoted"']) {
			const shown = document.createElement('div');
			shown.innerHTML = highlightText(TEXT, query);
			expect(shown.textContent, query).toBe(TEXT);
			const marks = Array.from(shown.querySelectorAll('*'));
			expect(marks.length, query).toBeGreaterThan(0);
			expect(marks.every((node) => node.localName === 'mark'), query).toBe(true);
		}
	});

	it('gives a wiki heading an anchor and nothing else', async () => {
		wiki.get.mockResolvedValue({
			title: 'Home', content: '# One" onclick="alert(1)" x="\n\ntext', version: 1, updated_at: timestamp,
		});
		setTestPage('/alice/demo/wiki/Home', { owner: 'alice', repo: 'demo', title: 'Home' });
		rendered = await renderComponent(WikiPage);
		const heading = element(rendered.container, '.wiki-content h1');
		expect(heading.textContent).toContain('onclick="alert(1)"');
		expect(heading.getAttributeNames()).toEqual(['id']);
		expect(heading.id).toBe('one-onclick-alert-1-x');
		expect(active(rendered.container)).toEqual([]);
	});

	it('is the title, the tag and the body of a release', async () => {
		const release = {
			id: 7, tag_name: TEXT, title: TEXT, body: TEXT, is_draft: false, is_prerelease: false,
			created_at: timestamp,
		};
		releases.list.mockResolvedValue({ data: [release], pagination: { total_pages: 1 } });
		releases.listAssets.mockResolvedValue([]);
		setTestPage('/alice/demo/releases', { owner: 'alice', repo: 'demo' });
		rendered = await renderComponent(ReleasesPage);
		await vi.waitFor(() => element(rendered!.container, '.release-body'));
		expect(element(rendered.container, '.release-body').textContent).toBe(TEXT);
		expect(element(rendered.container, '.release-title').textContent).toBe(TEXT);
		expect(element(rendered.container, '.tag-badge').textContent).toContain(TEXT);
		expect(active(rendered.container)).toEqual([]);
	});

	it('is the log of a job and the names of its steps', async () => {
		const run = { status: 'success', started_at: timestamp, finished_at: timestamp };
		const pipeline = { id: 1, commit_sha: 'abcdef1', commit_message: TEXT, ref_name: 'main', ...run };
		const step = { number: 1, name: TEXT, conclusion: 'success', exit_code: 0, has_log: true, ...run };
		pipelines.list.mockResolvedValue({ data: [pipeline], pagination: { total_pages: 1 } });
		pipelines.get.mockResolvedValue({
			pipeline,
			stages: [{ id: 2, name: TEXT, ...run, jobs: [{ id: 5, name: TEXT, steps: [step], ...run }] }],
		});
		const log = `\u001b[31m${TEXT}\u001b[0m`;
		pipelines.jobLog.mockResolvedValue({
			content: log, offset: 0, next_offset: log.length, total_length: log.length,
		});
		setTestPage('/alice/demo/pipelines', { owner: 'alice', repo: 'demo' });
		rendered = await renderComponent(PipelinesPage);
		await click(element<HTMLElement>(rendered.container, '.pipeline-item'));
		const dialog = await openModalFrom(
			rendered.container,
			element<HTMLElement>(rendered.container, '.job-card'),
		);
		await vi.waitFor(() =>
			expect(element(dialog, '.log-content').textContent).toContain(TEXT),
		);
		expect(element(dialog, '.log-step-name').textContent).toBe(`1. ${TEXT}`);
		expect(active(document)).toEqual([]);
	});

	// Everywhere else it is a Svelte expression, which is text by itself. These
	// are the places that put markup in a page, and what each of them puts
	// there: `renderMarkdown` sanitizes, the highlighters escape, and the QR
	// code is drawn by the server. A new one belongs here once the same is true
	// of it.
	it('becomes markup only where a page says so', () => {
		const src = join(process.cwd(), 'src');
		const found: Record<string, string[]> = {};
		const walk = (directory: string) => {
			for (const entry of readdirSync(directory, { withFileTypes: true })) {
				const path = join(directory, entry.name);
				if (entry.isDirectory()) walk(path);
				else if (entry.name.endsWith('.svelte')) {
					const markup = readFileSync(path, 'utf8')
						.replace(/<script[\s\S]*?<\/script>/g, '')
						.replace(/<!--[\s\S]*?-->/g, '');
					const puts = [...markup.matchAll(/\{@html\s+(\w+(?:\.\w+)*)/g)].map((match) => match[1]);
					if (puts.length !== markup.split('{@html').length - 1) puts.push('unreadable');
					if (/innerHTML|insertAdjacentHTML/.test(markup)) puts.push('innerHTML');
					if (puts.length > 0) {
						found[relative(src, path).replaceAll('\\', '/')] = [...new Set(puts)].sort();
					}
				}
			}
		};
		walk(src);
		expect(found).toEqual({
			'lib/components/FileEditor.svelte': ['highlightedContent', 'renderedPreview'],
			'routes/[owner]/[repo]/+page.svelte': ['renderedReadme'],
			'routes/[owner]/[repo]/blob/[...path]/+page.svelte': ['highlightedLines', 'renderedMarkdown'],
			'routes/[owner]/[repo]/issues/[number]/+page.svelte': ['renderMarkdown'],
			'routes/[owner]/[repo]/pulls/[number]/+page.svelte': ['renderMarkdown'],
			'routes/[owner]/[repo]/wiki/[title]/+page.svelte': ['renderedHtml'],
			'routes/search/+page.svelte': ['highlightText'],
			'routes/settings/security/+page.svelte': ['setup.qr_svg'],
		});
	});
});
