<!--
  Labels on a pull request (card_0c40fd9712de): shown as coloured chips to
  every reader, and editable via keyboard-accessible checkboxes for anyone with
  write access to the base repository.
-->
<script lang="ts">
  import LabelChip from '#lib/components/LabelChip.svelte';
  import { labels } from '#lib/api/client.svelte';
  import { createT } from '#lib/i18n';
  import { safeHexColor } from '#lib/utils/color';

  interface RepoLabel {
    id: number;
    name: string;
    color: string;
    description?: string | null;
  }

  interface Props {
    owner: string;
    repo: string;
    prLabels: string[];
    canWrite: boolean;
    disabled: boolean;
    /** Another value when the page has read its data again. */
    reads?: number;
    /** Resolves `true` when the server accepted the new label set. */
    save: (nextLabels: string[]) => Promise<boolean>;
  }

  let { owner, repo, prLabels, canWrite, disabled, reads = 0, save }: Props = $props();

  const t = createT();

  let list = $state<RepoLabel[]>([]);
  let failed = $state(false);
  let editing = $state(false);
  let saving = $state(false);
  let draft = $state<string[]>([]);
  let generation = 0;
  let shownFor = '';

  let colorByName = $derived(new Map(list.map((label) => [label.name, label.color])));
  let wanted = $derived(canWrite || prLabels.length > 0);

  $effect(() => {
    void reads;
    const mine = ++generation;
    if (shownFor !== `${owner}/${repo}`) {
      shownFor = `${owner}/${repo}`;
      list = [];
      editing = false;
      draft = [];
    }
    failed = false;
    if (wanted) void load(owner, repo, mine);
  });

  async function load(expectedOwner: string, expectedRepo: string, mine: number) {
    try {
      const read = await labels.list(expectedOwner, expectedRepo);
      if (mine === generation) list = Array.isArray(read) ? read : [];
    } catch {
      if (mine === generation) failed = true;
    }
  }

  function startEdit() {
    draft = [...prLabels];
    editing = true;
  }

  function cancelEdit() {
    editing = false;
    draft = [];
  }

  function toggle(name: string, checked: boolean) {
    if (checked) {
      if (!draft.includes(name)) draft = [...draft, name];
    } else {
      draft = draft.filter((item) => item !== name);
    }
  }

  function handleKeydown(event: KeyboardEvent) {
    if (event.key === 'Escape' && editing && !saving) {
      event.preventDefault();
      cancelEdit();
    }
  }

  async function apply() {
    if (saving || disabled) return;
    saving = true;
    try {
      const ok = await save([...draft]);
      if (ok) editing = false;
    } finally {
      saving = false;
    }
  }
</script>

<svelte:window onkeydown={handleKeydown} />

<section class="pr-labels">
  <div class="pr-labels-header">
    <h3 id="pr-labels-title">{t('pulls.labels.title')}</h3>
    {#if canWrite && !editing}
      <button
        type="button"
        class="btn-edit-labels"
        onclick={startEdit}
        {disabled}
        aria-expanded="false"
      >
        {t('pulls.labels.edit')}
      </button>
    {/if}
  </div>

  {#if !editing}
    {#if prLabels.length === 0}
      <p class="empty-labels">{t('pulls.labels.empty')}</p>
    {:else}
      <div class="pr-label-chips">
        {#each prLabels as name (name)}
          <LabelChip {name} color={colorByName.get(name) ?? null} />
        {/each}
      </div>
    {/if}
  {:else}
    <div id="pr-labels-picker" class="pr-labels-picker">
      {#if list.length === 0 && !failed}
        <p class="empty-labels">{t('pulls.labels.none_in_repo')}</p>
      {:else}
        <fieldset class="label-options" disabled={disabled || saving}>
          <legend class="sr-only">{t('pulls.labels.choose')}</legend>
          {#each list as label (label.id)}
            <label class="label-option">
              <input
                type="checkbox"
                checked={draft.includes(label.name)}
                onchange={(e) => toggle(label.name, e.currentTarget.checked)}
              />
              <span
                class="label-dot"
                style={`background-color: ${safeHexColor(label.color, '#888888')}`}
                aria-hidden="true"
              ></span>
              <span class="label-option-name">{label.name}</span>
            </label>
          {/each}
        </fieldset>
      {/if}
      <div class="picker-actions">
        <button
          type="button"
          class="btn-save-labels"
          onclick={apply}
          disabled={disabled || saving || failed}
        >
          {saving ? t('common.saving') : t('common.save')}
        </button>
        <button
          type="button"
          class="btn-cancel-labels"
          onclick={cancelEdit}
          disabled={saving}
        >
          {t('common.cancel')}
        </button>
      </div>
    </div>
  {/if}

  {#if failed}
    <p class="labels-error" role="alert">{t('pulls.labels.unavailable')}</p>
  {/if}
</section>

<style>
  .pr-labels {
    margin-bottom: 16px;
    padding: 16px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--bg-primary);
  }
  .pr-labels-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    flex-wrap: wrap;
    margin-bottom: 8px;
  }
  h3 {
    margin: 0;
    font-size: 14px;
    color: var(--text-primary);
  }
  .empty-labels {
    margin: 0;
    font-size: 13px;
    color: var(--text-secondary);
  }
  .pr-label-chips {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    align-items: center;
  }
  .pr-label-chips :global(.label-chip) {
    margin-left: 0;
    max-width: 100%;
    overflow-wrap: anywhere;
  }
  .btn-edit-labels,
  .btn-cancel-labels {
    padding: 4px 10px;
    border: 1px solid var(--control-border);
    border-radius: var(--radius);
    background: var(--bg-primary);
    color: var(--text-primary);
    font-size: 12px;
    cursor: pointer;
  }
  .btn-edit-labels:hover,
  .btn-cancel-labels:hover {
    background: var(--bg-secondary);
  }
  .btn-save-labels {
    padding: 4px 12px;
    border: 1px solid var(--fill-accent);
    border-radius: var(--radius);
    background: var(--fill-accent);
    color: var(--on-fill);
    font-size: 12px;
    font-weight: 600;
    cursor: pointer;
  }
  .btn-save-labels:hover {
    background: var(--fill-accent-hover);
  }
  .btn-edit-labels:focus-visible,
  .btn-save-labels:focus-visible,
  .btn-cancel-labels:focus-visible,
  .label-option input:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  button:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }
  .label-options {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    border: none;
    padding: 0;
    margin: 0 0 10px;
  }
  .label-option {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 4px 8px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--bg-secondary);
    color: var(--text-primary);
    font-size: 12px;
    cursor: pointer;
    max-width: 100%;
  }
  .label-option input {
    margin: 0;
    flex-shrink: 0;
  }
  .label-dot {
    width: 10px;
    height: 10px;
    border-radius: 50%;
    flex-shrink: 0;
  }
  .label-option-name {
    overflow-wrap: anywhere;
  }
  .picker-actions {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
  }
  .labels-error {
    margin: 8px 0 0;
    font-size: 12px;
    color: var(--red);
  }
  .sr-only {
    position: absolute;
    width: 1px;
    height: 1px;
    padding: 0;
    margin: -1px;
    overflow: hidden;
    clip: rect(0, 0, 0, 0);
    white-space: nowrap;
    border: 0;
  }
</style>
