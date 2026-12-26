import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import LoginPage from '../../routes/login/+page.svelte';
import { logout } from '../stores/auth.svelte';
import { setMaintenanceMode } from '../stores/instance.svelte';
import { ApiError, auth, resetTestClient } from '../test/client';
import { element, input, renderComponent, settle, submit, type RenderedComponent } from '../test/render';

// card_87f5f7b8ea29: in maintenance mode the server refuses a wrong password and
// the right one of somebody who may not come in with one answer. The page has to
// say so beforehand, or a person would think they forgot their password.

let rendered: RenderedComponent | undefined;

beforeEach(async () => {
	await logout();
	resetTestClient();
	auth.listSsoProviders.mockResolvedValue([]);
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
	setMaintenanceMode(false);
	await logout();
});

const notice = () => rendered!.container.querySelector('[data-testid="maintenance-notice"]');

describe('the sign-in page in maintenance mode', () => {
	it('says who can sign in before anything is typed', async () => {
		setMaintenanceMode(true);
		rendered = await renderComponent(LoginPage);
		await settle();
		expect(notice()?.textContent).toContain('Only an administrator can sign in');
		expect(auth.login).not.toHaveBeenCalled();
	});

	it('says nothing about it otherwise', async () => {
		rendered = await renderComponent(LoginPage);
		await settle();
		expect(notice()).toBeNull();
	});

	it('explains the refusal in the language of the page', async () => {
		auth.login.mockRejectedValueOnce(
			new ApiError('the words of the server', 503, 'MAINTENANCE_MODE'),
		);
		rendered = await renderComponent(LoginPage);
		const fields = rendered.container.querySelectorAll<HTMLInputElement>('form input');
		await input(fields[0], 'carol');
		await input(fields[1], 'a-password');
		await submit(element<HTMLFormElement>(rendered.container, 'form'));

		const refusal = element(rendered.container, '.error-banner').textContent;
		expect(refusal).toContain('If you are an administrator, check your username and password.');
		expect(refusal).not.toContain('the words of the server');
		// The page was opened before the mode was turned on.
		expect(notice()).not.toBeNull();
	});
});
