import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import PipelinesPage from '../../routes/[owner]/[repo]/pipelines/+page.svelte';
import { fetchUser, logout } from '../stores/auth.svelte';
import type { JobGate, JobGateReason } from './pipelines';
import { setTestPage } from '../test/app';
import { artifacts, auth, pipelines, repos, resetTestClient } from '../test/client';
import { click, element, renderComponent, settle, type RenderedComponent } from '../test/render';

// W14B-N1: Run and Approve were offered by the job's status alone, so a click
// before the pipeline reached the stage could only fetch a 409.

const summary = (status: string) => ({
	id: 7, status, commit_sha: 'abcdef0123456789', commit_message: 'Ship', ref_name: 'main',
	started_at: null, finished_at: null, waits_for: null,
});
const job = (id: number, name: string, status: string, gate: JobGate | null = null) => ({
	id, name, status, started_at: null, finished_at: null, exit_code: null, steps: [], gate,
});
const detail = (
	pipelineStatus: string, buildStatus: string, gateStatus: string, stageStatus: string, reason: JobGateReason | null,
) => ({
	pipeline: summary(pipelineStatus),
	stages: [
		{ stage: { id: 1, name: 'build', status: buildStatus }, jobs: [job(11, 'compile', buildStatus)] },
		{ stage: { id: 2, name: 'deploy', status: stageStatus }, jobs: [job(12, 'ship', gateStatus, {
			action: gateStatus === 'manual' ? 'play' : 'approve', allowed: reason === null, reason,
		})] },
	],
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
	await rendered?.destroy();
	rendered = undefined;
	await logout();
});

async function open(body: ReturnType<typeof detail>) {
	pipelines.list.mockResolvedValue({ data: [body.pipeline], pagination: { total_pages: 1 } });
	pipelines.get.mockResolvedValue(body);
	rendered = await renderComponent(PipelinesPage);
	await click(element(rendered.container, '.pipeline-item'));
	await settle();
	return [...rendered.container.querySelectorAll('.job-card')].find((card) => card.textContent?.includes('ship'))!;
}

describe.each([
	['manual', 'Run', () => pipelines.play],
	['waiting_approval', 'Approve', () => pipelines.approve],
] as const)('a %s job', (status, label, method) => {
	it.each([
		['held_code', 'has approved CI of this code yet'],
		['group_over', 'nothing can come of this merge group any more'],
		[status === 'manual' ? 'no_write_access' : 'not_an_approver', status === 'manual' ? 'write access' : 'approve this environment'],
	] as const)('says why the one who reads it cannot answer for it (%s)', async (reason, text) => {
		const card = await open(detail(status, 'success', status, status, reason));
		expect(card.querySelector('.play-job')).toBeNull();
		expect(card.querySelector('.job-waits')?.textContent).toContain(text);
	});

	it('says which stage it waits for, and offers nothing to press', async () => {
		const card = await open(detail('running', 'running', status, 'pending', 'not_reached'));
		expect(card.querySelector('.play-job')).toBeNull();
		expect(card.querySelector('.job-waits')?.textContent).toContain('build');
	});

	it('is offered once the pipeline has stopped at it', async () => {
		method().mockResolvedValue({ released: true });
		const card = await open(detail(status, 'success', status, status, null));
		expect(card.querySelector('.job-waits')).toBeNull();
		const press = element<HTMLButtonElement>(card, '.play-job');
		expect(press.textContent).toContain(label);
		await click(press);
		expect(method()).toHaveBeenCalledWith('alice', 'demo', 7, 12);
	});
});

it('says that an approval was given and more are needed', async () => {
	pipelines.approve.mockResolvedValue({ released: false });
	const card = await open(detail('waiting_approval', 'success', 'waiting_approval', 'waiting_approval', null));
	pipelines.get.mockResolvedValue(
		detail('waiting_approval', 'success', 'waiting_approval', 'waiting_approval', 'already_approved'),
	);
	await click(element(card, '.play-job'));
	await settle();
	const after = [...rendered!.container.querySelectorAll('.job-card')].find((one) => one.textContent?.includes('ship'))!;
	expect(after.querySelector('.play-job')).toBeNull();
	expect(after.querySelector('.job-waits')?.textContent).toContain('needs more approvals');
});
