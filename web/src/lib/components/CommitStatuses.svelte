<!--
  What was reported about one commit: the statuses of an external CI, or of
  anything else that may write to the repository. A branch protection rule can
  wait for one by name. Nothing is shown for a commit nobody reported on; a list
  that could not be read says so.
-->
<script lang="ts">
  import { repos } from '#lib/api/client.svelte';
  import { createT, formatTranslationFallback } from '#lib/i18n';
  import { isHttpUrl } from '#lib/utils/url';

  interface Props {
    owner: string;
    repo: string;
    sha: string;
    /** Another value when the page has read its data again: what was reported may have changed. */
    reads?: number;
  }

  interface CommitStatus {
    id: number;
    context: string;
    state: string;
    description?: string | null;
    target_url?: string | null;
  }

  let { owner, repo, sha, reads = 0 }: Props = $props();

  const t = createT();

  let statuses = $state<CommitStatus[]>([]);
  let unavailable = $state(false);
  let generation = 0;
  let shownFor = '';

  $effect(() => {
    void reads;
    const commit = `${owner}/${repo}/${sha}`;
    if (commit !== shownFor) {
      shownFor = commit;
      statuses = [];
      unavailable = false;
    }
    void load(owner, repo, sha, ++generation);
  });

  async function load(expectedOwner: string, expectedRepo: string, expectedSha: string, mine: number) {
    try {
      const listed = await repos.listCommitStatuses(expectedOwner, expectedRepo, expectedSha);
      if (mine !== generation) return;
      statuses = listed ?? [];
      unavailable = false;
    } catch (err) {
      console.warn('Could not load the statuses of the commit:', err);
      if (mine === generation) unavailable = true;
    }
  }

  const stateText = (state: string) => t(`commit.${state}`, undefined, formatTranslationFallback(state));
</script>

{#if unavailable || statuses.length > 0}
  <section class="commit-statuses" aria-label={t('commit.status')}>
    <h3>{t('commit.status')}</h3>
    {#if unavailable}
      <p class="unavailable" role="status">{t('commit.status_unavailable')}</p>
    {:else}
      <ul>
        {#each statuses as status (status.id)}
          <li>
            <span class="state {status.state}">{stateText(status.state)}</span>
            <strong>{status.context}</strong>
            {#if status.description}<span class="description">{status.description}</span>{/if}
            {#if isHttpUrl(status.target_url)}
              <a href={status.target_url} target="_blank" rel="noopener noreferrer">{t('commit.details')}</a>
            {/if}
          </li>
        {/each}
      </ul>
    {/if}
  </section>
{/if}

<style>
  .commit-statuses {
    margin: 16px 0;
    padding: 12px 16px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
  }
  h3 { margin: 0 0 8px; font-size: 14px; }
  ul { margin: 0; padding: 0; list-style: none; }
  li {
    display: flex;
    flex-wrap: wrap;
    gap: 4px 8px;
    padding: 4px 0;
    font-size: 13px;
    overflow-wrap: anywhere;
  }
  .state { color: var(--text-secondary); }
  .state.failure{ color: var(--red); }
  .state.pending { color: var(--yellow); }
  .description, .unavailable { color: var(--text-secondary); }
  .unavailable { margin: 0; font-size: 13px; }
</style>
