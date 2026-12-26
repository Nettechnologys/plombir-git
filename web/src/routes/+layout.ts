import { locale } from '#lib/i18n';

export const ssr = false;
export const prerender = false;

// The first page waits for the texts of its language. Drawn before them it would
// start in English and change under the reader's eyes.
export async function load(): Promise<void> {
	await locale.init();
}
