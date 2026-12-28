import { request, qs, type PaginatedResponse } from './_base.svelte';
import { repoPath } from './repoPath';

export interface TriggerPipelineResponse {
  id: number;
  status: string;
  commit_sha: string;
  ref_name: string;
}

export type WorkflowDispatchInputType = 'boolean' | 'choice' | 'number' | 'environment' | 'string';

export interface WorkflowDispatchInput {
  name: string;
  description: string | null;
  required: boolean;
  type: WorkflowDispatchInputType;
  default: string | null;
  options: string[];
}

export interface WorkflowDispatchWorkflow {
  path: string;
  name: string;
  inputs: WorkflowDispatchInput[];
}

export interface WorkflowDispatchSchemaResponse {
  ref_name: string;
  commit_sha: string;
  inputs: WorkflowDispatchInput[];
  workflows: WorkflowDispatchWorkflow[];
  /** The workflow files that name an event this server never emits. */
  notes: WorkflowNote[];
}

/** Why a workflow file does not run for all the events it names. */
export interface WorkflowNote {
  path: string;
  reason: string;
}

/** One pipeline as `GET /pipelines` and `GET /pipelines/{id}` send it (`PipelineResponse`). */
export interface PipelineSummary {
  id: number;
  repo_id: number;
  commit_sha: string;
  ref_name: string;
  status: string;
  trigger_type: string;
  triggered_by: number | null;
  /** The workflow's `run-name:`, rendered for this run. */
  run_name: string | null;
  /** First line of the commit's message; `null` once the repository no longer holds it. */
  commit_message: string | null;
  /** The pipeline of the same concurrency group this one waits for. */
  waits_for: number | null;
  started_at: string | null;
  finished_at: string | null;
  created_at: string;
  html_url?: string;
}

/** Why the caller may not let a job go on (`JobGateResponse.reason`). */
export type JobGateReason =
  | 'not_reached'
  | 'group_over'
  | 'sign_in'
  | 'no_write_access'
  | 'not_an_approver'
  | 'needs_person'
  | 'already_approved'
  | 'held_code'
  | 'no_environment';

/** The person a job of `GET /pipelines/{id}` waits for, and whether the caller is one. */
export interface JobGate {
  action: 'play' | 'approve';
  allowed: boolean;
  reason: JobGateReason | null;
}

export const pipelines = {
  list: (owner: string, repo: string, page?: number, perPage?: number) =>
    request<PaginatedResponse<PipelineSummary>>(`${repoPath(owner, repo)}/pipelines${qs({ page, per_page: perPage })}`),
  get: (owner: string, repo: string, id: number) =>
    request<any>(`${repoPath(owner, repo)}/pipelines/${id}`),
  workflowDispatchSchema: (owner: string, repo: string, ref?: string) =>
    request<WorkflowDispatchSchemaResponse>(
      `${repoPath(owner, repo)}/pipelines/workflow-dispatch${qs({ ref })}`,
    ),
  trigger: (owner: string, repo: string, ref?: string, inputs: Record<string, string> = {}) =>
    request<TriggerPipelineResponse>(`${repoPath(owner, repo)}/pipelines`, {
      method: 'POST',
      body: JSON.stringify({ ref, inputs }),
    }),
  retry: (owner: string, repo: string, id: number) =>
    request<any>(`${repoPath(owner, repo)}/pipelines/${id}/retry`, { method: 'POST' }),
  cancel: (owner: string, repo: string, id: number) =>
    request<any>(`${repoPath(owner, repo)}/pipelines/${id}/cancel`, { method: 'POST' }),
  job: (owner: string, repo: string, pipelineId: number, jobId: number) =>
    request<any>(`${repoPath(owner, repo)}/pipelines/${pipelineId}/jobs/${jobId}`),
  jobLog: (owner: string, repo: string, pipelineId: number, jobId: number, offset = 0, limit = 262144) =>
    request<{ content: string; offset: number; next_offset: number; total_length: number; log_removed_at?: string }>(
      `${repoPath(owner, repo)}/pipelines/${pipelineId}/jobs/${jobId}/log${qs({ offset, limit })}`,
    ),
  jobStepLog: (owner: string, repo: string, pipelineId: number, jobId: number, number: number) =>
    request<{ number: number; status: string; content: string; log_removed_at?: string }>(
      `${repoPath(owner, repo)}/pipelines/${pipelineId}/jobs/${jobId}/steps/${number}/log`,
    ),
  play: (owner: string, repo: string, pipelineId: number, jobId: number) =>
    request<any>(`${repoPath(owner, repo)}/pipelines/${pipelineId}/jobs/${jobId}/play`, { method: 'POST' }),
  approve: (owner: string, repo: string, pipelineId: number, jobId: number) =>
    request<any>(`${repoPath(owner, repo)}/pipelines/${pipelineId}/jobs/${jobId}/approve`, { method: 'POST' }),
};
