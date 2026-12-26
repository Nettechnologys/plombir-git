/// Global instance state store — maintenance mode, banner, keyboard shortcuts.
/// Uses Svelte 5 runes ($state).

// ── Instance Banner ─────────────────────────────────────

let bannerMessage = $state('');
let bannerType = $state<'info' | 'warning' | 'error'>('info');

export function getBanner() {
  return { message: bannerMessage, type: bannerType };
}

export function setBanner(message: string, type: 'info' | 'warning' | 'error' = 'info') {
  bannerMessage = message;
  bannerType = type;
}

export function clearBanner() {
  bannerMessage = '';
}

// ── Source code link ────────────────────────────────────

/// Where this instance's source is offered (AGPL §13), as `GET /api/v1/instance`
/// reported it. `null` until that answer arrives — and for good if it never
/// does: a link the server did not supply would be a guess, and the only guess
/// available is upstream's repository, which is exactly the wrong one for a
/// modified fork.
export interface SourceLink {
  url: string;
  commit: string | null;
}

let sourceLink = $state<SourceLink | null>(null);

export function getSourceLink(): SourceLink | null {
  return sourceLink;
}

export function setSourceLink(link: SourceLink | null) {
  sourceLink = link;
}

// The server can publish a different SSH port from its container listener.
// Keep the build-time setting as a fallback for older servers.
let sshClonePort = $state<number | null>(null);

export function getSshClonePort(): number | null {
  return sshClonePort;
}

export function setSshClonePort(port: number | null) {
  sshClonePort = port;
}

// ── Self-service registration ───────────────────────────

/// Whether `/users/register` would accept a sign-up, as `GET /api/v1/instance`
/// reported it (card_e1baa94866ed). `null` until that answer arrives; only an
/// explicit `false` hides the sign-up links, so a server that predates the
/// field keeps them.
let registrationOpen = $state<boolean | null>(null);

export function getRegistrationOpen(): boolean | null {
  return registrationOpen;
}

export function setRegistrationOpen(open: boolean | null) {
  registrationOpen = open;
}

/// Whether the instance is still waiting for its first account, which needs
/// the one-time setup token from the server's startup log
/// (`GET /api/v1/instance` → `setup_required`). `false` until that answer
/// arrives: the register endpoint names the token itself when it refuses.
let setupRequired = $state(false);

export function getSetupRequired(): boolean {
  return setupRequired;
}

export function setSetupRequired(required: boolean) {
  setupRequired = required;
}

// ── Maintenance mode ────────────────────────────────────

/// Whether the instance is in maintenance mode, as `GET /api/v1/instance`
/// reported it or a refused sign-in said since. The sign-in page shows it before
/// anything is typed: the server's refusal does not say whether the password was
/// right (card_87f5f7b8ea29).
let maintenanceMode = $state(false);

export function getMaintenanceMode(): boolean {
  return maintenanceMode;
}

export function setMaintenanceMode(on: boolean) {
  maintenanceMode = on;
}

// ── Trial mode ──────────────────────────────────────────

/// Whether the server was started by `plombir-git trial`
/// (`GET /api/v1/instance` → `trial_mode`). Kept apart from the operator's
/// banner above: that one can be dismissed and replaced, while a trial
/// instance has to say what it is on every page.
let trialMode = $state(false);

export function getTrialMode(): boolean {
  return trialMode;
}

export function setTrialMode(trial: boolean) {
  trialMode = trial;
}

// ── Keyboard Shortcuts ──────────────────────────────────

/// Call this once in root layout to register global keyboard shortcuts.
///
/// One shortcut: `?` focuses the global search. It is matched on the
/// character, not on the modifier — `?` takes Shift on most layouts, and the
/// old `!e.shiftKey` guard made it unreachable on all of them
/// (card_c30077df5603).
export function registerKeyboardShortcuts() {
  if (typeof window === 'undefined') return;

  function handler(e: KeyboardEvent) {
    // Not while typing, and not when another modifier makes it a different chord.
    const target = e.target as HTMLElement | null;
    const tag = target?.tagName;
    if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || target?.isContentEditable) return;
    if (e.ctrlKey || e.metaKey || e.altKey) return;

    if (e.key === '?') {
      e.preventDefault();
      focusSearch();
    }
  }

  document.addEventListener('keydown', handler);
  return () => document.removeEventListener('keydown', handler);
}

function focusSearch() {
  // Try to find and focus the global search input
  const searchInput = document.querySelector<HTMLInputElement>(
    '[data-global-search], input[type="search"]'
  );
  if (searchInput) {
    searchInput.focus();
    searchInput.select();
  }
}
