import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// card_17593f7f902c. The pages get the REAL reactions client over this
// transport, so each assertion reads the request as it leaves the browser.
const base = vi.hoisted(() => ({
	downloadApiFile: vi.fn(),
	getToken: vi.fn(() => 'test-token'),
	request: vi.fn(),
	qs: vi.fn(() => ''),
	withApiBase: vi.fn((path: string) => `/api/v1${path}`),
}));

vi.mock('./_base.svelte', () => base);

const viewer = vi.hoisted(() => ({ user: null as null | { id: number; username: string } }));

vi.mock('#lib/stores/auth.svelte', async (importOriginal) => ({
	...(await importOriginal<typeof import('#lib/stores/auth.svelte')>()),
	isLoggedIn: () => viewer.user !== null,
	getUser: () => (viewer.user ? { ...viewer.user, email: '', is_admin: false, display_name: null } : null),
}));

import IssuePage from '../../routes/[owner]/[repo]/issues/[number]/+page.svelte';
import PullRequestPage from '../../routes/[owner]/[repo]/pulls/[number]/+page.svelte';
import { ApiError } from './error';
import { reactions, withReaction, withoutReaction, type ReactionContent, type ReactionSummary } from './reactions';
import { setTestPage } from '../test/app';
import {
	attachments,
	issues,
	pulls,
	reactions as routeReactions,
	repos,
	resetTestClient,
	reviews,
} from '../test/client';
import { button, click, element, input, renderComponent, settle, type RenderedComponent } from '../test/render';

const at = '2026-10-01T10:00:00Z';

const summary = (content: ReactionContent, users: string[], own: number | null = null): ReactionSummary => ({
	content,
	count: users.length,
	users,
	viewer_reaction_id: own,
});

const comment = (id: number, given: ReactionSummary[] = [], overrides: Record<string, unknown> = {}) => ({
	id,
	author_id: 2,
	author: 'bob',
	body: `Comment ${id}`,
	created_at: at,
	updated_at: at,
	attachments: [],
	reactions: given,
	...overrides,
});

let rendered: RenderedComponent | undefined;

const shown = () => rendered!.container;
const chips = (selector: string) =>
	Array.from(element(shown(), selector).querySelectorAll<HTMLElement>('[data-reaction]'));
const chip = (selector: string, content: ReactionContent) =>
	element<HTMLElement>(element(shown(), selector), `[data-reaction="${content}"]`);

function picker(selector: string): HTMLButtonElement {
	const trigger = element<HTMLButtonElement>(element(shown(), selector), '.add-reaction');
	// jsdom lays nothing out, and the menu of a button that is off the screen closes.
	trigger.getBoundingClientRect = () => new DOMRect(20, 80, 100, 36);
	return trigger;
}

async function choose(selector: string, content: ReactionContent) {
	await click(picker(selector));
	await click(element(element(shown(), selector), `[data-choice="${content}"]`));
}

beforeEach(() => {
	vi.clearAllMocks();
	resetTestClient();
	base.request.mockReset();
	viewer.user = { id: 1, username: 'alice' };
	repos.get.mockResolvedValue({ owner_id: 1, default_branch: 'main', viewer_permission: 'read' });
	repos.starred.mockResolvedValue({ starred: false });
	repos.watchStatus.mockResolvedValue({ watch_state: 'not_watching' });
	repos.listCommitStatuses.mockResolvedValue([]);
	attachments.list.mockResolvedValue([]);
	routeReactions.add.mockImplementation(reactions.add);
	routeReactions.remove.mockImplementation(reactions.remove);
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
	document.body.innerHTML = '';
});

describe('the reactions to the comments of an issue', () => {
	beforeEach(async () => {
		setTestPage('/alice/demo/issues/5', { owner: 'alice', repo: 'demo', number: '5' });
		issues.get.mockResolvedValue({
			id: 50, repo_id: 1, number: 5, title: 'Issue', body: null, state: 'open', author_id: 1, author: 'alice',
			assignee_id: null, milestone_id: null, labels: [], created_at: at, updated_at: at, closed_at: null,
		});
		issues.comments.mockResolvedValue([
			comment(11, [
				summary('heart', ['bob']),
				{ content: 'eyes', count: 12, users: Array.from({ length: 10 }, (_, n) => `user${n}`), viewer_reaction_id: 70 },
			]),
			comment(12),
		]);
	});

	it('are shown with who gave them, the viewer’s own apart', async () => {
		rendered = await renderComponent(IssuePage);

		expect(chips('#comment-11').map((each) => each.textContent?.replace(/\s+/g, ' ').trim())).toEqual(['❤️ 1', '👀 12']);
		expect(chip('#comment-11', 'heart').getAttribute('aria-label')).toBe('Heart: 1. bob');
		expect(chip('#comment-11', 'heart').getAttribute('aria-pressed')).toBe('false');
		expect(chip('#comment-11', 'eyes').getAttribute('aria-label')).toMatch(/^Eyes: 12\. user0, .*user9 and 2 more$/);
		expect(chip('#comment-11', 'eyes').getAttribute('aria-pressed')).toBe('true');
		expect(chips('#comment-12')).toEqual([]);
		expect(picker('#comment-12').getAttribute('aria-label')).toBe('Add a reaction');
		expect(base.request).not.toHaveBeenCalled();
	});

	it('are chosen from a menu that the keyboard walks', async () => {
		base.request.mockResolvedValue({ id: 71, content: 'rocket', author_id: 1, author: 'alice', created_at: at });
		rendered = await renderComponent(IssuePage);
		await input(element<HTMLTextAreaElement>(shown(), '.comment-form textarea'), 'half a thought');

		const trigger = picker('#comment-12');
		trigger.focus();
		const press = async (key: string) => {
			document.activeElement!.dispatchEvent(new KeyboardEvent('keydown', { key, bubbles: true, cancelable: true }));
			await settle();
		};
		await press('ArrowDown');
		const choices = Array.from(element(shown(), '#comment-12').querySelectorAll('[role="menuitemcheckbox"]'));
		expect(choices.map((each) => each.textContent?.replace(/\s+/g, ' ').trim())).toEqual([
			'👍 Thumbs up', '👎 Thumbs down', '😄 Laugh', '🎉 Hooray', '😕 Confused', '❤️ Heart', '🚀 Rocket', '👀 Eyes',
		]);
		expect(document.activeElement).toBe(choices[0]);
		await press('End');
		await press('ArrowUp');
		expect(document.activeElement).toBe(choices[6]);
		await click(document.activeElement!);

		expect(base.request.mock.calls).toEqual([
			['/repos/alice/demo/issues/comments/12/reactions', { method: 'POST', body: JSON.stringify({ content: 'rocket' }) }],
		]);
		expect(shown().querySelector('[role="menu"]')).toBeNull();
		expect(document.activeElement).toBe(trigger);
		expect(chip('#comment-12', 'rocket').getAttribute('aria-label')).toBe('Rocket: 1. alice');
		expect(chip('#comment-12', 'rocket').getAttribute('aria-pressed')).toBe('true');
		expect(chips('#comment-11')).toHaveLength(2);
		// What was typed is there, and the page was not read again.
		expect(element<HTMLTextAreaElement>(shown(), '.comment-form textarea').value).toBe('half a thought');
		expect(issues.comments).toHaveBeenCalledTimes(1);
	});

	it('are joined and taken back with their own button, which keeps the focus or hands it on', async () => {
		base.request.mockResolvedValue({ id: 72, content: 'heart', author_id: 1, author: 'alice', created_at: at });
		rendered = await renderComponent(IssuePage);
		const heart = chip('#comment-11', 'heart');
		heart.focus();
		await click(heart);
		expect(chip('#comment-11', 'heart')).toBe(heart);
		expect(heart.getAttribute('aria-label')).toBe('Heart: 2. bob, alice');
		expect(document.activeElement).toBe(heart);

		base.request.mockResolvedValue(undefined);
		await click(heart);
		expect(base.request.mock.lastCall).toEqual([
			'/repos/alice/demo/issues/comments/11/reactions/72', { method: 'DELETE' },
		]);
		expect(heart.getAttribute('aria-label')).toBe('Heart: 1. bob');
		expect(heart.getAttribute('aria-pressed')).toBe('false');

		// The only one of its kind goes, and the keyboard is not left nowhere.
		base.request.mockResolvedValue({ id: 73, content: 'laugh', author_id: 1, author: 'alice', created_at: at });
		await choose('#comment-12', 'laugh');
		const laugh = chip('#comment-12', 'laugh');
		laugh.focus();
		base.request.mockRejectedValue(new ApiError('reaction not found', 404));
		await click(laugh);
		expect(chips('#comment-12')).toEqual([]);
		expect(document.activeElement).toBe(picker('#comment-12'));
	});

	it('are sent once however often the button is pressed, and stay as they were after a refusal', async () => {
		let refuse!: (reason: unknown) => void;
		base.request.mockReturnValue(new Promise((_, reject) => (refuse = reject)));
		rendered = await renderComponent(IssuePage);
		await click(chip('#comment-11', 'heart'));
		await click(chip('#comment-11', 'heart'));
		expect(base.request).toHaveBeenCalledTimes(1);

		refuse(new Error('the server is away'));
		await settle();
		expect(chip('#comment-11', 'heart').getAttribute('aria-label')).toBe('Heart: 1. bob');
		expect(element(shown(), '#comment-11').textContent).toContain('the server is away');
	});

	it('are both there when two are given at once', async () => {
		const answers: ((reaction: unknown) => void)[] = [];
		base.request.mockImplementation(() => new Promise((resolve) => answers.push(resolve)));
		rendered = await renderComponent(IssuePage);
		await choose('#comment-12', 'heart');
		await choose('#comment-12', 'eyes');
		// Nothing is drawn between the two answers.
		answers[0]({ id: 74, content: 'heart' });
		answers[1]({ id: 75, content: 'eyes' });
		await settle();
		expect(chips('#comment-12').map((each) => each.getAttribute('aria-label'))).toEqual(['Heart: 1. alice', 'Eyes: 1. alice']);
	});

	it('are only read by somebody who is not signed in', async () => {
		viewer.user = null;
		repos.get.mockResolvedValue({ owner_id: 1, default_branch: 'main', viewer_permission: null });
		rendered = await renderComponent(IssuePage);

		expect(chip('#comment-11', 'heart').tagName).toBe('SPAN');
		expect(chip('#comment-11', 'heart').getAttribute('aria-label')).toBe('Heart: 1. bob');
		expect(shown().querySelector('.add-reaction')).toBeNull();
		expect(shown().querySelector('#comment-12 .reaction-bar')).toBeNull();
	});
});

describe('the reactions to the comments of a pull request', () => {
	beforeEach(() => {
		setTestPage('/alice/demo/pulls/3', { owner: 'alice', repo: 'demo', number: '3' });
		pulls.get.mockResolvedValue({
			id: 30, number: 3, title: 'Pull', body: '', state: 'open', is_draft: false, author: 'alice', created_at: at,
			head_branch: 'feature', base_branch: 'main', head_repo_id: null, head_sha: 'head', ci_approved_sha: null,
			auto_merge_enabled: false, auto_merge_strategy: 'merge',
		});
		pulls.diff.mockResolvedValue({
			head_sha: 'head',
			files_changed: [{
				path: 'a.rs', additions: 1, deletions: 0,
				lines: [{ kind: 'addition', content: '+new', old_line: null, new_line: 1 }],
			}],
			stats: { files_changed: 1, total_additions: 1, total_deletions: 0 },
		});
		pulls.mergeQueue.mockResolvedValue([]);
		reviews.requestedReviewers.mockResolvedValue([]);
		reviews.list.mockResolvedValue([]);
		reviews.timeline.mockResolvedValue([]);
		const line = { path: 'a.rs', line: 1, side: 'RIGHT', suggestion: null };
		reviews.comments.mockResolvedValue([
			comment(21, [summary('eyes', ['bob'])], line),
			comment(22, [], { ...line, reply_to_id: 21 }),
		]);
	});

	it('are given in the conversation and beside the line, as the same ones', async () => {
		base.request.mockResolvedValue({ id: 81, content: 'eyes', author_id: 1, author: 'alice', created_at: at });
		rendered = await renderComponent(PullRequestPage);
		await click(chip('#review-comment-21', 'eyes'));
		expect(base.request.mock.lastCall).toEqual([
			'/repos/alice/demo/pulls/comments/21/reactions', { method: 'POST', body: JSON.stringify({ content: 'eyes' }) },
		]);
		expect(chip('#review-comment-21', 'eyes').getAttribute('aria-label')).toBe('Eyes: 2. bob, alice');

		await click(button(shown(), 'Changes'));
		expect(chip('[data-inline-comment="21"]', 'eyes').getAttribute('aria-pressed')).toBe('true');
		base.request.mockResolvedValue({ id: 82, content: '+1', author_id: 1, author: 'alice', created_at: at });
		await choose('[data-inline-comment="22"]', '+1');
		expect(base.request.mock.lastCall?.[0]).toBe('/repos/alice/demo/pulls/comments/22/reactions');
		expect(chip('[data-inline-comment="22"]', '+1').getAttribute('aria-label')).toBe('Thumbs up: 1. alice');
	});

	it('are both there when one is answered after the other tab has given its own', async () => {
		const answers: ((reaction: unknown) => void)[] = [];
		base.request.mockImplementation(() => new Promise((resolve) => answers.push(resolve)));
		rendered = await renderComponent(PullRequestPage);
		await choose('#review-comment-22', '+1');
		await click(button(shown(), 'Changes'));
		await choose('[data-inline-comment="22"]', 'eyes');
		answers[1]({ id: 84, content: 'eyes' });
		await settle();
		answers[0]({ id: 83, content: '+1' });
		await settle();
		expect(chips('[data-inline-comment="22"]').map((each) => each.dataset.reaction)).toEqual(['+1', 'eyes']);
	});
});

describe('what is shown after a change', () => {
	it('keeps the order, counts once and names ten', () => {
		const many = { ...summary('+1', Array.from({ length: 10 }, (_, n) => `user${n}`)), count: 10 };
		const given = [many, summary('eyes', ['bob'])];
		const joined = withReaction(given, { id: 5, content: '+1' }, 'alice');
		expect(joined[0]).toEqual({ ...many, count: 11, viewer_reaction_id: 5 });
		expect(withReaction(joined, { id: 5, content: '+1' }, 'alice')).toBe(joined);
		expect(withReaction(joined, { id: 9, content: '+1' }, 'alice')[0]).toEqual({ ...many, count: 11, viewer_reaction_id: 9 });
		expect(withReaction(given, { id: 6, content: 'heart' }, 'alice').map((each) => each.content)).toEqual(['+1', 'heart', 'eyes']);
		expect(withoutReaction(joined, 5, 'alice')).toEqual(given);
	});
});
