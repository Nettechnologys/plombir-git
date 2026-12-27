import { describe, expect, it } from 'vitest';

import en from './translations/en.json';
import ru from './translations/ru.json';
import zhCN from './translations/zh-CN.json';

// What the server records in the timeline of a pull request. A kind without a
// text is shown by its name, in English for every reader.
const kinds = [
	'pull_request_opened', 'pull_request_closed', 'pull_request_reopened', 'pull_request_merged',
	'pull_request_converted_to_draft', 'pull_request_marked_ready',
	'review_comment', 'review_approve', 'review_request_changes', 'review_dismiss', 'review_reply',
	'reviewer_requested', 'reviewer_removed', 'thread_resolved', 'thread_reopened',
	'code_suggestion', 'suggestion_applied', 'auto_merge_enabled', 'auto_merge_disabled',
	'merge_group_created', 'merge_queue_enqueued', 'merge_queue_merged', 'merge_queue_failed', 'merge_queue_canceled',
];

describe('the timeline of a pull request', () => {
	it.each(Object.entries({ en, ru, 'zh-CN': zhCN }))('has a text for whatever happens, in %s', (_, catalog) => {
		const texts: Record<string, string> = catalog.pulls.timeline;
		expect(kinds.filter((kind) => !texts[kind])).toEqual([]);
	});
});
