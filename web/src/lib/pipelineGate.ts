// When a job that waits for a person can be answered (W14B-N1).
//
// Such a job is `manual` or `waiting_approval` from the moment its pipeline is
// created, while the server lets it go only once the pipeline has stopped at
// it, and only at the word of somebody who may give it. The server says so in
// the job's `gate`, by the rule it judges the request by. What is worked out
// here is only the name of what the job waits for until then.

import type { JobGate, JobGateReason } from './api/pipelines';

export type GateJob = { name: string; display_name?: string | null; status: string; gate?: JobGate | null };
export type GateStage = { name: string; status: string; jobs?: GateJob[] };
export type GatePipeline = { status: string; waits_for?: number | null; stages?: GateStage[] };

type WaitsFor = 'stage' | 'jobs' | 'approval' | 'pipeline' | 'turn' | Exclude<JobGateReason, 'not_reached'>;
export type PersonGate = { ready: true } | { ready: false; waitsFor: WaitsFor; name: string };

const NEEDS_PERSON = new Set(['manual', 'waiting_approval']);
const OVER = new Set(['success', 'failed', 'failure', 'error', 'canceled', 'cancelled', 'skipped']);

const named = (jobs: GateJob[]) => jobs.map((job) => job.display_name ?? job.name).join(', ');

/** What `job` waits for, or `null` for a job that waits for nobody any more. */
export function personGate(pipeline: GatePipeline, stage: GateStage, job: GateJob): PersonGate | null {
	// The page marks a pipeline canceled before it has read it again.
	if (!job.gate || OVER.has(pipeline.status)) return null;
	if (job.gate.allowed) return { ready: true };
	const waits = (waitsFor: WaitsFor, name = ''): PersonGate => ({ ready: false, waitsFor, name });
	if (job.gate.reason && job.gate.reason !== 'not_reached') return waits(job.gate.reason);

	const stages = pipeline.stages ?? [];
	const ahead = stages.slice(0, stages.indexOf(stage)).find((other) => !OVER.has(other.status));
	if (ahead) return waits('stage', ahead.name);

	const others = (stage.jobs ?? []).filter((other) => other !== job && !OVER.has(other.status));
	const running = others.filter((other) => !NEEDS_PERSON.has(other.status));
	if (running.length > 0) return waits('jobs', named(running));
	// An approval in the stage is asked for before its manual jobs are offered.
	const approvals = others.filter((other) => other.status === 'waiting_approval');
	if (job.status === 'manual' && approvals.length > 0) return waits('approval', named(approvals));
	if (pipeline.waits_for) return waits('pipeline', String(pipeline.waits_for));
	return waits('turn');
}
