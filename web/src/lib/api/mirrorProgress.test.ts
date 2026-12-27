import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import MirrorPage from '../../routes/[owner]/[repo]/settings/mirror/+page.svelte';
import PushMirrorsPage from '../../routes/[owner]/[repo]/settings/push-mirrors/+page.svelte';
import en from '../i18n/translations/en.json';
import { LONGEST_POLL_MS, PROGRESS_POLL_MS } from '../polling';
import { ApiError } from './error';
import { setTestPage } from '../test/app';
import { mirrors, pushMirrors, resetTestClient } from '../test/client';
import { button, click, element, input, renderComponent, settle, type RenderedComponent } from '../test/render';

// "Sync now" and "Push now" only begin a pass. The page says how it went, and
// asks no longer than there is something to hear.

const pullMirror = {
	id: 3, repo_id: 1, url: 'https://upstream.example/a.git', username: null, has_credentials: false,
	sync_interval_seconds: 86_400, next_sync_at: null, last_sync_at: null as string | null,
	last_sync_error: null as string | null, status: 'active', syncing: false, created_at: '', updated_at: '',
};
const pushMirror = {
	id: 7, url: 'https://remote.example/a.git', username: null, has_credentials: false, sync_on_commit: true,
	sync_interval_seconds: 0, force: false, enabled: true, syncing: false, queued: false, next_sync_at: null,
	pending_since: null, last_sync_at: null as string | null, last_success_at: null,
	last_sync_error: null as string | null, created_at: '', updated_at: '',
};
const over = { last_sync_at: '2026-12-27T10:00:00Z' };

const pages = {
	mirror: {
		page: MirrorPage,
		read: mirrors.get,
		start: mirrors.sync,
		answer: (changes: object = {}) => ({ ...pullMirror, ...changes }),
		underWay: [{ syncing: true }],
		words: en.settings.mirror,
	},
	'push-mirrors': {
		page: PushMirrorsPage,
		read: pushMirrors.list,
		start: pushMirrors.sync,
		answer: (changes: object = {}) => [{ ...pushMirror, ...changes }],
		underWay: [{ queued: true }, { syncing: true }],
		words: en.settings.push_mirrors,
	},
};

let rendered: RenderedComponent | undefined;

beforeEach(() => {
	resetTestClient();
	vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout', 'setInterval', 'clearInterval'] });
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
	vi.useRealTimers();
});

async function wait(times = 1) {
	for (let turn = 0; turn < times; turn += 1) {
		await vi.advanceTimersByTimeAsync(PROGRESS_POLL_MS);
		await settle();
	}
}

describe.each(Object.entries(pages))('the %s page', (path, { page, read, start, answer, underWay, words }) => {
	async function open() {
		setTestPage(`/alice/demo/settings/${path}`, { owner: 'alice', repo: 'demo' });
		rendered = await renderComponent(page);
		await settle();
		return rendered.container;
	}

	async function begin() {
		read.mockResolvedValueOnce(answer());
		for (const state of underWay) read.mockResolvedValueOnce(answer(state));
		start.mockResolvedValue({});
		const container = await open();
		await click(button(container, words.sync_now));
		await settle();
		return container;
	}

	it('says why a pass failed, without being loaded again', async () => {
		const container = await begin();
		const running = button(container, words.syncing);
		expect(running.disabled).toBe(true);
		expect(container.textContent).toContain(words.sync_started);

		read.mockResolvedValue(answer({ ...over, last_sync_error: 'the remote refused' }));
		await wait(underWay.length);
		expect(element(container, '.error-detail').textContent).toContain('the remote refused');
		expect(element(container, '.error-detail').getAttribute('role')).toBe('alert');
		expect(container.querySelector('.success-banner')).toBeNull();
		expect(button(container, words.sync_now).disabled).toBe(false);
	});

	it('says that a pass succeeded, and asks no more', async () => {
		const container = await begin();
		read.mockResolvedValue(answer(over));
		await wait(underWay.length);
		expect(element(container, '.success-banner').textContent).toBe(
			words.synced.replace('{url}', pushMirror.url),
		);
		const asked = read.mock.calls.length;
		await wait(3);
		expect(read).toHaveBeenCalledTimes(asked);
	});

	it('calls a pass that was cut short no success', async () => {
		const container = await begin();
		read.mockResolvedValue(answer());
		await wait(underWay.length);
		expect(container.querySelector('.success-banner')).toBeNull();
		expect(button(container, words.sync_now).disabled).toBe(false);
	});

	it('follows a pass that was under way when it was opened, and one read that fails', async () => {
		read.mockResolvedValueOnce(answer({ syncing: true }));
		const container = await open();
		expect(button(container, words.syncing).disabled).toBe(true);
		read.mockRejectedValueOnce(new Error('offline'));
		read.mockResolvedValue(answer({ ...over, last_sync_error: 'the remote refused' }));
		await wait(2);
		expect(container.textContent).toContain('the remote refused');
	});

	it.each([401, 403, 404])('asks no more once it is refused with %i, and says so', async (status) => {
		const container = await begin();
		read.mockRejectedValue(new ApiError('not for you', status));
		await wait(underWay.length);
		expect(element(container, '.error-banner').textContent).toContain('not for you');
		expect(container.querySelector('.success-banner')).toBeNull();
		expect(button(container, words.sync_now).disabled).toBe(false);
		const asked = read.mock.calls.length;
		await vi.advanceTimersByTimeAsync(LONGEST_POLL_MS * 5);
		expect(read).toHaveBeenCalledTimes(asked);

		// It can be asked again, and is followed again.
		read.mockResolvedValue(answer({ syncing: true }));
		await click(button(container, words.sync_now));
		await settle();
		expect(container.querySelector('.error-banner')).toBeNull();
		read.mockResolvedValue(answer(over));
		await wait();
		expect(container.textContent).toContain(words.synced.replace('{url}', pushMirror.url));
	});

	it('says that the server does not answer, asks more and more rarely, and takes it back', async () => {
		read.mockResolvedValueOnce(answer({ syncing: true }));
		const container = await open();
		read.mockRejectedValue(new Error('offline'));
		await wait();
		expect(container.querySelector('.error-banner')).toBeNull();
		await wait();
		expect(element(container, '.error-banner').textContent).toContain('offline');
		expect(button(container, words.syncing).disabled).toBe(true);

		const asked = read.mock.calls.length;
		await vi.advanceTimersByTimeAsync(LONGEST_POLL_MS * 10);
		const more = read.mock.calls.length - asked;
		expect(more).toBeGreaterThanOrEqual(10);
		expect(more).toBeLessThanOrEqual(13);

		read.mockResolvedValue(answer(over));
		await vi.advanceTimersByTimeAsync(LONGEST_POLL_MS);
		await settle();
		expect(container.querySelector('.error-banner')).toBeNull();
		expect(button(container, words.sync_now).disabled).toBe(false);
	});

	// Nothing says on the other page that a push has begun, so it follows none.
	it.runIf(path === 'mirror')('takes back that the page could not be read once the pass is followed', async () => {
		read.mockResolvedValueOnce(answer());
		read.mockRejectedValueOnce(new Error('offline'));
		read.mockResolvedValue(answer({ syncing: true }));
		start.mockResolvedValue({});
		const container = await open();
		await click(button(container, words.sync_now));
		await settle();
		expect(element(container, '.error-banner').textContent).toContain('offline');
		await wait();
		expect(container.querySelector('.error-banner')).toBeNull();
	});

	it('asks nothing once it is left', async () => {
		read.mockResolvedValue(answer({ syncing: true }));
		await open();
		await wait();
		const asked = read.mock.calls.length;
		expect(asked).toBe(2);
		await rendered!.destroy();
		rendered = undefined;
		await vi.advanceTimersByTimeAsync(PROGRESS_POLL_MS * 5);
		expect(read).toHaveBeenCalledTimes(asked);
	});

	it('asks nothing while there is nothing under way', async () => {
		read.mockResolvedValue(answer());
		await open();
		await wait(3);
		expect(read).toHaveBeenCalledTimes(1);
	});
});

it('a mirror cannot be deleted during a pass, and what is typed meanwhile stays', async () => {
	mirrors.get.mockResolvedValue({ ...pullMirror, syncing: true });
	setTestPage('/alice/demo/settings/mirror', { owner: 'alice', repo: 'demo' });
	rendered = await renderComponent(MirrorPage);
	await settle();
	const { container } = rendered;
	expect(button(container, en.settings.mirror.delete).disabled).toBe(true);
	const username = element<HTMLInputElement>(container, '#mirror-username');
	await input(username, 'bot');
	await wait();

	mirrors.get.mockResolvedValue({ ...pullMirror, ...over });
	await wait();
	expect(button(container, en.settings.mirror.delete).disabled).toBe(false);
	expect(username.value).toBe('bot');
});

it('a pass that fails leaves what the page says of the settings', async () => {
	mirrors.get.mockResolvedValueOnce({ ...pullMirror, syncing: true });
	mirrors.update.mockResolvedValue({ ...pullMirror, syncing: true });
	setTestPage('/alice/demo/settings/mirror', { owner: 'alice', repo: 'demo' });
	rendered = await renderComponent(MirrorPage);
	await settle();
	const { container } = rendered;
	await click(element<HTMLButtonElement>(container, 'form.mirror-form button[type="submit"]'));
	await settle();
	mirrors.get.mockResolvedValue({ ...pullMirror, ...over, last_sync_error: 'the remote refused' });
	await wait();
	expect(element(container, '.error-detail').textContent).toContain('the remote refused');
	expect(element(container, '.success-banner').textContent).toBe(en.settings.mirror.updated);
});

it('a push that fails leaves what the page says of another mirror', async () => {
	const other = { ...pushMirror, id: 8, url: 'https://remote.example/b.git' };
	pushMirrors.list.mockResolvedValueOnce([{ ...pushMirror, queued: true }, other]);
	pushMirrors.update.mockResolvedValue({ ...other, enabled: false });
	setTestPage('/alice/demo/settings/push-mirrors', { owner: 'alice', repo: 'demo' });
	rendered = await renderComponent(PushMirrorsPage);
	await settle();
	const { container } = rendered;
	pushMirrors.list.mockResolvedValue([
		{ ...pushMirror, ...over, last_sync_error: 'the remote refused' },
		{ ...other, enabled: false },
	]);
	const row = Array.from(container.querySelectorAll<HTMLElement>('li.mirror')).find((item) => item.textContent?.includes(other.url));
	await click(button(row!, en.settings.push_mirrors.disable));
	await settle();
	expect(element(container, '.error-detail').textContent).toContain('the remote refused');
	expect(element(container, '.success-banner').textContent).toBe(en.settings.push_mirrors.updated);
});

it('a mirror that somebody else removed during a pass is gone from the page', async () => {
	mirrors.get.mockResolvedValueOnce({ ...pullMirror, syncing: true });
	mirrors.get.mockRejectedValue(new ApiError('no mirror configured', 404));
	setTestPage('/alice/demo/settings/mirror', { owner: 'alice', repo: 'demo' });
	rendered = await renderComponent(MirrorPage);
	await settle();
	await wait();
	const { container } = rendered;
	expect(container.textContent).toContain(en.settings.mirror.create_title);
	expect(container.querySelector('.error-banner')).toBeNull();
	expect(element<HTMLInputElement>(container, '#mirror-url').value).toBe('');
	const asked = mirrors.get.mock.calls.length;
	await wait(5);
	expect(mirrors.get).toHaveBeenCalledTimes(asked);
});
