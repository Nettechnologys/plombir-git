<script lang="ts">
  import { tick, type Snippet } from 'svelte';
  import { createT } from '#lib/i18n';

  /** A long text among other things: its beginning, and a button for the rest.
      One that fits is shown as it is. */
  let { whole = false, describedby, children }: {
    /** Show all of it from the start, and offer nothing. */
    whole?: boolean;
    /** The id of what the text is about, for the name of the button. */
    describedby?: string;
    children: Snippet;
  } = $props();
  const t = createT();
  const id = $props.id();

  const FOLDED_HEIGHT = 320;
  // Folding away less than the button takes would gain nothing.
  const WORTH_FOLDING = 60;

  let box: HTMLDivElement | undefined = $state();
  let content: HTMLDivElement | undefined = $state();
  let height = $state(0);
  let open = $state(false);
  let long = $derived(!whole && height > FOLDED_HEIGHT + WORTH_FOLDING);
  let folded = $derived(long && !open);

  // A picture that loads and a window that narrows make the text longer.
  $effect(() => {
    if (!content) return;
    const measured = content;
    const measure = () => { height = measured.offsetHeight; };
    measure();
    if (typeof ResizeObserver === 'undefined') return;
    const observer = new ResizeObserver(measure);
    observer.observe(measured);
    return () => observer.disconnect();
  });

  // Tab, a search in the page and a link to a heading all bring what they found
  // into view, and it may be in the part that is folded away.
  async function reveal() {
    const above = box?.scrollTop ?? 0;
    if (!folded || above === 0) return;
    open = true;
    await tick();
    // The box no longer scrolls: the page does, and what was found stays put.
    window.scrollBy(0, above);
  }

  async function toggle() {
    open = !open;
    await tick();
    // The button was under the whole text: go back to where it begins.
    if (!open && box && box.getBoundingClientRect().top < 0) box.scrollIntoView();
  }
</script>

<div {id} class="folded-text" class:folded style:--folded-height="{FOLDED_HEIGHT}px" bind:this={box} onscroll={reveal}>
  <div class="content" bind:this={content}>{@render children()}</div>
</div>
{#if long}
  <button type="button" class="btn-link" aria-expanded={open} aria-controls={id} aria-describedby={describedby} onclick={toggle}>
    {open ? t('common.show_less') : t('common.show_all')}
  </button>
{/if}

<style>
  /* The margins of the text are part of its height. */
  .content { display: flow-root; }
  .folded { max-height: var(--folded-height); overflow: hidden; mask-image: linear-gradient(to bottom, black calc(100% - 48px), transparent); }
  .btn-link { margin-top: 8px; padding: 0; border: 0; background: none; color: var(--accent); font-size: 13px; cursor: pointer; }
  .btn-link:hover { text-decoration: underline; }
  @media print {
    .folded { max-height: none; overflow: visible; mask-image: none; }
  }
</style>
