/** Something that goes on working after the person who set it up is removed. */
export interface LeftItem {
  kind: 'deploy_key' | 'webhook' | 'push_mirror' | 'pull_mirror' | 'bot' | 'collaborator';
  id: number;
  /** `owner/name`; `null` for what belongs to the organization itself. */
  repository: string | null;
  /** A title, an account, or only the origin of an address. */
  name: string;
  access: string;
}

export interface LeftAccess {
  /** What a removal can take along. */
  left: LeftItem[];
  /** What is there without a recorded author; a removal leaves it alone. */
  unattributed: LeftItem[];
}

/** What a change that takes access away answers when an agent run goes on. */
export interface RunsStopping {
  /** `202`: a run that rested on the access ends within a minute, not now. */
  agent_runs_stopping?: boolean;
}
