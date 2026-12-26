import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import IssueListPage from '../../routes/[owner]/[repo]/issues/+page.svelte';
import { setTestPage } from '../test/app';
import { issues, labels, repos, resetTestClient } from '../test/client';
import { button, element, click, renderComponent, submit, type RenderedComponent } from '../test/render';

// card_f31698df8e92: the labels of a template used to be sent as the reporter's
// own choice, which only a writer may make.

let rendered: RenderedComponent | undefined;

const template = {
	name: 'Bug report',
	title: '[Bug] ',
	about: 'Report a problem',
	labels: ['bug', 'nobody made this one'],
	assignees: [],
	ref: '',
	content: '## Steps\n',
	file_name: '.gitea/ISSUE_TEMPLATE/bug.md',
};

beforeEach(() => {
	resetTestClient();
	setTestPage('/alice/demo/issues', { owner: 'alice', repo: 'demo' });
	issues.list.mockResolvedValue({
		data: [],
		pagination: { page: 1, per_page: 20, total: 0, total_pages: 0 },
	});
	issues.templates.mockResolvedValue([template]);
	issues.templateConfig.mockResolvedValue({ blank_issues_enabled: true, contact_links: [] });
	issues.create.mockResolvedValue({});
	labels.list.mockResolvedValue([{ id: 2, name: 'bug', color: '#0075ca', description: null }]);
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
});

async function chooseTemplate(viewer: 'read' | 'write'): Promise<HTMLElement> {
	repos.get.mockResolvedValue({ viewer_permission: viewer });
	rendered = await renderComponent(IssueListPage);
	await click(button(rendered.container, 'New Issue'));
	await click(button(rendered.container, 'Get started'));
	return rendered.container;
}

describe('an issue from a template with labels', () => {
	it('names the template when the reporter may not set labels', async () => {
		const container = await chooseTemplate('read');
		expect(container.querySelector('.label-picker')).toBeNull();
		await submit(element(container, '.create-form form'));

		expect(issues.create).toHaveBeenCalledWith(
			'alice',
			'demo',
			'[Bug] ',
			'## Steps\n',
			undefined,
			template.file_name,
		);
	});

	it('sends a writer the labels they see ticked, and none the repository lacks', async () => {
		const container = await chooseTemplate('write');
		expect(element<HTMLInputElement>(container, 'input[value="bug"]').checked).toBe(true);
		await submit(element(container, '.create-form form'));

		expect(issues.create.mock.calls[0].slice(4)).toEqual([['bug'], template.file_name]);
	});

	it('leaves the labels to the template when the list did not load', async () => {
		labels.list.mockRejectedValue(new Error('unavailable'));
		const container = await chooseTemplate('write');
		await submit(element(container, '.create-form form'));

		expect(issues.create.mock.calls[0].slice(4)).toEqual([undefined, template.file_name]);
	});
});
