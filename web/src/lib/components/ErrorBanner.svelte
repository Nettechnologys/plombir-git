<!--
  How a page says that something failed. It announces itself: a red box that
  appears where a screen reader is not looking says nothing on its own
  (card_896cba52136d). Pass `message`, or children when there is a button too.
-->
<script lang="ts">
  import type { Snippet } from 'svelte';

  interface Props {
    message?: string | null;
    /** A name for this one, for a page or a test to find it by. */
    class?: string;
    children?: Snippet;
  }

  let { message = '', class: className = '', children }: Props = $props();
</script>

{#if message || children}
  <div class={`error-banner ${className}`.trim()} role="alert">
    {#if children}{@render children()}{:else}{message}{/if}
  </div>
{/if}

<style>
  .error-banner {
    background: var(--error-bg);
    border: 1px solid var(--error-border);
    color: var(--danger-text);
    border-radius: var(--radius);
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px 12px;
    padding: 10px 14px;
    margin-bottom: 16px;
    font-size: 13px;
    overflow-wrap: anywhere;
    /* A refusal may name several things, one to a line. */
    white-space: pre-line;
  }
</style>
