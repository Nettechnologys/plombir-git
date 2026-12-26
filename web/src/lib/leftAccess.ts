// The question a page asks before it removes somebody: who, and what of theirs
// would go on working without them (card_1a06eda8bb7e).

import type { LeftAccess, LeftItem, RunsStopping } from '#lib/api/leftAccess';
import type { ConfirmRequest } from '#lib/confirm.svelte';
import type { createT } from '#lib/i18n';

type Translate = ReturnType<typeof createT>;

/** What to say after such a change beside that it was made; often nothing. */
export function stillStopping(t: Translate, answer: RunsStopping | undefined): string {
	return answer?.agent_runs_stopping ? t('left_access.runs_stopping') : '';
}

function describe(t: Translate, item: LeftItem): string {
	const name = item.name;
	const what = {
		deploy_key: () => t('left_access.deploy_key', { name }),
		webhook: () => t('left_access.webhook', { name }),
		push_mirror: () => t('left_access.push_mirror', { name }),
		pull_mirror: () => t('left_access.pull_mirror', { name }),
		bot: () => t('left_access.bot', { name }),
		collaborator: () => t('left_access.collaborator', { name }),
	}[item.kind]();
	return item.repository === null ? what : `${what} — ${item.repository}`;
}

/**
 * `request` with what `load` finds, and the offer to take it away. When that
 * could not be found out the offer stands: the server looks for itself.
 */
export async function askingAboutLeftAccess(
	t: Translate,
	request: ConfirmRequest,
	load: () => Promise<LeftAccess>,
): Promise<ConfirmRequest> {
	const option = { label: t('left_access.revoke'), checked: true };
	let found: LeftAccess | undefined;
	try {
		found = await load();
	} catch {
		return { ...request, message: `${request.message}\n${t('left_access.unknown')}`, option };
	}
	const left = found?.left ?? [];
	const message = found?.unattributed?.length
		? `${request.message}\n${t('left_access.unattributed')}`
		: request.message;
	if (left.length === 0) return { ...request, message };
	return {
		...request,
		message,
		details: { title: t('left_access.title'), lines: left.map((item) => describe(t, item)) },
		option,
	};
}
