import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// card_788017c8dceb: all three catalogs came with the first page, 60% of the
// JavaScript of a first visit. English comes with it, the others when they are
// chosen — and a page in another language still must not start in English.
//
// The setup file loads every catalog for the other tests, so these begin from
// modules nobody has touched.

async function freshI18n() {
	vi.resetModules();
	return import('.');
}

beforeEach(() => {
	document.documentElement.lang = 'en';
});

afterEach(() => {
	localStorage.removeItem('locale');
	vi.doUnmock('./translations/ru.json');
	vi.restoreAllMocks();
	vi.resetModules();
});

describe('a catalog on demand', () => {
	it('is fetched when its language is chosen', async () => {
		const { activeLocale, locale, t } = await freshI18n();
		const chosen = locale.set('ru');
		// Nothing changes until every text can.
		expect(activeLocale()).toBe('en');
		expect(t('nav.sign_in')).toBe('Sign in');
		expect(localStorage.getItem('locale')).toBe('ru');

		await chosen;
		expect(activeLocale()).toBe('ru');
		expect(t('nav.sign_in')).toBe('Войти');
		expect(document.documentElement.lang).toBe('ru');
	});

	it('gives way to a language chosen after it', async () => {
		const { activeLocale, locale } = await freshI18n();
		const slow = locale.set('ru');
		await locale.set('en');
		await slow;
		expect(activeLocale()).toBe('en');
		expect(localStorage.getItem('locale')).toBe('en');
	});

	it('is there before the first page is drawn', async () => {
		localStorage.setItem('locale', 'ru');
		vi.resetModules();
		const { load } = await import('../../routes/+layout');
		await load();
		const { t } = await import('.');
		expect(t('nav.sign_in')).toBe('Войти');
	});

	it('leaves the page in English when it cannot be fetched', async () => {
		vi.doMock('./translations/ru.json', () => {
			throw new Error('the file is gone');
		});
		vi.spyOn(console, 'warn').mockImplementation(() => {});
		localStorage.setItem('locale', 'ru');
		const { activeLocale, locale, t } = await freshI18n();
		await locale.init();
		expect(activeLocale()).toBe('en');
		expect(t('nav.sign_in')).toBe('Sign in');
		// The choice stands for the next visit.
		expect(localStorage.getItem('locale')).toBe('ru');
	});
});
