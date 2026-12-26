import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import CommitStatuses from './CommitStatuses.svelte';
import { repos, resetTestClient } from '../test/client';
import { renderComponent, settle, type RenderedComponent } from '../test/render';

let rendered: RenderedComponent | null = null;

const props = { owner: 'alice', repo: 'demo', sha: 'a'.repeat(40) };

beforeEach(() => {
	resetTestClient();
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = null;
	vi.restoreAllMocks();
});

// F34 (card_b0b511d5de99): what an external CI reported on the head commit is
// what a merge may be waiting for, so the pull request shows it.
describe('commit statuses', () => {
	it('names every check with its state, and links only to the web', async () => {
		repos.listCommitStatuses.mockResolvedValue([
			{ id: 1, context: 'jenkins/pipe', state: 'success', description: 'Build #42', target_url: 'https://ci.example.com/42' },
			{ id: 2, context: 'lint', state: 'failure', description: null, target_url: 'javascript:alert(1)' },
		]);
		rendered = await renderComponent(CommitStatuses, props);
		await settle();
		expect(repos.listCommitStatuses).toHaveBeenCalledWith('alice', 'demo', props.sha);
		const rows = [...rendered.container.querySelectorAll('li')];
		expect(rows).toHaveLength(2);
		expect(rows[0].textContent).toContain('jenkins/pipe');
		expect(rows[0].textContent).toContain('Success');
		expect(rows[0].textContent).toContain('Build #42');
		expect(rows[1].textContent).toContain('Failure');
		const links = [...rendered.container.querySelectorAll('a')].map((link) => link.getAttribute('href'));
		expect(links).toEqual(['https://ci.example.com/42']);
	});

	it('shows nothing for a commit nobody reported on', async () => {
		repos.listCommitStatuses.mockResolvedValue([]);
		rendered = await renderComponent(CommitStatuses, props);
		await settle();
		expect(rendered.container.textContent?.trim()).toBe('');
	});

	it('does not pass an unread list for an empty one', async () => {
		vi.spyOn(console, 'warn').mockImplementation(() => undefined);
		repos.listCommitStatuses.mockRejectedValue(new Error('down'));
		rendered = await renderComponent(CommitStatuses, props);
		await settle();
		expect(rendered.container.textContent).toContain('Status checks could not be loaded.');
	});
});
