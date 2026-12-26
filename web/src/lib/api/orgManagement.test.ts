import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import OrganizationPage from '../../routes/orgs/[name]/+page.svelte';
import { buildOrganizationUpdatePayload } from './orgManagement';
import { fetchUser, logout } from '../stores/auth.svelte';
import { setTestPage } from '../test/app';
import { auth, orgs, repos, resetTestClient } from '../test/client';
import {
	answerConfirm,
	button,
	click,
	element,
	input,
	renderComponent,
	settle,
	submit,
	type RenderedComponent,
} from '../test/render';

let rendered: RenderedComponent | undefined;

const organization = {
	id: 4,
	name: 'acme',
	display_name: 'Acme',
	description: 'Old description',
	visibility: 'public',
	owner_id: 1,
	created_at: '2026-08-15T12:00:00Z',
};

const members = [
	{ id: 1, user_id: 1, username: 'alice', role: 'owner' },
	{ id: 2, user_id: 2, username: 'bob', role: 'member' },
];

const teams = [
	{ id: 5, name: 'core', description: null, permission: 'write' },
];

beforeEach(async () => {
	resetTestClient();
	setTestPage('/orgs/acme', { name: 'acme' });
	auth.me.mockResolvedValue({
		id: 1,
		username: 'alice',
		email: 'alice@example.com',
		is_admin: false,
		display_name: 'Alice',
	});
	orgs.get.mockResolvedValue(organization);
	orgs.listMembers.mockResolvedValue(members);
	orgs.listTeams.mockResolvedValue(teams);
	orgs.listTeamMembers.mockResolvedValue([
		{ id: 8, user_id: 2, username: 'bob', role: 'member' },
	]);
	orgs.update.mockResolvedValue({
		...organization,
		display_name: 'Acme Inc',
		description: '',
		visibility: 'private',
	});
	repos.list.mockResolvedValue({ data: [] });
	await fetchUser();
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
	await logout();
	vi.unstubAllGlobals();
});

describe('organization management', () => {
  it('normalizes editable organization fields while preserving an explicit clear', () => {
    expect(
      buildOrganizationUpdatePayload({
        displayName: ' Acme ',
        description: '  ',
        visibility: 'private',
      }),
    ).toEqual({
      display_name: 'Acme',
      description: '',
      visibility: 'private',
    });
  });

	it('submits the rendered organization editor through the canonical builder', async () => {
		rendered = await renderComponent(OrganizationPage);
		await click(element(rendered.container, '.header-actions .btn-secondary'));
		const editForm = element<HTMLFormElement>(rendered.container, '.edit-organization');
		const fields = editForm.querySelectorAll<HTMLInputElement | HTMLTextAreaElement>('input, textarea');
		await input(fields[0], ' Acme Inc ');
		await input(fields[1], '   ');
		const visibility = element<HTMLSelectElement>(editForm, 'select');
		visibility.value = 'private';
		visibility.dispatchEvent(new Event('change', { bubbles: true }));
		await submit(editForm);

		expect(orgs.update).toHaveBeenCalledWith('acme', {
			display_name: 'Acme Inc',
			description: '',
			visibility: 'private',
		});
	});

	it('lets an owner open repository creation to members, and sends the choice only when it changed', async () => {
		orgs.get.mockResolvedValue({ ...organization, members_can_create_repos: false });
		orgs.update.mockResolvedValue({ ...organization, members_can_create_repos: true });
		rendered = await renderComponent(OrganizationPage);
		const edit = async () => {
			await click(element(rendered!.container, '.header-actions .btn-secondary'));
			return element<HTMLFormElement>(rendered!.container, '.edit-organization');
		};

		const closed = await edit();
		expect(closed.textContent).toContain('Members can create repositories');
		const box = element<HTMLInputElement>(closed, 'input[type="checkbox"]');
		expect(box.checked).toBe(false);
		await click(box);
		await submit(closed);
		expect(orgs.update).toHaveBeenLastCalledWith(
			'acme',
			expect.objectContaining({ members_can_create_repos: true }),
		);

		// The answer said it is on, and saving the form again says nothing about it.
		const opened = await edit();
		expect(element<HTMLInputElement>(opened, 'input[type="checkbox"]').checked).toBe(true);
		await submit(opened);
		expect(orgs.update.mock.lastCall?.[1].members_can_create_repos).toBeUndefined();
	});

	it('keeps the creation setting from an admin and follows it for a member', async () => {
		const carol = { id: 3, user_id: 3, username: 'carol', role: 'owner' };
		orgs.listMembers.mockResolvedValue([{ ...members[0], role: 'admin' }, carol]);
		rendered = await renderComponent(OrganizationPage);
		await click(element(rendered.container, '.header-actions .btn-secondary'));
		expect(
			element(rendered.container, '.edit-organization').querySelector('input[type="checkbox"]'),
		).toBeNull();
		await rendered.destroy();

		orgs.listMembers.mockResolvedValue([{ ...members[0], role: 'member' }, carol]);
		orgs.get.mockResolvedValue({ ...organization, viewer_can_create_repositories: true });
		rendered = await renderComponent(OrganizationPage);
		expect(rendered.container.querySelector('.repositories-section .create-form')).not.toBeNull();
	});

	it('asks again what the viewer may do once they change their own role', async () => {
		const carol = { id: 3, user_id: 3, username: 'carol', role: 'owner' };
		orgs.listMembers.mockResolvedValue([{ ...members[0], role: 'admin' }, carol]);
		orgs.get.mockResolvedValue({ ...organization, viewer_can_create_repositories: true });
		orgs.changeMemberRole.mockResolvedValue({});
		rendered = await renderComponent(OrganizationPage);
		expect(rendered.container.querySelector('.repositories-section .create-form')).not.toBeNull();

		orgs.listMembers.mockResolvedValue([{ ...members[0], role: 'member' }, carol]);
		orgs.get.mockResolvedValue({ ...organization, viewer_can_create_repositories: false });
		await choose(element<HTMLSelectElement>(memberRow('alice'), '.role-select'), 'member');
		expect(rendered.container.querySelector('.repositories-section .create-form')).toBeNull();
	});

	it('renders working organization and team membership controls', async () => {
		rendered = await renderComponent(OrganizationPage);
		const sections = rendered.container.querySelectorAll<HTMLElement>('.grid > .section');
		const teamSection = sections[0];
		const memberSection = sections[1];

		const memberForm = element<HTMLFormElement>(memberSection, '.member-form');
		await input(element(memberForm, 'input'), ' carol ');
		await submit(memberForm);
		expect(orgs.addMember).toHaveBeenCalledWith('acme', 'carol', 'member');

		const bobRow = Array.from(memberSection.querySelectorAll('.item')).find((row) =>
			row.textContent?.includes('bob'),
		)!;
		await click(element(bobRow, '.btn-danger'));
		expect(await answerConfirm()).toContain('bob');
		expect(orgs.removeMember).toHaveBeenCalledWith('acme', 2);

		await click(button(teamSection, 'View members'));
		expect(orgs.listTeamMembers).toHaveBeenCalledWith('acme', 5);
		const teamMemberForm = element<HTMLFormElement>(teamSection, '.team-members .member-form');
		await input(element(teamMemberForm, 'input'), ' dave ');
		await submit(teamMemberForm);
		expect(orgs.addTeamMember).toHaveBeenCalledWith('acme', 5, 'dave', 'member');

		await click(element(teamSection, '.team-members .item .btn-danger'));
		await answerConfirm();
		expect(orgs.removeTeamMember).toHaveBeenCalledWith('acme', 5, 2);

		await click(element(teamSection, '.managed-item > .item-row .btn-danger'));
		await answerConfirm();
		expect(orgs.deleteTeam).toHaveBeenCalledWith('acme', 5);

		await click(element(rendered.container, '.header-actions .btn-danger'));
		expect(orgs.delete).not.toHaveBeenCalled();
		expect(await answerConfirm()).toContain('Delete organization');
		expect(orgs.delete).toHaveBeenCalledWith('acme');
	});

	function memberRow(name: string): Element {
		const row = Array.from(
			rendered!.container.querySelectorAll('.grid > .section:last-child .item'),
		).find((item) => item.textContent?.includes(name));
		if (!row) throw new Error(`no member row for ${name}`);
		return row;
	}

	async function choose(control: HTMLSelectElement, value: string) {
		control.value = value;
		control.dispatchEvent(new Event('change', { bubbles: true }));
		await settle();
	}

	it('changes a member\'s role in place and puts the old one back when refused', async () => {
		rendered = await renderComponent(OrganizationPage);
		const control = element<HTMLSelectElement>(memberRow('bob'), '.role-select');
		expect(control.value).toBe('member');

		orgs.changeMemberRole.mockRejectedValueOnce(new Error('the server said no'));
		await choose(control, 'admin');
		expect(orgs.changeMemberRole).toHaveBeenCalledWith('acme', 2, 'admin');
		expect(rendered.container.textContent).toContain('the server said no');
		expect(element<HTMLSelectElement>(memberRow('bob'), '.role-select').value).toBe('member');

		orgs.changeMemberRole.mockResolvedValueOnce({});
		orgs.listMembers.mockResolvedValue([members[0], { ...members[1], role: 'admin' }]);
		await choose(element<HTMLSelectElement>(memberRow('bob'), '.role-select'), 'admin');
		expect(element<HTMLSelectElement>(memberRow('bob'), '.role-select').value).toBe('admin');
		expect(orgs.removeMember).not.toHaveBeenCalled();
	});

	it('lets a member leave, offers them no repository form, and keeps the last owner in', async () => {
		// Alice is the only owner: there is no way out to offer.
		rendered = await renderComponent(OrganizationPage);
		expect(memberRow('alice').querySelector('.btn-danger')).toBeNull();
		expect(rendered.container.querySelector('.repositories-section .create-form')).not.toBeNull();
		await rendered.destroy();

		orgs.listMembers.mockResolvedValue([
			{ id: 1, user_id: 1, username: 'alice', role: 'member' },
			{ id: 3, user_id: 3, username: 'carol', role: 'owner' },
		]);
		orgs.leave.mockResolvedValue({ left: true });
		rendered = await renderComponent(OrganizationPage);
		expect(rendered.container.querySelector('.repositories-section .create-form')).toBeNull();
		expect(rendered.container.querySelector('.role-select')).toBeNull();
		await click(element(memberRow('alice'), '.btn-danger'));
		expect(orgs.leave).not.toHaveBeenCalled();
		expect(await answerConfirm()).toContain('acme');
		expect(orgs.leave).toHaveBeenCalledWith('acme');
		expect(orgs.removeMember).not.toHaveBeenCalled();
	});

	it('keys every control on the viewer\'s membership role, never on owner_id', async () => {
		// The recorded owner who has left the organization: the server grants
		// nothing on `owner_id`, so nothing is offered.
		orgs.listMembers.mockResolvedValue([
			{ id: 3, user_id: 3, username: 'carol', role: 'owner' },
			{ id: 2, user_id: 2, username: 'bob', role: 'member' },
		]);
		rendered = await renderComponent(OrganizationPage);
		expect(rendered.container.querySelector('.header-actions')).toBeNull();
		expect(rendered.container.querySelector('.member-form')).toBeNull();
		await rendered.destroy();

		// An admin runs the organization but does not dispose of it: no delete,
		// no owner role to hand out, no removing an owner.
		orgs.listMembers.mockResolvedValue([
			{ id: 1, user_id: 1, username: 'alice', role: 'admin' },
			{ id: 3, user_id: 3, username: 'carol', role: 'owner' },
		]);
		rendered = await renderComponent(OrganizationPage);
		const actions = element(rendered.container, '.header-actions');
		expect(actions.querySelector('.btn-danger')).toBeNull();
		const roles = Array.from(
			rendered.container.querySelectorAll<HTMLOptionElement>('.member-form select option'),
		).map((option) => option.value);
		expect(roles).toEqual(['member', 'admin']);
		const carolRow = Array.from(rendered.container.querySelectorAll('.item')).find((row) =>
			row.textContent?.includes('carol'),
		)!;
		expect(carolRow.querySelector('.btn-danger')).toBeNull();
	});
});
