import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// card_f07e83bd6bf4: a person sees what an agent is doing without leaving the
// issue — the run's status, its live log, the pull request it opened or why it
// failed — and may cancel it when the server says they may. The bot's comments
// in the feed are ordinary comments; this is the panel beside them, and the
// bot owner's page of every run.

const viewer = vi.hoisted(() => ({ user: null as null | { id: number; username: string } }));

vi.mock('#lib/stores/auth.svelte', async (importOriginal) => {
	const actual = await importOriginal<typeof import('#lib/stores/auth.svelte')>();
	return {
		...actual,
		isAuthReady: () => true,
		isLoggedIn: () => viewer.user !== null,
		getUser: () =>
			viewer.user ? { ...viewer.user, email: '', is_admin: false, display_name: null } : null,
	};
});

import IssuePage from '../../routes/[owner]/[repo]/issues/[number]/+page.svelte';
import PullRequestPage from '../../routes/[owner]/[repo]/pulls/[number]/+page.svelte';
import PipelinesPage from '../../routes/[owner]/[repo]/pipelines/+page.svelte';
import BotRunsPage from '../../routes/settings/agents/[bot]/runs/+page.svelte';
import { setTestPage } from '../test/app';
import {
	ApiError,
	agentRuns,
	artifacts,
	attachments,
	collaborators,
	formatRunDuration,
	issues,
	milestones,
	pipelines,
	pulls,
	repos,
	resetTestClient,
	reviews,
} from '../test/client';
import { click, element, renderComponent, settle, type RenderedComponent } from '../test/render';

const timestamp = '2026-11-28T10:00:00Z';

const run = (overrides: Record<string, unknown> = {}) => ({
	id: 11,
	bot: 'alice-agent',
	repository: 'alice/demo',
	status: 'running',
	active: true,
	iteration: 1,
	issue_number: 5,
	pull_request_number: null,
	pipeline_id: 41,
	failure_reason: null,
	question: null,
	created_issues: [],
	triggered_by: 'alice',
	created_at: timestamp,
	finished_at: null,
	duration_secs: 75,
	can_cancel: false,
	...overrides,
});

let rendered: RenderedComponent | undefined;

beforeEach(() => {
	vi.clearAllMocks();
	resetTestClient();
	viewer.user = { id: 3, username: 'carol' };
	attachments.list.mockResolvedValue([]);
	repos.starred.mockResolvedValue({ starred: false });
	repos.watchStatus.mockResolvedValue({ watch_state: 'not_watching' });
	repos.get.mockResolvedValue({
		id: 1,
		owner_id: 2,
		name: 'demo',
		default_branch: 'main',
		stars_count: 0,
		is_private: false,
		created_at: timestamp,
		viewer_permission: 'write',
	});
	issues.get.mockResolvedValue({
		id: 50,
		repo_id: 1,
		number: 5,
		title: 'Broken thing',
		body: 'It is broken.',
		state: 'open',
		author_id: 2,
		author: 'alice',
		assignee_id: 9,
		assignee: 'alice-agent',
		milestone_id: null,
		labels: [],
		created_at: timestamp,
		updated_at: timestamp,
		closed_at: null,
	});
	issues.comments.mockResolvedValue([]);
	milestones.list.mockResolvedValue([]);
	collaborators.list.mockResolvedValue([]);
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
	document.body.innerHTML = '';
});

async function openIssue() {
	setTestPage('/alice/demo/issues/5', { owner: 'alice', repo: 'demo', number: '5' });
	rendered = await renderComponent(IssuePage);
	await settle();
	expect(agentRuns.forIssue).toHaveBeenCalledWith('alice', 'demo', 5);
	return rendered.container;
}

function runRow(container: ParentNode, id: number): HTMLElement {
	return element<HTMLElement>(container, `.agent-runs [data-run="${id}"]`);
}

describe('agent runs on the issue page', () => {
	it('shows a run under way with a link to its live log', async () => {
		agentRuns.forIssue.mockResolvedValue([run()]);
		const row = runRow(await openIssue(), 11);
		expect(row.textContent).toContain('Running');
		expect(row.textContent).toContain('@alice-agent');
		const log = element<HTMLAnchorElement>(row, '.agent-run-log');
		expect(log.getAttribute('href')).toBe('/alice/demo/pipelines?pipeline=41');
		expect(log.textContent?.trim()).toBe('Live log');
		expect(row.querySelector('.agent-run-pr')).toBeNull();
		expect(row.querySelector('.agent-run-reason')).toBeNull();
	});

	it('shows the pull request a run opened', async () => {
		agentRuns.forIssue.mockResolvedValue([
			run({ status: 'succeeded', active: false, pull_request_number: 8, finished_at: timestamp }),
		]);
		const row = runRow(await openIssue(), 11);
		expect(row.textContent).toContain('Done');
		const pr = element<HTMLAnchorElement>(row, '.agent-run-pr');
		expect(pr.getAttribute('href')).toBe('/alice/demo/pulls/8');
		expect(pr.textContent).toContain('#8');
		expect(element(row, '.agent-run-log').textContent?.trim()).toBe('Log');
		expect(row.querySelector('.cancel-run')).toBeNull();
	});

	it('shows why a run failed', async () => {
		agentRuns.forIssue.mockResolvedValue([
			run({
				status: 'failed',
				active: false,
				failure_reason: 'the agent finished without opening a pull request',
				finished_at: timestamp,
			}),
		]);
		const row = runRow(await openIssue(), 11);
		expect(row.textContent).toContain('Failed');
		expect(element(row, '.agent-run-reason').textContent).toContain(
			'the agent finished without opening a pull request',
		);
		expect(row.querySelector('.agent-run-pr')).toBeNull();
	});

	it('links to the question a run ended with and says whether it waits', async () => {
		const asked = (id: number, comment_id: number | null, waiting: boolean) =>
			run({ id, status: 'asked', active: false, finished_at: timestamp, question: { comment_id, url: null, waiting } });
		agentRuns.forIssue.mockResolvedValue([asked(13, 72, true), asked(12, 71, false), asked(11, null, false)]);
		const container = await openIssue();
		const waiting = runRow(container, 13);
		expect(element(waiting, '.agent-run-status').textContent?.trim()).toBe('Asked');
		const link = element<HTMLAnchorElement>(waiting, 'a.agent-run-question');
		expect(link.getAttribute('href')).toBe('/alice/demo/issues/5#comment-72');
		expect(link.textContent?.trim()).toBe('Question: waits for an answer');
		expect(waiting.querySelector('.agent-run-reason')).toBeNull();
		expect(element(runRow(container, 12), 'a.agent-run-question').textContent?.trim()).toBe('Question');
		const gone = element(runRow(container, 11), '.agent-run-question');
		expect(gone.tagName).toBe('SPAN');
		expect(gone.textContent?.trim()).toBe('Question deleted');
	});

	it('links to issues created by a run on the issue page', async () => {
		agentRuns.forIssue.mockResolvedValue([
			run({
				id: 14,
				status: 'succeeded',
				active: false,
				finished_at: timestamp,
				created_issues: [
					{ number: 9, url: 'https://git.example.test/alice/demo/issues/9' },
					{ number: 10, url: 'https://git.example.test/alice/demo/issues/10' },
				],
			}),
		]);
		const row = runRow(await openIssue(), 14);
		expect(element(row, '.agent-run-status').textContent?.trim()).toBe('Done');
		const links = Array.from(row.querySelectorAll<HTMLAnchorElement>('a.agent-run-created-issue'));
		expect(links.map((a) => a.getAttribute('href'))).toEqual([
			'/alice/demo/issues/9',
			'/alice/demo/issues/10',
		]);
		expect(links.map((a) => a.textContent?.trim())).toEqual(['Issue #9', 'Issue #10']);
	});

	it('names a later run on the issue by its number', async () => {
		agentRuns.forIssue.mockResolvedValue([run({ id: 12, iteration: 2, pull_request_number: 8 })]);
		expect(runRow(await openIssue(), 12).textContent).toContain('run 2');
	});

	it('shows the run and the bot’s word on it as soon as the bot is assigned', async () => {
		agentRuns.forIssue.mockResolvedValueOnce([]).mockResolvedValue([run({ status: 'queued' })]);
		issues.comments
			.mockResolvedValueOnce([])
			.mockResolvedValue([
				{
					id: 70,
					issue_id: 50,
					author_id: 9,
					author: 'alice-agent',
					author_bot_owner: 'alice',
					body: "I'm on it. You can follow my log as I work: /alice/demo/pipelines?pipeline=41",
					created_at: timestamp,
					updated_at: timestamp,
				},
			]);
		issues.update.mockResolvedValue({
			id: 50, repo_id: 1, number: 5, title: 'Broken thing', body: 'It is broken.', state: 'open',
			author_id: 2, author: 'alice', assignee_id: 9, assignee: 'alice-agent', milestone_id: null,
			labels: [], created_at: timestamp, updated_at: timestamp, closed_at: null,
		});
		const container = await openIssue();
		expect(container.querySelector('.agent-runs')).toBeNull();
		await click(element(container, '.save-links'));
		await settle();
		expect(runRow(container, 11).textContent).toContain('Queued');
		expect(container.textContent).toContain("I'm on it");
	});

	it('has no panel when the issue never had a run', async () => {
		agentRuns.forIssue.mockResolvedValue([]);
		const container = await openIssue();
		expect(container.querySelector('.agent-runs')).toBeNull();
	});

	it('keeps the page when the runs cannot be read', async () => {
		agentRuns.forIssue.mockRejectedValue(new ApiError('boom', 500));
		const container = await openIssue();
		expect(container.querySelector('.agent-runs')).toBeNull();
		expect(container.textContent).toContain('Broken thing');
	});

	it('keeps the runs it shows when they cannot be read again', async () => {
		agentRuns.forIssue.mockResolvedValueOnce([run({ can_cancel: true })]).mockRejectedValue(new ApiError('boom', 500));
		agentRuns.cancel.mockResolvedValue({ cancelled: true });
		const container = await openIssue();
		await click(element(runRow(container, 11), '.cancel-run'));
		await settle();
		expect(agentRuns.forIssue.mock.calls.length).toBeGreaterThan(1);
		expect(runRow(container, 11).textContent).toContain('alice-agent');
	});

	it('shows what was asked for last, whichever answer comes last', async () => {
		let late!: (value: unknown) => void;
		const container = await (async () => {
			agentRuns.forIssue.mockResolvedValueOnce([run({ can_cancel: true })]);
			return openIssue();
		})();
		agentRuns.forIssue
			.mockReturnValueOnce(new Promise((resolve) => (late = resolve)))
			.mockResolvedValue([run({ status: 'cancelled', active: false })]);
		agentRuns.cancel.mockResolvedValue({ cancelled: true });
		await click(element(runRow(container, 11), '.cancel-run'));
		await settle();
		late([run()]);
		await settle();
		expect(runRow(container, 11).textContent).toContain('Cancelled');
	});

	// The server answers `can_cancel` for the reader: the person who asked for
	// the run, the bot's owner or a repository admin — a writer who is none of
	// those, a reader and an anonymous visitor get `false`. The button follows
	// that answer and nothing else, not the reader's own repository role.
	describe.each([
		['the assigner', 'write', true],
		['the bot owner', 'read', true],
		['a repository admin', 'admin', true],
		['a bystander writer', 'write', false],
		['a reader', 'read', false],
	] as const)('for %s', (_who, permission, mayCancel) => {
		it(`${mayCancel ? 'offers' : 'withholds'} cancelling the run`, async () => {
			repos.get.mockResolvedValue({
				id: 1,
				owner_id: 2,
				name: 'demo',
				default_branch: 'main',
				stars_count: 0,
				is_private: false,
				created_at: timestamp,
				viewer_permission: permission,
			});
			agentRuns.forIssue.mockResolvedValue([run({ can_cancel: mayCancel })]);
			const row = runRow(await openIssue(), 11);
			expect(row.querySelector('.cancel-run') !== null).toBe(mayCancel);
		});
	});

	it('withholds cancelling from an anonymous visitor', async () => {
		viewer.user = null;
		repos.get.mockResolvedValue({
			id: 1,
			owner_id: 2,
			name: 'demo',
			default_branch: 'main',
			stars_count: 0,
			is_private: false,
			created_at: timestamp,
		});
		agentRuns.forIssue.mockResolvedValue([run({ can_cancel: false })]);
		expect(runRow(await openIssue(), 11).querySelector('.cancel-run')).toBeNull();
	});

	it('cancels the run and reads it again', async () => {
		agentRuns.forIssue
			.mockResolvedValueOnce([run({ can_cancel: true })])
			.mockResolvedValue([
				run({ status: 'cancelled', active: false, can_cancel: false, failure_reason: 'cancelled by @carol' }),
			]);
		agentRuns.cancel.mockResolvedValue({ cancelled: true });
		const container = await openIssue();
		await click(element(runRow(container, 11), '.cancel-run'));
		await settle();
		expect(agentRuns.cancel).toHaveBeenCalledWith('alice', 'demo', 11);
		const row = runRow(container, 11);
		expect(row.textContent).toContain('Cancelled');
		expect(row.textContent).toContain('cancelled by @carol');
		expect(row.querySelector('.cancel-run')).toBeNull();
	});

	it('says when a cancel is refused', async () => {
		agentRuns.forIssue.mockResolvedValue([run({ can_cancel: true })]);
		agentRuns.cancel.mockRejectedValue(new ApiError('the agent run has already ended', 409));
		const container = await openIssue();
		await click(element(runRow(container, 11), '.cancel-run'));
		await settle();
		expect(element(container, '.agent-run-error').textContent).toContain('already ended');
	});
});

describe('the bot owner’s page of runs', () => {
	async function openRuns() {
		setTestPage('/settings/agents/alice-agent/runs', { bot: 'alice-agent' });
		rendered = await renderComponent(BotRunsPage);
		await settle();
		expect(agentRuns.forBot).toHaveBeenCalledWith('alice-agent');
		return rendered.container;
	}

	it('lists every run with its status, issue, pull request, duration and reason', async () => {
		agentRuns.forBot.mockResolvedValue([
			run({ id: 13, iteration: 2, pull_request_number: 8, can_cancel: true }),
			run({ id: 12, status: 'succeeded', active: false, pull_request_number: 8, duration_secs: 245 }),
			run({ id: 11, status: 'timed_out', active: false, failure_reason: 'the run took longer than its time limit' }),
		]);
		const container = await openRuns();
		const rows = container.querySelectorAll('.run-table tbody tr');
		expect(rows).toHaveLength(3);

		const done = element<HTMLElement>(container, '[data-run="12"]');
		expect(done.textContent).toContain('Done');
		expect(element<HTMLAnchorElement>(done, '.agent-run-issue').getAttribute('href')).toBe(
			'/alice/demo/issues/5',
		);
		expect(element<HTMLAnchorElement>(done, '.agent-run-pr').getAttribute('href')).toBe('/alice/demo/pulls/8');
		expect(element(done, '.agent-run-duration').textContent?.trim()).toBe('4m 05s');
		expect(done.querySelector('.cancel-run')).toBeNull();

		const late = element<HTMLElement>(container, '[data-run="11"]');
		expect(late.textContent).toContain('Timed out');
		expect(element(late, '.agent-run-reason').textContent).toContain('longer than its time limit');

		expect(element<HTMLElement>(container, '[data-run="13"]').querySelector('.cancel-run')).not.toBeNull();
	});

	it('links to the question of a run in its repository, where the reader may see it', async () => {
		const question = { comment_id: 72, url: null, waiting: true };
		agentRuns.forBot.mockResolvedValue([
			run({ id: 12, status: 'asked', active: false, question }),
			run({ id: 11, status: 'asked', active: false, question, repository: null }),
		]);
		const container = await openRuns();
		const link = element<HTMLAnchorElement>(container, '[data-run="12"] a.agent-run-question');
		expect(link.getAttribute('href')).toBe('/alice/demo/issues/5#comment-72');
		expect(element(container, '[data-run="11"]').querySelector('.agent-run-question')).toBeNull();
	});

	// card_e574bdc1b5c0: the run is the bot owner's to stop even where they
	// cannot read the repository, so the page asks through the bot. The server
	// then names no repository, and the button works all the same.
	it.each([['alice/demo'], [null]])('cancels a run through its bot (repository %s)', async (repository) => {
		agentRuns.forBot.mockResolvedValue([run({ can_cancel: true, repository })]);
		agentRuns.cancelForBot.mockResolvedValue({ cancelled: true });
		const container = await openRuns();
		await click(element(container, '[data-run="11"] .cancel-run'));
		await settle();
		expect(agentRuns.cancelForBot).toHaveBeenCalledWith('alice-agent', 11);
		expect(agentRuns.cancel).not.toHaveBeenCalled();
		const row = element(container, '[data-run="11"]');
		expect(row.textContent).toContain('Cancelled');
		expect(row.querySelector('.cancel-run')).toBeNull();
	});

	it('keeps the run cancellable when the cancel is refused', async () => {
		agentRuns.forBot.mockResolvedValue([run({ can_cancel: true })]);
		agentRuns.cancelForBot.mockRejectedValue(new ApiError('the agent run has already ended', 409));
		const container = await openRuns();
		await click(element(container, '[data-run="11"] .cancel-run'));
		await settle();
		expect(element(container, '.error-banner').textContent).toContain('already ended');
		expect(element(container, '[data-run="11"]').textContent).toContain('Running');
	});

	it('says so when the agent never ran', async () => {
		agentRuns.forBot.mockResolvedValue([]);
		const container = await openRuns();
		expect(container.textContent).toContain('has not run yet');
	});

	it('shows the error of a bot that is not the caller’s', async () => {
		agentRuns.forBot.mockRejectedValue(new ApiError('bot not found', 404));
		const container = await openRuns();
		expect(element(container, '.error-banner').textContent).toContain('bot not found');
	});

	it('links to issues created by a run on the bot runs page', async () => {
		agentRuns.forBot.mockResolvedValue([
			run({
				id: 21,
				status: 'succeeded',
				active: false,
				finished_at: timestamp,
				created_issues: [
					{ number: 12, url: null },
					{ number: 15, url: null },
				],
			}),
		]);
		const container = await openRuns();
		const links = Array.from(
			container.querySelectorAll<HTMLAnchorElement>('[data-run="21"] a.agent-run-created-issue'),
		);
		expect(links.map((a) => a.getAttribute('href'))).toEqual([
			'/alice/demo/issues/12',
			'/alice/demo/issues/15',
		]);
		expect(links.map((a) => a.textContent?.trim())).toEqual(['Issue #12', 'Issue #15']);
	});
});

// card_f573f8f39585 held CI on a pull request whose head an agent wrote, but
// the page offered the approval only to a fork's head: the agent's pull
// request waited for a click nobody could make. `agent_written` is the
// server's answer, and the page offers the button for it.
describe('CI approval of an agent’s head', () => {
	async function openPull(overrides: Record<string, unknown>) {
		setTestPage('/alice/demo/pulls/8', { owner: 'alice', repo: 'demo', number: '8' });
		pulls.get.mockResolvedValue({
			id: 18,
			number: 8,
			title: 'Fix it',
			body: 'Fixes #5',
			state: 'open',
			is_draft: false,
			author: 'alice-agent',
			author_bot_owner: 'alice',
			created_at: timestamp,
			head_branch: 'agent/alice-agent/5-fix',
			base_branch: 'main',
			head_repo_id: null,
			head_sha: 'agenthead',
			ci_approved_sha: null,
			auto_merge_enabled: false,
			auto_merge_strategy: 'merge',
			...overrides,
		});
		pulls.diff.mockResolvedValue({ head_sha: 'agenthead', files_changed: [], stats: {} });
		pulls.mergeQueue.mockResolvedValue([]);
		reviews.list.mockResolvedValue([]);
		reviews.timeline.mockResolvedValue([]);
		reviews.requestedReviewers.mockResolvedValue([]);
		reviews.comments.mockResolvedValue([]);
		rendered = await renderComponent(PullRequestPage);
		await settle();
		return rendered.container;
	}

	it('offers a writer the approval of the agent’s head and sends it', async () => {
		pulls.approveCi.mockResolvedValue({});
		const container = await openPull({ agent_written: true });
		expect(element(container, '.ci-held').textContent).toContain("CI is held for the agent's head");
		await click(element(container, '.ci-approve'));
		expect(pulls.approveCi).toHaveBeenCalledWith('alice', 'demo', 8, 'agenthead');
	});

	it('offers nothing on a pull request no agent wrote', async () => {
		const container = await openPull({ agent_written: undefined, author: 'bob', author_bot_owner: undefined });
		expect(container.querySelector('.ci-held')).toBeNull();
		expect(container.querySelector('.ci-approve')).toBeNull();
	});

	it('offers nothing once this head is approved', async () => {
		const container = await openPull({ agent_written: true, ci_approved_sha: 'agenthead' });
		expect(container.querySelector('.ci-held')).toBeNull();
	});
});

// The other door to the same cancel (card_231f9eb28ee3): the issue's link to
// the live log opens the run's pipeline, and cancelling the pipeline there ends
// the run. The server answers who may; the page sends the request.
describe('the run’s pipeline page', () => {
	it('cancels the agent run’s pipeline the issue links to', async () => {
		setTestPage('/alice/demo/pipelines?pipeline=41', { owner: 'alice', repo: 'demo' });
		const pipeline = {
			id: 41,
			status: 'running',
			ref_name: 'refs/heads/main',
			commit_sha: 'abc123',
			trigger_type: 'agent_run',
			created_at: timestamp,
		};
		pipelines.list.mockResolvedValue({ data: [pipeline], pagination: { total_pages: 1 } });
		pipelines.get.mockResolvedValue({ pipeline, stages: [] });
		pipelines.cancel.mockResolvedValue({});
		artifacts.list.mockResolvedValue([]);
		rendered = await renderComponent(PipelinesPage);
		await settle();
		expect(pipelines.get).toHaveBeenCalledWith('alice', 'demo', 41);
		await click(element(rendered.container, '.detail-actions .btn-danger'));
		expect(pipelines.cancel).toHaveBeenCalledWith('alice', 'demo', 41);
	});
});

describe('run durations', () => {
	it('reads as a person would say them', () => {
		expect(formatRunDuration(42)).toBe('42s');
		expect(formatRunDuration(185)).toBe('3m 05s');
		expect(formatRunDuration(3720)).toBe('1h 02m');
		expect(formatRunDuration(-3)).toBe('0s');
	});
});
