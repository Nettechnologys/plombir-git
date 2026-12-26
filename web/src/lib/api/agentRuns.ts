import { request } from './_base.svelte';

/** Where an agent run is (ADR-0001 D10). */
export type AgentRunStatus = 'queued' | 'running' | 'succeeded' | 'failed' | 'timed_out' | 'cancelled';

/** One agent run, as an issue page or the bot's owner reads it. */
export interface AgentRun {
  id: number;
  /** The bot's username. */
  bot: string | null;
  /** `owner/name` of the run's repository. */
  repository: string | null;
  status: AgentRunStatus;
  /** Whether the run is still under way. */
  active: boolean;
  /** 1 for the run of an issue, then one more per review iteration. */
  iteration: number;
  issue_number: number | null;
  /** The pull request the run opened, or the one an iteration works on. */
  pull_request_number: number | null;
  /** The pipeline whose page streams the run's log. */
  pipeline_id: number | null;
  failure_reason: string | null;
  triggered_by: string | null;
  created_at: string;
  finished_at: string | null;
  duration_secs: number;
  /** Whether the reader may cancel it now — the server's answer. */
  can_cancel: boolean;
}

const repoPath = (owner: string, repo: string) =>
  `/repos/${encodeURIComponent(owner)}/${encodeURIComponent(repo)}`;

export const agentRuns = {
  forIssue: (owner: string, repo: string, number: number) =>
    request<AgentRun[]>(`${repoPath(owner, repo)}/issues/${number}/agent-runs`),
  cancel: (owner: string, repo: string, id: number) =>
    request<{ cancelled: boolean }>(`${repoPath(owner, repo)}/agent-runs/${id}/cancel`, { method: 'POST' }),
  /** The bot owner's cancel: works in a repository they cannot read. */
  cancelForBot: (bot: string, id: number) =>
    request<{ cancelled: boolean }>(`/users/bots/${encodeURIComponent(bot)}/agent-runs/${id}/cancel`, { method: 'POST' }),
  forBot: (bot: string) => request<AgentRun[]>(`/users/bots/${encodeURIComponent(bot)}/agent-runs`),
};

/** The page of a run's pipeline, where its log streams while it runs. */
export function agentRunLogHref(repository: string, pipelineId: number): string {
  return `/${repository}/pipelines?pipeline=${pipelineId}`;
}

/** A run's length, as a person reads it: `42s`, `3m 05s`, `1h 02m`. */
export function formatRunDuration(seconds: number): string {
  const s = Math.max(0, Math.floor(seconds));
  if (s < 60) return `${s}s`;
  const minutes = Math.floor(s / 60);
  if (minutes < 60) return `${minutes}m ${String(s % 60).padStart(2, '0')}s`;
  return `${Math.floor(minutes / 60)}h ${String(minutes % 60).padStart(2, '0')}m`;
}
