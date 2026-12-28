import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import PipelinesPage from '../../routes/[owner]/[repo]/pipelines/+page.svelte';
import { fetchUser, logout } from '../stores/auth.svelte';
import { setTestPage } from '../test/app';
import {
	artifacts,
	auth,
	connectJobLogWebSocket,
	pipelines,
	repos,
	resetTestClient,
} from '../test/client';
import { openModalFrom } from '../test/modalContract';
import { click, element, renderComponent, type RenderedComponent } from '../test/render';

// card_c8b3fa9f0ebc: a job translated from an Actions workflow runs its steps
// one by one, and the job log lists them — each with its own status and its
// own log, the whole job's log one click away.

const timestamp = '2026-10-20T00:00:00Z';

let rendered: RenderedComponent | undefined;

beforeEach(async () => {
	resetTestClient();
	auth.me.mockResolvedValue({ id: 1, username: 'alice', email: 'alice@example.com', is_admin: false });
	repos.get.mockResolvedValue({ default_branch: 'main', viewer_permission: 'read' });
	repos.starred.mockResolvedValue({ starred: false });
	repos.watchStatus.mockResolvedValue({ watch_state: 'not_watching' });
	repos.branches.mockResolvedValue([]);
	artifacts.list.mockResolvedValue([]);
	connectJobLogWebSocket.mockReturnValue({ close: vi.fn() });
	await fetchUser();
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
	await logout();
});

describe('pipeline job steps', () => {
	it('lists a job’s steps and shows one step’s own log', async () => {
		const pipeline = {
			id: 1, status: 'success', commit_sha: 'abcdef1', commit_message: 'Pipeline 1',
			ref_name: 'main', started_at: timestamp, finished_at: timestamp,
		};
		const step = (number: number, name: string, status: string, conclusion: string | null) => ({
			number, name, status, conclusion, exit_code: null, has_log: true,
			started_at: timestamp, finished_at: timestamp,
		});
		const job = {
			id: 5, name: 'build/build [os=linux]', display_name: 'Build on linux', status: 'success',
			started_at: timestamp, finished_at: timestamp,
			steps: [
				step(1, 'Compile', 'success', 'success'),
				step(2, 'Flaky', 'failure', 'success'),
				step(3, 'Deploy', 'skipped', 'skipped'),
			],
		};
		pipelines.list.mockResolvedValue({ data: [pipeline], pagination: { total_pages: 1 } });
		pipelines.get.mockResolvedValue({
			pipeline,
			stages: [{ id: 2, name: 'build', status: 'success', started_at: timestamp, finished_at: timestamp, jobs: [job] }],
		});
		pipelines.jobLog.mockResolvedValue({ content: 'the whole job', offset: 0, next_offset: 13, total_length: 13 });
		pipelines.jobStepLog.mockResolvedValue({ number: 2, status: 'failure', content: 'flaky output' });
		setTestPage('/alice/demo/pipelines', { owner: 'alice', repo: 'demo' });
		rendered = await renderComponent(PipelinesPage);
		await click(element(rendered.container, '.pipeline-item'));
		// card_1535b3af81ac: `jobs.<id>.name` is shown, the job's id beside it.
		expect(element(rendered.container, '.job-card .job-name').textContent).toBe('Build on linux');
		expect(element(rendered.container, '.job-card .job-id').textContent).toBe('build/build [os=linux]');

		const dialog = await openModalFrom(rendered.container, element<HTMLElement>(rendered.container, '.job-card'));
		expect(element(dialog, '#pipeline-log-title').textContent).toBe('Build on linux');
		const names = [...dialog.querySelectorAll('.log-step-name')].map((name) => name.textContent);
		expect(names).toEqual(['1. Compile', '2. Flaky', '3. Deploy']);
		expect(dialog.textContent).toContain('failed, continued on error');
		expect(element(dialog, '.log-content').textContent).toContain('the whole job');

		const steps = [...dialog.querySelectorAll<HTMLButtonElement>('.log-step')];
		await click(steps[2]);
		await vi.waitFor(() => expect(element(dialog, '.log-content').textContent).toContain('flaky output'));
		expect(pipelines.jobStepLog).toHaveBeenCalledWith('alice', 'demo', 1, 5, 2);
		expect(element(dialog, '.log-content').textContent).not.toContain('the whole job');
		expect(steps[2].getAttribute('aria-pressed')).toBe('true');

		await click(steps[0]);
		await vi.waitFor(() => expect(element(dialog, '.log-content').textContent).toContain('the whole job'));
	});

	// card_d2d1294d9d26: no log, and a log that was there, are two things.
	it('says that the log was deleted for its age, of the job and of a step', async () => {
		const pipeline = {
			id: 1, status: 'success', commit_sha: 'abcdef1', commit_message: 'Pipeline 1',
			ref_name: 'main', started_at: timestamp, finished_at: timestamp,
		};
		const removed = '2026-12-01 00:00:00';
		const job = {
			id: 5, name: 'build', status: 'success', started_at: timestamp, finished_at: timestamp,
			has_log: false, log_removed_at: removed,
			steps: [{
				number: 1, name: 'Compile', status: 'success', conclusion: 'success', exit_code: 0,
				has_log: false, started_at: timestamp, finished_at: timestamp,
			}],
		};
		const silent = { ...job, id: 6, name: 'silent', log_removed_at: undefined, steps: [] };
		pipelines.list.mockResolvedValue({ data: [pipeline], pagination: { total_pages: 1 } });
		pipelines.get.mockResolvedValue({
			pipeline,
			stages: [{ id: 2, name: 'build', status: 'success', started_at: timestamp, finished_at: timestamp, jobs: [job, silent] }],
		});
		pipelines.jobLog.mockImplementation(async (_owner: string, _repo: string, _pipeline: number, id: number) => ({
			content: '', offset: 0, next_offset: 0, total_length: 0,
			...(id === 5 ? { log_removed_at: removed } : {}),
		}));
		pipelines.jobStepLog.mockResolvedValue({ number: 1, status: 'success', content: '', log_removed_at: removed });
		setTestPage('/alice/demo/pipelines', { owner: 'alice', repo: 'demo' });
		rendered = await renderComponent(PipelinesPage);
		await click(element(rendered.container, '.pipeline-item'));
		const cards = [...rendered.container.querySelectorAll<HTMLElement>('.job-card')];

		let dialog = await openModalFrom(rendered.container, cards[0]);
		const shown = () => element(dialog, '.log-content').textContent;
		await vi.waitFor(() => expect(shown()).toContain('The log was deleted on'));
		await click([...dialog.querySelectorAll<HTMLButtonElement>('.log-step')][1]);
		await vi.waitFor(() => expect(pipelines.jobStepLog).toHaveBeenCalled());
		expect(shown()).toContain('The log was deleted on');
		await click(element(dialog, '.btn-close'));

		dialog = await openModalFrom(rendered.container, cards[1]);
		expect(shown()).toBe('(no log output)');
	});

	// card_e925c7cedd46: a job's log arrives live, then the runner writes the
	// whole log once more when the job ends. That one replaces the live text,
	// so it is read from the start, not appended at the live text's offset.
	it('reads a replaced log from the start instead of appending to the live one', async () => {
		const pipeline = {
			id: 1, status: 'running', commit_sha: 'abcdef1', commit_message: 'Pipeline 1',
			ref_name: 'main', started_at: timestamp, finished_at: null,
		};
		const job = { id: 5, name: 'agent', status: 'running', started_at: timestamp, finished_at: null, steps: [] };
		pipelines.list.mockResolvedValue({ data: [pipeline], pagination: { total_pages: 1 } });
		pipelines.get.mockResolvedValue({
			pipeline,
			stages: [{ id: 2, name: 'agent', status: 'running', started_at: timestamp, finished_at: null, jobs: [job] }],
		});
		let stored = 'live part';
		pipelines.jobLog.mockImplementation(
			async (_owner: string, _repo: string, _pipeline: number, _job: number, offset = 0) => ({
				content: stored.slice(offset),
				offset,
				next_offset: stored.length,
				total_length: stored.length,
			}),
		);
		setTestPage('/alice/demo/pipelines', { owner: 'alice', repo: 'demo' });
		rendered = await renderComponent(PipelinesPage);
		await click(element(rendered.container, '.pipeline-item'));
		const dialog = await openModalFrom(rendered.container, element<HTMLElement>(rendered.container, '.job-card'));
		await vi.waitFor(() => expect(element(dialog, '.log-content').textContent).toBe('live part'));

		const onLog = connectJobLogWebSocket.mock.calls[0]?.[1] as (chunk: string, replaced: boolean) => void;
		stored = 'the final whole log';
		onLog(stored, true);
		await vi.waitFor(() => expect(element(dialog, '.log-content').textContent).toBe('the final whole log'));
	});

	// card_ebbae18b176c: a step has a log of its own once it has ended.
	it('shows what a running step prints, and goes on with it', async () => {
		const pipeline = {
			id: 1, status: 'running', commit_sha: 'abcdef1', commit_message: 'Pipeline 1',
			ref_name: 'main', started_at: timestamp, finished_at: null,
		};
		const step = (number: number, name: string, status: string, has_log: boolean) => ({
			number, name, status, conclusion: null, exit_code: null, has_log, started_at: timestamp, finished_at: null,
		});
		const job = {
			id: 5, name: 'build', status: 'running', started_at: timestamp, finished_at: null,
			steps: [step(1, 'Compile', 'success', true), step(2, 'Test', 'running', false), step(3, 'Pack', 'queued', false)],
		};
		pipelines.list.mockResolvedValue({ data: [pipeline], pagination: { total_pages: 1 } });
		pipelines.get.mockResolvedValue({
			pipeline,
			stages: [{ id: 2, name: 'build', status: 'running', started_at: timestamp, finished_at: null, jobs: [job] }],
		});
		let stored = '▶ step 1/3: Compile\ncompiled\n▶ step 2/3: Test\nfirst\n';
		pipelines.jobLog.mockImplementation(
			async (_owner: string, _repo: string, _pipeline: number, _job: number, offset = 0) => ({
				content: stored.slice(offset), offset, next_offset: stored.length, total_length: stored.length,
			}),
		);
		pipelines.jobStepLog.mockResolvedValue({ number: 2, status: 'running', content: '' });
		setTestPage('/alice/demo/pipelines', { owner: 'alice', repo: 'demo' });
		rendered = await renderComponent(PipelinesPage);
		await click(element(rendered.container, '.pipeline-item'));
		const dialog = await openModalFrom(rendered.container, element<HTMLElement>(rendered.container, '.job-card'));
		await vi.waitFor(() => expect(element(dialog, '.log-content').textContent).toContain('compiled'));

		await click([...dialog.querySelectorAll<HTMLButtonElement>('.log-step')][2]);
		await vi.waitFor(() => expect(element(dialog, '.log-content').textContent).toBe('first\n'));

		const log = element<HTMLElement>(dialog, '.log-content');
		Object.defineProperty(log, 'scrollHeight', { value: 1000 });
		const onLog = connectJobLogWebSocket.mock.calls[0]?.[1] as (chunk: string, replaced: boolean) => void;
		const print = async (text: string) => {
			const asked = pipelines.jobLog.mock.calls.length;
			stored += text;
			onLog(text, false);
			await vi.waitFor(() => expect(pipelines.jobLog.mock.calls.length).toBeGreaterThan(asked));
			await new Promise((resolve) => setTimeout(resolve, 50));
		};
		await print('second\n');
		expect(log.textContent).toBe('first\nsecond\n');
		expect(log.scrollTop).toBe(1000);

		// The next step prints, and this one stays where it is read.
		log.scrollTop = 5;
		await print('▶ step 3/3: Pack\npacked\n');
		expect(log.textContent).toBe('first\nsecond\n');
		expect(log.scrollTop).toBe(5);
	});

	it('does not say in the log of one job that a step of another was not read', async () => {
		const pipeline = {
			id: 1, status: 'success', commit_sha: 'abcdef1', commit_message: 'Pipeline 1',
			ref_name: 'main', started_at: timestamp, finished_at: timestamp,
		};
		const job = (id: number, name: string) => ({
			id, name, status: 'success', started_at: timestamp, finished_at: timestamp,
			steps: [{
				number: 1, name: 'Compile', status: 'success', conclusion: 'success', exit_code: null,
				has_log: true, started_at: timestamp, finished_at: timestamp,
			}],
		});
		pipelines.list.mockResolvedValue({ data: [pipeline], pagination: { total_pages: 1 } });
		pipelines.get.mockResolvedValue({
			pipeline,
			stages: [{
				id: 2, name: 'build', status: 'success', started_at: timestamp, finished_at: timestamp,
				jobs: [job(5, 'one'), job(6, 'other')],
			}],
		});
		pipelines.jobLog.mockResolvedValue({ content: 'whole\n', offset: 0, next_offset: 6, total_length: 6 });
		let fail = (_error: Error) => {};
		pipelines.jobStepLog.mockImplementation((_owner: string, _repo: string, _pipeline: number, jobId: number) =>
			jobId === 5
				? new Promise((_, reject) => { fail = reject; })
				: Promise.resolve({ number: 1, status: 'success', content: 'of the other\n' }));
		setTestPage('/alice/demo/pipelines', { owner: 'alice', repo: 'demo' });
		rendered = await renderComponent(PipelinesPage);
		await click(element(rendered.container, '.pipeline-item'));
		const cards = () => [...rendered!.container.querySelectorAll<HTMLElement>('.job-card')];
		await vi.waitFor(() => expect(cards()).toHaveLength(2));
		const step = (dialog: Element) => [...dialog.querySelectorAll<HTMLButtonElement>('.log-step')][1];

		const first = await openModalFrom(rendered.container, cards()[0]);
		await vi.waitFor(() => expect(step(first)).toBeTruthy());
		await click(step(first));
		await click(cards()[1]);
		await vi.waitFor(() => expect(element(document, '.log-content').textContent).toBe('whole\n'));
		await click(step(document.documentElement));
		await vi.waitFor(() => expect(element(document, '.log-content').textContent).toBe('of the other\n'));
		fail(new Error('gone'));
		await new Promise((resolve) => setTimeout(resolve, 50));
		expect(element(document, '.log-content').textContent).toBe('of the other\n');
	});

	it('shows no step list for a job that runs one script', async () => {
		const pipeline = {
			id: 1, status: 'success', commit_sha: 'abcdef1', commit_message: 'Pipeline 1',
			ref_name: 'main', started_at: timestamp, finished_at: timestamp,
		};
		const job = { id: 5, name: 'native', status: 'success', started_at: timestamp, finished_at: timestamp, steps: [] };
		pipelines.list.mockResolvedValue({ data: [pipeline], pagination: { total_pages: 1 } });
		pipelines.get.mockResolvedValue({
			pipeline,
			stages: [{ id: 2, name: 'build', status: 'success', started_at: timestamp, finished_at: timestamp, jobs: [job] }],
		});
		pipelines.jobLog.mockResolvedValue({ content: 'script output', offset: 0, next_offset: 13, total_length: 13 });
		setTestPage('/alice/demo/pipelines', { owner: 'alice', repo: 'demo' });
		rendered = await renderComponent(PipelinesPage);
		await click(element(rendered.container, '.pipeline-item'));
		expect(element(rendered.container, '.job-card .job-name').textContent).toBe('native');
		expect(rendered.container.querySelector('.job-card .job-id')).toBeNull();

		const dialog = await openModalFrom(rendered.container, element<HTMLElement>(rendered.container, '.job-card'));
		expect(dialog.querySelector('.log-steps')).toBeNull();
		expect(element(dialog, '.log-content').textContent).toContain('script output');
	});
});
