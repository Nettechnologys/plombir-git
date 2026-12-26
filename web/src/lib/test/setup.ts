import { beforeEach, vi } from 'vitest';

import { loadCatalog } from '#lib/i18n';

// With every catalog at hand a switch of the language is immediate, as it is for
// someone who has made it before. `catalogOnDemand.test.ts` covers the first time.
await Promise.all([loadCatalog('ru'), loadCatalog('zh-CN')]);

vi.mock('$app/state', async () => {
	const { pageState } = await import('#lib/test/app');
	return {
		navigating: null,
		page: pageState,
		updated: { check: vi.fn(), current: false },
	};
});

vi.mock('$app/navigation', async () => {
	const { navigation } = await import('#lib/test/app');
	return navigation;
});

vi.mock('$app/env', () => ({
	browser: true,
	building: false,
	dev: false,
	version: 'test',
}));

vi.mock('#lib/api/client.svelte', async () => import('#lib/test/client'));

// Pages confirm irreversible actions in their own `ConfirmModal`, never in a
// native dialog (card_4c186d530f59): a browser that suppresses dialogs answers
// `false` without showing anything. Any `window.confirm()` fails the test.
beforeEach(() => {
	window.confirm = () => {
		throw new Error('window.confirm() was called; confirm through ConfirmModal');
	};
});
