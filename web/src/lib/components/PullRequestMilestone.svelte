<!--
  The milestone a pull request is planned for (card_23c0e793c5fa): its name for
  every reader, and a choice for those who may write to the repository. The
  page makes the change, with every other one of the pull request.
-->
<script lang="ts">
  import { milestones, type Milestone } from '#lib/api/client.svelte';
  import { createT, formatTranslationFallback } from '#lib/i18n';

  interface Props {
    owner: string;
    repo: string;
    milestoneId: number | null;
    canWrite: boolean;
    disabled: boolean;
    /** Another value when the page has read its data again. */
    reads?: number;
    /** Settles once the change was made or refused; the page says which. */
    choose: (milestoneId: number | null) => Promise<void>;
  }

  let { owner, repo, milestoneId, canWrite, disabled, reads = 0, choose }: Props = $props();

  const t = createT();

  let list = $state<Milestone[]>([]);
  let failed = $state(false);
  let generation = 0;
  let shownFor = '';

  let current = $derived(list.find((milestone) => milestone.id === milestoneId));
  let wanted = $derived(canWrite || milestoneId !== null);

  $effect(() => {
    void reads;
    const mine = ++generation;
    if (shownFor !== `${owner}/${repo}`) {
      shownFor = `${owner}/${repo}`;
      list = [];
    }
    failed = false;
    if (wanted) void load(owner, repo, mine);
  });

  async function load(expectedOwner: string, expectedRepo: string, mine: number) {
    try {
      const read = await milestones.list(expectedOwner, expectedRepo);
      if (mine === generation) list = read ?? [];
    } catch {
      if (mine === generation) failed = true;
    }
  }

  async function picked(event: Event & { currentTarget: HTMLSelectElement }) {
    const select = event.currentTarget;
    await choose(select.value ? Number(select.value) : null);
    // A choice that was refused is not what the pull request has.
    select.value = String(milestoneId ?? '');
  }

  function named(milestone: Milestone) {
    return `${milestone.title} · ${t(`milestones.${milestone.state}`, undefined, formatTranslationFallback(milestone.state))}`;
  }
</script>

<section class="pr-milestone">
  <h3 id="pr-milestone-title">{t('issues.milestone')}</h3>
  {#if canWrite}
    <select aria-labelledby="pr-milestone-title" value={String(milestoneId ?? '')} onchange={picked} {disabled}>
      <option value="">{t('issues.no_milestone')}</option>
      {#if milestoneId !== null && !current}
        <option value={String(milestoneId)}>#{milestoneId}</option>
      {/if}
      {#each list as milestone (milestone.id)}
        <option value={String(milestone.id)}>{named(milestone)}</option>
      {/each}
    </select>
  {:else}
    <p>{current ? named(current) : milestoneId === null ? t('issues.no_milestone') : `#${milestoneId}`}</p>
  {/if}
  {#if failed}
    <p class="milestone-error" role="alert">{t('pulls.milestones_unavailable')}</p>
  {/if}
</section>

<style>
  .pr-milestone {
    margin-bottom: 16px;
    padding: 16px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
  }
  h3 { margin: 0 0 8px; font-size: 14px; }
  p { margin: 0; overflow-wrap: anywhere; }
  select {
    max-width: 100%;
    border: 1px solid var(--control-border);
    border-radius: var(--radius);
    background: var(--bg-primary);
    color: var(--text-primary);
    padding: 6px 8px;
  }
  .milestone-error { margin-top: 8px; font-size: 12px; color: var(--red); }
</style>
