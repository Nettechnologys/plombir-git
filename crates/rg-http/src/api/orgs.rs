//! REST API handlers for organizations and teams.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::api::agent_runs::withdrawn_answer;
use crate::api::auth::AuthUser;
use crate::api::collaborators::with_revoked;
use crate::api::user_ref::{accounts_by_id, UserRef};
use crate::error::AppError;
use crate::AppState;

// ── Response types ───────────────────────────────────────────

#[derive(Serialize)]
struct OrgResponse {
    id: i64,
    name: String,
    display_name: Option<String>,
    description: Option<String>,
    owner_id: i64,
    visibility: String,
    created_at: String,
    updated_at: String,
    /// The owners' setting, shown to them alone; everybody else is told what
    /// it means for them, below.
    #[serde(skip_serializing_if = "Option::is_none")]
    members_can_create_repos: Option<bool>,
    /// The caller's own role. Left out for a caller who is not a member.
    #[serde(skip_serializing_if = "Option::is_none")]
    viewer_role: Option<String>,
    /// Whether the caller may bring repositories in, so a client offers the
    /// choice by the rule the server applies rather than by a copy of it.
    #[serde(skip_serializing_if = "Option::is_none")]
    viewer_can_create_repositories: Option<bool>,
}

/// A membership row, named.
///
/// `user_id` alone is what the page had to render, and it rendered it as
/// "User #3" — a member list that cannot tell its reader who is in the
/// organization (card_cb9f71672b11). The name travels with the row rather than
/// being looked up per entry by the client, which has no endpoint to look it
/// up with.
///
/// `username` is `Option` because the row, not the account, is the thing this
/// endpoint is listing: an id that resolves to nothing is a membership that
/// exists and must stay visible, unnamed, instead of quietly vanishing from
/// the list that is supposed to answer "who has access".
#[derive(Serialize)]
struct OrgMemberResponse {
    id: i64,
    org_id: i64,
    user_id: i64,
    username: Option<String>,
    display_name: Option<String>,
    role: String,
    created_at: String,
}

#[derive(Serialize)]
struct TeamResponse {
    id: i64,
    org_id: i64,
    name: String,
    description: Option<String>,
    permission: String,
    created_at: String,
    updated_at: String,
}

/// A team membership row, named. Same reasoning as [`OrgMemberResponse`].
#[derive(Serialize)]
struct TeamMemberResponse {
    id: i64,
    team_id: i64,
    user_id: i64,
    username: Option<String>,
    display_name: Option<String>,
    role: String,
    created_at: String,
}

#[derive(Deserialize)]
pub struct CreateOrgRequest {
    name: String,
    display_name: Option<String>,
    description: Option<String>,
    visibility: Option<String>,
}

#[derive(Deserialize)]
pub struct UpdateOrgRequest {
    display_name: Option<String>,
    description: Option<String>,
    visibility: Option<String>,
    /// Whether plain members may create, fork, transfer and import
    /// repositories here. An owner's to change.
    members_can_create_repos: Option<bool>,
}

/// Who to let into the organization, and as what.
///
/// The account is named through [`UserRef`], so `username` and `email` work
/// here exactly as they already did on the repository collaborator endpoint.
/// A body that sends `user_id` still works — this widened what the endpoint
/// accepts, it did not replace it.
#[derive(Deserialize)]
pub struct AddOrgMemberRequest {
    #[serde(flatten)]
    user: UserRef,
    role: Option<String>,
}

/// The role a member is to hold from now on.
#[derive(Deserialize)]
pub struct ChangeOrgMemberRoleRequest {
    role: String,
}

#[derive(Deserialize)]
pub struct CreateTeamRequest {
    name: String,
    description: Option<String>,
    permission: Option<String>,
}

/// Who to put on the team, and as what. Same three names as
/// [`AddOrgMemberRequest`].
#[derive(Deserialize)]
pub struct AddTeamMemberRequest {
    #[serde(flatten)]
    user: UserRef,
    role: Option<String>,
}

// ── Organization handlers ────────────────────────────────────

/// POST /api/v1/orgs
#[utoipa::path(
    post,
    path = "/orgs",
    tag = "Organizations",
    request_body(content = serde_json::Value),
    responses(
        (status = 201, description = "Created", body = serde_json::Value),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "The caller is a bot, which cannot own an organization", body = serde_json::Value),
        (status = 409, description = "That organization name is already taken", body = serde_json::Value),
        (status = 502, description = "A configured directory is unavailable", body = serde_json::Value),
    ),
)]
pub async fn create_org(
    State(state): State<AppState>,
    AuthUser(user_id): AuthUser,
    headers: HeaderMap,
    Json(body): Json<CreateOrgRequest>,
) -> impl IntoResponse {
    // The organization is the *resource*, never the actor. This file used to
    // pass `&org.name` (and, on create, `&body.name`) into the actor column —
    // one call site even said so: "username not available, use org name". The
    // admin journal renders that column as who acted, so `acme-corp (#3)` read
    // as a person doing things (card_fcc07f8d1505). The org's name is recorded
    // where it belongs, as `resource_name`, a few lines below.
    let audit_actor = match rg_core::audit::AuditActor::resolve(&state.db, user_id).await {
        Ok(actor) => actor,
        Err(error) => return AppError::from(error).into_response(),
    };
    let visibility = body.visibility.as_deref().unwrap_or("public");

    match rg_core::org::create_org(
        &state.db,
        rg_core::user::service::LdapDirectories {
            encryption_key: &state.encryption_key,
            transport_policy: &state.ldap_transport_policy,
        },
        &body.name,
        body.display_name.as_deref(),
        body.description.as_deref(),
        user_id,
        visibility,
    )
    .await
    {
        Ok(org) => {
            // Record audit log
            let details = serde_json::json!({
                "name": body.name,
                "display_name": body.display_name,
                "visibility": visibility
            });
            rg_core::audit::record(
                &state.db,
                &audit_actor,
                "org.create",
                Some("org"),
                Some(org.id),
                Some(&org.name),
                Some(&headers),
                Some(details),
            )
            .await;

            (
                StatusCode::CREATED,
                Json(serde_json::json!({
                    "id": org.id,
                    "name": org.name,
                    "display_name": org.display_name,
                    "visibility": org.visibility,
                })),
            )
                .into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// GET /api/v1/orgs/:name
#[utoipa::path(
    get,
    path = "/orgs/{name}",
    tag = "Organizations",
    params(
        ("name" = String, Path, description = "name"),
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn get_org(
    State(state): State<AppState>,
    OrgRead { org, .. }: OrgRead,
    headers: HeaderMap,
) -> impl IntoResponse {
    // `OrgRead` has decided; this only asks what else to say to a member.
    let role = match super::auth::extract_user_id(&headers, &state.jwt_secret) {
        Some(viewer) => match member_role(&state.db, &org, viewer).await {
            Ok(role) => role,
            Err(error) => return AppError::from(error).into_response(),
        },
        None => None,
    };
    Json(org_to_response(&org, role)).into_response()
}

/// GET /api/v1/orgs
/// List organizations for the authenticated user.
#[utoipa::path(
    get,
    path = "/orgs",
    tag = "Organizations",
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn list_orgs(
    State(state): State<AppState>,
    AuthUser(user_id): AuthUser,
) -> impl IntoResponse {
    match rg_core::org::list_user_orgs_with_roles(&state.db, user_id).await {
        Ok(orgs) => {
            let resp: Vec<OrgResponse> = orgs
                .into_iter()
                .map(|(org, role)| org_to_response(&org, Some(role)))
                .collect();
            Json(resp).into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// PATCH /api/v1/orgs/:name
#[utoipa::path(
    patch,
    path = "/orgs/{name}",
    tag = "Organizations",
    params(
        ("name" = String, Path, description = "name"),
    ),
    request_body(content = serde_json::Value),
    responses(
        (status = 200, description = "Updated", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Forbidden", body = serde_json::Value),
    ),
)]
pub async fn update_org(
    State(state): State<AppState>,
    // Ahead of `Json<_>` because it has to run ahead of it: the gate used to be
    // the first three statements of this body, which put it *behind* the
    // deserializer, and an anonymous caller was told its payload was malformed
    // instead of being turned away — a rejection that doubles as a schema
    // oracle. As an argument it runs first, and forgetting it is a compile error.
    OrgAdmin { org, actor_id }: OrgAdmin,
    fresh_proof: Result<super::auth::SudoUser, AppError>,
    headers: HeaderMap,
    Json(body): Json<UpdateOrgRequest>,
) -> impl IntoResponse {
    // An admin runs the organization; whether its members may add to it is the
    // owners' decision, so the whole patch is refused to anybody else.
    let role = match member_role(&state.db, &org, actor_id).await {
        Ok(role) => role,
        Err(error) => return AppError::from(error).into_response(),
    };
    if body.members_can_create_repos.is_some() && role.as_deref() != Some("owner") {
        return AppError::forbidden(
            "only an organization owner may change `members_can_create_repos`",
        )
        .into_response();
    }
    // Either field can change access, including in a racing write. Preserve
    // ordinary metadata edits while requiring proof for every such patch.
    if body.visibility.is_some() || body.members_can_create_repos.is_some() {
        if let Err(refusal) = fresh_proof {
            return refusal.into_response();
        }
    }

    // The organization is the *resource*, never the actor. This file used to
    // pass `&org.name` (and, on create, `&body.name`) into the actor column —
    // one call site even said so: "username not available, use org name". The
    // admin journal renders that column as who acted, so `acme-corp (#3)` read
    // as a person doing things (card_fcc07f8d1505). The org's name is recorded
    // where it belongs, as `resource_name`, a few lines below.
    let audit_actor = match rg_core::audit::AuditActor::resolve(&state.db, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return AppError::from(error).into_response(),
    };
    match rg_core::org::update_org(
        &state.db,
        Some(actor_id),
        org.id,
        body.display_name.as_deref(),
        body.description.as_deref(),
        body.visibility.as_deref(),
        body.members_can_create_repos,
    )
    .await
    {
        Ok(updated) => {
            let details = serde_json::json!({
                "name": org.name,
                "display_name": body.display_name,
                "visibility": body.visibility,
                "members_can_create_repos": body.members_can_create_repos
            });
            rg_core::audit::record(
                &state.db,
                &audit_actor,
                "org.update",
                Some("org"),
                Some(org.id),
                Some(&org.name),
                Some(&headers),
                Some(details),
            )
            .await;
            Json(org_to_response(&updated, role)).into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// DELETE /api/v1/orgs/:name
#[utoipa::path(
    delete,
    path = "/orgs/{name}",
    tag = "Organizations",
    params(
        ("name" = String, Path, description = "name"),
    ),
    responses(
        (status = 200, description = "Deleted", body = serde_json::Value),
        (status = 204, description = "No content"),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Forbidden", body = serde_json::Value),
    ),
)]
pub async fn delete_org(
    State(state): State<AppState>,
    // Deleting an organization is owner-only, and the owners are the members
    // holding the `owner` role — decided here, by the gate, because the core
    // service may not read membership. It used to be decided there instead,
    // against `organizations.owner_id`: a creator removed from the
    // organization could still delete it, and an owner-role member could not.
    OrgOwner { org, actor_id }: OrgOwner,
    super::auth::SudoUser(_): super::auth::SudoUser,
    headers: HeaderMap,
) -> impl IntoResponse {
    // The organization is the *resource*, never the actor. This file used to
    // pass `&org.name` (and, on create, `&body.name`) into the actor column —
    // one call site even said so: "username not available, use org name". The
    // admin journal renders that column as who acted, so `acme-corp (#3)` read
    // as a person doing things (card_fcc07f8d1505). The org's name is recorded
    // where it belongs, as `resource_name`, a few lines below.
    let audit_actor = match rg_core::audit::AuditActor::resolve(&state.db, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return AppError::from(error).into_response(),
    };
    let audit = rg_core::audit::AuditEvent::new(
        &audit_actor,
        "org.delete",
        Some("org"),
        Some(org.id),
        Some(&org.name),
        Some(&headers),
        Some(serde_json::json!({"name": org.name})),
    );
    // As long as its repositories take, which is longer than a browser waits:
    // cut half way, the organization would stay claimed for good (F41).
    let operation = state.clone();
    let deleted = state
        .tracked_ref_operation(async move {
            let deleted = rg_core::org::delete_org(
                &operation.db,
                &operation.repo_root,
                operation.blob_storage.as_ref(),
                operation.oci_storage.as_ref(),
                org.id,
                rg_core::org::OrgDeleteActor::Owner(actor_id),
                &audit,
            )
            .await;
            operation.notification_hub.access_changed();
            deleted
        })
        .await;
    match deleted {
        Ok(()) => Json(serde_json::json!({"deleted": true})).into_response(),
        // The refusal was the gate's. A failed lookup or a dead pool
        // underneath is ours, and must not be reported as "you are not allowed
        // to delete this organization".
        Err(e) => AppError::from(e).into_response(),
    }
}

// ── Organization Member handlers ────────────────────────────

/// GET /api/v1/orgs/:name/members
#[utoipa::path(
    get,
    path = "/orgs/{name}/members",
    tag = "Organizations",
    params(
        ("name" = String, Path, description = "name"),
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn list_org_members(
    State(state): State<AppState>,
    OrgRead { org, .. }: OrgRead,
) -> impl IntoResponse {
    match rg_core::org::list_org_members(&state.db, org.id).await {
        Ok(members) => {
            let ids: Vec<i64> = members.iter().map(|m| m.user_id).collect();
            let named = match accounts_by_id(&state.db, &ids).await {
                Ok(named) => named,
                Err(e) => return AppError::from(e).into_response(),
            };
            let resp: Vec<OrgMemberResponse> = members
                .into_iter()
                .map(|m| {
                    let user = named.get(&m.user_id);
                    OrgMemberResponse {
                        id: m.id,
                        org_id: m.org_id,
                        user_id: m.user_id,
                        username: user.map(|u| u.username.clone()),
                        display_name: user.and_then(|u| u.display_name.clone()),
                        role: m.role,
                        created_at: m.created_at.to_string(),
                    }
                })
                .collect();
            Json(resp).into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// POST /api/v1/orgs/:name/members
#[utoipa::path(
    post,
    path = "/orgs/{name}/members",
    tag = "Organizations",
    params(
        ("name" = String, Path, description = "name"),
    ),
    request_body(content = serde_json::Value),
    responses(
        (status = 201, description = "Created", body = serde_json::Value),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Forbidden", body = serde_json::Value),
        (status = 409, description = "The user is already a member; change the role instead", body = serde_json::Value),
    ),
)]
pub async fn add_org_member(
    State(state): State<AppState>,
    OrgAdmin { org, actor_id }: OrgAdmin,
    super::auth::SudoUser(_): super::auth::SudoUser,
    headers: HeaderMap,
    Json(body): Json<AddOrgMemberRequest>,
) -> impl IntoResponse {
    // The organization is the *resource*, never the actor. This file used to
    // pass `&org.name` (and, on create, `&body.name`) into the actor column —
    // one call site even said so: "username not available, use org name". The
    // admin journal renders that column as who acted, so `acme-corp (#3)` read
    // as a person doing things (card_fcc07f8d1505). The org's name is recorded
    // where it belongs, as `resource_name`, a few lines below.
    let audit_actor = match rg_core::audit::AuditActor::resolve(&state.db, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return AppError::from(error).into_response(),
    };
    let role = body.role.as_deref().unwrap_or("member");
    // Resolving before the insert is also what keeps a mistyped identifier a
    // 400: `organization_members.user_id` is a foreign key, so an id naming
    // nobody used to reach the database and come back as a constraint failure.
    let member_user = match body.user.resolve(&state.db).await {
        Ok(user) => user,
        Err(e) => return AppError::from(e).into_response(),
    };
    // Admins run the organization; owners may dispose of it. Handing out the
    // `owner` role is handing out that power, so only an owner may.
    if role == "owner" {
        if let Err(refusal) = require_owner_role(&state.db, &org, actor_id).await {
            return refusal.into_response();
        }
    }

    match rg_core::org::add_org_member(&state.db, org.id, member_user.id, role, actor_id).await {
        Ok(m) => {
            // The journal records the name too: this whole endpoint exists
            // because an owner could not find out who `#3` was, and an audit
            // entry that only says `added_user_id: 3` has the same problem.
            let details = serde_json::json!({
                "org_name": org.name,
                "added_user_id": member_user.id,
                "added_username": member_user.username,
                "role": role
            });
            rg_core::audit::record(
                &state.db,
                &audit_actor,
                "org.add_member",
                Some("org"),
                Some(org.id),
                Some(&org.name),
                Some(&headers),
                Some(details),
            )
            .await;
            announce_membership_change(
                &state,
                org.clone(),
                MembershipNotice::Org {
                    role: m.role.clone(),
                },
                member_user.id,
                actor_id,
                rg_core::collaborator::service::AccessChange::Granted,
            );
            (
                StatusCode::CREATED,
                Json(serde_json::json!({
                    "id": m.id,
                    "org_id": m.org_id,
                    "user_id": m.user_id,
                    "username": member_user.username,
                    "display_name": member_user.display_name,
                    "role": m.role,
                })),
            )
                .into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// PATCH /api/v1/orgs/:name/members/:user_id
///
/// The membership and the team seats stay; only the role changes. Before this
/// the one way to change it was to remove the member and add them again, which
/// took their teams with it.
#[utoipa::path(
    patch,
    path = "/orgs/{name}/members/{user_id}",
    tag = "Organizations",
    params(
        ("name" = String, Path, description = "name"),
        ("user_id" = i64, Path, description = "user_id"),
        ("revoke_left_access" = Option<bool>, Query, description = "Also take away what the \
          person set up with the access they lose (see …/left-access?role=). Default: false"),
    ),
    request_body(content = serde_json::Value, description = "`{ \"role\": \"owner\" | \"admin\" | \"member\" }`"),
    responses(
        (status = 200, description = "The role is changed; with `revoke_left_access`, `revoked` lists what \
          was taken away", body = serde_json::Value),
        (status = 202, description = "The same change, and an agent run that rested on it is still \
          going: `agent_runs_stopping` is true, and the run ends within a minute", body = serde_json::Value),
        (status = 400, description = "Unknown role, or a bot offered the owner role", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Only an owner gives or takes the owner role", body = serde_json::Value),
        (status = 404, description = "Organization member not found", body = serde_json::Value),
        (status = 409, description = "The member is the organization's last owner", body = serde_json::Value),
    ),
)]
pub async fn change_org_member_role(
    State(state): State<AppState>,
    OrgAdmin { org, actor_id }: OrgAdmin,
    super::auth::SudoUser(_): super::auth::SudoUser,
    Query(query): Query<super::collaborators::RemovalQuery>,
    headers: HeaderMap,
    Path((_name, user_id)): Path<(String, i64)>,
    Json(body): Json<ChangeOrgMemberRoleRequest>,
) -> impl IntoResponse {
    let audit_actor = match rg_core::audit::AuditActor::resolve(&state.db, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return AppError::from(error).into_response(),
    };
    let previous = match member_role(&state.db, &org, user_id).await {
        Ok(Some(role)) => role,
        Ok(None) => return AppError::not_found("organization member not found").into_response(),
        Err(error) => return AppError::from(error).into_response(),
    };
    // Giving the role and taking it are both an owner's; that is decided where
    // the change is made, on the roles as they are then.
    let outcome = if query.revoke_left_access {
        rg_core::left_access::change_org_member_role(
            &state.db, &org, user_id, &previous, &body.role, actor_id,
        )
        .await
        .map(|(member, revoked)| (member, Some(revoked)))
    } else {
        rg_core::org::change_org_member_role(
            &state.db, org.id, user_id, &previous, &body.role, actor_id,
        )
        .await
        .map(|member| (member, None))
    };
    let (member, revoked) = match outcome {
        Ok(changed) => changed,
        Err(error) => return AppError::from(error).into_response(),
    };
    let named = match accounts_by_id(&state.db, &[member.user_id]).await {
        Ok(mut named) => named.remove(&member.user_id),
        Err(error) => {
            // The change has committed; a name that could not be read is not a
            // reason to report it as failed.
            tracing::warn!(user_id, error = %format!("{error:#}"), "could not name the member whose role changed");
            None
        }
    };
    let mut runs = rg_core::left_access::RunsEnded::Now;
    if previous != member.role {
        let people = rg_core::left_access::who_lost_access([user_id], revoked.as_deref());
        runs = rg_core::left_access::end_runs(&state.db_pools(), &people, actor_id).await;
        rg_core::audit::record(
            &state.db,
            &audit_actor,
            "org.change_member_role",
            Some("org"),
            Some(org.id),
            Some(&org.name),
            Some(&headers),
            Some(serde_json::json!({
                "org_name": org.name,
                "member_user_id": user_id,
                "member_username": named.as_ref().map(|user| &user.username),
                "old_role": previous,
                "role": member.role,
                "revoked": revoked,
            })),
        )
        .await;
        announce_membership_change(
            &state,
            org.clone(),
            MembershipNotice::Org {
                role: member.role.clone(),
            },
            user_id,
            actor_id,
            rg_core::collaborator::service::AccessChange::Changed,
        );
    }
    withdrawn_answer(
        runs,
        with_revoked(
            serde_json::json!(OrgMemberResponse {
                id: member.id,
                org_id: member.org_id,
                user_id: member.user_id,
                username: named.as_ref().map(|user| user.username.clone()),
                display_name: named.and_then(|user| user.display_name),
                role: member.role,
                created_at: member.created_at.to_string(),
            }),
            revoked,
        ),
    )
}

/// DELETE /api/v1/orgs/:name/membership
///
/// Leaving, which is every member's own: the removal below it is an admin's,
/// so without this a plain member could only ask somebody to take them out.
#[utoipa::path(
    delete,
    path = "/orgs/{name}/membership",
    tag = "Organizations",
    params(
        ("name" = String, Path, description = "name"),
        ("revoke_left_access" = Option<bool>, Query, description = "Also take away what the \
          caller set up and may delete (see …/left-access). Default: false"),
    ),
    responses(
        (status = 200, description = "The caller left the organization; with `revoke_left_access`, `revoked` lists what \
          was taken away", body = serde_json::Value),
        (status = 202, description = "The same change, and an agent run that rested on it is still \
          going: `agent_runs_stopping` is true, and the run ends within a minute", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Fresh authentication required", body = serde_json::Value),
        (status = 404, description = "No such organization, or the caller is not a member of it", body = serde_json::Value),
        (status = 409, description = "The caller is the organization's last owner", body = serde_json::Value),
    ),
)]
pub async fn leave_org(
    State(state): State<AppState>,
    super::auth::SudoUser(user_id): super::auth::SudoUser,
    OrgRead { org }: OrgRead,
    Query(query): Query<super::collaborators::RemovalQuery>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let audit_actor = match rg_core::audit::AuditActor::resolve(&state.db, user_id).await {
        Ok(actor) => actor,
        Err(error) => return AppError::from(error).into_response(),
    };
    let outcome = if query.revoke_left_access {
        rg_core::left_access::remove_org_member(&state.db, &org, user_id, user_id)
            .await
            .map(Some)
    } else {
        rg_core::org::remove_org_member(&state.db, org.id, user_id, user_id)
            .await
            .map(|()| None)
    };
    match outcome {
        Ok(revoked) => {
            let people = rg_core::left_access::who_lost_access([user_id], revoked.as_deref());
            let runs = rg_core::left_access::end_runs(&state.db_pools(), &people, user_id).await;
            rg_core::audit::record(
                &state.db,
                &audit_actor,
                "org.leave",
                Some("org"),
                Some(org.id),
                Some(&org.name),
                Some(&headers),
                Some(serde_json::json!({ "org_name": org.name, "revoked": revoked })),
            )
            .await;
            state.notification_hub.access_changed();
            withdrawn_answer(
                runs,
                with_revoked(serde_json::json!({"left": true}), revoked),
            )
        }
        Err(error) => AppError::from(error).into_response(),
    }
}

/// GET /api/v1/orgs/:name/membership/left-access
///
/// What the caller leaves by leaving, for them to take along.
#[utoipa::path(
    get,
    path = "/orgs/{name}/membership/left-access",
    tag = "Organizations",
    params(
        ("name" = String, Path, description = "name"),
    ),
    responses(
        (status = 200, description = "`left`: what goes on working; what is `revocable` of it, \
          the caller may take along with `revoke_left_access`, and the rest is an administrator's \
          to delete. `unattributed`: what is there without anybody's name on it, told to owners \
          and admins", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 404, description = "No such organization, or the caller is not a member of it", body = serde_json::Value),
    ),
)]
pub async fn own_leftovers(
    State(state): State<AppState>,
    AuthUser(user_id): AuthUser,
    OrgRead { org }: OrgRead,
) -> impl IntoResponse {
    match member_role(&state.db, &org, user_id).await {
        Ok(Some(_)) => {}
        Ok(None) => return AppError::not_found("organization member not found").into_response(),
        Err(error) => return AppError::from(error).into_response(),
    }
    match rg_core::left_access::leaving(&state.db, &org, user_id).await {
        Ok(found) => Json(found).into_response(),
        Err(error) => AppError::from(error).into_response(),
    }
}

/// The role a member is asked about having, instead of being removed.
#[derive(Deserialize)]
pub struct RoleQuery {
    pub role: Option<String>,
}

/// GET /api/v1/orgs/:name/members/:user_id/left-access
///
/// What somebody leaves in the organization and its repositories when they are
/// removed: keys, webhooks and mirrors they set up, bots of theirs, and grants
/// of their own on single repositories. With `role`, what they had set up beyond
/// what that role gives them.
#[utoipa::path(
    get,
    path = "/orgs/{name}/members/{user_id}/left-access",
    tag = "Organizations",
    params(
        ("name" = String, Path, description = "name"),
        ("user_id" = i64, Path, description = "user_id"),
        ("role" = Option<String>, Query, description = "What the member would leave by having \
          this role: owner, admin or member. Default: by being removed"),
    ),
    responses(
        (status = 200, description = "`left`: what goes on working; what is `revocable` of it, \
          the change takes along with `revoke_left_access`. `unattributed`: what is there without \
          anybody's name on it, which it does not", body = serde_json::Value),
        (status = 400, description = "No such role", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Forbidden", body = serde_json::Value),
        (status = 404, description = "Organization not found", body = serde_json::Value),
    ),
)]
pub async fn org_member_leftovers(
    State(state): State<AppState>,
    OrgAdmin { org, .. }: OrgAdmin,
    Path((_name, user_id)): Path<(String, i64)>,
    Query(query): Query<RoleQuery>,
) -> impl IntoResponse {
    let change = match query.role.as_deref() {
        Some(role) => {
            if let Err(error) = rg_core::org::check_org_role(role) {
                return AppError::from(error).into_response();
            }
            rg_core::left_access::Change::Role(role)
        }
        None => rg_core::left_access::Change::Removed,
    };
    let place = rg_core::left_access::Place::Organization {
        id: org.id,
        name: &org.name,
    };
    match rg_core::left_access::find(&state.db, place, user_id, change).await {
        Ok(found) => Json(found).into_response(),
        Err(error) => AppError::from(error).into_response(),
    }
}

/// DELETE /api/v1/orgs/:name/members/:user_id
#[utoipa::path(
    delete,
    path = "/orgs/{name}/members/{user_id}",
    tag = "Organizations",
    params(
        ("name" = String, Path, description = "name"),
        ("user_id" = i64, Path, description = "user_id"),
        ("revoke_left_access" = Option<bool>, Query, description = "Also take away what the \
          person left in the organization and its repositories (see …/left-access). Default: \
          false"),
    ),
    responses(
        (status = 200, description = "Removed; with `revoke_left_access`, `revoked` lists what \
          was taken away", body = serde_json::Value),
        (status = 202, description = "The same change, and an agent run that rested on it is still \
          going: `agent_runs_stopping` is true, and the run ends within a minute", body = serde_json::Value),
        (status = 204, description = "No content"),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Forbidden", body = serde_json::Value),
        (status = 404, description = "Organization member not found", body = serde_json::Value),
        (status = 409, description = "The member is the organization's last owner", body = serde_json::Value),
    ),
)]
pub async fn remove_org_member(
    State(state): State<AppState>,
    OrgAdmin { org, actor_id }: OrgAdmin,
    super::auth::SudoUser(_): super::auth::SudoUser,
    headers: HeaderMap,
    Path((_name, user_id)): Path<(String, i64)>,
    Query(query): Query<super::collaborators::RemovalQuery>,
) -> impl IntoResponse {
    // The organization is the *resource*, never the actor. This file used to
    // pass `&org.name` (and, on create, `&body.name`) into the actor column —
    // one call site even said so: "username not available, use org name". The
    // admin journal renders that column as who acted, so `acme-corp (#3)` read
    // as a person doing things (card_fcc07f8d1505). The org's name is recorded
    // where it belongs, as `resource_name`, a few lines below.
    let audit_actor = match rg_core::audit::AuditActor::resolve(&state.db, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return AppError::from(error).into_response(),
    };
    // Removing an owner takes away the power to dispose of the organization,
    // so it is an owner's to do, as handing it out is. Which of the two this is
    // is decided inside, on the roles as they are when the member is removed.
    let outcome = if query.revoke_left_access {
        rg_core::left_access::remove_org_member(&state.db, &org, user_id, actor_id)
            .await
            .map(Some)
    } else {
        rg_core::org::remove_org_member(&state.db, org.id, user_id, actor_id)
            .await
            .map(|()| None)
    };
    match outcome {
        Ok(revoked) => {
            state.notification_hub.access_changed();
            let people = rg_core::left_access::who_lost_access([user_id], revoked.as_deref());
            let runs = rg_core::left_access::end_runs(&state.db_pools(), &people, actor_id).await;
            let details = serde_json::json!({
                "org_name": org.name,
                "removed_user_id": user_id,
                "revoked": revoked,
            });
            rg_core::audit::record(
                &state.db,
                &audit_actor,
                "org.remove_member",
                Some("org"),
                Some(org.id),
                Some(&org.name),
                Some(&headers),
                Some(details),
            )
            .await;
            announce_membership_change(
                &state,
                org.clone(),
                MembershipNotice::Org {
                    role: String::new(),
                },
                user_id,
                actor_id,
                rg_core::collaborator::service::AccessChange::Revoked,
            );
            withdrawn_answer(
                runs,
                match revoked {
                    Some(revoked) => serde_json::json!({ "removed": true, "revoked": revoked }),
                    None => serde_json::json!({ "removed": true }),
                },
            )
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

// ── Team handlers ────────────────────────────────────────────

/// POST /api/v1/orgs/:name/teams
#[utoipa::path(
    post,
    path = "/orgs/{name}/teams",
    tag = "Organizations",
    params(
        ("name" = String, Path, description = "name"),
    ),
    request_body(content = serde_json::Value),
    responses(
        (status = 201, description = "Created", body = serde_json::Value),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Forbidden", body = serde_json::Value),
        (status = 409, description = "The organization already has a team of that name", body = serde_json::Value),
    ),
)]
pub async fn create_team(
    State(state): State<AppState>,
    OrgAdmin { org, actor_id }: OrgAdmin,
    super::auth::SudoUser(_): super::auth::SudoUser,
    headers: HeaderMap,
    Json(body): Json<CreateTeamRequest>,
) -> impl IntoResponse {
    let permission = body.permission.as_deref().unwrap_or("read");
    // The team surface hands out access to the organization's private
    // repositories — `require_org_admin` says so itself, and
    // `rg_core::org::add_team_member` flushes the permission cache precisely
    // because it can. `org.add_member` was audited and this, the operation that
    // actually grants the repository permission, was not (card_cb0d1ca78d57).
    let audit_actor = match rg_core::audit::AuditActor::resolve(&state.db, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return AppError::from(error).into_response(),
    };

    match rg_core::org::create_team(
        &state.db,
        actor_id,
        org.id,
        &body.name,
        body.description.as_deref(),
        permission,
    )
    .await
    {
        Ok(team) => {
            rg_core::audit::record(
                &state.db,
                &audit_actor,
                "team.create",
                Some("team"),
                Some(team.id),
                Some(&team.name),
                Some(&headers),
                Some(serde_json::json!({
                    "org": org.name,
                    "org_id": org.id,
                    "permission": team.permission,
                })),
            )
            .await;
            (
                StatusCode::CREATED,
                Json(serde_json::json!({
                    "id": team.id,
                    "org_id": team.org_id,
                    "name": team.name,
                    "permission": team.permission,
                })),
            )
                .into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// GET /api/v1/orgs/:name/teams
#[utoipa::path(
    get,
    path = "/orgs/{name}/teams",
    tag = "Organizations",
    params(
        ("name" = String, Path, description = "name"),
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn list_org_teams(
    State(state): State<AppState>,
    OrgRead { org, .. }: OrgRead,
) -> impl IntoResponse {
    match rg_core::org::list_org_teams(&state.db, org.id).await {
        Ok(teams) => {
            let resp: Vec<TeamResponse> = teams
                .into_iter()
                .map(|t| TeamResponse {
                    id: t.id,
                    org_id: t.org_id,
                    name: t.name,
                    description: t.description,
                    permission: t.permission,
                    created_at: t.created_at.to_string(),
                    updated_at: t.updated_at.to_string(),
                })
                .collect();
            Json(resp).into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// GET /api/v1/orgs/:name/teams/:team_id
#[utoipa::path(
    get,
    path = "/orgs/{name}/teams/{team_id}",
    tag = "Organizations",
    params(
        ("name" = String, Path, description = "name"),
        ("team_id" = i64, Path, description = "team_id"),
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn get_team(
    State(state): State<AppState>,
    OrgRead { org, .. }: OrgRead,
    Path((_name, team_id)): Path<(String, i64)>,
) -> impl IntoResponse {
    let team = match resolve_team_in_org(&state.db, org.id, team_id).await {
        Ok(team) => team,
        Err(e) => return e.into_response(),
    };

    Json(TeamResponse {
        id: team.id,
        org_id: team.org_id,
        name: team.name,
        description: team.description,
        permission: team.permission,
        created_at: team.created_at.to_string(),
        updated_at: team.updated_at.to_string(),
    })
    .into_response()
}

/// DELETE /api/v1/orgs/:name/teams/:team_id
#[utoipa::path(
    delete,
    path = "/orgs/{name}/teams/{team_id}",
    tag = "Organizations",
    params(
        ("name" = String, Path, description = "name"),
        ("team_id" = i64, Path, description = "team_id"),
        ("revoke_left_access" = Option<bool>, Query, description = "Also take away what the \
          members set up with the access they lose (see …/left-access). Default: false"),
    ),
    responses(
        (status = 200, description = "Deleted; with `revoke_left_access`, `revoked` lists what \
          was taken away", body = serde_json::Value),
        (status = 202, description = "The same change, and an agent run that rested on it is still \
          going: `agent_runs_stopping` is true, and the run ends within a minute", body = serde_json::Value),
        (status = 204, description = "No content"),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Forbidden", body = serde_json::Value),
    ),
)]
pub async fn delete_team(
    State(state): State<AppState>,
    OrgAdmin { org, actor_id }: OrgAdmin,
    super::auth::SudoUser(_): super::auth::SudoUser,
    Query(query): Query<super::collaborators::RemovalQuery>,
    headers: HeaderMap,
    Path((_name, team_id)): Path<(String, i64)>,
) -> impl IntoResponse {
    let team = match resolve_team_in_org(&state.db, org.id, team_id).await {
        Ok(team) => team,
        Err(e) => return e.into_response(),
    };
    // The team surface hands out access to the organization's private
    // repositories — `require_org_admin` says so itself, and
    // `rg_core::org::add_team_member` flushes the permission cache precisely
    // because it can. `org.add_member` was audited and this, the operation that
    // actually grants the repository permission, was not (card_cb0d1ca78d57).
    let audit_actor = match rg_core::audit::AuditActor::resolve(&state.db, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return AppError::from(error).into_response(),
    };

    // Read before the rows go: deleting the team takes its repository access
    // from every member, and each of them is told, as a single removal is.
    let members = match rg_core::org::list_team_members(&state.db, team.id).await {
        Ok(members) => members,
        Err(error) => return AppError::from(error).into_response(),
    };

    let outcome = if query.revoke_left_access {
        rg_core::left_access::delete_team(&state.db, actor_id, &org, team.id)
            .await
            .map(Some)
    } else {
        rg_core::org::delete_team(&state.db, actor_id, team.id)
            .await
            .map(|()| None)
    };
    match outcome {
        Ok(revoked) => {
            state.notification_hub.access_changed();
            let people = rg_core::left_access::who_lost_access(
                members.iter().map(|member| member.user_id),
                revoked.as_deref(),
            );
            let runs = rg_core::left_access::end_runs(&state.db_pools(), &people, actor_id).await;
            for member in &members {
                announce_membership_change(
                    &state,
                    org.clone(),
                    MembershipNotice::Team(team.clone()),
                    member.user_id,
                    actor_id,
                    rg_core::collaborator::service::AccessChange::Revoked,
                );
            }
            rg_core::audit::record(
                &state.db,
                &audit_actor,
                "team.delete",
                Some("team"),
                Some(team.id),
                Some(&team.name),
                Some(&headers),
                Some(serde_json::json!({
                    "org": org.name,
                    "org_id": org.id,
                    "permission": team.permission,
                    "revoked": revoked,
                })),
            )
            .await;
            withdrawn_answer(
                runs,
                with_revoked(serde_json::json!({"deleted": true}), revoked),
            )
        }
        // Only the typed `NotFound` the service raises for an absent team may
        // become a `404` here; a failed delete is ours and stays a 5xx (its
        // `db: …` context would otherwise reach the body verbatim — a `404` is
        // not sanitized in `IntoResponse`).
        Err(e) => AppError::from(e).into_response(),
    }
}

/// GET /api/v1/orgs/:name/teams/:team_id/left-access
///
/// What the members of the team set up with what it gives them, and would go on
/// working without it.
#[utoipa::path(
    get,
    path = "/orgs/{name}/teams/{team_id}/left-access",
    tag = "Organizations",
    params(
        ("name" = String, Path, description = "name"),
        ("team_id" = i64, Path, description = "team_id"),
    ),
    responses(
        (status = 200, description = "`left`: what goes on working, each with the `left_by` who set it up; what is `revocable` of it, \
          the change takes along with `revoke_left_access`. `unattributed`: what is there without \
          anybody's name on it, which it does not", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Forbidden", body = serde_json::Value),
        (status = 404, description = "No such organization or team", body = serde_json::Value),
    ),
)]
pub async fn team_leftovers(
    State(state): State<AppState>,
    OrgAdmin { org, .. }: OrgAdmin,
    Path((_name, team_id)): Path<(String, i64)>,
) -> impl IntoResponse {
    let team = match resolve_team_in_org(&state.db, org.id, team_id).await {
        Ok(team) => team,
        Err(e) => return e.into_response(),
    };
    match rg_core::left_access::without_team(&state.db, &org, team.id).await {
        Ok(found) => Json(found).into_response(),
        Err(error) => AppError::from(error).into_response(),
    }
}

/// GET /api/v1/orgs/:name/teams/:team_id/members
#[utoipa::path(
    get,
    path = "/orgs/{name}/teams/{team_id}/members",
    tag = "Organizations",
    params(
        ("name" = String, Path, description = "name"),
        ("team_id" = i64, Path, description = "team_id"),
    ),
    responses(
        (status = 200, description = "Success", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
    ),
)]
pub async fn list_team_members(
    State(state): State<AppState>,
    OrgRead { org, .. }: OrgRead,
    Path((_name, team_id)): Path<(String, i64)>,
) -> impl IntoResponse {
    let team = match resolve_team_in_org(&state.db, org.id, team_id).await {
        Ok(team) => team,
        Err(e) => return e.into_response(),
    };

    match rg_core::org::list_team_members(&state.db, team.id).await {
        Ok(members) => {
            let ids: Vec<i64> = members.iter().map(|m| m.user_id).collect();
            let named = match accounts_by_id(&state.db, &ids).await {
                Ok(named) => named,
                Err(e) => return AppError::from(e).into_response(),
            };
            let resp: Vec<TeamMemberResponse> = members
                .into_iter()
                .map(|m| {
                    let user = named.get(&m.user_id);
                    TeamMemberResponse {
                        id: m.id,
                        team_id: m.team_id,
                        user_id: m.user_id,
                        username: user.map(|u| u.username.clone()),
                        display_name: user.and_then(|u| u.display_name.clone()),
                        role: m.role,
                        created_at: m.created_at.to_string(),
                    }
                })
                .collect();
            Json(resp).into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// POST /api/v1/orgs/:name/teams/:team_id/members
#[utoipa::path(
    post,
    path = "/orgs/{name}/teams/{team_id}/members",
    tag = "Organizations",
    params(
        ("name" = String, Path, description = "name"),
        ("team_id" = i64, Path, description = "team_id"),
    ),
    request_body(content = serde_json::Value),
    responses(
        (status = 201, description = "Created", body = serde_json::Value),
        (status = 400, description = "Bad request", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Forbidden", body = serde_json::Value),
        (status = 409, description = "The user is already a member of the team", body = serde_json::Value),
    ),
)]
pub async fn add_team_member(
    State(state): State<AppState>,
    OrgAdmin { org, actor_id }: OrgAdmin,
    super::auth::SudoUser(_): super::auth::SudoUser,
    headers: HeaderMap,
    Path((_name, team_id)): Path<(String, i64)>,
    Json(body): Json<AddTeamMemberRequest>,
) -> impl IntoResponse {
    let team = match resolve_team_in_org(&state.db, org.id, team_id).await {
        Ok(team) => team,
        Err(e) => return e.into_response(),
    };

    let role = body.role.as_deref().unwrap_or("member");
    // The team surface hands out access to the organization's private
    // repositories — `require_org_admin` says so itself, and
    // `rg_core::org::add_team_member` flushes the permission cache precisely
    // because it can. `org.add_member` was audited and this, the operation that
    // actually grants the repository permission, was not (card_cb0d1ca78d57).
    let audit_actor = match rg_core::audit::AuditActor::resolve(&state.db, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return AppError::from(error).into_response(),
    };

    let member_user = match body.user.resolve(&state.db).await {
        Ok(user) => user,
        Err(e) => return AppError::from(e).into_response(),
    };

    match rg_core::org::add_team_member(&state.db, team.id, member_user.id, role, actor_id).await {
        Ok(m) => {
            rg_core::audit::record(
                &state.db,
                &audit_actor,
                "team.add_member",
                Some("team"),
                Some(team.id),
                Some(&team.name),
                Some(&headers),
                Some(serde_json::json!({
                    "org": org.name,
                    "org_id": org.id,
                    "member_user_id": member_user.id,
                    "member_username": member_user.username,
                    "role": role,
                    "team_permission": team.permission,
                })),
            )
            .await;
            announce_membership_change(
                &state,
                org.clone(),
                MembershipNotice::Team(team.clone()),
                member_user.id,
                actor_id,
                rg_core::collaborator::service::AccessChange::Granted,
            );
            (
                StatusCode::CREATED,
                Json(serde_json::json!({
                    "id": m.id,
                    "team_id": m.team_id,
                    "user_id": m.user_id,
                    "username": member_user.username,
                    "display_name": member_user.display_name,
                    "role": m.role,
                })),
            )
                .into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// DELETE /api/v1/orgs/:name/teams/:team_id/members/:user_id
#[utoipa::path(
    delete,
    path = "/orgs/{name}/teams/{team_id}/members/{user_id}",
    tag = "Organizations",
    params(
        ("name" = String, Path, description = "name"),
        ("team_id" = i64, Path, description = "team_id"),
        ("user_id" = i64, Path, description = "user_id"),
        ("revoke_left_access" = Option<bool>, Query, description = "Also take away what the \
          person set up with the access they lose (see …/left-access). Default: false"),
    ),
    responses(
        (status = 200, description = "Removed; with `revoke_left_access`, `revoked` lists what \
          was taken away", body = serde_json::Value),
        (status = 202, description = "The same change, and an agent run that rested on it is still \
          going: `agent_runs_stopping` is true, and the run ends within a minute", body = serde_json::Value),
        (status = 204, description = "No content"),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Forbidden", body = serde_json::Value),
        (status = 404, description = "Team member not found", body = serde_json::Value),
    ),
)]
pub async fn remove_team_member(
    State(state): State<AppState>,
    OrgAdmin { org, actor_id }: OrgAdmin,
    super::auth::SudoUser(_): super::auth::SudoUser,
    Query(query): Query<super::collaborators::RemovalQuery>,
    headers: HeaderMap,
    Path((_name, team_id, user_id)): Path<(String, i64, i64)>,
) -> impl IntoResponse {
    let team = match resolve_team_in_org(&state.db, org.id, team_id).await {
        Ok(team) => team,
        Err(e) => return e.into_response(),
    };
    // The team surface hands out access to the organization's private
    // repositories — `require_org_admin` says so itself, and
    // `rg_core::org::add_team_member` flushes the permission cache precisely
    // because it can. `org.add_member` was audited and this, the operation that
    // actually grants the repository permission, was not (card_cb0d1ca78d57).
    let audit_actor = match rg_core::audit::AuditActor::resolve(&state.db, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return AppError::from(error).into_response(),
    };

    let outcome = if query.revoke_left_access {
        rg_core::left_access::remove_team_member(&state.db, actor_id, &org, &team, user_id)
            .await
            .map(Some)
    } else {
        rg_core::org::remove_team_member(&state.db, actor_id, team.id, user_id)
            .await
            .map(|()| None)
    };
    match outcome {
        Ok(revoked) => {
            state.notification_hub.access_changed();
            let people = rg_core::left_access::who_lost_access([user_id], revoked.as_deref());
            let runs = rg_core::left_access::end_runs(&state.db_pools(), &people, actor_id).await;
            rg_core::audit::record(
                &state.db,
                &audit_actor,
                "team.remove_member",
                Some("team"),
                Some(team.id),
                Some(&team.name),
                Some(&headers),
                Some(serde_json::json!({
                    "org": org.name,
                    "org_id": org.id,
                    "member_user_id": user_id,
                    "team_permission": team.permission,
                    "revoked": revoked,
                })),
            )
            .await;
            announce_membership_change(
                &state,
                org.clone(),
                MembershipNotice::Team(team.clone()),
                user_id,
                actor_id,
                rg_core::collaborator::service::AccessChange::Revoked,
            );
            withdrawn_answer(
                runs,
                with_revoked(serde_json::json!({"removed": true}), revoked),
            )
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// GET /api/v1/orgs/:name/teams/:team_id/members/:user_id/left-access
///
/// What somebody set up with what the team gives them, and would go on working
/// without it.
#[utoipa::path(
    get,
    path = "/orgs/{name}/teams/{team_id}/members/{user_id}/left-access",
    tag = "Organizations",
    params(
        ("name" = String, Path, description = "name"),
        ("team_id" = i64, Path, description = "team_id"),
        ("user_id" = i64, Path, description = "user_id"),
    ),
    responses(
        (status = 200, description = "`left`: what goes on working; what is `revocable` of it, \
          the change takes along with `revoke_left_access`. `unattributed`: what is there without \
          anybody's name on it, which it does not", body = serde_json::Value),
        (status = 401, description = "Unauthorized", body = serde_json::Value),
        (status = 403, description = "Forbidden", body = serde_json::Value),
        (status = 404, description = "No such organization or team", body = serde_json::Value),
    ),
)]
pub async fn team_member_leftovers(
    State(state): State<AppState>,
    OrgAdmin { org, .. }: OrgAdmin,
    Path((_name, team_id, user_id)): Path<(String, i64, i64)>,
) -> impl IntoResponse {
    let team = match resolve_team_in_org(&state.db, org.id, team_id).await {
        Ok(team) => team,
        Err(e) => return e.into_response(),
    };
    let place = rg_core::left_access::Place::Organization {
        id: org.id,
        name: &org.name,
    };
    let change = rg_core::left_access::Change::Team(team.id);
    match rg_core::left_access::find(&state.db, place, user_id, change).await {
        Ok(found) => Json(found).into_response(),
        Err(error) => AppError::from(error).into_response(),
    }
}

// ── Helpers ──────────────────────────────────────────────────

/// Which membership [`announce_membership_change`] reports, owned so it can
/// cross into the delivery task.
enum MembershipNotice {
    Org { role: String },
    Team(rg_db::entities::team::Model),
}

/// Tell the member, in their inbox and live over the notification socket, that
/// an organization or team membership was given or taken away.
///
/// Detached like the collaborator notice in `collaborators.rs`: the change has
/// committed and answered, and a failed notice is logged, not returned.
fn announce_membership_change(
    state: &AppState,
    org: rg_db::entities::organization::Model,
    membership: MembershipNotice,
    user_id: i64,
    actor_id: i64,
    change: rg_core::collaborator::service::AccessChange,
) {
    let db = state.db_pools();
    let hub = state.notification_hub.clone();
    rg_core::task_tracker::delivery_tracker().spawn(async move {
        let membership = match &membership {
            MembershipNotice::Org { role } => rg_core::org::Membership::Org { role },
            MembershipNotice::Team(team) => rg_core::org::Membership::Team { team },
        };
        match rg_core::org::notify_membership_change(
            &db, &org, membership, user_id, actor_id, change,
        )
        .await
        {
            Ok(Some(row)) => {
                hub.push_notification(
                    user_id,
                    rg_core::collaborator::service::ACCESS_NOTIFICATION_TYPE,
                    serde_json::json!(row),
                )
                .await
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(
                org_id = org.id,
                user_id,
                ?change,
                error = %format!("{error:#}"),
                "membership change notification was not delivered"
            ),
        }
    });
}

/// Authentication gate for the handlers below.
///
/// The `/api/v1` router carries no mandatory-auth layer: `pat_auth_middleware`
/// only *translates* a PAT into a JWT and lets a request with no credentials
/// through untouched. Requiring a caller is therefore each handler's own job —
/// a handler that forgets this is anonymous, not merely unauthorized.
fn require_user(headers: &HeaderMap, jwt_secret: &str) -> Result<i64, AppError> {
    super::auth::extract_user_id(headers, jwt_secret)
        .ok_or_else(|| AppError::unauthorized("authentication required"))
}

/// Resolve the organization named in the path.
async fn resolve_org(
    db: &sea_orm::DatabaseConnection,
    name: &str,
) -> Result<rg_db::entities::organization::Model, AppError> {
    match rg_core::org::get_org_by_name(db, name).await {
        Ok(Some(org)) => Ok(org),
        Ok(None) => Err(AppError::not_found("organization not found")),
        Err(e) => Err(AppError::from(e)),
    }
}

/// The role `user_id` holds in `org`, if they are a member at all.
///
/// Membership is the only source of an organization right. `organizations.
/// owner_id` names the account that created the organization (or whoever it
/// was handed to), and it used to answer "yes" here on its own — so a creator
/// removed from the organization kept administering it (security audit
/// PR #11). The column stays as bookkeeping and is never read as a grant.
async fn member_role(
    db: &sea_orm::DatabaseConnection,
    org: &rg_db::entities::organization::Model,
    user_id: i64,
) -> anyhow::Result<Option<String>> {
    Ok(rg_core::org::find_org_member(db, org.id, user_id)
        .await?
        .map(|member| member.role))
}

/// Whether `user_id` may administer `org`: a member holding the `owner` or
/// `admin` role.
async fn is_org_admin(
    db: &sea_orm::DatabaseConnection,
    org: &rg_db::entities::organization::Model,
    user_id: i64,
) -> anyhow::Result<bool> {
    Ok(member_role(db, org, user_id)
        .await?
        .is_some_and(|role| role == "owner" || role == "admin"))
}

/// Refuse unless `user_id` holds the `owner` role of `org`.
async fn require_owner_role(
    db: &sea_orm::DatabaseConnection,
    org: &rg_db::entities::organization::Model,
    user_id: i64,
) -> Result<(), AppError> {
    match member_role(db, org, user_id).await {
        Ok(Some(role)) if role == "owner" => Ok(()),
        Ok(_) => Err(AppError::forbidden("only organization owners can do this")),
        Err(error) => Err(AppError::from(error)),
    }
}

/// Authorization gate for every org mutation — membership changes and the whole
/// team surface, both of which hand out access to the organization's private
/// repositories (`rg_core::org::add_team_member` flushes the permission cache
/// precisely because it can).
async fn require_org_admin(
    db: &sea_orm::DatabaseConnection,
    org: &rg_db::entities::organization::Model,
    user_id: i64,
) -> Result<(), AppError> {
    match is_org_admin(db, org, user_id).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(AppError::forbidden(
            "only organization owners and admins can do this",
        )),
        // A failed membership lookup is ours, not a refusal: answering `403`
        // would tell the caller they lack a permission we never managed to read.
        Err(e) => Err(AppError::from(e)),
    }
}

/// Whether `viewer` may see that `org` exists — [`require_org_visible`] as a
/// question, for a route that answers for users and organizations alike.
pub(crate) async fn may_see_org(
    db: &sea_orm::DatabaseConnection,
    org: &rg_db::entities::organization::Model,
    viewer: Option<i64>,
) -> Result<bool, AppError> {
    match require_org_visible(db, org, viewer).await {
        Ok(()) => Ok(true),
        Err(AppError::NotFound(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Visibility gate for org-scoped routes. A public org is world-readable; a
/// private one answers `404` — not `403` — to everyone outside it, so no
/// org-scoped route confirms its members, teams, settings or repositories.
///
/// The name itself is not what the `404` protects, and this comment used to say
/// otherwise ("so the endpoint cannot be used to enumerate private
/// organizations by name"). Organization names live in one global namespace
/// with usernames, so `POST /orgs` answers `organization name 'x' is already
/// taken` to any account that can log in — an existence check on any name, one
/// request, no `404` involved (card_2179245d41db). What this gate is worth is
/// the *contents*: an outsider who already knows a private org is there still
/// cannot read a member list off it, and the `404` keeps a name they guessed
/// from being confirmed on the read path too.
///
/// Every org gate runs it, reading and mutating alike: masking that only one
/// level performs is not masking, because the caller picks the level by picking
/// the verb.
async fn require_org_visible(
    db: &sea_orm::DatabaseConnection,
    org: &rg_db::entities::organization::Model,
    user_id: Option<i64>,
) -> Result<(), AppError> {
    // Unknown legacy values are member-only, never an implicit public grant.
    if org.visibility == "public" {
        return Ok(());
    }
    let Some(user_id) = user_id else {
        return Err(AppError::not_found("organization not found"));
    };
    match rg_core::org::is_org_member(db, org.id, user_id).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(AppError::not_found("organization not found")),
        Err(e) => Err(AppError::from(e)),
    }
}

/// Resolve a team *inside* the organization named in the path.
///
/// The `org_id` comparison is the whole point: without it `{name}` is decorative
/// and any org admin can name another organization's `team_id` under their own
/// path. A team belonging elsewhere is a `404` rather than a `403` — a `403`
/// would confirm that the id exists.
async fn resolve_team_in_org(
    db: &sea_orm::DatabaseConnection,
    org_id: i64,
    team_id: i64,
) -> Result<rg_db::entities::team::Model, AppError> {
    match rg_core::org::get_team(db, team_id).await {
        Ok(Some(team)) if team.org_id == org_id => Ok(team),
        Ok(_) => Err(AppError::not_found("team not found")),
        Err(e) => Err(AppError::from(e)),
    }
}

// ── The org-admin gate as a handler argument ─────────────────
//
// `require_user` + `resolve_org` + `require_org_admin` is the same three-step
// rule in every mutating handler, and a handler that also takes a body ran it
// *after* `Json<_>`: axum runs every `FromRequestParts` before the single
// `FromRequest`, so an anonymous caller was told its JSON was malformed rather
// than being turned away, and a well-formed-looking rejection doubled as a
// schema oracle. Stating the gate in the signature runs it first and makes
// forgetting it a compile error rather than a review miss.

/// A caller allowed to read the organization named by `{name}`.
///
/// Same steps, same order, same answers as the hand-written prologue it
/// replaces: a public organization resolves for anybody, a private one is a
/// `404` — not a `403` — to everyone outside it, so the route reveals nothing
/// about the organization it refuses to show. Not the same thing as hiding the
/// name: see [`require_org_visible`] for what the `404` does and does not buy.
///
/// The viewer is `None` for an anonymous caller, and that is precisely why this
/// is its own extractor rather than a weaker rung of [`OrgAdmin`]: the level
/// admits a caller with no identity to report, so there is no `actor_id` to hand
/// over and no scale the two levels share. It stays inside the extractor's
/// `from_request_parts` — deciding visibility is this extractor's whole job, and
/// every one of the five handlers destructures
/// `OrgRead { org, .. }`. Carrying it out as a `pub` field only offered a second,
/// ungated way to identify the caller.
pub struct OrgRead {
    pub org: rg_db::entities::organization::Model,
}

impl axum::extract::FromRequestParts<AppState> for OrgRead {
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let viewer = super::auth::extract_user_id(&parts.headers, &state.jwt_secret);
        let name = org_name_in_path(parts, state).await?;
        let org = resolve_org(&state.db, &name).await?;
        require_org_visible(&state.db, &org, viewer).await?;
        Ok(Self { org })
    }
}

/// An authenticated administrator of the organization named by `{name}`.
///
/// Same steps, same order, same answers as the hand-written prologue it
/// replaces: no session is `401`, an unknown organization is `404`, and a
/// caller who is neither its owner nor an admin is `403`.
///
/// It runs [`require_org_visible`] before [`require_org_admin`] for the reason
/// that gate exists at all: without it a private organization answered `403`
/// here while an unknown one answered `404`, so the masking [`OrgRead`] provides
/// came off by changing the verb on a neighbouring route — `PATCH /orgs/{name}`
/// confirmed by name what `GET /orgs/{name}` refuses to. Visibility first makes
/// both answers `404`. A *member* of the private organization still gets `403`:
/// they can already see it, so refusing them by permission leaks nothing.
pub struct OrgAdmin {
    pub org: rg_db::entities::organization::Model,
    pub actor_id: i64,
}

impl axum::extract::FromRequestParts<AppState> for OrgAdmin {
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let actor_id = require_user(&parts.headers, &state.jwt_secret)?;
        let name = org_name_in_path(parts, state).await?;
        let org = resolve_org(&state.db, &name).await?;
        require_org_visible(&state.db, &org, Some(actor_id)).await?;
        require_org_admin(&state.db, &org, actor_id).await?;
        Ok(Self { org, actor_id })
    }
}

/// An authenticated member of the organization named by `{name}` holding the
/// `owner` role — the level that may dispose of the organization itself.
///
/// [`OrgAdmin`] first, with every answer it gives, then the role: an admin is
/// a member who already sees the organization, so refusing them with `403`
/// leaks nothing. `admin` deliberately does not reach this level — admins run
/// the organization, owners may destroy it — the line `RepoAdmin` /
/// `RepoOwner` draws for a repository.
pub struct OrgOwner {
    pub org: rg_db::entities::organization::Model,
    pub actor_id: i64,
}

impl axum::extract::FromRequestParts<AppState> for OrgOwner {
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let OrgAdmin { org, actor_id } = OrgAdmin::from_request_parts(parts, state).await?;
        require_owner_role(&state.db, &org, actor_id).await?;
        Ok(Self { org, actor_id })
    }
}

/// Pull the `{name}` capture an org-scoped route carries.
///
/// Read through `Path<HashMap<_, _>>` rather than a positional `Path<_>` so the
/// one gate serves `/orgs/{name}/members` and
/// `/orgs/{name}/teams/{team_id}/members` alike — a tuple would demand the
/// exact arity of each route. Extracting it here does not consume it: axum
/// reads the captures out of the request extensions, so the handler can still
/// take its own `Path<...>`.
async fn org_name_in_path(
    parts: &mut axum::http::request::Parts,
    state: &AppState,
) -> Result<String, AppError> {
    use axum::extract::FromRequestParts as _;

    let Path(params) =
        Path::<std::collections::HashMap<String, String>>::from_request_parts(parts, state)
            .await
            .map_err(|_| {
                AppError::internal("route carries no path parameters to authorize against")
            })?;

    params
        .get("name")
        .cloned()
        .ok_or_else(|| AppError::internal("route is not organization-scoped: no {name} capture"))
}

/// `role` is the caller's own in `org`, `None` for anybody else.
fn org_to_response(
    org: &rg_db::entities::organization::Model,
    role: Option<String>,
) -> OrgResponse {
    OrgResponse {
        id: org.id,
        name: org.name.clone(),
        display_name: org.display_name.clone(),
        description: org.description.clone(),
        owner_id: org.owner_id,
        visibility: org.visibility.clone(),
        created_at: org.created_at.to_string(),
        updated_at: org.updated_at.to_string(),
        members_can_create_repos: (role.as_deref() == Some("owner"))
            .then_some(org.members_can_create_repos),
        viewer_can_create_repositories: role
            .as_deref()
            .map(|role| rg_core::org::may_create_repositories(org, role)),
        viewer_role: role,
    }
}
