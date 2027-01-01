<script lang="ts">
  import { page } from '$app/state';
  import AttachmentPanel from '#lib/components/AttachmentPanel.svelte';
</script>

<AttachmentPanel owner={page.params.owner!} repo={page.params.repo!} target="issues" targetId={Number(page.params.number)} canWrite />
