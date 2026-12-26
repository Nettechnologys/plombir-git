import { request } from './_base.svelte';
import { NO_TIMEOUT } from './timeouts';
import { buildUserRef } from './userRef';
import { pathSegment } from './repoPath';

export type OrganizationVisibility = 'public' | 'private';
export type OrganizationMemberRole = 'owner' | 'admin' | 'member';
export type TeamPermission = 'read' | 'write' | 'admin';
export type TeamMemberRole = 'member' | 'maintainer';

export interface Organization {
  id: number;
  name: string;
  display_name: string | null;
  description: string | null;
  owner_id: number;
  visibility: OrganizationVisibility;
  created_at: string;
  updated_at: string;
}

export interface OrganizationMember {
  id: number;
  org_id: number;
  user_id: number;
  /** `null` when the membership row outlives the account it names. */
  username: string | null;
  display_name: string | null;
  role: OrganizationMemberRole;
  created_at: string;
}

export interface OrganizationTeam {
  id: number;
  org_id: number;
  name: string;
  description: string | null;
  permission: TeamPermission;
  created_at: string;
  updated_at: string;
}

export interface TeamMember {
  id: number;
  team_id: number;
  user_id: number;
  /** `null` when the membership row outlives the account it names. */
  username: string | null;
  display_name: string | null;
  role: TeamMemberRole;
  created_at: string;
}

export interface OrganizationUpdatePayload {
  display_name: string;
  description: string;
  visibility: OrganizationVisibility;
}

export const orgs = {
  list: (userId?: number) =>
    request<Organization[]>(`/orgs${userId ? `?user_id=${userId}` : ''}`),
  get: (name: string) =>
    request<Organization>(`/orgs/${pathSegment(name)}`),
  create: (name: string, displayName?: string, description?: string, visibility?: OrganizationVisibility) =>
    request<Pick<Organization, 'id' | 'name' | 'display_name' | 'visibility'>>('/orgs', {
      method: 'POST',
      body: JSON.stringify({ name, display_name: displayName, description, visibility }),
    }),
  update: (name: string, data: OrganizationUpdatePayload) =>
    request<Organization>(`/orgs/${pathSegment(name)}`, {
      method: 'PATCH',
      body: JSON.stringify(data),
    }),
  delete: (name: string) =>
    request<{ deleted: boolean }>(`/orgs/${pathSegment(name)}`, { method: 'DELETE', timeoutMs: NO_TIMEOUT }),
  listMembers: (name: string) =>
    request<OrganizationMember[]>(`/orgs/${pathSegment(name)}/members`),
  // The owner types a name, not a row key: there is no endpoint on this
  // instance that would let them turn one into the other.
  addMember: (name: string, user: string | number, role?: OrganizationMemberRole) => {
    const ref = buildUserRef(user);
    if (ref === null) return Promise.reject(new Error('A user is required.'));
    return request<OrganizationMember>(`/orgs/${pathSegment(name)}/members`, {
      method: 'POST',
      body: JSON.stringify({ ...ref, role: role || 'member' }),
    });
  },
  removeMember: (name: string, userId: number) =>
    request<{ removed: boolean }>(`/orgs/${pathSegment(name)}/members/${userId}`, { method: 'DELETE' }),
  listTeams: (name: string) =>
    request<OrganizationTeam[]>(`/orgs/${pathSegment(name)}/teams`),
  createTeam: (name: string, teamName: string, description?: string, permission?: TeamPermission) =>
    request<OrganizationTeam>(`/orgs/${pathSegment(name)}/teams`, {
      method: 'POST',
      body: JSON.stringify({ name: teamName, description, permission: permission || 'read' }),
    }),
  deleteTeam: (name: string, teamId: number) =>
    request<{ deleted: boolean }>(`/orgs/${pathSegment(name)}/teams/${teamId}`, { method: 'DELETE' }),
  listTeamMembers: (name: string, teamId: number) =>
    request<TeamMember[]>(`/orgs/${pathSegment(name)}/teams/${teamId}/members`),
  addTeamMember: (name: string, teamId: number, user: string | number, role?: TeamMemberRole) => {
    const ref = buildUserRef(user);
    if (ref === null) return Promise.reject(new Error('A user is required.'));
    return request<TeamMember>(`/orgs/${pathSegment(name)}/teams/${teamId}/members`, {
      method: 'POST',
      body: JSON.stringify({ ...ref, role: role || 'member' }),
    });
  },
  removeTeamMember: (name: string, teamId: number, userId: number) =>
    request<{ removed: boolean }>(`/orgs/${pathSegment(name)}/teams/${teamId}/members/${userId}`, { method: 'DELETE' }),
};
