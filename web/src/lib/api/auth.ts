import { getToken, request, withApiBase } from './_base.svelte';
import { NO_TIMEOUT } from './timeouts';
import { ApiError } from './error';

export interface AuthLoginResponse {
  token: string;
  user_id: number;
  username: string;
  mfa_required?: boolean;
  /**
   * The password was chosen by an administrator: no session was opened, and
   * `setInitialPassword` replaces it before one is.
   */
  password_change_required?: boolean;
}

/**
 * `POST /users/register` either signs the account in at once, or — on an
 * instance whose registration is `verify-email` — answers that a link went
 * to the address and nothing exists yet.
 */
export type RegisterResponse =
  | AuthLoginResponse
  | { status: 'confirmation_sent'; message: string };

/** The signed-in account, as `/users/me` describes it. */
export interface Me {
  remember_me?: boolean;
  id: number;
  username: string;
  email: string;
  is_admin: boolean;
  display_name: string | null;
  avatar_url: string | null;
  bio: string | null;
  /** `local` accounts have a password and an address of their own here. */
  auth_provider: string;
  /** Whether a second factor is enrolled. */
  mfa_enabled?: boolean;
  /**
   * Whether the account has a password here. Without one it proves itself
   * again by signing in through its provider, or with a passkey.
   */
  has_password?: boolean;
  /** When the address was proved by a mailed link; `null` when it was not. */
  email_verified_at?: string | null;
}

/**
 * Following a mailed confirmation link: a new account, a moved address, or
 * (`email_verified`) the account's own address proved.
 */
export type ConfirmEmailResponse =
  | AuthLoginResponse
  | { email: string; email_verified?: boolean };

export interface PublicSsoProvider {
  slug: string;
  name: string;
  provider_type: string;
  icon_url: string | null;
}

/** One external identity linked to the signed-in account. */
/**
 * What an import brought into one repository that a GitHub / GitLab account
 * this account signs in with wrote (card_2a006cf365f6). Moved only by
 * `claimImportedAuthorship`, after the person confirms.
 */
export interface ClaimableImportedRepository {
  repo_id: number;
  /** `owner/name`. */
  repository: string;
  /** `github` (github.com) or `gitlab` (gitlab.com). */
  service: string;
  /** The login on that service the sign-in vouched for. */
  login: string;
  issues: number;
  comments: number;
  pull_requests: number;
  reviews: number;
  releases: number;
}

export interface ImportedAuthorshipClaim {
  issues: number;
  comments: number;
  pull_requests: number;
  reviews: number;
  releases: number;
}

export interface SsoLink {
  slug: string;
  name: string;
  provider_username: string;
  email: string;
  linked_at: string;
  /**
   * False when the operator has switched the provider off or removed it. The
   * link still exists and can still be dropped — the backend unlink is written
   * to keep working past that point on purpose.
   */
  provider_enabled: boolean;
}

/**
 * What `POST /users/me/sudo` asks for: the password (the directory's, for an
 * LDAP account), plus one second-factor spelling when MFA is enrolled.
 */
export interface SudoConfirmation {
  password: string;
  totp_code?: string;
  backup_code?: string;
}

function isEndedSession(cause: unknown): cause is ApiError {
  // A proxy's HTML 401 does not prove that the application ended its session.
  // Identity conflicts also need reconciliation, never a logout as the other
  // account on a cookie-only retry.
  return cause instanceof ApiError && cause.status === 401 && cause.code === 'UNAUTHORIZED'
    && (cause.reason === null || cause.reason === 'session_revoked');
}

export const auth = {
  // `setupToken` is the one-time secret the first account on an empty
  // instance has to present (`GET /instance` says when: `setup_required`).
  // Left out of the body entirely when absent, so an ordinary registration
  // looks exactly as it always did.
  register: (username: string, email: string, password: string, setupToken?: string) =>
    request<RegisterResponse>('/users/register', {
      method: 'POST',
      body: JSON.stringify(
        setupToken ? { username, email, password, setup_token: setupToken } : { username, email, password },
      ),
    }),
  login: (username: string, password: string, rememberMe?: boolean) =>
    request<AuthLoginResponse>('/users/login', {
      method: 'POST',
      body: JSON.stringify({ username, password, remember_me: rememberMe }),
    }),
  verifyMfa: (username: string, code: string, backup = false) =>
    request<AuthLoginResponse>('/users/mfa/verify', {
      method: 'POST',
      body: JSON.stringify({ username, code, backup }),
    }),
  me: (options?: { omitBearer?: boolean }) => request<Me>('/users/me', options),
  refreshSession: () => request<{ user_id: number; remember_me: boolean; refreshed: boolean }>(
    '/users/me/session/refresh', { method: 'POST', omitBearer: true },
  ),
  // Sudo mode: the same session re-issued for ten minutes, answered like
  // `login`. `request` calls the prompt that calls this when a route answers
  // `reason: sudo_required`.
  sudo: (confirmation: SudoConfirmation) =>
    request<AuthLoginResponse>('/users/me/sudo', {
      method: 'POST',
      body: JSON.stringify(confirmation),
    }),
  // Sudo mode for an account whose password lives with its provider: the
  // browser goes to `authorize_url`, signs in there again, and comes back to
  // `returnTo` with a session in sudo mode.
  reauthenticateSso: (slug: string, returnTo: string) =>
    request<{ authorize_url: string }>(`/auth/sso/${encodeURIComponent(slug)}/reauthenticate`, {
      method: 'POST',
      body: JSON.stringify({ return_to: returnTo }),
    }),
  // Signs every other session out; this one continues with the token in the
  // answer, which the HttpOnly cookie already carries.
  changePassword: (currentPassword: string, newPassword: string) =>
    request<AuthLoginResponse>('/users/me/password', {
      method: 'PUT',
      body: JSON.stringify({ current_password: currentPassword, new_password: newPassword }),
    }),
  // The second half of a login that answered `password_change_required`.
  setInitialPassword: (login: string, password: string, newPassword: string, rememberMe?: boolean) =>
    request<AuthLoginResponse>('/users/password/initial', {
      method: 'POST',
      body: JSON.stringify({ login, password, new_password: newPassword, remember_me: rememberMe }),
    }),
  // `null` clears a field; leaving a key out keeps it.
  updateProfile: (data: { display_name?: string | null; bio?: string | null }) =>
    request<Me>('/users/me', {
      method: 'PATCH',
      body: JSON.stringify(data),
    }),
  requestEmailChange: (email: string, password: string) =>
    request<{ status: string; message: string }>('/users/me/email', {
      method: 'POST',
      body: JSON.stringify({ email, password }),
    }),
  requestEmailVerification: () =>
    request<{ status: string; message: string }>('/users/me/email/verify', {
      method: 'POST',
    }),
  confirmEmail: (token: string) =>
    request<ConfirmEmailResponse>('/users/verify-email', {
      method: 'POST',
      body: JSON.stringify({ token }),
    }),
  // A local account confirms with its password; one that signs in through a
  // provider types its username instead.
  deleteAccount: (confirmation: { password?: string; confirm_username?: string }) =>
    request<{ deleted: boolean }>('/users/me', {
      method: 'DELETE',
      body: JSON.stringify(confirmation),
      timeoutMs: NO_TIMEOUT,
    }),
  uploadAvatar: (image: Blob) =>
    request<{ avatar_url: string }>('/users/me/avatar', {
      method: 'PUT',
      headers: { 'Content-Type': 'application/octet-stream' },
      body: image,
    }),
  deleteAvatar: () =>
    request<void>('/users/me/avatar', { method: 'DELETE' }),
  forgotPassword: (email: string) =>
    request<{ message: string }>('/users/forgot-password', {
      method: 'POST',
      body: JSON.stringify({ email }),
    }),
  // Answers with `mfa_required` and an empty token for an account that has a
  // second factor: the reset changes the password, the session comes from
  // `verifyMfa`. Same shape as `login`, so the same handling applies.
  resetPassword: (token: string, newPassword: string) =>
    request<AuthLoginResponse>('/users/reset-password', {
      method: 'POST',
      body: JSON.stringify({ token, new_password: newPassword }),
    }),
  async logout(): Promise<{ logged_out: boolean }> {
    const hadBearer = getToken() !== null;
    try {
      return await request<{ logged_out: boolean }>('/users/logout', { method: 'POST' });
    } catch (cause) {
      if (!isEndedSession(cause)) throw cause;
      if (!hadBearer) return { logged_out: true };
    }
    // A rejected bearer says nothing about a newer HttpOnly cookie. Revoke
    // that session too before confirming logout. Never retry other mutations.
    try {
      return await request<{ logged_out: boolean }>('/users/logout', {
        method: 'POST',
        omitBearer: true,
      });
    } catch (cause) {
      if (isEndedSession(cause)) return { logged_out: true };
      throw cause;
    }
  },
  listSsoProviders: () =>
    request<PublicSsoProvider[]>('/auth/sso/providers'),
  ssoAuthorizeUrl: (slug: string, rememberMe?: boolean) =>
    withApiBase(`/auth/sso/${encodeURIComponent(slug)}${rememberMe === undefined ? '' : `?remember_me=${rememberMe}`}`),
  listSsoLinks: () => request<SsoLink[]>('/users/me/sso'),
  listImportedAuthorship: () =>
    request<ClaimableImportedRepository[]>('/users/me/imported-authorship'),
  claimImportedAuthorship: (repositories: number[]) =>
    request<ImportedAuthorshipClaim>('/users/me/imported-authorship/claim', {
      method: 'POST',
      body: JSON.stringify({ repositories }),
    }),
  // Starts linking a provider to the signed-in account. The browser then goes
  // to `authorize_url`; the provider's callback attaches the identity to this
  // account and comes back to `/settings/security?sso_linked=<slug>`. A first
  // sign-in through a provider never joins an existing account by itself.
  linkSso: (slug: string) =>
    request<{ authorize_url: string }>(`/auth/sso/${encodeURIComponent(slug)}/link`, {
      method: 'POST',
    }),
  unlinkSso: (slug: string) =>
    request<{ unlinked: boolean }>(`/auth/sso/${encodeURIComponent(slug)}/unlink`, {
      method: 'DELETE',
    }),
};
