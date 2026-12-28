<!--
  The reactions to one comment (card_17593f7f902c). They come with the comment,
  so nothing is asked for here. Whoever may comment gives one from the menu or
  by joining in, and takes back their own; anybody else reads them.
-->
<script lang="ts">
  import { tick } from 'svelte';
  import { SvelteSet } from 'svelte/reactivity';
  import Dropdown from '#lib/components/Dropdown.svelte';
  import ErrorBanner from '#lib/components/ErrorBanner.svelte';
  import {
    ApiError,
    REACTIONS,
    reactions,
    withReaction,
    withoutReaction,
    type ReactionContent,
    type ReactionSummary,
    type ReactionTarget,
  } from '#lib/api/client.svelte';
  import { createT } from '#lib/i18n';

  interface Props {
    owner: string;
    repo: string;
    target: ReactionTarget;
    commentId: number;
    given: ReactionSummary[];
    /** Who reacts here; nobody, for a reader who is not signed in. */
    viewer: string | null;
    /**
     * Called before a change is sent; what it returns is called when that is
     * over, with what the change makes of the reactions there are by then, or
     * with nothing after a refusal.
     */
    change: () => (update?: (now: { reactions?: ReactionSummary[] }) => { reactions: ReactionSummary[] }) => void;
  }

  let { owner, repo, target, commentId, given, viewer, change }: Props = $props();

  const t = createT();

  let names = $derived<Record<ReactionContent, string>>({
    '+1': t('reactions.thumbs_up'),
    '-1': t('reactions.thumbs_down'),
    laugh: t('reactions.laugh'),
    hooray: t('reactions.hooray'),
    confused: t('reactions.confused'),
    heart: t('reactions.heart'),
    rocket: t('reactions.rocket'),
    eyes: t('reactions.eyes'),
  });
  const contents = Object.keys(REACTIONS) as ReactionContent[];

  let bar = $state<HTMLDivElement>();
  let error = $state('');
  // The ones that are being given or taken back. A control in use is not
  // disabled, or it would lose the focus; the next click on it does nothing.
  const underWay = new SvelteSet<ReactionContent>();

  const ownOf = (content: ReactionContent) =>
    given.find((summary) => summary.content === content)?.viewer_reaction_id ?? null;

  function people(summary: ReactionSummary): string {
    const named = summary.users.join(', ');
    const others = summary.count - summary.users.length;
    return others > 0 ? t('reactions.and_others', { names: named, count: others }) : named;
  }

  const label = (summary: ReactionSummary) =>
    t('reactions.given', { reaction: names[summary.content], count: summary.count, names: people(summary) });

  async function toggle(content: ReactionContent) {
    if (!viewer || underWay.has(content)) return;
    const who = viewer;
    const own = ownOf(content);
    const focused = document.activeElement;
    const changed = change();
    underWay.add(content);
    error = '';
    try {
      if (own === null) {
        const reaction = await reactions.add(owner, repo, target, commentId, content);
        changed((now) => ({ reactions: withReaction(now.reactions ?? [], reaction, who) }));
      } else {
        await reactions.remove(owner, repo, target, commentId, own).catch((refusal: unknown) => {
          // Taken back elsewhere already.
          if (!(refusal instanceof ApiError && refusal.status === 404)) throw refusal;
        });
        changed((now) => ({ reactions: withoutReaction(now.reactions ?? [], own, who) }));
      }
    } catch (e: any) {
      error = e?.message || t('reactions.failed');
      changed();
    } finally {
      underWay.delete(content);
    }
    await tick();
    // The last one of a kind takes its button along, and with it the focus.
    if (focused && !focused.isConnected && document.activeElement === document.body) toTrigger();
  }

  function toTrigger() {
    bar?.querySelector<HTMLElement>('.add-reaction')?.focus({ preventScroll: true });
  }

  function choose(content: ReactionContent, close: () => void) {
    close();
    toTrigger();
    void toggle(content);
  }
</script>

{#if viewer || given.length > 0}
  <div class="reaction-bar" bind:this={bar}>
    <div class="reactions" role="group" aria-label={t('reactions.title')}>
      {#each given as summary (summary.content)}
        {#if viewer}
          <button
            type="button"
            class="reaction"
            data-reaction={summary.content}
            aria-pressed={summary.viewer_reaction_id !== null}
            aria-label={label(summary)}
            title={people(summary)}
            onclick={() => toggle(summary.content)}
          >
            <span aria-hidden="true">{REACTIONS[summary.content] ?? summary.content}</span>
            <span aria-hidden="true">{summary.count}</span>
          </button>
        {:else}
          <span class="reaction" data-reaction={summary.content} role="img" aria-label={label(summary)} title={people(summary)}>
            <span aria-hidden="true">{REACTIONS[summary.content] ?? summary.content}</span>
            <span aria-hidden="true">{summary.count}</span>
          </span>
        {/if}
      {/each}
      {#if viewer}
        <Dropdown ariaLabel={t('reactions.add')} triggerClass="reaction add-reaction" placement="left" fitViewport>
          {#snippet trigger()}
            <svg viewBox="0 0 16 16" width="16" height="16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" aria-hidden="true">
              <path d="M9.2 2.1A6 6 0 1 0 13.9 6.8M5.3 9.3a3 3 0 0 0 5.2 0M6 6.2v.3M9.8 6.2v.3M13 1v4M11 3h4" />
            </svg>
          {/snippet}
          {#snippet menu(close)}
            {#each contents as content (content)}
              <button
                type="button"
                role="menuitemcheckbox"
                aria-checked={ownOf(content) !== null}
                class:active={ownOf(content) !== null}
                data-choice={content}
                onclick={() => choose(content, close)}
              >
                <span class="choice-emoji" aria-hidden="true">{REACTIONS[content]}</span>
                {names[content]}
              </button>
            {/each}
          {/snippet}
        </Dropdown>
      {/if}
    </div>
    {#if error}<ErrorBanner message={error} />{/if}
  </div>
{/if}

<style>
  .reaction-bar { margin-top: 8px; white-space: normal; }
  .reactions { display: flex; flex-wrap: wrap; align-items: center; gap: 6px; }
  .reactions .reaction,
  .reactions :global(.dropdown-trigger.reaction) {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    min-height: 28px;
    padding: 2px 10px;
    border: 1px solid var(--border);
    border-radius: 14px;
    background: var(--bg-secondary);
    color: var(--text-secondary);
    font: inherit;
    font-size: 13px;
    line-height: 1.4;
  }
  button.reaction { cursor: pointer; }
  button.reaction:hover,
  .reactions :global(.dropdown-trigger.reaction:hover) { background: var(--bg-hover); color: var(--text-primary); }
  .reaction[aria-pressed='true'] { border-color: var(--accent); color: var(--accent); font-weight: 600; }
  .choice-emoji { display: inline-block; width: 1.6em; }
</style>
