<script lang="ts">
  import '#lib/app.css';
  import Navbar from '#lib/components/Navbar.svelte';
  import InstanceBanner from '#lib/components/InstanceBanner.svelte';
  import TrialBanner from '#lib/components/TrialBanner.svelte';
  import SessionStatusBanner from '#lib/components/SessionStatusBanner.svelte';
  import SudoPrompt from '#lib/components/SudoPrompt.svelte';
  import Layout from '#lib/components/Layout.svelte';
  import SourceFooter from '#lib/components/SourceFooter.svelte';
import { fetchUser, getAudience, isAuthReady, refreshSessionAfterNavigation } from '#lib/stores/auth.svelte';
import { registerKeyboardShortcuts } from '#lib/stores/instance.svelte';
import { t } from '#lib/i18n';
import { onMount } from 'svelte';
import { afterNavigate } from '$app/navigation';
import type { Snippet } from 'svelte';
import {
  setBanner,
  setRegistrationOpen,
  setSetupRequired,
  setSourceLink,
  setSshClonePort,
  setTrialMode,
  setMaintenanceMode,
} from '#lib/stores/instance.svelte';
import { instance } from '#lib/api/client.svelte';
import { withBackendBase } from '#lib/api/_base';

  interface Props {
    children: Snippet;
  }

  let { children }: Props = $props();

  // Fetch the user on first load. The language is ready: see `+layout.ts`.
  const initialSession = fetchUser();
  afterNavigate(() => { void initialSession.then(() => refreshSessionAfterNavigation()); });

  // Register global keyboard shortcuts
  onMount(() => {
    const unregister = registerKeyboardShortcuts();
    checkBackendReadiness();
    return unregister;
  });

  async function checkBackendReadiness() {
    try {
      const res = await fetch(withBackendBase('/health'), { cache: 'no-store' });
      if (!res.ok) {
        setBanner(t('errors.backend_health_failed', { status: res.status }), 'error');
        return;
      }
      const body = await res.json().catch(() => null);
      if (!body || !['healthy', 'ok'].includes(String(body.status || ''))) {
        setBanner(t('errors.backend_unhealthy'), 'warning');
        return;
      }
    } catch {
      setBanner(t('errors.backend_unreachable'), 'error');
      return;
    }
    await loadInstanceBanner();
  }

  // Only after the health check has passed, and only on its success path: the
  // banners above are about this browser failing to reach the backend, and an
  // operator's announcement must not overwrite that diagnosis.
  //
  // Without this call the operator's banner had no reader at all — it lived
  // behind `/admin/settings`, which answers 403 to everyone else and is not
  // fetched on any other page (card_801b8bcdb880).
  async function loadInstanceBanner() {
    try {
      const info = await instance.get();
      // The source offer (AGPL §13) rides on the same answer: one request, and
      // the link exists only once the server has said where its source is.
      setSourceLink({ url: info.source_url, commit: info.source_commit });
      setSshClonePort(info.ssh_clone_port ?? null);
      setRegistrationOpen(info.registration_open ?? null);
      setSetupRequired(info.setup_required === true);
      setTrialMode(info.trial_mode === true);
      setMaintenanceMode(info.maintenance_mode === true);
      if (info.banner_message) {
        setBanner(info.banner_message, info.banner_type ?? 'info');
      }
    } catch {
      // The instance has nothing to announce, or could not say so. Either way
      // this is not the browser's problem to report — the health check above is
      // what speaks about reachability.
    }
  }
</script>

<div class="app">
  <TrialBanner />
  <InstanceBanner />
  <SessionStatusBanner />
  <Navbar />
  <Layout>
    <main>
      {#if isAuthReady()}
        <!-- A page keeps what it read: for somebody else it starts from nothing. -->
        {#key getAudience()}
          {@render children()}
        {/key}
      {:else}
        <div class="loading">{t('common.loading')}</div>
      {/if}
    </main>
  </Layout>
  <SourceFooter />
  {#key getAudience()}
    <SudoPrompt />
  {/key}
</div>

<style>
  .app {
    min-height: 100vh;
    display: flex;
    flex-direction: column;
  }

  main {
    flex: 1;
  }
</style>
