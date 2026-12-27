<script lang="ts">
  import { renderMarkdown } from '#lib/utils/markdown';

  /** A text somebody wrote, as Markdown among the other things of a page. */
  let { text }: { text: string } = $props();
</script>

<div class="markdown-body">{@html renderMarkdown(text)}</div>

<style>
  .markdown-body { overflow-wrap: anywhere; line-height: 1.6; }
  .markdown-body :global(:is(h1, h2, h3, h4, h5, h6)) { margin: 16px 0 8px; font-size: 1em; font-weight: 600; color: var(--text-primary); }
  .markdown-body :global(h1) { font-size: 1.3em; }
  .markdown-body :global(h2) { font-size: 1.15em; }
  .markdown-body :global(p) { margin: 0 0 12px; }
  .markdown-body :global(:is(ul, ol)) { padding-left: 24px; margin: 8px 0 12px; }
  .markdown-body :global(li > :is(ul, ol)) { margin: 0; }
  .markdown-body :global(pre) { overflow-x: auto; background: var(--bg-tertiary); border: 1px solid var(--border); border-radius: var(--radius); padding: 12px; margin: 0 0 12px; }
  .markdown-body :global(code) { font-family: var(--font-mono); font-size: 12px; }
  .markdown-body > :global(:first-child) { margin-top: 0; }
  .markdown-body > :global(:last-child) { margin-bottom: 0; }
</style>
