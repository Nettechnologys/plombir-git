import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import MilestonesPage from '../../routes/[owner]/[repo]/milestones/+page.svelte';
import {
  buildMilestoneCreatePayload,
  buildMilestoneUpdatePayload,
  dueDateForInput,
  type MilestoneFormState,
} from './milestoneForm';
import { setTestPage } from '../test/app';
import { milestones, resetTestClient, repos as viewerRepos } from '../test/client';
import { button, click, element, input, renderComponent, submit, type RenderedComponent } from '../test/render';

let rendered: RenderedComponent | undefined;

const milestone = {
	id: 7,
	title: 'v1.0',
	description: 'First stable release',
	due_date: '2030-01-01T00:00:00Z',
	state: 'open',
};

beforeEach(() => {
	resetTestClient();
	// The write controls follow `viewer_permission` (card_3625a7b89abb).
	viewerRepos.get.mockResolvedValue({ viewer_permission: 'write' });
	setTestPage('/alice/demo/milestones', { owner: 'alice', repo: 'demo' });
	milestones.list.mockResolvedValue([milestone]);
	milestones.get.mockResolvedValue(milestone);
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
});

function formState(overrides: Partial<MilestoneFormState> = {}): MilestoneFormState {
  return {
    title: 'v1.0',
    description: 'First stable release',
    dueDate: '2030-01-01',
    state: 'open',
    ...overrides,
  };
}

function wire(payload: unknown): Record<string, unknown> {
  return JSON.parse(JSON.stringify(payload));
}

describe('milestone form payloads', () => {
  it('sends blank update fields as explicit nulls so both stored values clear', () => {
    const body = wire(buildMilestoneUpdatePayload(formState({ description: ' ', dueDate: '' })));

    expect(body).toHaveProperty('description', null);
    expect(body).toHaveProperty('due_date', null);
  });

  it('keeps create payloads compact and converts dates to RFC 3339', () => {
    expect(wire(buildMilestoneCreatePayload(formState({ description: ' ', dueDate: '' })))).toEqual({
      title: 'v1.0',
      state: 'open',
    });
    expect(buildMilestoneCreatePayload(formState()).due_date).toBe('2030-01-01T00:00:00Z');
    expect(dueDateForInput('2030-01-01T00:00:00Z')).toBe('2030-01-01');
  });

	it('shows the description as Markdown, and nothing in it that runs', async () => {
		milestones.list.mockResolvedValue([
			{ ...milestone, description: '- [x] price\n- [ ] stock\n\n<b onclick="alert(1)">bold</b> [x](javascript:alert(1))' },
		]);
		rendered = await renderComponent(MilestonesPage);
		const description = element(rendered.container, '.milestone .markdown-body');
		const boxes = Array.from(description.querySelectorAll('input'));
		expect(boxes.map((box) => [box.type, box.disabled, box.checked])).toEqual([
			['checkbox', true, true],
			['checkbox', true, false],
		]);
		expect(description.querySelector('[onclick], [href]')).toBeNull();
		expect(description.textContent).toContain('bold');
	});

	it('submits explicit clears from the rendered milestone editor', async () => {
		rendered = await renderComponent(MilestonesPage);
		await click(button(rendered.container, 'Edit'));
		await input(element(rendered.container, '.editor textarea'), '   ');
		await input(element(rendered.container, '.editor input[type="date"]'), '');
		await submit(element(rendered.container, '.editor form'));

		expect(milestones.update).toHaveBeenCalledWith('alice', 'demo', 7, {
			title: 'v1.0',
			description: null,
			due_date: null,
			state: 'open',
		});
	});
});
