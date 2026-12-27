<script lang="ts">
  import { goto } from '$app/navigation';
  import { page } from '$app/state';
  import { untrack } from 'svelte';
  import { notifications, connectNotificationWebSocket, type NotificationRow } from '#lib/api/client.svelte';
  import { setUnreadCount } from '#lib/stores/unreadNotifications.svelte';
  import { getUser, isLoggedIn } from '#lib/stores/auth.svelte';
  import ErrorBanner from '#lib/components/ErrorBanner.svelte';
  import { focusHold } from '#lib/focusHold';
  import Pagination from '#lib/components/Pagination.svelte';
  import { filterValue, leftForLastPage, listHref, pageNumber } from '#lib/utils/listAddress';
  import { createT, formatDateTime, formatTranslationFallback } from '#lib/i18n';

  const t = createT();

  let notifs = $state<NotificationRow[]>([]);
  let unreadCount = $state(0);
  let loading = $state(true);
  // Why a list could not be read, and which: another one has yet to be.
  let failure = $state({ list: '', reason: '' });
  // Marking failed: said above the list, which stays (card_896cba52136d).
  let actionError = $state('');
  let filterUnread = $derived(filterValue(page.url, 'unread', ['', '1']) === '1');
  let currentPage = $derived(pageNumber(page.url));
  let totalPages = $state<number | null>(null);
  let wsConnected = $state(false);
  let marking = $state(false);
  let loadGeneration = 0;
  // Which list the rows on the screen are of, and which one the address asks for.
  let listed = $state('');
  let wanted = $derived(`${getUser()?.id}:${filterUnread}:${currentPage}`);
  let loadError = $derived(failure.list === wanted ? failure.reason : '');
  const focus = focusHold();

  type LoadClaim = Readonly<{
    generation: number;
    userId: number | undefined;
    unreadOnly: boolean;
    page: number;
  }>;

  function ownsLoad(claim: LoadClaim): boolean {
    return claim.generation === loadGeneration
      && claim.userId === getUser()?.id
      && claim.unreadOnly === filterUnread
      && claim.page === currentPage;
  }

  function pageHref(number: number, unreadOnly = filterUnread): string {
    return listHref('/notifications', number, { unread: unreadOnly ? '1' : undefined });
  }

  function listKey(claim: LoadClaim): string {
    return `${claim.userId}:${claim.unreadOnly}:${claim.page}`;
  }

  async function load() {
    const claim: LoadClaim = {
      generation: ++loadGeneration,
      userId: getUser()?.id,
      unreadOnly: filterUnread,
      page: currentPage,
    };
    loading = true;
    try {
      const [listData, countData] = await Promise.all([
        notifications.list(claim.userId, claim.unreadOnly, claim.page),
        notifications.unreadCount(claim.userId),
      ]);
      if (!ownsLoad(claim)) return;
      if (await leftForLastPage(claim.page, listData, pageHref)) return;
      notifs = listData.data;
      listed = listKey(claim);
      failure = { list: '', reason: '' };
      totalPages = listData.pagination?.total_pages ?? 1;
      unreadCount = countData.unread_count || 0;
      setUnreadCount(unreadCount);
    } catch (e) {
      if (!ownsLoad(claim)) return;
      // The rows of this list stay when it could not be read again; those of
      // another are not what the address asks for.
      if (listed !== listKey(claim)) {
        notifs = [];
        totalPages = null;
      }
      failure = { list: listKey(claim), reason: e instanceof Error ? e.message : t('errors.load_failed') };
      console.error('Failed to load notifications:', e);
    } finally {
      if (ownsLoad(claim)) loading = false;
    }
  }

  function markFailure(cause: unknown): string {
    const reason = cause instanceof Error ? cause.message : String(cause);
    return t('notifications.mark_failed', { reason });
  }

  async function markRead(id: number) {
    if (marking) return;
    focus.take();
    marking = true;
    actionError = '';
    try {
      await notifications.markRead(id);
      await load();
    } catch (e) {
      actionError = markFailure(e);
    } finally {
      marking = false;
      void focus.giveBack();
    }
  }

  async function markAllRead() {
    if (marking) return;
    focus.take();
    marking = true;
    actionError = '';
    try {
      const userId = getUser()?.id;
      await notifications.markAllRead(userId);
      await load();
    } catch (e) {
      actionError = markFailure(e);
    } finally {
      marking = false;
      void focus.giveBack();
    }
  }

  // card_349c2b6a0d7c: a row now says where it points (`link`, a path inside
  // this app) and why it reached the reader (`reason`). Only an app-relative
  // path is followed; anything else stays plain text.
  function internalLink(notif: NotificationRow): string | null {
    const link = notif.link;
    return typeof link === 'string' && link.startsWith('/') && !link.startsWith('//') ? link : null;
  }

  function reasonLabel(reason: string): string {
    return t(`notifications.reason.${reason}`, undefined, formatTranslationFallback(reason));
  }

  async function openNotification(event: MouseEvent, notif: NotificationRow) {
    const link = internalLink(notif);
    if (!link) return;
    // A modified click keeps the browser's own behaviour (new tab, etc.).
    if (event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    if (!notif.is_read) {
      try {
        await notifications.markRead(notif.id);
        setUnreadCount(unreadCount - 1);
      } catch (e) {
        // The reader asked for the link; they still get it, and the row that
        // stayed unread says why if they are still here.
        actionError = markFailure(e);
      }
    }
    await goto(link);
  }

  function eventIcon(type: string): string {
    switch (type) {
      case 'push': return '📦';
      case 'ci_triggered': return '🔧';
      case 'issue': return '❗';
      case 'pr': case 'pull_request': return '🔀';
      case 'review': return '👀';
      case 'pipeline': return '🔧';
      case 'access': return '🔑';
      default: return '🔔';
    }
  }

  function setupWebSocket() {
    return connectNotificationWebSocket(
      (event) => {
        // Every event on this socket is a row written for the reader — a push,
        // CI, an access change, or a thread notification named by its reason
        // (`review_requested`, `mention`, …; card_6abf2e3c4287). The count comes
        // back with the reload rather than being bumped here: a thread event
        // can fold into a row that was already unread.
        if (event?.event_type) void load();
      },
      () => {
        wsConnected = false;
      },
      () => isLoggedIn() === true,
      (connected) => {
        wsConnected = connected;
      },
    );
  }

  $effect(() => {
    // Whose they are too: that may turn out only after the page has opened.
    void wanted;
    if (isLoggedIn() === false) return;
    untrack(() => void load());
  });

  $effect(() => {
    if (!isLoggedIn()) {
      wsConnected = false;
      if (isLoggedIn() === false) void goto('/login');
      return;
    }

    const connection = setupWebSocket();
    return () => {
      connection.disconnect();
      wsConnected = false;
      loadGeneration++;
    };
  });
</script>

<svelte:head>
  <title>{t('notifications.title')} · Plombir Git</title>
</svelte:head>

<div class="container">
  <div class="header">
    <h1>{t('notifications.title')} {unreadCount > 0 ? `(${unreadCount})` : ''}</h1>
    <div class="actions">
      <span class="ws-status" class:connected={wsConnected}>
        {wsConnected ? `🟢 ${t('nav.live')}` : `🔴 ${t('nav.offline')}`}
      </span>
      <label class="filter">
        <input type="checkbox" checked={filterUnread} onchange={(event) => goto(pageHref(1, event.currentTarget.checked), { reset: false })} />
        {t('notifications.unread_only')}
      </label>
      {#if unreadCount > 0}
        <button class="btn-sm" onclick={markAllRead} disabled={marking} aria-busy={marking}>
          {t('notifications.mark_all_read')}
        </button>
      {/if}
    </div>
  </div>

  {#if actionError}<ErrorBanner message={actionError} />{/if}

  {#if loadError}<ErrorBanner message={loadError} />{/if}

  {#if loading && listed !== wanted && notifs.length === 0}
    {#if !loadError}<p>{t('common.loading')}</p>{/if}
  {:else if notifs.length === 0}
    {#if !loadError}
    <div class="empty-state">
      <p>{t('notifications.empty')}</p>
      {#if wsConnected}
        <p class="hint">{t('notifications.hint')}</p>
      {/if}
    </div>
    {/if}
  {:else}
    <div class="notif-list" aria-busy={loading && listed !== wanted}>
      {#each notifs as notif (notif.id)}
        <div class="notif-item" class:unread={!notif.is_read}>
          <div class="notif-icon">{eventIcon(notif.subject_type ?? notif.event_type)}</div>
          <div class="notif-content">
            <div class="notif-title">
              {#if internalLink(notif)}
                <a class="notif-link" href={internalLink(notif)} onclick={(event) => openNotification(event, notif)}>{notif.title}</a>
              {:else}
                {notif.title}
              {/if}
            </div>
            {#if notif.body}<div class="notif-body">{notif.body}</div>{/if}
            <div class="notif-meta">
              <span class="notif-type">{notif.event_type}</span>
              {#if notif.reason}
                <span class="notif-reason">{reasonLabel(notif.reason)}</span>
              {/if}
              <span class="notif-time">{formatDateTime(notif.created_at)}</span>
            </div>
          </div>
          <div class="notif-actions">
            {#if !notif.is_read}
              <button
                class="btn-xs"
                onclick={() => markRead(notif.id)}
                disabled={marking}
                aria-busy={marking}
              >
                {t('notifications.mark_read')}
              </button>
            {/if}
          </div>
        </div>
      {/each}
    </div>
  {/if}

  <Pagination page={currentPage} {totalPages} href={pageHref} label={t('notifications.title')} />
</div>

<style>
  .header { display: flex; align-items: center; justify-content: space-between; margin-bottom: 1.5rem; }
  h1 { color: var(--text-primary); margin: 0; }
  .actions { display: flex; align-items: center; gap: 1rem; }
  .ws-status { font-size: 0.8rem; color: var(--text-secondary); }
  .ws-status.connected { color: var(--green); }
  .filter { display: flex; align-items: center; gap: 0.3rem; color: var(--text-secondary); font-size: 0.9rem; cursor: pointer; }
  .btn-sm { background: var(--fill-accent); color: var(--on-fill); border: none; border-radius: 4px; padding: 0.4rem 0.8rem; cursor: pointer; font-size: 0.85rem; }
  .btn-xs { background: transparent; color: var(--accent); border: 1px solid var(--accent); border-radius: 4px; padding: 0.2rem 0.5rem; cursor: pointer; font-size: 0.75rem; }
  .empty-state { text-align: center; padding: 3rem; color: var(--text-secondary); }
  .hint { font-size: 0.85rem; color: var(--text-secondary); margin-top: 0.5rem; }
  .notif-list { display: flex; flex-direction: column; gap: 0; }
  .notif-item { display: flex; align-items: flex-start; gap: 0.75rem; padding: 0.75rem 1rem; border-bottom: 1px solid var(--border); background: var(--bg-secondary); }
  .notif-item:first-child { border-radius: 8px 8px 0 0; }
  .notif-item:last-child { border-radius: 0 0 8px 8px; border-bottom: none; }
  .notif-item.unread { border-left: 3px solid var(--accent); }
  .notif-icon { font-size: 1.2rem; flex-shrink: 0; margin-top: 0.1rem; }
  .notif-content { flex: 1; min-width: 0; }
  .notif-title { color: var(--text-primary); font-weight: 500; }
  .notif-item.unread .notif-title { font-weight: 700; }
  .notif-body { color: var(--text-secondary); font-size: 0.85rem; margin-top: 0.2rem; }
  .notif-meta { display: flex; gap: 0.75rem; margin-top: 0.3rem; font-size: 0.8rem; }
  .notif-type { color: var(--accent); text-transform: uppercase; font-size: 0.7rem; font-weight: 600; }
  .notif-time { color: var(--text-secondary); }
  .notif-reason { color: var(--text-secondary); font-size: 0.75rem; padding: 0 0.4rem; border: 1px solid var(--border); border-radius: 10px; }
  .notif-link { color: inherit; text-decoration: none; }
  .notif-link:hover { text-decoration: underline; }
  .notif-actions { flex-shrink: 0; }
</style>
