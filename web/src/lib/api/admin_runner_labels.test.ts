import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

vi.mock('$lib/stores/auth.svelte', () => ({
	getUser: () => ({ id: 999, username: 'admin' }),
	isAdmin: () => true,
	isAuthReady: () => true,
	isLoggedIn: () => true,
}));

import AdminRunnersPage from '../../routes/admin/runners/+page.svelte';
import { setTestPage } from '../test/app';
import { resetTestClient, runners } from '../test/client';
import { click, element, input, renderComponent, settle, type RenderedComponent } from '../test/render';

let rendered: RenderedComponent | undefined;

const pagination = {
	page: 1,
	per_page: 20,
	total: 0,
	total_pages: 1,
};

beforeEach(() => {
	resetTestClient();
	setTestPage('/admin/runners', {});
	runners.list.mockResolvedValue({ data: [], pagination });
	runners.register.mockResolvedValue({ id: 7, token: 'runner-secret' });
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
	vi.unstubAllGlobals();
});

async function renderRegistrationForm() {
	rendered = await renderComponent(AdminRunnersPage);
	await input(element(rendered.container, '.form-grid > label:first-child input'), 'builder-1');
	await input(element(rendered.container, '.form-grid > label:nth-child(2) input'), 'owner/project');
}

async function addLabel(value: string) {
	await click(element(rendered!.container, '.add-runner-label'));
	const inputs = rendered!.container.querySelectorAll<HTMLInputElement>('.runner-label-row input');
	await input(inputs[inputs.length - 1], value);
}

describe('admin runner label registration', () => {
	it('submits a comma-bearing label as one element next to a separate label', async () => {
		await renderRegistrationForm();
		await addLabel('gpu,a100');
		await addLabel('linux');
		await click(element(rendered!.container, '.form-grid > .btn-primary'));
		await settle();

		expect(runners.register).toHaveBeenCalledWith({
			repository: 'owner/project',
			name: 'builder-1',
			labels: ['gpu,a100', 'linux'],
		});
		const writeText = vi.fn().mockResolvedValue(undefined);
		vi.stubGlobal('navigator', { clipboard: { writeText } });
		expect(element<HTMLInputElement>(rendered!.container, '.runner-token .value').value).toBe('runner-secret');
		await click(element(rendered!.container, '.runner-token .copy-button'));
		expect(writeText).toHaveBeenCalledWith('runner-secret');
		expect(element(rendered!.container, '.runner-token [role="status"]').textContent?.trim()).toBe('Copied');
		expect(runners.register).toHaveBeenCalledOnce();
	});

	it('shows the new runner id beside its token and as runner.toml lines', async () => {
		await renderRegistrationForm();
		await click(element(rendered!.container, '.form-grid > .btn-primary'));
		await settle();

		expect(element<HTMLInputElement>(rendered!.container, '.runner-id .value').value).toBe('7');
		const config = 'runner_id = 7\ntoken = "runner-secret"\n';
		expect(element(rendered!.container, '.runner-config pre').textContent).toBe(config);
		const writeText = vi.fn().mockResolvedValue(undefined);
		vi.stubGlobal('navigator', { clipboard: { writeText } });
		await click(element(rendered!.container, '.runner-config .copy-button'));
		expect(writeText).toHaveBeenCalledWith(config);
	});

	it('lists each runner with its id', async () => {
		runners.list.mockResolvedValue({
			data: [{ id: 12, name: 'builder-2', repository: 'owner/project', status: 'online', labels: [], version: '', last_seen: null }],
			pagination: { ...pagination, total: 1 },
		});
		rendered = await renderComponent(AdminRunnersPage);
		await settle();

		const headers = [...rendered.container.querySelectorAll('.runners-table th')].map((th) => th.textContent?.trim());
		expect(headers.slice(0, 2)).toEqual(['ID', 'Name']);
		expect(element(rendered.container, '.runners-table tbody td:first-child').textContent?.trim()).toBe('12');
	});

	it('omits labels when the structural editor is empty', async () => {
		await renderRegistrationForm();
		await addLabel('');
		await click(element(rendered!.container, '.form-grid > .btn-primary'));
		await settle();

		expect(runners.register).toHaveBeenCalledWith({
			repository: 'owner/project',
			name: 'builder-1',
			labels: undefined,
		});
	});
});
