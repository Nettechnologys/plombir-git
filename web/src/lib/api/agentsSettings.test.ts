import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

vi.mock('#lib/stores/auth.svelte', () => ({
	getUser: () => ({ id: 7, username: 'alice' }),
	isAdmin: () => false,
	isAuthReady: () => true,
	isLoggedIn: () => true,
}));

import AgentsPage from '../../routes/settings/agents/+page.svelte';
import BotBadge from '../components/BotBadge.svelte';
import { setTestPage } from '../test/app';
import { ApiError, bots, instance, resetTestClient, splitList } from '../test/client';
import {
	expectEscapeClosesAndRestoresFocus,
	expectModalSurvivesInteraction,
	openModalFrom,
} from '../test/modalContract';
import {
	answerConfirm,
	check,
	click,
	element,
	input,
	renderComponent,
	settle,
	submit,
	type RenderedComponent,
} from '../test/render';

const timestamp = '2026-10-03T10:00:00Z';

const bot = (id: number, username: string) => ({
	id,
	username,
	display_name: null,
	is_active: true,
	created_at: timestamp,
});

const botToken = (id: number, name: string) => ({
	id,
	name,
	scopes: 'repo',
	expires_at: null,
	last_used_at: null,
	created_at: timestamp,
	repositories: ['alice/app'],
	mcp_tools: null,
	deny_protected_merge: true,
});

let rendered: RenderedComponent | undefined;

beforeEach(() => {
	resetTestClient();
	setTestPage('/settings/agents', {});
	bots.list.mockResolvedValue([bot(2, 'alice-agent')]);
	bots.listTokens.mockResolvedValue([botToken(5, 'claude-code')]);
	bots.getAgentProfile.mockRejectedValue(new ApiError('this bot has no agent profile', 404));
	instance.get.mockResolvedValue({ agents_enabled: true });
});

const storedProfile = (overrides: Record<string, unknown> = {}) => ({
	enabled: true,
	preset: 'claude_code',
	image: null,
	command: null,
	runner_tags: ['docker'],
	has_model_key: true,
	timeout_secs: 1800,
	max_runs_per_day: 20,
	max_iterations: 5,
	can_create_issues: false,
	max_issues_per_run: 10,
	egress_allow: [],
	egress_allow_default: ['git.example.test', 'api.anthropic.com', 'registry.npmjs.org'],
	repositories: ['alice/app'],
	agents_enabled: true,
	created_at: timestamp,
	updated_at: timestamp,
	...overrides,
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
	vi.unstubAllGlobals();
});

async function openTokens() {
	rendered = await renderComponent(AgentsPage);
	await click(element(rendered.container, '.manage-tokens'));
	expect(bots.listTokens).toHaveBeenCalledWith('alice-agent');
}

describe('agents settings', () => {
	it('lists the caller’s agents and creates one', async () => {
		bots.create.mockResolvedValue(bot(3, 'review-bot'));
		rendered = await renderComponent(AgentsPage);
		expect(bots.list).toHaveBeenCalledOnce();
		expect(rendered.container.textContent).toContain('@alice-agent');

		const inputs = rendered.container.querySelectorAll<HTMLInputElement>('.create-form input');
		await input(inputs[0], ' review-bot ');
		await input(inputs[1], 'Reviewer');
		await submit(element<HTMLFormElement>(rendered.container, 'form.create-form'));

		expect(bots.create).toHaveBeenCalledWith('review-bot', 'Reviewer');
		expect(bots.list).toHaveBeenCalledTimes(2);
		expect(rendered.container.textContent).toContain('Add it as a collaborator');
	});

	it('mints a narrowed token and shows the raw value once', async () => {
		bots.createToken.mockResolvedValue({ ...botToken(6, 'ci'), token: 'ifp_secret' });
		await openTokens();
		expect(rendered!.container.textContent).toContain('Repositories: alice/app');
		expect(rendered!.container.textContent).toContain('Kept off protected branches');

		const form = element<HTMLFormElement>(rendered!.container, 'form.token-form');
		const textInputs = form.querySelectorAll<HTMLInputElement>('input:not([type="checkbox"]):not([type="date"])');
		await input(textInputs[0], 'ci');
		await input(element<HTMLTextAreaElement>(form, 'textarea'), 'alice/app,\nalice/docs');
		await input(textInputs[1], 'get_issue, create_pr');
		await check(element<HTMLInputElement>(form, 'input[type="checkbox"]'), false);
		await submit(form);

		expect(bots.createToken).toHaveBeenCalledWith('alice-agent', 'ci', undefined, {
			repositories: ['alice/app', 'alice/docs'],
			mcp_tools: ['get_issue', 'create_pr'],
			deny_protected_merge: false,
		});
		expect(element<HTMLInputElement>(rendered!.container, '.token-created .value').value).toBe('ifp_secret');
		const writeText = vi.fn().mockResolvedValue(undefined);
		vi.stubGlobal('navigator', { clipboard: { writeText } });
		await click(element(rendered!.container, '.token-created .copy-button'));
		expect(writeText).toHaveBeenCalledWith('ifp_secret');
		expect(element(rendered!.container, '.token-created [role="status"]').textContent?.trim()).toBe('Copied');
		expect(bots.createToken).toHaveBeenCalledOnce();
		expect(bots.listTokens).toHaveBeenCalledTimes(2);
	});

	it('mints an unconfined token kept off protected branches by default', async () => {
		bots.createToken.mockResolvedValue({ ...botToken(6, 'plain'), token: 'ifp_plain' });
		await openTokens();
		const form = element<HTMLFormElement>(rendered!.container, 'form.token-form');
		await input(form.querySelector<HTMLInputElement>('input')!, 'plain');
		await submit(form);

		expect(bots.createToken).toHaveBeenCalledWith('alice-agent', 'plain', undefined, {
			repositories: undefined,
			mcp_tools: undefined,
			deny_protected_merge: true,
		});
	});

	it('revokes a token of the open agent', async () => {
		bots.deleteToken.mockResolvedValue(undefined);
		await openTokens();
		await click(element(rendered!.container, '.revoke-token'));
		expect(bots.deleteToken).not.toHaveBeenCalled();
		await answerConfirm();
		expect(bots.deleteToken).toHaveBeenCalledWith('alice-agent', 5);
	});

	it('deletes an agent after confirmation', async () => {
		bots.delete.mockResolvedValue(undefined);
		rendered = await renderComponent(AgentsPage);
		await click(element(rendered.container, '.delete-bot'));
		expect(bots.delete).not.toHaveBeenCalled();
		expect(await answerConfirm()).toContain('@alice-agent');
		expect(bots.delete).toHaveBeenCalledWith('alice-agent');
		expect(bots.list).toHaveBeenCalledTimes(2);
	});

	it('says that a run of the deleted agent is still going', async () => {
		bots.delete.mockResolvedValue({ agent_runs_stopping: true });
		rendered = await renderComponent(AgentsPage);
		await click(element(rendered.container, '.delete-bot'));
		await answerConfirm();
		expect(element(rendered.container, '.success-banner').textContent).toContain('is still going');
	});

	it('keeps an agent when deletion is not confirmed', async () => {
		rendered = await renderComponent(AgentsPage);
		await click(element(rendered.container, '.delete-bot'));
		await answerConfirm(false);
		expect(rendered.container.querySelector('[role="dialog"]')).toBeNull();
		expect(bots.delete).not.toHaveBeenCalled();
	});

	// card_4c186d530f59: the confirmation is the page's own dialog, so it names
	// the agent, starts on Cancel and closes on Escape without deleting.
	it('asks in a modal that starts on Cancel and closes on Escape', async () => {
		rendered = await renderComponent(AgentsPage);
		const opener = element<HTMLButtonElement>(rendered.container, '.delete-bot');
		const dialog = await openModalFrom(rendered.container, opener);
		expect(dialog.querySelector('h2')?.textContent).toBe('Delete agent');
		expect(document.activeElement).toBe(element(dialog, '.confirm-modal-cancel'));
		await expectModalSurvivesInteraction(rendered.container, element(dialog, 'h2'));
		await expectEscapeClosesAndRestoresFocus(rendered.container, opener);
		expect(bots.delete).not.toHaveBeenCalled();
	});
});

async function openProfile() {
	await openTokens();
	await click(element(rendered!.container, '.agent-profile summary'));
	expect(element<HTMLDetailsElement>(rendered!.container, '.agent-profile').open).toBe(true);
}

describe('agent profile', () => {
	const profileForm = () => element<HTMLFormElement>(rendered!.container, 'form.profile-form');
	const field = (label: string) => {
		const found = Array.from(profileForm().querySelectorAll('label')).find((node) =>
			node.textContent?.includes(label),
		);
		if (!found) throw new Error(`no field labelled ${label}`);
		return found.querySelector<HTMLInputElement | HTMLTextAreaElement>('input, textarea')!;
	};

	it('sets up a profile for an agent that has none, key and repositories included', async () => {
		bots.saveAgentProfile.mockResolvedValue(storedProfile());
		await openProfile();
		expect(bots.getAgentProfile).toHaveBeenCalledWith('alice-agent');
		expect(field('Model API key').getAttribute('placeholder')).toBe('No key stored');
		expect(rendered!.container.querySelector('.delete-profile')).toBeNull();

		await check(field('Start a run') as HTMLInputElement, true);
		await input(field('Model API key'), '  sk-ant-test  ');
		await input(field('Repositories it may work in'), 'alice/app\nalice/docs');
		await input(field('Runner labels'), 'docker, gpu');
		await input(field('Network: hosts the agent may also reach'), 'api.example.test\n*.pkg.example.test:8443');
		await submit(profileForm());

		expect(bots.saveAgentProfile).toHaveBeenCalledWith('alice-agent', {
			enabled: true,
			preset: 'claude_code',
			image: undefined,
			command: undefined,
			runner_tags: ['docker', 'gpu'],
			model_key: 'sk-ant-test',
			clear_model_key: undefined,
			timeout_secs: 1800,
			max_runs_per_day: 20,
			max_iterations: 5,
			can_create_issues: false,
			max_issues_per_run: 10,
			egress_allow: ['api.example.test', '*.pkg.example.test:8443'],
			repositories: ['alice/app', 'alice/docs'],
		});
		expect(rendered!.container.textContent).toContain('Agent profile saved');
		// What every run reaches anyway is shown beside the field.
		expect(element(rendered!.container, '.egress-default').textContent).toContain('registry.npmjs.org');
		expect(field('Model API key').getAttribute('placeholder')).toContain('A key is stored');
	});

	it('lets the owner enable issue creation and set its per-run limit', async () => {
		bots.getAgentProfile.mockResolvedValue(storedProfile());
		bots.saveAgentProfile.mockResolvedValue(
			storedProfile({ can_create_issues: true, max_issues_per_run: 7 }),
		);
		await openProfile();

		const allow = field('Allow creating issues in its repository') as HTMLInputElement;
		const limit = field('Issues created per run') as HTMLInputElement;
		expect(allow.checked).toBe(false);
		expect(limit.disabled).toBe(true);

		await check(allow, true);
		expect(limit.disabled).toBe(false);
		await input(limit, '7');
		await submit(profileForm());

		expect(bots.saveAgentProfile).toHaveBeenCalledWith(
			'alice-agent',
			expect.objectContaining({
				can_create_issues: true,
				max_issues_per_run: 7,
			}),
		);
	});

	it('keeps the stored key when the field is left empty and removes it only when asked', async () => {
		bots.getAgentProfile.mockResolvedValue(storedProfile());
		bots.saveAgentProfile.mockResolvedValue(storedProfile({ has_model_key: false }));
		await openProfile();

		await submit(profileForm());
		expect(bots.saveAgentProfile.mock.calls[0][1]).toMatchObject({
			model_key: undefined,
			clear_model_key: undefined,
			repositories: ['alice/app'],
		});

		bots.saveAgentProfile.mockResolvedValue(storedProfile({ has_model_key: false }));
		bots.getAgentProfile.mockResolvedValue(storedProfile());
		await rendered!.destroy();
		await openProfile();
		await check(field('Remove the stored key') as HTMLInputElement, true);
		await submit(profileForm());
		expect(bots.saveAgentProfile.mock.calls[1][1]).toMatchObject({
			model_key: undefined,
			clear_model_key: true,
		});
	});

	it('offers no form over a profile it could not read', async () => {
		bots.getAgentProfile.mockRejectedValueOnce(new ApiError('database is busy', 503));
		await openProfile();
		expect(rendered!.container.textContent).toContain('database is busy');
		expect(rendered!.container.querySelector('form.profile-form')).toBeNull();

		bots.getAgentProfile.mockResolvedValue(storedProfile());
		await click(element(rendered!.container, '.agent-profile .retry'));
		expect(rendered!.container.textContent).not.toContain('database is busy');
		expect(field('Repositories').value).toBe('alice/app');
	});

	it('says when this instance does not run agents', async () => {
		instance.get.mockResolvedValue({ agents_enabled: false });
		await openProfile();
		expect(element(rendered!.container, '.agents-off').textContent).toContain('Automatic runs are disabled');
		expect(element(rendered!.container, '.agents-off').textContent).toContain('access tokens still work');
		expect(element(rendered!.container, '.agents-off').textContent).not.toContain('profile is saved');
	});

	it('deletes the profile after confirmation', async () => {
		bots.getAgentProfile.mockResolvedValue(storedProfile());
		bots.deleteAgentProfile.mockResolvedValue(undefined);
		await openProfile();
		await click(element(rendered!.container, '.delete-profile'));
		expect(bots.deleteAgentProfile).not.toHaveBeenCalled();
		expect(await answerConfirm()).toContain('@alice-agent');
		expect(bots.deleteAgentProfile).toHaveBeenCalledWith('alice-agent');
		expect(rendered!.container.textContent).toContain('Agent profile deleted');
	});

	it('keeps tokens first and the optional run profile collapsed with its stored status visible', async () => {
		bots.getAgentProfile.mockResolvedValue(storedProfile({ agents_enabled: false }));
		await openTokens();
		const details = element<HTMLDetailsElement>(rendered!.container, '.agent-profile');
		const tokenForm = element<HTMLFormElement>(rendered!.container, '.token-form');
		expect(details.open).toBe(false);
		expect(element(details, 'summary').textContent).toContain('Profile configured');
		expect(element(details, 'summary').textContent).toContain('Automatic runs disabled');
		expect(tokenForm.compareDocumentPosition(details) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
		expect(rendered!.container.querySelector('form form')).toBeNull();
		expect(element<HTMLButtonElement>(rendered!.container, '.mint-token').form).toBe(tokenForm);
		expect(element<HTMLButtonElement>(rendered!.container, '.save-profile').form).toBe(profileForm());
	});

	it('preserves unsaved fields in both forms through native disclosure toggles', async () => {
		await openProfile();
		const form = profileForm();
		const tokenName = element<HTMLInputElement>(rendered!.container, '.token-form input');
		await input(tokenName, 'git-client');
		await input(field('Image'), 'example.test/unsaved:1');
		await input(field('Model API key'), 'fixture-only-key');
		await input(field('Repositories it may work in'), 'alice/draft');
		await input(field('Runs per day'), '37');
		const details = element<HTMLDetailsElement>(rendered!.container, '.agent-profile');
		const summary = element(details, 'summary');
		await click(summary);
		expect(details.open).toBe(false);
		await click(summary);
		expect(details.open).toBe(true);
		expect(profileForm()).toBe(form);
		expect(field('Image').value).toBe('example.test/unsaved:1');
		expect(field('Model API key').value).toBe('fixture-only-key');
		expect(field('Repositories it may work in').value).toBe('alice/draft');
		expect(field('Runs per day').value).toBe('37');
		expect(tokenName.value).toBe('git-client');
		expect(bots.getAgentProfile).toHaveBeenCalledOnce();
		expect(bots.saveAgentProfile).not.toHaveBeenCalled();
		expect(bots.createToken).not.toHaveBeenCalled();
	});

	it('saves the run profile and creates a token independently while server runs are disabled', async () => {
		instance.get.mockResolvedValue({ agents_enabled: false });
		bots.saveAgentProfile.mockResolvedValue(storedProfile({ agents_enabled: false }));
		bots.createToken.mockResolvedValue({ ...botToken(6, 'git-client'), token: 'fixture-only-token' });
		await openProfile();
		const tokenForm = element<HTMLFormElement>(rendered!.container, '.token-form');
		const tokenName = element<HTMLInputElement>(tokenForm, 'input');
		await input(tokenName, 'git-client');
		await submit(profileForm());
		expect(bots.saveAgentProfile).toHaveBeenCalledOnce();
		expect(bots.createToken).not.toHaveBeenCalled();
		expect(tokenName.value).toBe('git-client');

		await input(field('Image'), 'example.test/still-unsaved:2');
		// An unfinished profile cannot make the separate token form invalid.
		await input(field('Runs per day'), '0');
		expect(profileForm().checkValidity()).toBe(false);
		expect(tokenForm.checkValidity()).toBe(true);
		await submit(tokenForm);
		expect(bots.createToken).toHaveBeenCalledOnce();
		expect(bots.saveAgentProfile).toHaveBeenCalledOnce();
		expect(field('Image').value).toBe('example.test/still-unsaved:2');
		expect(field('Runs per day').value).toBe('0');
	});
});

describe('bot badge', () => {
	it('marks a bot author and names its owner', async () => {
		rendered = await renderComponent(BotBadge, { owner: 'alice' });
		expect(rendered.container.textContent).toContain('bot');
		expect(rendered.container.textContent).toContain('@alice');
		expect(rendered.container.querySelector('a')?.getAttribute('href')).toBe('/alice');
	});

	it('renders no link inside a link, and nothing for a person', async () => {
		rendered = await renderComponent(BotBadge, { owner: 'alice', link: false });
		expect(rendered.container.querySelector('a')).toBeNull();
		await rendered.destroy();
		rendered = await renderComponent(BotBadge, { owner: null });
		expect(rendered.container.textContent?.trim()).toBe('');
	});
});

describe('splitList', () => {
	it('splits on commas and newlines and drops blanks', () => {
		expect(splitList(' a/b,\n c/d ,, \n')).toEqual(['a/b', 'c/d']);
		expect(splitList('')).toEqual([]);
	});
});
