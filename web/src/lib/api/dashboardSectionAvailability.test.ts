import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import DashboardPage from '../../routes/dashboard/+page.svelte';
import { fetchUser, logout } from '../stores/auth.svelte';
import { setTestPage } from '../test/app';
import { auth, imports, orgs, repos, resetTestClient } from '../test/client';
import {
	click,
	element,
	input,
	renderComponent,
	submit,
	type RenderedComponent,
} from '../test/render';

const timestamp = '2026-09-06T12:00:00Z';

function user() {
	return {
		id: 1,
		username: 'alice',
		email: 'alice@example.test',
		is_admin: false,
		display_name: 'Alice',
	};
}

function organization(name: string) {
	return {
		id: 1,
		name,
		display_name: name,
		description: `${name} description`,
		visibility: 'public',
		created_at: timestamp,
		viewer_role: 'admin',
		viewer_can_create_repositories: true,
	};
}

function emptyRepositories() {
	return {
		data: [],
		pagination: {
			page: 1,
			per_page: 20,
			total: 0,
			total_pages: 1,
			has_next: false,
			has_prev: false,
		},
	};
}

function template(name: string) {
	return { data: [{ key: name, name, description: `${name} description` }] };
}

function prepareTemplates(): void {
	repos.templates.gitignores.mockResolvedValue(template('Node'));
	repos.templates.licenses.mockResolvedValue(template('MIT'));
	repos.templates.readmes.mockResolvedValue(template('Default README'));
	repos.templates.labels.mockResolvedValue(template('Default labels'));
}

let rendered: RenderedComponent | undefined;
let warn: ReturnType<typeof vi.spyOn>;

beforeEach(async () => {
	await logout();
	resetTestClient();
	warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined);
	setTestPage('/dashboard', {});
	auth.me.mockResolvedValueOnce(user());
	repos.list.mockResolvedValue(emptyRepositories());
	repos.collaborations.mockResolvedValue(emptyRepositories());
	prepareTemplates();
	await fetchUser();
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
	warn.mockRestore();
	await logout();
});

async function openCreateForm(): Promise<void> {
	rendered = await renderComponent(DashboardPage);
	await click(element(rendered.container, '.dashboard-header .btn-primary'));
}

// card_d96c59297b09: a grant used to be visible only from the granting side.
describe('repositories shared with the account', () => {
	function shared(owner: string, name: string, permission: string, is_private = false) {
		return { id: name.length, owner, name, permission, is_private, description: null, updated_at: timestamp };
	}

	it('lists another owner\'s repository with the access it grants', async () => {
		orgs.list.mockResolvedValue([]);
		repos.collaborations.mockResolvedValue({
			...emptyRepositories(),
			data: [shared('Rinat', 'raw_assets', 'admin', true)],
			pagination: { ...emptyRepositories().pagination, total: 1 },
		});

		rendered = await renderComponent(DashboardPage);

		const section = element(rendered.container, '.collaborations');
		expect(section.textContent).toContain('Shared with you');
		expect(section.textContent).toContain('Rinat/raw_assets');
		expect(section.textContent).toContain('admin');
		expect(section.querySelector('a[href="/Rinat/raw_assets"]')).not.toBeNull();
	});

	it('says how many more there are past the first page', async () => {
		orgs.list.mockResolvedValue([]);
		repos.collaborations.mockResolvedValue({
			...emptyRepositories(),
			data: [shared('Rinat', 'raw_assets', 'write')],
			pagination: { ...emptyRepositories().pagination, total: 150 },
		});

		rendered = await renderComponent(DashboardPage);

		expect(element(rendered.container, '.collaborations').textContent).toContain('Showing 1 of 150.');
	});

	it('stays out of the way when nothing is shared', async () => {
		orgs.list.mockResolvedValue([]);

		rendered = await renderComponent(DashboardPage);

		expect(rendered.container.querySelector('.collaborations')).toBeNull();
	});

	it('reports and retries a failed read instead of claiming nothing is shared', async () => {
		orgs.list.mockResolvedValue([]);
		repos.collaborations
			.mockRejectedValueOnce(new Error('HTTP 503'))
			.mockResolvedValueOnce({
				...emptyRepositories(),
				data: [shared('Rinat', 'raw_assets', 'write')],
				pagination: { ...emptyRepositories().pagination, total: 1 },
			});

		rendered = await renderComponent(DashboardPage);

		const section = element(rendered.container, '.collaborations');
		expect(section.textContent).toContain('The repositories shared with you could not be loaded.');
		await click(element(section, 'button'));

		expect(repos.collaborations).toHaveBeenCalledTimes(2);
		expect(element(rendered.container, '.collaborations').textContent).toContain('Rinat/raw_assets');
	});
});

describe('dashboard optional section availability', () => {
	it('does not treat a failed organization read as a personal-only account', async () => {
		orgs.list.mockRejectedValue(new Error('HTTP 500'));
		setTestPage('/dashboard?owner=acme', {});

		rendered = await renderComponent(DashboardPage);

		const notice = element(rendered!.container, '.owner-availability');
		expect(notice.textContent).toContain('Repository owner options could not be loaded.');
		expect(notice.textContent).toContain('The shown target is acme.');
		expect(rendered!.container.querySelector('.owner-select')).toBeNull();
		expect(element<HTMLButtonElement>(rendered!.container, 'button[type="submit"]').disabled).toBe(true);

		await input(element(rendered!.container, 'form input[type="text"]'), 'must-not-land-personally');
		await submit(element<HTMLFormElement>(rendered!.container, 'form'));
		expect(repos.create).not.toHaveBeenCalled();
		expect(warn).toHaveBeenCalledWith(
			'Could not load organization ownership options:',
			expect.any(Error),
		);
	});

	it('retries organization ownership and enables creation only after a real answer', async () => {
		orgs.list
			.mockRejectedValueOnce(new Error('HTTP 503'))
			.mockResolvedValueOnce([organization('acme')]);

		await openCreateForm();
		await click(element(rendered!.container, '.owner-availability button'));

		expect(orgs.list).toHaveBeenCalledTimes(2);
		expect(rendered!.container.textContent).toContain('acme');
		expect(rendered!.container.querySelector('.owner-availability')).toBeNull();
		expect(element<HTMLButtonElement>(rendered!.container, 'button[type="submit"]').disabled).toBe(false);
	});

	// card_ae5803b9e525: the server refuses a plain member's repository, so the
	// form offers only the organizations it says would accept one.
	it('offers only the organizations this account may create in', async () => {
		orgs.list.mockResolvedValue([
			organization('runs-this'),
			{
				...organization('belongs-here'),
				viewer_role: 'member',
				viewer_can_create_repositories: false,
			},
		]);

		await openCreateForm();

		const offered = Array.from(
			rendered!.container.querySelectorAll<HTMLOptionElement>('.owner-select option'),
		).map((option) => option.value);
		expect(offered).toEqual(['', 'runs-this']);
	});

	it('keeps a successful empty organization list quiet and personal', async () => {
		orgs.list.mockResolvedValue([]);

		await openCreateForm();

		expect(rendered!.container.querySelector('.owner-availability')).toBeNull();
		expect(rendered!.container.querySelector('.owner-select')).toBeNull();
		expect(element<HTMLButtonElement>(rendered!.container, 'button[type="submit"]').disabled).toBe(false);
		expect(warn).not.toHaveBeenCalled();
	});

	it('reports and retries an unavailable template catalog', async () => {
		orgs.list.mockResolvedValue([]);
		repos.templates.gitignores
			.mockRejectedValueOnce(new Error('HTTP 502'))
			.mockResolvedValueOnce(template('Recovered ignore'));

		await openCreateForm();
		const notice = element(rendered!.container, '.template-availability');
		expect(notice.textContent).toContain('Repository templates could not be loaded.');
		expect(warn).toHaveBeenCalledWith('Could not load repository templates:', expect.any(Error));

		await click(element(notice, 'button'));

		expect(repos.templates.gitignores).toHaveBeenCalledTimes(2);
		expect(rendered!.container.textContent).toContain('Recovered ignore');
		expect(rendered!.container.querySelector('.template-availability')).toBeNull();
	});
});

// card_f9686a3f8141: on an empty dashboard the first thing offered is to bring
// a repository over, and it leads to the import form; creating one comes second.
describe('an account with no repositories yet', () => {
	it('offers the import first, and it leads to the import form', async () => {
		orgs.list.mockResolvedValue([]);
		rendered = await renderComponent(DashboardPage);

		const actions = [...rendered.container.querySelectorAll('.empty-actions > .empty-action')];
		expect(actions.map((action) => action.getAttribute('data-testid'))).toEqual(['empty-import', 'empty-create']);
		const importLink = element<HTMLAnchorElement>(actions[0] as HTMLElement, 'a.btn-primary');
		expect(importLink.getAttribute('href')).toBe('/imports');
		expect(importLink.textContent).toContain('Import a repository');
		expect(actions[0].textContent).toContain('GitHub');
		expect(actions[0].textContent).toContain('keep their numbers');

		// Following the link lands on the page whose first panel is the form.
		await rendered.destroy();
		imports.list.mockResolvedValue([]);
		const { default: ImportsPage } = await import('../../routes/imports/+page.svelte');
		setTestPage(importLink.getAttribute('href')!, {});
		rendered = await renderComponent(ImportsPage);
		const form = element(rendered.container, 'form.import-form');
		expect(form.querySelector('input[type="url"]')).not.toBeNull();
	});

	it('still opens the create form from the second card', async () => {
		orgs.list.mockResolvedValue([]);
		rendered = await renderComponent(DashboardPage);

		await click(element(rendered.container, '[data-testid="empty-create"] button'));
		expect(rendered.container.textContent).toContain('Create a new repository');
	});
});
