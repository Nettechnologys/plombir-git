import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const base = vi.hoisted(() => ({
	request: vi.fn(),
	qs: vi.fn(() => ''),
}));

vi.mock('./_base.svelte', () => base);

import PipelinesPage from '../../routes/[owner]/[repo]/pipelines/+page.svelte';
import en from '../i18n/translations/en.json';
import zhCN from '../i18n/translations/zh-CN.json';
import { setTestPage } from '../test/app';
import {
	artifacts as routeArtifacts,
	pipelines as routePipelines,
	repos as routeRepos,
	resetTestClient,
} from '../test/client';
import {
	change,
	check,
	click,
	element,
	input,
	renderComponent,
	submit,
	type RenderedComponent,
} from '../test/render';
import { pipelines, type PipelineSummary } from './pipelines';

let rendered: RenderedComponent | undefined;

function pipelineDetail(id: number) {
	return {
		pipeline: {
			id,
			status: 'success',
			commit_sha: 'abcdef0123456789',
			commit_message: `Pipeline ${id}`,
			ref_name: 'main',
			started_at: '2026-08-24T10:00:00Z',
			finished_at: '2026-08-24T10:01:00Z',
		},
		stages: [],
	};
}

beforeEach(() => {
	vi.clearAllMocks();
	resetTestClient();
	// The write controls under test are offered to writers only (card_270a0a77fd79).
	routeRepos.get.mockResolvedValue({ default_branch: 'main', viewer_permission: 'admin' });
	setTestPage('/alice/demo/pipelines', { owner: 'alice', repo: 'demo' });
	routePipelines.list.mockResolvedValue({
		data: [pipelineDetail(7).pipeline],
		pagination: { total_pages: 1 },
	});
	routePipelines.get.mockImplementation(
		(_owner: string, _repo: string, id: number) => Promise.resolve(pipelineDetail(id)),
	);
	routePipelines.trigger.mockResolvedValue({ id: 8 });
	routeRepos.branches.mockResolvedValue([
		{ name: 'release', is_default: false },
		{ name: 'main', is_default: true },
	]);
	routePipelines.workflowDispatchSchema.mockResolvedValue({
		inputs: [
			{
				name: 'deploy',
				type: 'boolean',
				required: true,
				default: null,
				options: [],
				description: 'Deploy after the build',
			},
			{
				name: 'target',
				type: 'choice',
				required: true,
				default: null,
				options: ['staging', 'production'],
				description: '',
			},
			{
				name: 'replicas',
				type: 'number',
				required: false,
				default: '2',
				options: [],
				description: '',
			},
			{
				name: 'environment',
				type: 'string',
				required: false,
				default: null,
				options: [],
				description: '',
			},
		],
		notes: [
			{
				path: '.gitea/workflows/release.yml',
				reason: '.gitea/workflows/release.yml does not run: no source',
			},
		],
	});
	routeArtifacts.list.mockResolvedValue([]);
});

afterEach(async () => {
	await rendered?.destroy();
	rendered = undefined;
});

describe('manual pipeline trigger transport', () => {
	it('loads the selected refs dispatch schema', () => {
		base.qs.mockReturnValue('?ref=refs%2Ftags%2Fv1.2.3');

		pipelines.workflowDispatchSchema('alice', 'demo', 'refs/tags/v1.2.3');

		expect(base.qs).toHaveBeenCalledWith({ ref: 'refs/tags/v1.2.3' });
		expect(base.request).toHaveBeenCalledWith(
			'/repos/alice/demo/pipelines/workflow-dispatch?ref=refs%2Ftags%2Fv1.2.3',
		);
	});

	it('sends the selected ref and user inputs on the canonical wire fields', () => {
		pipelines.trigger('alice', 'demo', 'refs/tags/v1.2.3', {
			deploy: 'true',
			target: 'production',
		});

		expect(base.request).toHaveBeenCalledWith('/repos/alice/demo/pipelines', {
			method: 'POST',
			body: JSON.stringify({
				ref: 'refs/tags/v1.2.3',
				inputs: { deploy: 'true', target: 'production' },
			}),
		});
	});
});

describe('manual pipeline trigger production wiring', () => {
	it('renders branch and schema controls with the committed defaults', async () => {
		rendered = await renderComponent(PipelinesPage);

		expect(routeRepos.branches).toHaveBeenCalledWith('alice', 'demo');
		expect(routePipelines.workflowDispatchSchema).toHaveBeenCalledWith('alice', 'demo', 'main');
		expect(element<HTMLInputElement>(rendered.container, '#pipeline-trigger-ref').value).toBe(
			'main',
		);
		expect(element<HTMLInputElement>(rendered.container, '#pipeline-trigger-input-deploy')).toMatchObject(
			{ type: 'checkbox', checked: false, required: false },
		);
		expect(element<HTMLSelectElement>(rendered.container, '#pipeline-trigger-input-target')).toMatchObject(
			{ value: 'staging', required: true },
		);
		expect(element<HTMLInputElement>(rendered.container, '#pipeline-trigger-input-replicas')).toMatchObject(
			{ type: 'number', value: '2', required: false },
		);
		expect(element<HTMLInputElement>(rendered.container, '#pipeline-trigger-input-environment')).toMatchObject(
			{ type: 'text', value: '', required: false },
		);
		for (const [name, required] of [['deploy', true], ['target', true], ['replicas', false], ['environment', false]] as const) {
			const control = element<HTMLInputElement | HTMLSelectElement>(rendered.container, `#pipeline-trigger-input-${name}`);
			const labels = Array.from(control.labels ?? [], label => label.textContent?.replace(/\s+/g, ' ').trim());
			expect(labels).toEqual([required ? `${name} *` : name]);
		}
		// A supplied boolean false is valid; HTML required would force it to true.
		expect(element<HTMLInputElement>(rendered.container, '#pipeline-trigger-input-deploy').checkValidity()).toBe(true);
		expect(rendered.container.textContent).toContain('Deploy after the build');
		expect(element(rendered.container, '.trigger-note').textContent).toBe(
			'.gitea/workflows/release.yml does not run: no source',
		);
	});

	it('submits the exact ref and rendered input values, then selects the created run', async () => {
		rendered = await renderComponent(PipelinesPage);
		await check(element(rendered.container, '#pipeline-trigger-input-deploy'), true);
		await change(
			element(rendered.container, '#pipeline-trigger-input-target'),
			'production',
		);
		await input(element(rendered.container, '#pipeline-trigger-input-replicas'), '3');
		await input(element(rendered.container, '#pipeline-trigger-input-environment'), 'prod');
		await submit(element(rendered.container, '.pipeline-trigger'));

		expect(routePipelines.trigger).toHaveBeenCalledWith('alice', 'demo', 'main', {
			deploy: 'true',
			target: 'production',
			replicas: '3',
			environment: 'prod',
		});
		expect(routePipelines.get).toHaveBeenCalledWith('alice', 'demo', 8);
		expect(rendered.container.textContent).toContain('#8');
	});

	it.each(['run_pipeline', 'starting', 'run_ref', 'run_ref_placeholder'])(
		'has a real label in both catalogs: pipeline.%s',
		(key) => {
			expect(en.pipeline).toHaveProperty(key);
			expect(zhCN.pipeline).toHaveProperty(key);
		},
	);
});

// card_6024c6294b94: the row label reads fields the server really sends. Typed as
// `PipelineSummary`, so a mock cannot hand the page a field no handler fills —
// which is how `commit_message` stayed green here while every live row said `#id`.
function listedPipeline(id: number, fields: Partial<PipelineSummary>): PipelineSummary {
	return {
		id,
		repo_id: 1,
		commit_sha: 'abcdef0123456789',
		ref_name: 'refs/heads/main',
		status: 'success',
		trigger_type: 'push',
		triggered_by: null,
		run_name: null,
		commit_message: null,
		waits_for: null,
		started_at: null,
		finished_at: null,
		created_at: '2026-08-24T10:00:00Z',
		...fields,
	};
}

describe('pipeline list rows', () => {
	it('names a run by run-name, then its commit subject, then its number', async () => {
		routePipelines.list.mockResolvedValue({
			data: [
				listedPipeline(3, { run_name: 'Deploy staging', commit_message: 'Ship the parser' }),
				listedPipeline(2, { commit_message: 'Ship the parser' }),
				listedPipeline(1, {}),
			],
			pagination: { total_pages: 1 },
		});

		rendered = await renderComponent(PipelinesPage);

		const labels = [...rendered.container.querySelectorAll('.pipeline-msg')].map((row) =>
			row.textContent?.trim(),
		);
		expect(labels).toEqual(['Deploy staging', 'Ship the parser', '#1']);
	});
});

// card_e7e839ab9027: a run that waits for its concurrency group is `pending`
// like one no runner has taken yet; the page says which run it waits for.
describe('a pipeline waiting for its concurrency group', () => {
	it('names the pipeline it waits for, and only while it waits', async () => {
		const open = async (waits_for: number | null) => {
			const pipeline = listedPipeline(8, { status: 'pending', waits_for });
			routePipelines.list.mockResolvedValue({ data: [pipeline], pagination: { total_pages: 1 } });
			routePipelines.get.mockResolvedValue({ pipeline, stages: [] });
			rendered = await renderComponent(PipelinesPage);
			await click(element(rendered.container, '.pipeline-item'));
			await vi.waitFor(() =>
				expect(rendered?.container.querySelector('.detail-info')).not.toBeNull(),
			);
			const line = rendered.container.querySelector('.waits-for')?.textContent ?? null;
			await rendered.destroy();
			rendered = undefined;
			return line;
		};

		expect(await open(7)).toContain('#7');
		expect(await open(null)).toBeNull();
	});

	// card_5938062699b0: a job may have a group of its own.
	it('names on a job the pipeline that job waits for', async () => {
		const pipeline = listedPipeline(8, { status: 'running' });
		const job = (id: number, status: string, waits_for: number | null) => ({
			id, stage_id: 1, name: `job-${id}`, status, waits_for, exit_code: null, gate: null, steps: [],
		});
		const jobs = [job(1, 'pending', 7), job(2, 'pending', null), job(3, 'canceled', 7)];
		routePipelines.list.mockResolvedValue({ data: [pipeline], pagination: { total_pages: 1 } });
		routePipelines.get.mockResolvedValue({
			pipeline,
			stages: [{ stage: { id: 1, name: 'stage-0', status: 'running' }, jobs }],
		});
		rendered = await renderComponent(PipelinesPage);
		await click(element(rendered.container, '.pipeline-item'));
		await vi.waitFor(() =>
			expect(rendered?.container.querySelectorAll('.job-card')).toHaveLength(3),
		);
		const lines = [...rendered.container.querySelectorAll('.job-card')].map(
			(card) => card.querySelector('.job-waits')?.textContent ?? null,
		);
		expect(lines).toEqual([expect.stringContaining('#7'), null, null]);
	});

	// card_1896cfed00da: the author of a workflow writes `environment.url`.
	it('links to where a job deployed to, and to nothing but the web', async () => {
		const pipeline = listedPipeline(8, { status: 'success' });
		const job = (id: number, environment_url: string | null) => ({
			id, stage_id: 1, name: `job-${id}`, status: 'success', environment_name: 'site', environment_url,
			waits_for: null, exit_code: null, gate: null, steps: [],
		});
		const jobs = [job(1, 'https://example.org/a?b=c'), job(2, 'javascript:alert(1)'), job(3, null)];
		routePipelines.list.mockResolvedValue({ data: [pipeline], pagination: { total_pages: 1 } });
		routePipelines.get.mockResolvedValue({
			pipeline,
			stages: [{ stage: { id: 1, name: 'stage-0', status: 'success' }, jobs }],
		});
		rendered = await renderComponent(PipelinesPage);
		await click(element(rendered.container, '.pipeline-item'));
		await vi.waitFor(() =>
			expect(rendered?.container.querySelectorAll('.job-card')).toHaveLength(3),
		);
		const links = [...rendered.container.querySelectorAll('.job-card')].map((card) =>
			card.querySelector('a'),
		);
		expect(links.map((link) => link?.getAttribute('href') ?? null)).toEqual([
			'https://example.org/a?b=c',
			null,
			null,
		]);
		const link = links[0]!;
		expect(link.textContent).toBe('example.org');
		expect(link.target).toBe('_blank');
		expect(link.rel).toBe('noopener noreferrer');

		// Enter on the link follows it; on the card it opens the log of the job.
		const pressed = () => new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true });
		const onLink = pressed();
		link.dispatchEvent(onLink);
		expect(onLink.defaultPrevented).toBe(false);
		const onCard = pressed();
		element(rendered.container, '.job-card').dispatchEvent(onCard);
		expect(onCard.defaultPrevented).toBe(true);
	});
});
