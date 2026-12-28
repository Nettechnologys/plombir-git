import { request } from './_base.svelte';
import { repoPath } from './repoPath';
export interface CiRetentionPolicy {
  artifact_retention_days: number;
  cache_retention_days: number;
  /** `null`: the setting of the server, `default_log_retention_days`, holds. */
  log_retention_days: number | null;
  /** `null`: the server keeps logs for good. */
  default_log_retention_days: number | null;
}
export type CiRetentionChange = Omit<CiRetentionPolicy, 'default_log_retention_days'>;
export interface CiCleanupResult { artifacts_deleted: number; caches_deleted: number; logs_deleted: number; failures: number; }
export const ciRetention = {
  get: (owner: string, repo: string) => request<CiRetentionPolicy>(`${repoPath(owner, repo)}/actions/retention`),
  update: (owner: string, repo: string, policy: CiRetentionChange) => request<CiRetentionPolicy>(`${repoPath(owner, repo)}/actions/retention`, { method: 'PUT', body: JSON.stringify(policy) }),
  cleanup: (owner: string, repo: string) => request<CiCleanupResult>(`${repoPath(owner, repo)}/actions/retention/expired`, { method: 'DELETE' }),
};
