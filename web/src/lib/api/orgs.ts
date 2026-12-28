import { request } from './_base.svelte';
import { NO_TIMEOUT } from './timeouts';
import { buildUserRef } from './userRef';
import { pathSegment } from './repoPath';
import type { LeftAccess, RunsStopping } from './leftAccess';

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
  /** Whether plain members may create repositories here; only an owner is told. */
  members_can_create_repos?: boolean;
  /** The viewer's own role; absent for somebody who is not a member. */
  viewer_role?: OrganizationMemberRole;
  /** Whether the viewer may create, fork, transfer or import repositories here. */
  viewer_can_create_repositories?: boolean;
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
  /** An owner's to send; the server refuses the whole request to anybody else. */
  members_can_create_repos?: boolean;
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
  changeMemberRole: (name: string, userId: number, role: OrganizationMemberRole) =>
    request<OrganizationMember & RunsStopping>(`/orgs/${pathSegment(name)}/members/${userId}`, {
      method: 'PATCH',
      body: JSON.stringify({ role }),
    }),
  /** `changeMemberRole`, taking along what `memberLeftAccess` lists for `role`. */
  changeMemberRoleWithLeftAccess: (name: string, userId: number, role: OrganizationMemberRole) =>
    request<OrganizationMember & { revoked: LeftAccess['left'] } & RunsStopping>(
      `/orgs/${pathSegment(name)}/members/${userId}?revoke_left_access=true`,
      { method: 'PATCH', body: JSON.stringify({ role }) },
    ),
  leave: (name: string) =>
    request<{ left: boolean }>(`/orgs/${pathSegment(name)}/membership`, { method: 'DELETE' }),
  /** What the viewer leaves behind by leaving. */
  ownLeftAccess: (name: string) =>
    request<LeftAccess>(`/orgs/${pathSegment(name)}/membership/left-access`),
  /** `leave`, taking along what `ownLeftAccess` lists as the viewer's to take. */
  leaveWithLeftAccess: (name: string) =>
    request<{ left: boolean; revoked: LeftAccess['left'] } & RunsStopping>(
      `/orgs/${pathSegment(name)}/membership?revoke_left_access=true`,
      { method: 'DELETE' },
    ),
  removeMember: (name: string, userId: number) =>
    request<{ removed: boolean } & RunsStopping>(`/orgs/${pathSegment(name)}/members/${userId}`, { method: 'DELETE' }),
  /** What `userId` leaves behind in the organization and its repositories: removed, or left with `role`. */
  memberLeftAccess: (name: string, userId: number, role?: OrganizationMemberRole) =>
    request<LeftAccess>(
      `/orgs/${pathSegment(name)}/members/${userId}/left-access${role ? `?role=${role}` : ''}`,
    ),
  /** `removeMember`, taking along what `memberLeftAccess` lists. */
  removeMemberWithLeftAccess: (name: string, userId: number) =>
    request<{ removed: boolean; revoked: LeftAccess['left'] } & RunsStopping>(
      `/orgs/${pathSegment(name)}/members/${userId}?revoke_left_access=true`,
      { method: 'DELETE' },
    ),
  listTeams: (name: string) =>
    request<OrganizationTeam[]>(`/orgs/${pathSegment(name)}/teams`),
  createTeam: (name: string, teamName: string, description?: string, permission?: TeamPermission) =>
    request<OrganizationTeam>(`/orgs/${pathSegment(name)}/teams`, {
      method: 'POST',
      body: JSON.stringify({ name: teamName, description, permission: permission || 'read' }),
    }),
  deleteTeam: (name: string, teamId: number) =>
    request<{ deleted: boolean } & RunsStopping>(`/orgs/${pathSegment(name)}/teams/${teamId}`, { method: 'DELETE' }),
  /** What the members of a team leave behind without it. */
  teamLeftAccess: (name: string, teamId: number) =>
    request<LeftAccess>(`/orgs/${pathSegment(name)}/teams/${teamId}/left-access`),
  /** `deleteTeam`, taking along what `teamLeftAccess` lists. */
  deleteTeamWithLeftAccess: (name: string, teamId: number) =>
    request<{ deleted: boolean; revoked: LeftAccess['left'] } & RunsStopping>(
      `/orgs/${pathSegment(name)}/teams/${teamId}?revoke_left_access=true`,
      { method: 'DELETE' },
    ),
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
    request<{ removed: boolean } & RunsStopping>(`/orgs/${pathSegment(name)}/teams/${teamId}/members/${userId}`, { method: 'DELETE' }),
  /** What `userId` leaves behind without their seat in the team. */
  teamMemberLeftAccess: (name: string, teamId: number, userId: number) =>
    request<LeftAccess>(`/orgs/${pathSegment(name)}/teams/${teamId}/members/${userId}/left-access`),
  /** `removeTeamMember`, taking along what `teamMemberLeftAccess` lists. */
  removeTeamMemberWithLeftAccess: (name: string, teamId: number, userId: number) =>
    request<{ removed: boolean; revoked: LeftAccess['left'] } & RunsStopping>(
      `/orgs/${pathSegment(name)}/teams/${teamId}/members/${userId}?revoke_left_access=true`,
      { method: 'DELETE' },
    ),
};
