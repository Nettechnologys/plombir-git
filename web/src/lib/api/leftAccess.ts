/** Something that goes on working after the person who set it up loses their access. */
export interface LeftItem {
  kind: 'deploy_key' | 'webhook' | 'push_mirror' | 'pull_mirror' | 'bot' | 'collaborator';
  id: number;
  /** `owner/name`; `null` for what belongs to the organization itself. */
  repository: string | null;
  /** A title, an account, or only the origin of an address. */
  name: string;
  access: string;
  /** Whether the change can take it along; the rest is taken away where it comes from. */
  revocable: boolean;
  /** Whose it is, where a change reaches several people. */
  left_by?: string;
}

export interface LeftAccess {
  /** What goes on working. */
  left: LeftItem[];
  /** What is there without a recorded author; the change leaves it alone. */
  unattributed: LeftItem[];
}

/** What a change that takes access away answers when an agent run goes on. */
export interface RunsStopping {
  /** `202`: a run that rested on the access ends within a minute, not now. */
  agent_runs_stopping?: boolean;
}
