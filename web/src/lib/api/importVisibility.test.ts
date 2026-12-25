import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import ImportsPage from '../../routes/imports/+page.svelte';
import { fetchUser, logout } from '../stores/auth.svelte';
import { setTestPage } from '../test/app';
import { auth, imports, resetTestClient } from '../test/client';
import { renderComponent, settle, type RenderedComponent } from '../test/render';

// An import used to create its target public without saying so.

let rendered: RenderedComponent | undefined;

beforeEach(() => {
	resetTestClient();
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
	await logout();
});

async function openForm(): Promise<{ visibility: HTMLInputElement; submit: () => Promise<void> }> {
	auth.me.mockResolvedValue({
		id: 7,
		username: 'alice',
		email: 'alice@example.com',
		is_admin: false,
		display_name: null,
	});
	await fetchUser();
	imports.list.mockResolvedValue([]);
	imports.start.mockResolvedValue({});
	setTestPage('/imports', {});
	rendered = await renderComponent(ImportsPage);
	await settle();

	const { container } = rendered;
	const source = container.querySelector<HTMLInputElement>('input[type="url"]')!;
	source.value = 'https://github.com/acme/widgets';
	source.dispatchEvent(new Event('input', { bubbles: true }));
	await settle();
	return {
		visibility: container.querySelector<HTMLInputElement>(
			'input[aria-describedby="import-visibility-hint"]',
		)!,
		submit: async () => {
			container
				.querySelector('form')!
				.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));
			await settle();
		},
	};
}

describe('import target visibility', () => {
	it('asks for a private repository unless the person unticks it', async () => {
		const { visibility, submit } = await openForm();
		expect(visibility.checked).toBe(true);
		await submit();
		expect(imports.start).toHaveBeenLastCalledWith(expect.objectContaining({ is_private: true }));
	});

	it('sends the public choice and returns to private for the next import', async () => {
		const { visibility, submit } = await openForm();
		visibility.click();
		await settle();
		await submit();
		expect(imports.start).toHaveBeenLastCalledWith(expect.objectContaining({ is_private: false }));
		expect(visibility.checked).toBe(true);
	});
});
