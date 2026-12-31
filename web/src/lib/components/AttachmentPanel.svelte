<script lang="ts">
  import { attachments, type Attachment, type AttachmentTarget } from '#lib/api/client.svelte';
  import ConfirmModal from '#lib/components/ConfirmModal.svelte';
  import ErrorBanner from '#lib/components/ErrorBanner.svelte';
  import { createConfirmer } from '#lib/confirm.svelte';
  import { createT } from '#lib/i18n';

  // Uploading and deleting are `RepoWrite` on the server; a reader sees the
  // files and nothing to do with them (card_270a0a77fd79).
  //
  // A comment comes with its files, so its panel is given them as `attached` and
  // asks for nothing; the panel of an issue or a pull request reads its own.
  // `change` is called before a given list is changed on the server, and what it
  // returns when that is over: with what the change makes of the list there is by
  // then, or with nothing after a refusal.
  let { owner, repo, target, targetId, canWrite = false, attached, change }: {
    owner: string;
    repo: string;
    target: AttachmentTarget;
    targetId: number;
    canWrite?: boolean;
    attached?: Attachment[];
    change?: () => (update?: (now: { attachments?: Attachment[] }) => { attachments: Attachment[] }) => void;
  } = $props();

  const t = createT();
  const confirmer = createConfirmer();
  let loaded = $state<Attachment[]>([]);
  let items = $derived(attached ?? loaded);
  let uploading = $state(false);
  let deletingId = $state<number | null>(null);
  let error = $state('');

  // What the panel shows, and a number for this showing of it: an answer about
  // anything it showed before is not put here.
  type Place = Readonly<{ owner: string; repo: string; target: AttachmentTarget; targetId: number; visit: number }>;
  let visit = 0;
  let reads = 0;
  let reading = false;
  let readsItsOwn = $derived(!attached);

  function here(): Place {
    return { owner, repo, target, targetId, visit };
  }

  $effect(() => {
    visit += 1;
    const place = here();
    loaded = [];
    uploading = false;
    deletingId = null;
    error = '';
    reading = false;
    if (readsItsOwn) void load(place);
  });

  async function load(place: Place) {
    const read = ++reads;
    const isNewest = () => place.visit === visit && read === reads;
    reading = true;
    try {
      const list = await attachments.list(place.owner, place.repo, place.target, place.targetId);
      if (isNewest()) loaded = list;
    } catch (e: any) {
      if (isNewest()) error = e.message;
    } finally {
      if (isNewest()) reading = false;
    }
  }

  function show(
    place: Place,
    update: (now: Attachment[]) => Attachment[],
    changed?: ReturnType<NonNullable<typeof change>>,
  ) {
    if (changed) changed((now) => ({ attachments: update(now.attachments ?? []) }));
    else if (place.visit === visit) {
      loaded = update(loaded);
      // The read under way may have been answered before this change.
      if (reading) void load(place);
    }
  }

  async function upload(event: Event) {
    const field = event.currentTarget as HTMLInputElement;
    const file = field.files?.[0];
    if (!file) return;
    const place = here();
    const changed = change?.();
    try {
      uploading = true;
      error = '';
      const item = await attachments.upload(place.owner, place.repo, place.target, place.targetId, file);
      show(place, (now) => [...now.filter((known) => known.id !== item.id), item], changed);
      field.value = '';
    } catch (e: any) {
      if (place.visit === visit) error = e.message;
      changed?.();
    } finally {
      if (place.visit === visit) uploading = false;
    }
  }

  async function remove(item: Attachment) {
    const place = here();
    if (!(await confirmer.ask({
      title: t('attachments.delete_title'),
      message: t('attachments.confirm_delete', { name: item.name }),
      confirmLabel: t('attachments.delete'),
    })) || place.visit !== visit) return;
    const changed = change?.();
    try {
      deletingId = item.id;
      error = '';
      await attachments.remove(place.owner, place.repo, place.target, place.targetId, item.id);
      show(place, (now) => now.filter((known) => known.id !== item.id), changed);
    } catch (e: any) {
      if (place.visit === visit) error = e.message;
      changed?.();
    } finally {
      if (place.visit === visit) deletingId = null;
    }
  }

  function sizeLabel(size: number): string {
    if (size < 1024) return `${size} B`;
    if (size < 1024 * 1024) return `${(size / 1024).toFixed(1)} KiB`;
    return `${(size / 1024 / 1024).toFixed(1)} MiB`;
  }
</script>

{#if canWrite || items.length > 0 || error}
<section class="attachment-panel">
  <div class="attachment-heading">
    <div>
      <h3>{t('attachments.title')}</h3>
      {#if canWrite}<p>{t('attachments.hint')}</p>{/if}
    </div>
    {#if canWrite}
      <label class="upload-button" class:disabled={uploading}>
        {uploading ? t('attachments.uploading') : t('attachments.upload')}
        <input type="file" onchange={upload} disabled={uploading} />
      </label>
    {/if}
  </div>

  {#if error}<ErrorBanner message={error} />{/if}
  {#if items.length > 0}
    <ul>
      {#each items as item (item.id)}
        <li>
          <a href={item.browser_download_url} download={item.name} data-sveltekit-reload>{item.name}</a>
          <span>{sizeLabel(item.size)}</span>
          {#if canWrite}
            <button class="btn-secondary" onclick={() => remove(item)} disabled={deletingId === item.id}>
              {t('attachments.delete')}
            </button>
          {/if}
        </li>
      {/each}
    </ul>
  {/if}
</section>
{/if}

<ConfirmModal {confirmer} />

<style>
  .attachment-panel { border: 1px solid var(--border); border-radius: var(--radius); padding: 16px; margin: 16px 0; }
  .attachment-heading { display: flex; justify-content: space-between; align-items: center; gap: 16px; }
  h3 { margin: 0 0 4px; font-size: 15px; }
  p { margin: 0; color: var(--text-muted); font-size: 12px; }
  .upload-button { display: inline-flex; padding: 6px 12px; border-radius: var(--radius); background: var(--fill-green); color: var(--on-fill); cursor: pointer; font-size: 13px; white-space: nowrap; }
  .upload-button.disabled { opacity: .55; cursor: default; }
  .upload-button input { display: none; }
  ul { list-style: none; margin: 14px 0 0; padding: 0; border-top: 1px solid var(--border); }
  li { display: grid; grid-template-columns: minmax(0, 1fr) auto auto; gap: 12px; align-items: center; padding: 10px 0; border-bottom: 1px solid var(--border-light); }
  li:last-child { border-bottom: 0; }
  li a { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  li span { color: var(--text-muted); font-size: 12px; }
  @media (max-width: 560px) {
    .attachment-heading { align-items: flex-start; }
    li { grid-template-columns: minmax(0, 1fr) auto; }
    li span { grid-row: 2; }
  }
</style>
