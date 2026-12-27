import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import CollaboratorsPage from '../routes/[owner]/[repo]/settings/collaborators/+page.svelte';
import OrganizationPage from '../routes/orgs/[name]/+page.svelte';
import { fetchUser, logout } from './stores/auth.svelte';
import { setTestPage } from './test/app';
import { auth, collaborators, orgs, repos, resetTestClient } from './test/client';
import {
	answerConfirm,
	check,
	click,
	element,
	renderComponent,
	type RenderedComponent,
} from './test/render';

let rendered: RenderedComponent | undefined;

const timestamp = '2026-12-26T00:00:00Z';
const key = { kind: 'deploy_key', id: 7, repository: 'acme/app', name: 'deploy', access: 'write' };
const hook = {
	kind: 'webhook',
	id: 8,
	repository: null,
	name: 'https://hooks.example.com',
	access: 'read',
};

beforeEach(async () => {
	resetTestClient();
	auth.me.mockResolvedValue({
		id: 1,
		username: 'alice',
		email: 'alice@example.com',
		is_admin: false,
		display_name: 'Alice',
	});
	await fetchUser();
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
	await logout();
});

function dialog(): HTMLElement {
	return element<HTMLElement>(document.body, '[role="dialog"]');
}

async function askToRemoveCollaborator(): Promise<void> {
	setTestPage('/acme/app/settings/collaborators', { owner: 'acme', repo: 'app' });
	collaborators.list.mockResolvedValue([
		{ id: 3, repo_id: 1, user_id: 103, username: 'bob', permission: 'write', created_at: timestamp },
		{
			id: 4,
			repo_id: 1,
			user_id: 104,
			username: 'bob-bot',
			permission: 'write',
			is_bot: true,
			bot_owner: 'bob',
			created_at: timestamp,
		},
	]);
	rendered = await renderComponent(CollaboratorsPage);
	const row = Array.from(rendered.container.querySelectorAll('tbody tr')).find(
		(item) => item.textContent?.includes('bob'),
	);
	if (!row) throw new Error('no row for bob');
	await click(element(row, '.btn-danger'));
}

describe('what somebody leaves behind', () => {
	it('is listed before a collaborator is removed, and goes along by default', async () => {
		collaborators.leftAccess.mockResolvedValue({ left: [key, hook], unattributed: [] });
		await askToRemoveCollaborator();

		expect(collaborators.leftAccess).toHaveBeenCalledWith('acme', 'app', 103);
		expect(rendered!.container.textContent).toContain('bot of bob');
		const lines = Array.from(dialog().querySelectorAll('.confirm-modal-details li')).map((line) =>
			line.textContent?.trim(),
		);
		expect(lines).toEqual(['Deploy key deploy — acme/app', 'Webhook to https://hooks.example.com']);
		expect(await answerConfirm()).toContain('bob');
		expect(collaborators.removeWithLeftAccess).toHaveBeenCalledWith('acme', 'app', 103);
		expect(collaborators.remove).not.toHaveBeenCalled();
	});

	it('stays when the box is cleared', async () => {
		collaborators.leftAccess.mockResolvedValue({ left: [key], unattributed: [] });
		await askToRemoveCollaborator();

		await check(element<HTMLInputElement>(dialog(), '.confirm-modal-option input'), false);
		await answerConfirm();
		expect(collaborators.remove).toHaveBeenCalledWith('acme', 'app', 103);
		expect(collaborators.removeWithLeftAccess).not.toHaveBeenCalled();
	});

	it('is not asked about when there is nothing, except for what has no author', async () => {
		collaborators.leftAccess.mockResolvedValue({ left: [], unattributed: [hook] });
		await askToRemoveCollaborator();

		expect(dialog().querySelector('.confirm-modal-option')).toBeNull();
		expect(await answerConfirm()).toContain('without a recorded author');
		expect(collaborators.remove).toHaveBeenCalledWith('acme', 'app', 103);
		expect(collaborators.removeWithLeftAccess).not.toHaveBeenCalled();
	});

	it('is still taken away when it could not be listed', async () => {
		orgs.get.mockResolvedValue({
			id: 4,
			name: 'acme',
			display_name: 'Acme',
			description: '',
			visibility: 'public',
			owner_id: 1,
			created_at: timestamp,
		});
		orgs.listMembers.mockResolvedValue([
			{ id: 1, user_id: 1, username: 'alice', role: 'owner' },
			{ id: 2, user_id: 2, username: 'bob', role: 'member' },
		]);
		orgs.listTeams.mockResolvedValue([]);
		repos.list.mockResolvedValue({ data: [] });
		orgs.memberLeftAccess.mockRejectedValue(new Error('no answer'));
		orgs.removeMemberWithLeftAccess.mockResolvedValue({
			removed: true,
			revoked: [],
			agent_runs_stopping: true,
		});
		setTestPage('/orgs/acme', { name: 'acme' });
		rendered = await renderComponent(OrganizationPage);
		const row = Array.from(
			rendered.container.querySelectorAll('.grid > .section:last-child .item'),
		).find((item) => item.textContent?.includes('bob'));
		if (!row) throw new Error('no row for bob');
		await click(element(row, '.btn-danger'));

		expect(orgs.memberLeftAccess).toHaveBeenCalledWith('acme', 2);
		expect(await answerConfirm()).toContain('could not be checked');
		expect(orgs.removeMemberWithLeftAccess).toHaveBeenCalledWith('acme', 2);
		expect(orgs.removeMember).not.toHaveBeenCalled();
		// The removal went through, and one thing it ends has not ended yet.
		expect(rendered.container.textContent).toContain('is still going');
	});

	it('is told apart from an agent run that could not be stopped yet', async () => {
		for (const [answer, going] of [
			[undefined, false],
			[{ agent_runs_stopping: true }, true],
		] as const) {
			collaborators.leftAccess.mockResolvedValue({ left: [], unattributed: [] });
			collaborators.remove.mockResolvedValue(answer);
			await askToRemoveCollaborator();
			await answerConfirm();
			const said = element(rendered!.container, '.success-banner').textContent ?? '';
			expect(said.includes('is still going'), said).toBe(going);
			await rendered!.destroy();
			rendered = undefined;
		}
	});
});
