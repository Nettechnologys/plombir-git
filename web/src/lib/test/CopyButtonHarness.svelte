<script lang="ts">
  import CopyButton from '$lib/components/CopyButton.svelte';
  let value = $state('alice/demo');
  let rowClicks = $state(0);
</script>

<!-- svelte-ignore a11y_click_events_have_key_events -->
<!-- svelte-ignore a11y_no_static_element_interactions -->
<div class="row" onclick={() => (rowClicks += 1)}>
  <a href="/alice/demo">demo</a>
  <CopyButton {value} label="Copy repository name" />
</div>
<button type="button" class="replace" onclick={() => (value = 'alice/other')}>Replace value</button>
<output>{rowClicks}</output>
