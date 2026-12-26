import type { OrganizationUpdatePayload, OrganizationVisibility } from './orgs';

export interface OrganizationEditFormState {
  displayName: string;
  description: string;
  visibility: OrganizationVisibility;
  /** Only when the owner changed it: absent leaves the setting alone. */
  membersCanCreateRepos?: boolean;
}

export function buildOrganizationUpdatePayload(
  form: OrganizationEditFormState,
): OrganizationUpdatePayload {
  return {
    display_name: form.displayName.trim(),
    description: form.description.trim(),
    visibility: form.visibility,
    ...(form.membersCanCreateRepos === undefined
      ? {}
      : { members_can_create_repos: form.membersCanCreateRepos }),
  };
}
