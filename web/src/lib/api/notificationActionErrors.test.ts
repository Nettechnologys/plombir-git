import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import NotificationsPage from '../../routes/notifications/+page.svelte';
import { fetchUser, logout } from '../stores/auth.svelte';
import { navigation } from '../test/app';
import { auth, connectNotificationWebSocket, notifications, resetTestClient } from '../test/client';
import { click, element, renderComponent, settle, type RenderedComponent } from '../test/render';

// card_896cba52136d: marking a notification read failed into the console. The
// button came back, the row stayed unread, and the reader learned nothing.

const row = (id: number, link?: string) => ({
	id,
	event_type: 'issue',
	title: `Notification ${id}`,
	body: '',
	created_at: '2026-08-26T00:00:00Z',
	is_read: false,
	link,
});

let rendered: RenderedComponent | undefined;

beforeEach(async () => {
	resetTestClient();
	navigation.goto.mockReset();
	vi.spyOn(console, 'error').mockImplementation(() => {});
	auth.me.mockResolvedValue({
		id: 1, username: 'alice', email: 'alice@example.com', is_admin: false, display_name: 'Alice',
	});
	connectNotificationWebSocket.mockReturnValue({ disconnect: vi.fn() });
	notifications.list.mockResolvedValue({ data: [row(1, '/alice/demo/issues/1'), row(2)] });
	notifications.unreadCount.mockResolvedValue({ unread_count: 2 });
	await fetchUser();
	rendered = await renderComponent(NotificationsPage);
	await settle();
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
	await logout();
	vi.restoreAllMocks();
});

const alertText = () => rendered!.container.querySelector('[role="alert"]')?.textContent ?? '';

describe('a notification that could not be marked read', () => {
	it.each([
		['one', '.btn-xs', () => notifications.markRead],
		['all of them', '.btn-sm', () => notifications.markAllRead],
	] as const)('says why, for %s, and keeps the list', async (_, selector, method) => {
		method().mockRejectedValue(new Error('The server is read-only'));
		await click(element(rendered!.container, selector));

		expect(alertText()).toContain('The server is read-only');
		expect(rendered!.container.querySelectorAll('.notif-item')).toHaveLength(2);
	});

	it('forgets the failure once a later attempt succeeds', async () => {
		notifications.markRead.mockRejectedValueOnce(new Error('The server is read-only'));
		await click(element(rendered!.container, '.btn-xs'));
		expect(alertText()).not.toBe('');

		notifications.markRead.mockResolvedValue({});
		await click(element(rendered!.container, '.btn-xs'));
		expect(alertText()).toBe('');
	});

	it('still opens what the notification points to', async () => {
		notifications.markRead.mockRejectedValue(new Error('The server is read-only'));
		await click(element(rendered!.container, '.notif-link'));
		expect(navigation.goto).toHaveBeenCalledWith('/alice/demo/issues/1');
	});
});
