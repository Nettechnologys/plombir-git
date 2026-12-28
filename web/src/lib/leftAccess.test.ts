import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import CollaboratorsPage from '../routes/[owner]/[repo]/settings/collaborators/+page.svelte';
import OrganizationPage from '../routes/orgs/[name]/+page.svelte';
import { fetchUser, logout } from './stores/auth.svelte';
import { setTestPage } from './test/app';
import { auth, collaborators, orgs, repos, resetTestClient } from './test/client';
import {
	answerConfirm,
	button,
	check,
	click,
	element,
	renderComponent,
	settle,
	type RenderedComponent,
} from './test/render';

let rendered: RenderedComponent | undefined;

const timestamp = '2026-12-26T00:00:00Z';
const key = { kind: 'deploy_key', id: 7, repository: 'acme/app', name: 'deploy', access: 'write', revocable: true };
const hook = {
	kind: 'webhook',
	id: 8,
	repository: null,
	name: 'https://hooks.example.com',
	access: 'read',
	revocable: true,
};
const bot = { kind: 'bot', id: 9, repository: null, name: 'helper', access: 'admin', revocable: false };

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

	async function openOrganization(role: string): Promise<void> {
		orgs.get.mockResolvedValue({
			id: 4,
			name: 'acme',
			display_name: 'Acme',
			description: '',
			visibility: 'public',
			owner_id: 3,
			created_at: timestamp,
		});
		orgs.listMembers.mockResolvedValue([
			{ id: 1, user_id: 1, username: 'alice', role },
			{ id: 2, user_id: 2, username: 'bob', role: 'admin' },
			{ id: 3, user_id: 3, username: 'carol', role: 'owner' },
		]);
		orgs.listTeams.mockResolvedValue([
			{ id: 5, org_id: 4, name: 'core', permission: 'admin', created_at: timestamp },
		]);
		orgs.listTeamMembers.mockResolvedValue([
			{ id: 6, team_id: 5, user_id: 2, username: 'bob', role: 'member' },
		]);
		repos.list.mockResolvedValue({ data: [] });
		setTestPage('/orgs/acme', { name: 'acme' });
		rendered = await renderComponent(OrganizationPage);
	}

	function memberRow(name: string): Element {
		const row = Array.from(
			rendered!.container.querySelectorAll('.grid > .section:last-child .item'),
		).find((item) => item.textContent?.includes(name));
		if (!row) throw new Error(`no row for ${name}`);
		return row;
	}

	function lines(): (string | undefined)[] {
		return Array.from(dialog().querySelectorAll('.confirm-modal-details li')).map((line) =>
			line.textContent?.trim(),
		);
	}

	async function choose(control: HTMLSelectElement, value: string): Promise<void> {
		control.value = value;
		control.dispatchEvent(new Event('change', { bubbles: true }));
		await settle();
	}

	it('is listed before a role is lowered, and only then', async () => {
		await openOrganization('owner');
		const control = () => element<HTMLSelectElement>(memberRow('bob'), '.role-select');
		orgs.changeMemberRole.mockResolvedValue({});
		await choose(control(), 'owner');
		expect(orgs.memberLeftAccess).not.toHaveBeenCalled();
		expect(orgs.changeMemberRole).toHaveBeenCalledWith('acme', 2, 'owner');
		orgs.changeMemberRole.mockClear();

		orgs.memberLeftAccess.mockResolvedValue({ left: [key, bot], unattributed: [] });
		await choose(control(), 'member');
		expect(orgs.memberLeftAccess).toHaveBeenCalledWith('acme', 2, 'member');
		expect(lines()).toEqual([
			'Deploy key deploy — acme/app',
			'Bot helper · stays: the bot is itself a member of the organization',
		]);
		await answerConfirm(false);
		expect(control().value).toBe('admin');
		expect(orgs.changeMemberRole).not.toHaveBeenCalled();

		await choose(control(), 'member');
		expect(await answerConfirm()).toContain('bob');
		expect(orgs.changeMemberRoleWithLeftAccess).toHaveBeenCalledWith('acme', 2, 'member');
		expect(orgs.changeMemberRole).not.toHaveBeenCalled();

		// Nothing left, nothing to ask.
		orgs.memberLeftAccess.mockResolvedValue({ left: [], unattributed: [] });
		await choose(control(), 'member');
		expect(orgs.changeMemberRole).toHaveBeenCalledWith('acme', 2, 'member');
	});

	it('is listed before a team is deleted or loses a member', async () => {
		await openOrganization('owner');
		const teams = element(rendered!.container, '.grid > .section');
		await click(button(teams, 'View members'));
		orgs.teamMemberLeftAccess.mockResolvedValue({ left: [key], unattributed: [] });
		await click(element(teams, '.team-members .item .btn-danger'));
		expect(orgs.teamMemberLeftAccess).toHaveBeenCalledWith('acme', 5, 2);
		expect(lines()).toEqual(['Deploy key deploy — acme/app']);
		await answerConfirm();
		expect(orgs.removeTeamMemberWithLeftAccess).toHaveBeenCalledWith('acme', 5, 2);
		expect(orgs.removeTeamMember).not.toHaveBeenCalled();

		orgs.teamLeftAccess.mockResolvedValue({ left: [{ ...key, left_by: 'bob' }], unattributed: [] });
		await click(element(teams, '.managed-item > .item-row .btn-danger'));
		expect(orgs.teamLeftAccess).toHaveBeenCalledWith('acme', 5);
		expect(lines()).toEqual(['Deploy key deploy — acme/app · set up by bob']);
		await answerConfirm();
		expect(orgs.deleteTeamWithLeftAccess).toHaveBeenCalledWith('acme', 5);
		expect(orgs.deleteTeam).not.toHaveBeenCalled();
	});

	it('is shown to whoever leaves, with nothing to tick when none of it is theirs to take', async () => {
		orgs.leave.mockResolvedValue({ left: true });
		orgs.leaveWithLeftAccess.mockResolvedValue({ left: true, revoked: [] });
		const kept = { ...key, revocable: false };
		for (const [left, takes] of [
			[[kept], false],
			[[kept, { ...key, id: 10, name: 'mine' }], true],
		] as const) {
			await openOrganization('member');
			orgs.ownLeftAccess.mockResolvedValue({ left, unattributed: [] });
			await click(element(memberRow('alice'), '.btn-danger'));
			expect(dialog().textContent).toContain('You set these up');
			expect(lines()[0]).toBe('Deploy key deploy — acme/app · stays: only an administrator can delete it');
			expect(dialog().querySelector('.confirm-modal-option') !== null).toBe(takes);
			await answerConfirm();
			expect(orgs.leaveWithLeftAccess).toHaveBeenCalledTimes(takes ? 1 : 0);
			expect(orgs.leave).toHaveBeenCalledTimes(1);
			await rendered!.destroy();
			rendered = undefined;
		}
	});

	it('is listed before a permission on a repository is lowered', async () => {
		setTestPage('/acme/app/settings/collaborators', { owner: 'acme', repo: 'app' });
		collaborators.list.mockResolvedValue([
			{ id: 3, repo_id: 1, user_id: 103, username: 'bob', permission: 'admin', created_at: timestamp },
		]);
		collaborators.leftAccess.mockResolvedValue({ left: [key], unattributed: [] });
		rendered = await renderComponent(CollaboratorsPage);
		await choose(element<HTMLSelectElement>(rendered.container, 'tbody select'), 'read');
		await click(button(element(rendered.container, 'tbody tr'), 'Save'));
		expect(collaborators.leftAccess).toHaveBeenCalledWith('acme', 'app', 103, 'read');
		expect(lines()).toEqual(['Deploy key deploy — acme/app']);
		expect(await answerConfirm()).toContain('Read');
		expect(collaborators.updatePermissionWithLeftAccess).toHaveBeenCalledWith('acme', 'app', 3, 'read');
		expect(collaborators.updatePermission).not.toHaveBeenCalled();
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
