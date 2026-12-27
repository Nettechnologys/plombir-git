import { request, qs, type PaginatedResponse } from './_base.svelte';
import { NO_TIMEOUT } from './timeouts';
import { pathSegment } from './repoPath';
import type { RunsStopping } from './leftAccess';

export interface AdminUser {
  id: number;
  username: string;
  email: string;
  display_name: string | null;
  avatar_url: string | null;
  bio: string | null;
  is_admin: boolean;
  is_active: boolean;
  auth_provider: string;
  /** Whether a TOTP factor is enrolled — what the "Reset MFA" action needs. */
  mfa_enabled?: boolean;
  last_login_at: string | null;
  login_attempts: number;
  locked_until: string | null;
  created_at: string;
}

export interface AdminOrg {
  id: number;
  name: string;
  display_name: string | null;
  description: string | null;
  owner_id: number;
  /** `null` when the owner id resolves to no account; the column falls back to the number. */
  owner_username: string | null;
  owner_display_name: string | null;
  /** `false` when only bots or blocked accounts hold the `owner` role, so nobody can manage it. */
  has_person_owner: boolean;
  visibility: string;
  created_at: string;
  updated_at: string;
}

export interface UpdateUserData {
  /** `null` clears the stored name; leaving the key out keeps it. */
  display_name?: string | null;
  /** `null` clears the stored bio; leaving the key out keeps it. */
  bio?: string | null;
  is_admin?: boolean;
  is_active?: boolean;
}

export interface AuditLogEntry {
  id: number;
  user_id: number | null;
  username: string | null;
  action: string;
  resource_type: string | null;
  resource_id: number | null;
  resource_name: string | null;
  ip_address: string | null;
  details: string | null;
  created_at: string;
}

export interface AuditLogResponse {
  total: number;
  page: number;
  per_page: number;
  logs: AuditLogEntry[];
}

export interface AuditLogQuery {
  page?: number;
  per_page?: number;
  user_id?: number;
  action?: string;
  resource_type?: string;
  start_time?: string;
  end_time?: string;
}

export interface LoginAttemptEntry {
  id: number;
  user_id: number | null;
  username: string;
  auth_provider: string;
  ip_address: string | null;
  user_agent: string | null;
  success: boolean;
  failure_reason: string | null;
  created_at: string;
}

export interface LoginAttemptResponse {
  total: number;
  page: number;
  per_page: number;
  attempts: LoginAttemptEntry[];
}

export interface LoginAttemptQuery {
  page?: number;
  per_page?: number;
  username?: string;
  auth_provider?: string;
  success?: boolean;
  start_time?: string;
  end_time?: string;
}

export interface AdminSettings {
  maintenance_mode: boolean;
  banner_message: string | null;
  banner_type: 'info' | 'warning' | 'error';
}

/// The provider kinds `validate_sso_provider_request` accepts, spelled out so a
/// typo in the admin form is a compile error rather than a `400` the operator
/// discovers. `oidc` is not a synonym of `oauth2`: only `oidc` reads
/// `discovery_url`; `oauth2` resolves its endpoints from the built-in table.
export type SsoProviderType = 'oauth2' | 'oidc' | 'ldap';

export interface AdminSsoProvider {
  id: number;
  name: string;
  slug: string;
  provider_type: SsoProviderType;
  client_id: string | null;
  discovery_url: string | null;
  scopes: string | null;
  ldap_host: string | null;
  ldap_port: number | null;
  ldap_bind_dn: string | null;
  ldap_base_dn: string | null;
  ldap_user_filter: string | null;
  enabled: boolean;
  auto_provision: boolean;
  allowed_email_domains: string | null;
  icon_url: string | null;
  created_at: string;
  updated_at: string;
}

export interface SsoProviderPayload {
  name: string;
  slug: string;
  provider_type?: SsoProviderType;
  client_id?: string;
  client_secret?: string;
  discovery_url?: string;
  scopes?: string;
  ldap_host?: string;
  ldap_port?: number;
  ldap_bind_dn?: string;
  ldap_bind_password?: string;
  ldap_base_dn?: string;
  ldap_user_filter?: string;
  enabled?: boolean;
  /** May a first login through this provider create an account? */
  auto_provision?: boolean;
  /** Comma-separated email domains that may be provisioned; empty clears the list. */
  allowed_email_domains?: string;
  icon_url?: string;
}

export const admin = {
  /** `q`: every word stands in the username, the display name or the address. */
  listUsers: (page?: number, perPage?: number, q?: string) =>
    request<PaginatedResponse<AdminUser>>(`/admin/users${qs({ page, per_page: perPage, q })}`),
  getUser: (id: number) =>
    request<AdminUser>(`/admin/users/${id}`),
  updateUser: (id: number, data: UpdateUserData) =>
    request<AdminUser & RunsStopping>(`/admin/users/${id}`, {
      method: 'PATCH',
      body: JSON.stringify(data),
    }),
  // The generated password comes back once, here; the account must replace
  // it at its first sign-in.
  createUser: (data: { username: string; email: string; display_name?: string; is_admin?: boolean }) =>
    request<{ user: AdminUser; temporary_password: string }>('/admin/users', {
      method: 'POST',
      body: JSON.stringify(data),
    }),
  resetUserPassword: (id: number) =>
    request<{ temporary_password: string }>(`/admin/users/${id}/password-reset`, {
      method: 'POST',
    }),
  unlockUser: (id: number) =>
    request<AdminUser>(`/admin/users/${id}/unlock`, { method: 'POST' }),
  // Takes every second factor (authenticator, backup codes, passkeys) off an
  // account whose owner is locked out and signs its sessions out. Needs sudo
  // mode, which `request` asks for when the server says so.
  resetUserMfa: (id: number) =>
    request<AdminUser>(`/admin/users/${id}/mfa/reset`, { method: 'POST' }),
  deleteUser: (id: number) =>
    request<{ deleted: boolean } & RunsStopping>(`/admin/users/${id}`, { method: 'DELETE', timeoutMs: NO_TIMEOUT }),
  listOrgs: (page?: number, perPage?: number) =>
    request<PaginatedResponse<AdminOrg>>(`/admin/orgs${qs({ page, per_page: perPage })}`),
  getOrg: (name: string) =>
    request<AdminOrg>(`/admin/orgs/${pathSegment(name)}`),
  deleteOrg: (name: string) =>
    request<{ deleted: boolean }>(`/admin/orgs/${pathSegment(name)}`, { method: 'DELETE', timeoutMs: NO_TIMEOUT }),
  listAuditLogs: (query?: AuditLogQuery) =>
    request<AuditLogResponse>(`/admin/audit/logs${qs({
      page: query?.page,
      per_page: query?.per_page,
      user_id: query?.user_id,
      action: query?.action,
      resource_type: query?.resource_type,
      start_time: query?.start_time,
      end_time: query?.end_time,
    })}`),
  getAuditLog: (id: number) =>
    request<AuditLogEntry>(`/admin/audit/logs/${id}`),
  listLoginAttempts: (query?: LoginAttemptQuery) =>
    request<LoginAttemptResponse>(`/admin/login-attempts${qs({
      page: query?.page,
      per_page: query?.per_page,
      username: query?.username,
      auth_provider: query?.auth_provider,
      success: query?.success,
      start_time: query?.start_time,
      end_time: query?.end_time,
    })}`),
  getSettings: () =>
    request<AdminSettings>('/admin/settings'),
  updateSettings: (payload: Partial<AdminSettings>) =>
    request<AdminSettings>('/admin/settings', {
      method: 'PATCH',
      body: JSON.stringify(payload),
    }),
  listSsoProviders: () =>
    request<AdminSsoProvider[]>('/admin/sso/providers'),
  createSsoProvider: (payload: SsoProviderPayload) =>
    request<AdminSsoProvider>('/admin/sso/providers', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),
  updateSsoProvider: (id: number, payload: SsoProviderPayload) =>
    request<AdminSsoProvider>(`/admin/sso/providers/${id}`, {
      method: 'PATCH',
      body: JSON.stringify(payload),
    }),
  deleteSsoProvider: (id: number) =>
    request<{ deleted: boolean }>(`/admin/sso/providers/${id}`, { method: 'DELETE' }),
  testSsoProvider: (id: number) =>
    request<{ ok: boolean; message: string }>(`/admin/sso/providers/${id}/test`, {
      method: 'POST',
    }),
};
