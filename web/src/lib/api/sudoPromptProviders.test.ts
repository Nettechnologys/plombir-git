import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import SudoPrompt from '../components/SudoPrompt.svelte';
import { auth, resetTestClient, setSudoPrompt } from '../test/client';
import { button, click, element, renderComponent, settle, type RenderedComponent } from '../test/render';

// An account without a password confirms through a provider it is linked to.
// Which one it first signed up through does not say that: that provider may be
// switched off since, or unlinked.

const link = (slug: string, name: string, enabled: boolean) => ({
	slug,
	name,
	provider_username: `alice@${slug}`,
	email: 'alice@example.com',
	linked_at: '2026-12-01T12:00:00Z',
	provider_enabled: enabled,
});

let prompt: RenderedComponent | undefined;

beforeEach(() => {
	resetTestClient();
	// jsdom has no WebAuthn, and the passkey button is there only with it.
	vi.stubGlobal('PublicKeyCredential', class {});
	Object.defineProperty(navigator, 'credentials', { value: {}, configurable: true });
	auth.me.mockResolvedValue({ id: 1, username: 'alice', has_password: false, auth_provider: 'idp-a' });
});

afterEach(async () => {
	await prompt?.destroy();
	prompt = undefined;
	Reflect.deleteProperty(navigator, 'credentials');
	vi.unstubAllGlobals();
});

/** Open the dialog the way a refused request does. */
async function open(): Promise<HTMLElement> {
	prompt = await renderComponent(SudoPrompt);
	const ask = setSudoPrompt.mock.calls.find(([handler]) => typeof handler === 'function')![0] as () => Promise<boolean>;
	void ask();
	await settle();
	return element<HTMLElement>(document.body, '[role=dialog]');
}

const labels = (dialog: HTMLElement) =>
	Array.from(dialog.querySelectorAll('button'), (candidate) => candidate.textContent?.trim());

describe('confirming an account that has no password', () => {
	it('offers every linked provider that is switched on, and signs in through the one chosen', async () => {
		auth.listSsoLinks.mockResolvedValue([
			link('idp-a', 'Corp A', false),
			link('idp-b', 'Corp B', true),
			link('idp-c', 'Corp C', true),
		]);
		auth.reauthenticateSso.mockResolvedValue({ authorize_url: 'https://idp-b.example/authorize' });
		const assign = vi.fn();
		vi.stubGlobal('location', { ...window.location, pathname: '/settings/security', search: '', assign });

		const dialog = await open();

		expect(labels(dialog)).toEqual([
			'Sign in again with Corp B',
			'Sign in again with Corp C',
			'Use a passkey instead',
			'Cancel',
		]);
		await click(button(dialog, 'Sign in again with Corp B'));
		expect(auth.reauthenticateSso).toHaveBeenCalledExactlyOnceWith('idp-b', '/settings/security');
		expect(assign).toHaveBeenCalledWith('https://idp-b.example/authorize');
	});

	it.each([
		['the provider is switched off', [link('idp-a', 'Corp A', false)]],
		['nothing is linked any more', []],
	])('offers a passkey and no provider when %s', async (_, links) => {
		auth.listSsoLinks.mockResolvedValue(links);

		const dialog = await open();

		expect(labels(dialog)).toEqual(['Use a passkey instead', 'Cancel']);
		expect(dialog.textContent).toContain('No sign-in service linked to your account is available');
	});

	it('keeps the passkey when the linked providers cannot be read, and says what failed', async () => {
		auth.listSsoLinks.mockRejectedValue(new Error('Links are unavailable'));

		const dialog = await open();

		expect(labels(dialog)).toEqual(['Use a passkey instead', 'Cancel']);
		expect(dialog.textContent).toContain('Links are unavailable');
		expect(dialog.textContent).not.toContain('No sign-in service linked');
	});

	it('does not ask about providers for an account with a password', async () => {
		auth.me.mockResolvedValue({ id: 1, username: 'alice', has_password: true, auth_provider: 'local' });

		const dialog = await open();

		expect(dialog.querySelector('#sudo-password')).not.toBeNull();
		expect(auth.listSsoLinks).not.toHaveBeenCalled();
	});
});
