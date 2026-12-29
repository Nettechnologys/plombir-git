<script lang="ts">
  // A bot's agent profile (ADR-0001): what the bot runs when a person assigns
  // it an issue, with which model key, where, and under which limits. The key
  // is write-only — the server answers `has_model_key` and nothing more — so an
  // empty key field means "keep the stored one", never "erase it".
  import {
    ApiError,
    bots,
    instance,
    splitList,
    type AgentPreset,
    type AgentProfile,
  } from '#lib/api/client.svelte';
  import { LatestRequestFence } from '#lib/asyncStateOwnership';
  import { createT } from '#lib/i18n';
  import ConfirmModal from '#lib/components/ConfirmModal.svelte';
  import { createConfirmer } from '#lib/confirm.svelte';
  import ErrorBanner from '#lib/components/ErrorBanner.svelte';
  import { stillStopping } from '#lib/leftAccess';

  let { username }: { username: string } = $props();

  const t = createT();
  const confirmer = createConfirmer();
  const requests = new LatestRequestFence<string>();
  const presets: AgentPreset[] = ['claude_code', 'codex', 'custom'];
  // Spelled out rather than built from the value, so each label is a key the
  // catalog checks can see.
  const presetLabel = (preset: AgentPreset) =>
    preset === 'claude_code'
      ? t('agents.profile.preset_claude_code')
      : preset === 'codex'
        ? t('agents.profile.preset_codex')
        : t('agents.profile.preset_custom');

  let loading = $state(true);
  // Whether the server has answered for this bot, "no profile" included. A form
  // over anything else would save defaults on top of the stored profile.
  let loaded = $state(false);
  let saving = $state(false);
  let deleting = $state(false);
  let error = $state('');
  let success = $state('');
  let profile = $state<AgentProfile | null>(null);
  let agentsEnabled = $state<boolean | null>(null);

  let enabled = $state(false);
  let preset = $state<AgentPreset>('claude_code');
  let image = $state('');
  let command = $state('');
  let runnerTags = $state('');
  let modelKey = $state('');
  let clearModelKey = $state(false);
  let timeoutMinutes = $state(30);
  let maxRunsPerDay = $state(20);
  let maxIterations = $state(5);
  let canCreateIssues = $state(false);
  let maxIssuesPerRun = $state(10);
  let repositories = $state('');
  let egressAllow = $state('');

  function fill(next: AgentProfile | null) {
    profile = next;
    enabled = next?.enabled ?? false;
    preset = next?.preset ?? 'claude_code';
    image = next?.image ?? '';
    command = next?.command ?? '';
    runnerTags = (next?.runner_tags ?? []).join(', ');
    modelKey = '';
    clearModelKey = false;
    timeoutMinutes = Math.round((next?.timeout_secs ?? 1800) / 60);
    maxRunsPerDay = next?.max_runs_per_day ?? 20;
    maxIterations = next?.max_iterations ?? 5;
    canCreateIssues = next?.can_create_issues ?? false;
    maxIssuesPerRun = next?.max_issues_per_run ?? 10;
    repositories = (next?.repositories ?? []).join('\n');
    egressAllow = (next?.egress_allow ?? []).join('\n');
    if (next) agentsEnabled = next.agents_enabled;
  }

  // A list of bots that was read again hands over the same name anew, and that is
  // no reason to read the profile over what is being typed.
  const shownBot = $derived(username);
  $effect(() => {
    // The profile of another bot is not this one's while this one's is loading.
    loaded = false;
    fill(null);
    load(shownBot);
  });

  async function load(bot: string) {
    const claim = requests.begin(bot);
    loading = true;
    error = '';
    success = '';
    try {
      const [answer, info] = await Promise.all([
        bots.getAgentProfile(bot).catch((cause) => {
          if (cause instanceof ApiError && cause.status === 404) return null;
          throw cause;
        }),
        instance.get().catch(() => null),
      ]);
      if (!requests.owns(claim, username)) return;
      if (info) agentsEnabled = info.agents_enabled;
      fill(answer);
      loaded = true;
    } catch (cause: any) {
      if (requests.owns(claim, username)) {
        error = cause.message || t('agents.profile.load_failed');
      }
    } finally {
      if (requests.owns(claim, username)) loading = false;
    }
  }

  async function save(event: SubmitEvent) {
    event.preventDefault();
    if (saving) return;
    const bot = username;
    const claim = requests.begin(bot);
    saving = true;
    error = '';
    success = '';
    const key = modelKey.trim();
    try {
      const saved = await bots.saveAgentProfile(bot, {
        enabled,
        preset,
        image: image.trim() || undefined,
        command: preset === 'custom' ? command.trim() || undefined : undefined,
        runner_tags: splitList(runnerTags),
        model_key: !clearModelKey && key ? key : undefined,
        clear_model_key: clearModelKey || undefined,
        timeout_secs: Math.round(timeoutMinutes * 60),
        max_runs_per_day: maxRunsPerDay,
        max_iterations: maxIterations,
        can_create_issues: canCreateIssues,
        max_issues_per_run: maxIssuesPerRun,
        egress_allow: splitList(egressAllow),
        repositories: splitList(repositories),
      });
      if (!requests.owns(claim, username)) return;
      fill(saved);
      success = [t('agents.profile.saved'), stillStopping(t, saved)].filter(Boolean).join(' ');
    } catch (cause: any) {
      if (requests.owns(claim, username)) {
        error = cause.message || t('agents.profile.save_failed');
      }
    } finally {
      saving = false;
    }
  }

  async function remove() {
    if (deleting || !profile) return;
    if (!(await confirmer.ask({
      title: t('agents.profile.delete_confirm_title'),
      message: t('agents.profile.delete_confirm', { username }),
      confirmLabel: t('common.delete'),
    }))) return;
    const bot = username;
    const claim = requests.begin(bot);
    deleting = true;
    error = '';
    success = '';
    try {
      const answer = await bots.deleteAgentProfile(bot);
      if (!requests.owns(claim, username)) return;
      fill(null);
      success = [t('agents.profile.deleted'), stillStopping(t, answer)].filter(Boolean).join(' ');
    } catch (cause: any) {
      if (requests.owns(claim, username)) {
        error = cause.message || t('agents.profile.delete_failed');
      }
    } finally {
      deleting = false;
    }
  }
</script>

<details class="agent-profile">
  <summary>
    <span class="profile-title">{t('agents.profile.title')}</span>
    <span class="profile-state">
      {loading ? t('common.loading') : profile ? t('agents.profile.configured') : error ? t('agents.profile.state_unavailable') : t('agents.profile.not_configured')}
    </span>
    {#if agentsEnabled === false}<span class="runs-off">{t('agents.profile.runs_off')}</span>{/if}
  </summary>
  <div class="profile-content">
    <p class="muted">{t('agents.profile.description')}</p>

    {#if agentsEnabled === false}
      <div class="notice agents-off" role="status">{t('agents.profile.instance_off')}</div>
    {/if}
    {#if error}
      <ErrorBanner message={error} />
    {/if}
    {#if success}
      <div class="success-banner" role="status">{success}</div>
    {/if}

    {#if loading}
      <p class="muted">{t('common.loading')}</p>
    {:else if !loaded}
      <button type="button" class="btn retry" onclick={() => load(username)}>{t('common.retry')}</button>
    {:else}
      <form class="profile-form" onsubmit={save}>
        <label class="checkbox wide">
          <input type="checkbox" bind:checked={enabled} disabled={saving} />
          {t('agents.profile.enabled')}
        </label>
        <label>
          {t('agents.profile.preset')}
          <select bind:value={preset} disabled={saving}>
            {#each presets as option (option)}
              <option value={option}>{presetLabel(option)}</option>
            {/each}
          </select>
        </label>
        <label>
          {t('agents.profile.image')}
          <input bind:value={image} placeholder={preset === 'custom' ? 'ghcr.io/acme/agent:1' : t('agents.profile.image_default')} disabled={saving} />
        </label>
        {#if preset === 'custom'}
          <label class="wide">
            {t('agents.profile.command')}
            <textarea bind:value={command} rows="3" disabled={saving}></textarea>
          </label>
        {/if}
        <label class="wide">
          {t('agents.profile.model_key')}
          <input
            type="password"
            autocomplete="off"
            bind:value={modelKey}
            placeholder={profile?.has_model_key ? t('agents.profile.model_key_keep') : t('agents.profile.model_key_none')}
            disabled={saving || clearModelKey}
          />
        </label>
        {#if profile?.has_model_key}
          <label class="checkbox wide">
            <input type="checkbox" bind:checked={clearModelKey} disabled={saving} />
            {t('agents.profile.clear_model_key')}
          </label>
        {/if}
        <label class="wide">
          {t('agents.profile.repositories')}
          <textarea bind:value={repositories} rows="3" placeholder="alice/app" disabled={saving}></textarea>
          <span class="muted small">{t('agents.profile.repositories_hint')}</span>
        </label>
        <label class="wide">
          {t('agents.profile.egress_allow')}
          <textarea class="egress-allow" bind:value={egressAllow} rows="3" placeholder={t('agents.profile.egress_allow_placeholder')} disabled={saving}></textarea>
          <span class="muted small">
            {t('agents.profile.egress_allow_hint')}
            {#if profile?.egress_allow_default?.length}
              <span class="egress-default">{profile.egress_allow_default.join(', ')}</span>
            {/if}
          </span>
        </label>
        <label>
          {t('agents.profile.runner_tags')}
          <input bind:value={runnerTags} placeholder={t('agents.profile.runner_tags_placeholder')} disabled={saving} />
        </label>
        <label>
          {t('agents.profile.timeout_minutes')}
          <input type="number" min="1" max="240" bind:value={timeoutMinutes} disabled={saving} />
        </label>
        <label>
          {t('agents.profile.max_runs_per_day')}
          <input type="number" min="1" max="500" bind:value={maxRunsPerDay} disabled={saving} />
        </label>
        <label>
          {t('agents.profile.max_iterations')}
          <input type="number" min="1" max="50" bind:value={maxIterations} disabled={saving} />
        </label>
        <label class="checkbox wide">
          <input type="checkbox" bind:checked={canCreateIssues} disabled={saving} />
          {t('agents.profile.can_create_issues')}
        </label>
        <label>
          {t('agents.profile.max_issues_per_run')}
          <input type="number" min="1" max="50" bind:value={maxIssuesPerRun} disabled={saving || !canCreateIssues} />
        </label>
        <div class="profile-actions wide">
          <button type="submit" class="btn btn-primary save-profile" disabled={saving}>
            {saving ? t('agents.profile.saving') : t('agents.profile.save')}
          </button>
          {#if profile}
            <button type="button" class="btn btn-danger delete-profile" disabled={deleting} onclick={remove}>
              {deleting ? t('agents.deleting') : t('agents.profile.delete')}
            </button>
          {/if}
        </div>
      </form>
    {/if}
  </div>
</details>

<ConfirmModal {confirmer} />

<style>
  .agent-profile {
    border-top: 1px solid var(--border-color);
    margin-top: 24px;
    padding-top: 12px;
  }
  summary { cursor: pointer; padding: 8px 0; }
  .profile-title { font-weight: 600; }
  .profile-state, .runs-off { display: block; margin-top: 4px; color: var(--text-secondary); font-size: 12px; }
  .runs-off { color: var(--warning-text); }
  .profile-content { padding: 12px 0 4px; }
  .profile-content > p { margin-bottom: 16px; color: var(--text-secondary); }
  .profile-form {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(min(220px, 100%), 1fr));
    align-items: end;
    gap: 12px;
  }
  .profile-form label {
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 4px;
  }
  .profile-form label.checkbox {
    flex-direction: row;
    align-items: center;
    gap: 8px;
  }
  .wide {
    grid-column: 1 / -1;
  }
  .profile-actions {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    margin-top: 4px;
    padding-top: 12px;
    border-top: 1px solid var(--border);
  }
  .notice {
    margin: 8px 0;
    padding: 8px 12px;
    border-radius: 6px;
    border: 1px solid var(--warning-border);
    background: var(--warning-bg);
    color: var(--warning-text);
  }
  .small {
    font-size: 12px;
  }
</style>
