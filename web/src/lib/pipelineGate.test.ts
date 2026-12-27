import { describe, expect, it } from 'vitest';

import type { JobGate, JobGateReason } from './api/pipelines';
import { personGate, type GateJob, type GateStage } from './pipelineGate';

// W14B-N1: a job that waits for a person has its status from the start, long
// before the pipeline gets to its stage, and the server answers 409 until then.
// It says so in the job's `gate`; the page finds the name of what is waited for.

const ACTIONS: Record<string, JobGate['action']> = { manual: 'play', waiting_approval: 'approve' };
const job = (name: string, status: string, reason: JobGateReason | null = 'not_reached'): GateJob => ({
	name,
	status,
	gate: ACTIONS[status] ? { action: ACTIONS[status], allowed: reason === null, reason } : null,
});
const stage = (name: string, status: string, ...jobs: GateJob[]): GateStage => ({ name, status, jobs });
const gate = (status: string, stages: GateStage[], of: GateJob, waits_for: number | null = null) =>
	personGate({ status, waits_for, stages }, stages.find((one) => one.jobs?.includes(of))!, of);

describe('what a job waiting for a person waits for', () => {
	it.each(['manual', 'waiting_approval'])('is that person once the pipeline has stopped at it (%s)', (status) => {
		const ship = job('ship', status, null);
		expect(gate(status, [stage('build', 'success', job('compile', 'success')), stage('deploy', status, ship)], ship))
			.toEqual({ ready: true });
	});

	it.each([
		'group_over', 'sign_in', 'no_write_access', 'not_an_approver', 'already_approved', 'held_code', 'no_environment',
	] as const)('is what the server says stands in the reader’s way (%s)', (reason) => {
		const ship = job('ship', 'waiting_approval', reason);
		expect(gate('waiting_approval', [stage('deploy', 'waiting_approval', ship)], ship))
			.toEqual({ ready: false, waitsFor: reason, name: '' });
	});

	it('is the first unfinished stage ahead of it', () => {
		const ship = job('ship', 'manual');
		const stages = [
			stage('lint', 'success', job('fmt', 'success')),
			stage('build', 'running', job('compile', 'running')),
			stage('test', 'pending', job('unit', 'pending')),
			stage('deploy', 'pending', ship),
		];
		expect(gate('running', stages, ship)).toEqual({ ready: false, waitsFor: 'stage', name: 'build' });
	});

	it('is the stage ahead even while the pipeline stands at a person there', () => {
		const ship = job('ship', 'manual');
		const stages = [stage('staging', 'manual', job('try', 'manual')), stage('production', 'pending', ship)];
		expect(gate('manual', stages, ship)).toEqual({ ready: false, waitsFor: 'stage', name: 'staging' });
	});

	it('is the other jobs of its own stage', () => {
		const ship = job('ship', 'manual');
		const stages = [stage('deploy', 'running', job('migrate', 'running'), job('done', 'success'), job('warm', 'pending'), ship)];
		expect(gate('running', stages, ship)).toEqual({ ready: false, waitsFor: 'jobs', name: 'migrate, warm' });
	});

	it('is the approval of another job of its stage', () => {
		const smoke = job('smoke', 'manual');
		const stages = [stage('deploy', 'waiting_approval', job('ship', 'waiting_approval'), smoke)];
		expect(gate('waiting_approval', stages, smoke)).toEqual({ ready: false, waitsFor: 'approval', name: 'ship' });
	});

	it('is the pipeline ahead in the same concurrency group', () => {
		const ship = job('ship', 'manual');
		expect(gate('pending', [stage('deploy', 'pending', ship)], ship, 12))
			.toEqual({ ready: false, waitsFor: 'pipeline', name: '12' });
	});

	it('is its turn when nothing else is left to name', () => {
		const ship = job('ship', 'manual');
		expect(gate('pending', [stage('deploy', 'pending', ship)], ship)).toEqual({ ready: false, waitsFor: 'turn', name: '' });
	});

	it('is nothing in a pipeline that is over, and for a job that waits for no person', () => {
		const ship = job('ship', 'manual');
		expect(gate('canceled', [stage('deploy', 'canceled', ship)], ship)).toBeNull();
		const compile = job('compile', 'running');
		expect(gate('running', [stage('build', 'running', compile)], compile)).toBeNull();
	});
});
