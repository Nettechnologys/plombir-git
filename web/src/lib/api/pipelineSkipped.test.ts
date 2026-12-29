import { afterEach, beforeEach, expect, it, vi } from 'vitest';

import PipelinesPage from '../../routes/[owner]/[repo]/pipelines/+page.svelte';
import { fetchUser, logout } from '../stores/auth.svelte';
import { setTestPage } from '../test/app';
import { artifacts, auth, pipelines, repos, resetTestClient } from '../test/client';
import { click, element, renderComponent, settle, type RenderedComponent } from '../test/render';

// card_76d60cbcebca: a pipeline every job of which was skipped is `skipped`.

const detail = (status: string) => ({
	pipeline: {
		id: 7, status, commit_sha: 'abcdef0123456789', commit_message: 'Ship', ref_name: 'main',
		started_at: null, finished_at: null, waits_for: null,
	},
	stages: [{
		stage: { id: 1, name: 'test', status },
		jobs: [{ id: 11, name: 'test', status, started_at: null, finished_at: null, exit_code: null, steps: [], gate: null }],
	}],
});

let rendered: RenderedComponent | undefined;

beforeEach(async () => {
	vi.clearAllMocks();
	resetTestClient();
	auth.me.mockResolvedValue({
		id: 1, username: 'alice', email: 'alice@example.com', is_admin: false, display_name: 'Alice',
	});
	await fetchUser();
	repos.get.mockResolvedValue({ default_branch: 'main', viewer_permission: 'admin' });
	repos.starred.mockResolvedValue({ starred: false });
	repos.watchStatus.mockResolvedValue({ watch_state: 'not_watching' });
	repos.branches.mockResolvedValue([{ name: 'main', is_default: true }]);
	artifacts.list.mockResolvedValue([]);
	setTestPage('/alice/demo/pipelines', { owner: 'alice', repo: 'demo' });
});

afterEach(async () => {
	vi.useRealTimers();
	await rendered?.destroy();
	rendered = undefined;
	await logout();
});

async function open(status: string) {
	const body = detail(status);
	pipelines.list.mockResolvedValue({ data: [body.pipeline], pagination: { total_pages: 1 } });
	pipelines.get.mockResolvedValue(body);
	rendered = await renderComponent(PipelinesPage);
	await click(element(rendered.container, '.pipeline-item'));
	await settle();
	return rendered.container;
}

it('says that nothing was checked, and why a rule does not accept it', async () => {
	const page = await open('skipped');
	expect(element(page, '.detail-header .badge').textContent).toContain('Skipped');
	const said = element(page, '.all-skipped').textContent;
	expect(said).toContain('every job of this pipeline was skipped');
	expect(said).toContain('branch rule');
});

it('says nothing of the kind of one that ran', async () => {
	const page = await open('success');
	expect(page.querySelector('.all-skipped')).toBeNull();
});

it('is asked about until it is skipped, and not after that', async () => {
	vi.useFakeTimers({ toFake: ['setInterval', 'clearInterval'] });
	await open('pending');
	const asked = pipelines.get.mock.calls.length;
	pipelines.get.mockResolvedValue(detail('skipped'));
	vi.advanceTimersByTime(5000);
	await settle();
	expect(pipelines.get.mock.calls.length).toBe(asked + 1);
	expect(element(rendered!.container, '.all-skipped')).not.toBeNull();
	vi.advanceTimersByTime(20000);
	await settle();
	expect(pipelines.get.mock.calls.length).toBe(asked + 1);
});
