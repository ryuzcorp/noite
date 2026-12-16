//! Admin API under `/api/v1/identity/*` (requires `instance:admin`): manage
//! the end-user directory, groups + memberships, OIDC clients (secret shown
//! once, rotated by hash), sign-up setting, invitations, and signing-key
//! rotation. The console consumes this API; the clients never expose the
//! operator `principal` table.

use axum::{
    extract::{Path, State},
    routing::{delete, get, patch, post},
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};

use crate::api_error::ApiError;
use crate::authority::{self, Access, AuditEntry, Scope};
use crate::AppState;

use super::{jwt, redirect, store};

fn require_admin(access: &Access) -> Result<(), ApiError> {
    if !matches!(access.resource, crate::authority::Resource::Instance)
        || !access.allows(Scope::InstanceAdmin, None, None)
    {
        return Err(ApiError::forbidden(
            "this operation requires the instance:admin scope",
        ));
    }
    Ok(())
}

async fn audit(
    state: &AppState,
    access: &Access,
    action: &str,
    target: Option<&str>,
    outcome: &str,
) {
    let _ = authority::write_audit(
        &state.pool,
        &AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: action.to_string(),
            project_id: None,
            target_id: target.map(str::to_string),
            sha: None,
            scopes: Vec::new(),
            outcome: outcome.to_string(),
        },
    )
    .await;
}

fn db_err(context: &str, e: sqlx::Error) -> ApiError {
    tracing::error!(error = format!("{e:#}"), "{context}");
    ApiError::internal("internal error")
}

// ---------------------------------------------------------------------------
// DTOs
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UserView {
    pub id: String,
    pub email: String,
    pub email_verified: bool,
    pub username: String,
    pub name: String,
    pub disabled: bool,
    pub group_ids: Vec<String>,
    pub passkey_count: i64,
    pub created_at: String,
    pub updated_at: String,
}

async fn user_view(pool: &sqlx::SqlitePool, user: &store::User) -> Result<UserView, ApiError> {
    let group_ids = store::user_group_ids(pool, &user.id)
        .await
        .map_err(|e| db_err("identity user groups lookup", e))?;
    let passkey_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM identity_passkey WHERE user_id = ?")
            .bind(&user.id)
            .fetch_one(pool)
            .await
            .map_err(|e| db_err("identity user passkeys lookup", e))?;
    Ok(UserView {
        id: user.id.clone(),
        email: user.email.clone(),
        email_verified: user.email_verified,
        username: user.username.clone(),
        name: user.name.clone(),
        disabled: user.disabled,
        group_ids,
        passkey_count,
        created_at: user.created_at.clone(),
        updated_at: user.updated_at.clone(),
    })
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateUserBody {
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub email_verified: bool,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpdateUserBody {
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub email_verified: Option<bool>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GroupView {
    pub id: String,
    pub name: String,
    pub member_count: i64,
    pub created_at: String,
}

impl From<store::Group> for GroupView {
    fn from(g: store::Group) -> Self {
        Self {
            id: g.id,
            name: g.name,
            member_count: g.member_count,
            created_at: g.created_at,
        }
    }
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GroupBody {
    pub name: String,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MemberBody {
    pub user_id: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GroupMembersView {
    pub group_id: String,
    pub user_ids: Vec<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ClientView {
    pub id: String,
    pub name: String,
    pub public: bool,
    pub redirect_uris: Vec<String>,
    pub post_logout_redirect_uris: Vec<String>,
    pub allowed_groups: Vec<String>,
    pub open_to_all: bool,
    pub created_at: String,
    pub updated_at: String,
    /// Client secret (confidential clients only), returned exactly once at
    /// creation or rotation. Never stored in plaintext and never listed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
}

impl ClientView {
    fn from_client(c: store::Client, secret: Option<String>) -> Self {
        Self {
            id: c.id,
            name: c.name,
            public: c.public,
            redirect_uris: c.redirect_uris,
            post_logout_redirect_uris: c.post_logout_redirect_uris,
            allowed_groups: c.allowed_groups,
            open_to_all: c.open_to_all,
            created_at: c.created_at,
            updated_at: c.updated_at,
            secret,
        }
    }
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateClientBody {
    pub name: String,
    #[serde(default)]
    pub public: bool,
    #[serde(default)]
    pub redirect_uris: Vec<String>,
    #[serde(default)]
    pub post_logout_redirect_uris: Vec<String>,
    #[serde(default)]
    pub allowed_groups: Vec<String>,
    /// Open to every user in the directory. A new client with neither this
    /// flag nor allowed groups admits nobody.
    #[serde(default)]
    pub open_to_all: bool,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpdateClientBody {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub redirect_uris: Option<Vec<String>>,
    #[serde(default)]
    pub post_logout_redirect_uris: Option<Vec<String>>,
    #[serde(default)]
    pub allowed_groups: Option<Vec<String>>,
    #[serde(default)]
    pub open_to_all: Option<bool>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SecretView {
    pub id: String,
    pub secret: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SignupSettingView {
    pub open: bool,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SignupSettingBody {
    pub open: bool,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateInvitationBody {
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub groups: Vec<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct InvitationView {
    pub id: String,
    pub email: String,
    pub name: String,
    pub groups: Vec<String>,
    pub created_at: String,
    pub expires_at: String,
    pub consumed_at: Option<String>,
}

impl From<store::Invitation> for InvitationView {
    fn from(i: store::Invitation) -> Self {
        Self {
            id: i.id,
            email: i.email,
            name: i.name,
            groups: i.groups,
            created_at: i.created_at,
            expires_at: i.expires_at,
            consumed_at: i.consumed_at,
        }
    }
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreatedInvitationView {
    pub id: String,
    pub email: String,
    pub name: String,
    pub groups: Vec<String>,
    pub created_at: String,
    pub expires_at: String,
    /// One-time invitation token, shown only at creation.
    pub token: String,
    /// `https://id.<base>/signup#<token>` (fragment-borne, never logged).
    pub invite_url: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct OkView {
    pub ok: bool,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SigningKeyView {
    pub kid: String,
    pub alg: String,
    pub created_at: String,
    pub retired_at: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RotatedKeyView {
    pub kid: String,
}

// ---------------------------------------------------------------------------
// Router + OpenAPI
// ---------------------------------------------------------------------------

pub(crate) fn router() -> Router<AppState> {
    use crate::api::farol::FarolRouteExt;
    Router::new()
        .farol_route(
            "/identity/users",
            get(list_users_handler).post(create_user_handler),
        )
        .farol_route(
            "/identity/users/{id}",
            get(get_user_handler)
                .patch(update_user_handler)
                .delete(delete_user_handler),
        )
        .farol_route("/identity/users/{id}/disable", post(disable_user_handler))
        .farol_route("/identity/users/{id}/enable", post(enable_user_handler))
        .farol_route(
            "/identity/groups",
            get(list_groups_handler).post(create_group_handler),
        )
        .farol_route(
            "/identity/groups/{id}",
            patch(rename_group_handler).delete(delete_group_handler),
        )
        .farol_route(
            "/identity/groups/{id}/members",
            get(list_members_handler).post(add_member_handler),
        )
        .farol_route(
            "/identity/groups/{id}/members/{user_id}",
            delete(remove_member_handler),
        )
        .farol_route(
            "/identity/clients",
            get(list_clients_handler).post(create_client_handler),
        )
        .farol_route(
            "/identity/clients/{id}",
            get(get_client_handler)
                .patch(update_client_handler)
                .delete(delete_client_handler),
        )
        .farol_route(
            "/identity/clients/{id}/rotate-secret",
            post(rotate_client_secret_handler),
        )
        .farol_route(
            "/identity/settings/signup",
            get(get_signup_setting_handler).put(set_signup_setting_handler),
        )
        .farol_route(
            "/identity/invitations",
            get(list_invitations_handler).post(create_invitation_handler),
        )
        .farol_route(
            "/identity/invitations/{id}",
            delete(revoke_invitation_handler),
        )
        .farol_route("/identity/signing-keys", get(list_signing_keys_handler))
        .farol_route(
            "/identity/signing-keys/rotate",
            post(rotate_signing_key_handler),
        )
}

#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        list_users_handler,
        create_user_handler,
        get_user_handler,
        update_user_handler,
        delete_user_handler,
        disable_user_handler,
        enable_user_handler,
        list_groups_handler,
        create_group_handler,
        rename_group_handler,
        delete_group_handler,
        list_members_handler,
        add_member_handler,
        remove_member_handler,
        list_clients_handler,
        create_client_handler,
        get_client_handler,
        update_client_handler,
        delete_client_handler,
        rotate_client_secret_handler,
        get_signup_setting_handler,
        set_signup_setting_handler,
        list_invitations_handler,
        create_invitation_handler,
        revoke_invitation_handler,
        list_signing_keys_handler,
        rotate_signing_key_handler,
    ),
    components(schemas(
        UserView,
        CreateUserBody,
        UpdateUserBody,
        GroupView,
        GroupBody,
        MemberBody,
        GroupMembersView,
        ClientView,
        CreateClientBody,
        UpdateClientBody,
        SecretView,
        SignupSettingView,
        SignupSettingBody,
        CreateInvitationBody,
        InvitationView,
        CreatedInvitationView,
        OkView,
        SigningKeyView,
        RotatedKeyView,
    ))
)]
pub(crate) struct IdentityApi;

// ---------------------------------------------------------------------------
// Users
// ---------------------------------------------------------------------------

#[utoipa::path(
    get,
    path = "/api/v1/identity/users",
    responses((status = 200, description = "End users", body = Vec<UserView>)),
    security(("grant" = []))
)]
async fn list_users_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
) -> Result<Json<Vec<UserView>>, ApiError> {
    require_admin(&access)?;
    let users = store::list_users(&state.pool)
        .await
        .map_err(|e| db_err("identity users list", e))?;
    let mut out = Vec::with_capacity(users.len());
    for user in &users {
        out.push(user_view(&state.pool, user).await?);
    }
    Ok(Json(out))
}

#[utoipa::path(
    post,
    path = "/api/v1/identity/users",
    request_body = CreateUserBody,
    responses((status = 201, description = "User created", body = UserView)),
    security(("grant" = []))
)]
async fn create_user_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Json(body): Json<CreateUserBody>,
) -> Result<(axum::http::StatusCode, Json<UserView>), ApiError> {
    require_admin(&access)?;
    if !body.email.is_empty()
        && (!body.email.contains('@') || body.email.contains([' ', '\r', '\n']))
    {
        return Err(ApiError::bad("email is malformed"));
    }
    let user = store::create_user(
        &state.pool,
        &body.email,
        body.email_verified,
        &body.username,
        &body.name,
    )
    .await
    .map_err(|e| {
        if e.to_string().contains("UNIQUE") {
            ApiError::conflict("email or username is already registered")
        } else {
            db_err("identity user create", e)
        }
    })?;
    audit(
        &state,
        &access,
        "identity.user.create",
        Some(&user.id),
        "ok",
    )
    .await;
    let view = user_view(&state.pool, &user).await?;
    Ok((axum::http::StatusCode::CREATED, Json(view)))
}

#[utoipa::path(
    get,
    path = "/api/v1/identity/users/{id}",
    params(("id" = String, Path, description = "User id")),
    responses((status = 200, description = "User", body = UserView)),
    security(("grant" = []))
)]
async fn get_user_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> Result<Json<UserView>, ApiError> {
    require_admin(&access)?;
    let user = store::get_user(&state.pool, &id)
        .await
        .map_err(|e| db_err("identity user get", e))?
        .ok_or_else(|| ApiError::not_found("user not found"))?;
    Ok(Json(user_view(&state.pool, &user).await?))
}

#[utoipa::path(
    patch,
    path = "/api/v1/identity/users/{id}",
    params(("id" = String, Path, description = "User id")),
    request_body = UpdateUserBody,
    responses((status = 200, description = "User updated", body = UserView)),
    security(("grant" = []))
)]
async fn update_user_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Json(body): Json<UpdateUserBody>,
) -> Result<Json<UserView>, ApiError> {
    require_admin(&access)?;
    let patch = store::UserPatch {
        email: body.email,
        email_verified: body.email_verified,
        username: body.username,
        name: body.name,
    };
    let user = store::update_user(&state.pool, &id, &patch)
        .await
        .map_err(|e| {
            if e.to_string().contains("UNIQUE") {
                ApiError::conflict("email or username is already registered")
            } else {
                db_err("identity user update", e)
            }
        })?
        .ok_or_else(|| ApiError::not_found("user not found"))?;
    audit(&state, &access, "identity.user.update", Some(&id), "ok").await;
    Ok(Json(user_view(&state.pool, &user).await?))
}

#[utoipa::path(
    delete,
    path = "/api/v1/identity/users/{id}",
    params(("id" = String, Path, description = "User id")),
    responses((status = 200, description = "User deleted", body = OkView)),
    security(("grant" = []))
)]
async fn delete_user_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> Result<Json<OkView>, ApiError> {
    require_admin(&access)?;
    let deleted = store::delete_user(&state.pool, &id)
        .await
        .map_err(|e| db_err("identity user delete", e))?;
    if !deleted {
        return Err(ApiError::not_found("user not found"));
    }
    audit(&state, &access, "identity.user.delete", Some(&id), "ok").await;
    Ok(Json(OkView { ok: true }))
}

#[utoipa::path(
    post,
    path = "/api/v1/identity/users/{id}/disable",
    params(("id" = String, Path, description = "User id")),
    responses((status = 200, description = "User disabled", body = OkView)),
    security(("grant" = []))
)]
async fn disable_user_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> Result<Json<OkView>, ApiError> {
    require_admin(&access)?;
    let found = store::disable_user(&state.pool, &id)
        .await
        .map_err(|e| db_err("identity user disable", e))?;
    if !found {
        return Err(ApiError::not_found("user not found"));
    }
    audit(&state, &access, "identity.user.disable", Some(&id), "ok").await;
    Ok(Json(OkView { ok: true }))
}

#[utoipa::path(
    post,
    path = "/api/v1/identity/users/{id}/enable",
    params(("id" = String, Path, description = "User id")),
    responses((status = 200, description = "User enabled", body = OkView)),
    security(("grant" = []))
)]
async fn enable_user_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> Result<Json<OkView>, ApiError> {
    require_admin(&access)?;
    let found = store::enable_user(&state.pool, &id)
        .await
        .map_err(|e| db_err("identity user enable", e))?;
    if !found {
        return Err(ApiError::not_found("user not found"));
    }
    audit(&state, &access, "identity.user.enable", Some(&id), "ok").await;
    Ok(Json(OkView { ok: true }))
}

// ---------------------------------------------------------------------------
// Groups + memberships
// ---------------------------------------------------------------------------

#[utoipa::path(
    get,
    path = "/api/v1/identity/groups",
    responses((status = 200, description = "Groups", body = Vec<GroupView>)),
    security(("grant" = []))
)]
async fn list_groups_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
) -> Result<Json<Vec<GroupView>>, ApiError> {
    require_admin(&access)?;
    let groups = store::list_groups(&state.pool)
        .await
        .map_err(|e| db_err("identity groups list", e))?;
    Ok(Json(groups.into_iter().map(GroupView::from).collect()))
}

#[utoipa::path(
    post,
    path = "/api/v1/identity/groups",
    request_body = GroupBody,
    responses((status = 201, description = "Group created", body = GroupView)),
    security(("grant" = []))
)]
async fn create_group_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Json(body): Json<GroupBody>,
) -> Result<(axum::http::StatusCode, Json<GroupView>), ApiError> {
    require_admin(&access)?;
    if body.name.trim().is_empty() || body.name.trim().len() > 128 {
        return Err(ApiError::bad("group name is required (max 128 chars)"));
    }
    let group = store::create_group(&state.pool, &body.name)
        .await
        .map_err(|e| {
            if e.to_string().contains("UNIQUE") {
                ApiError::conflict("group name already exists")
            } else {
                db_err("identity group create", e)
            }
        })?;
    audit(
        &state,
        &access,
        "identity.group.create",
        Some(&group.id),
        "ok",
    )
    .await;
    Ok((
        axum::http::StatusCode::CREATED,
        Json(GroupView::from(group)),
    ))
}

#[utoipa::path(
    patch,
    path = "/api/v1/identity/groups/{id}",
    params(("id" = String, Path, description = "Group id")),
    request_body = GroupBody,
    responses((status = 200, description = "Group renamed", body = GroupView)),
    security(("grant" = []))
)]
async fn rename_group_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Json(body): Json<GroupBody>,
) -> Result<Json<GroupView>, ApiError> {
    require_admin(&access)?;
    if body.name.trim().is_empty() || body.name.trim().len() > 128 {
        return Err(ApiError::bad("group name is required (max 128 chars)"));
    }
    let group = store::rename_group(&state.pool, &id, &body.name)
        .await
        .map_err(|e| {
            if e.to_string().contains("UNIQUE") {
                ApiError::conflict("group name already exists")
            } else {
                db_err("identity group rename", e)
            }
        })?
        .ok_or_else(|| ApiError::not_found("group not found"))?;
    audit(&state, &access, "identity.group.rename", Some(&id), "ok").await;
    Ok(Json(GroupView::from(group)))
}

#[utoipa::path(
    delete,
    path = "/api/v1/identity/groups/{id}",
    params(("id" = String, Path, description = "Group id")),
    responses((status = 200, description = "Group deleted", body = OkView)),
    security(("grant" = []))
)]
async fn delete_group_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> Result<Json<OkView>, ApiError> {
    require_admin(&access)?;
    if !store::delete_group(&state.pool, &id)
        .await
        .map_err(|e| db_err("identity group delete", e))?
    {
        return Err(ApiError::not_found("group not found"));
    }
    audit(&state, &access, "identity.group.delete", Some(&id), "ok").await;
    Ok(Json(OkView { ok: true }))
}

#[utoipa::path(
    get,
    path = "/api/v1/identity/groups/{id}/members",
    params(("id" = String, Path, description = "Group id")),
    responses((status = 200, description = "Group members", body = GroupMembersView)),
    security(("grant" = []))
)]
async fn list_members_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> Result<Json<GroupMembersView>, ApiError> {
    require_admin(&access)?;
    if store::get_group(&state.pool, &id)
        .await
        .map_err(|e| db_err("identity group get", e))?
        .is_none()
    {
        return Err(ApiError::not_found("group not found"));
    }
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT user_id FROM identity_group_member WHERE group_id = ? ORDER BY user_id",
    )
    .bind(&id)
    .fetch_all(&state.pool)
    .await
    .map_err(|e| db_err("identity group members list", e))?;
    Ok(Json(GroupMembersView {
        group_id: id,
        user_ids: rows.into_iter().map(|r| r.0).collect(),
    }))
}

#[utoipa::path(
    post,
    path = "/api/v1/identity/groups/{id}/members",
    params(("id" = String, Path, description = "Group id")),
    request_body = MemberBody,
    responses((status = 200, description = "Membership added", body = OkView)),
    security(("grant" = []))
)]
async fn add_member_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Json(body): Json<MemberBody>,
) -> Result<Json<OkView>, ApiError> {
    require_admin(&access)?;
    if store::get_group(&state.pool, &id)
        .await
        .map_err(|e| db_err("identity group get", e))?
        .is_none()
    {
        return Err(ApiError::not_found("group not found"));
    }
    if store::get_user(&state.pool, &body.user_id)
        .await
        .map_err(|e| db_err("identity user get", e))?
        .is_none()
    {
        return Err(ApiError::not_found("user not found"));
    }
    store::add_group_member(&state.pool, &id, &body.user_id)
        .await
        .map_err(|e| db_err("identity group member add", e))?;
    audit(
        &state,
        &access,
        "identity.group.member.add",
        Some(&body.user_id),
        "ok",
    )
    .await;
    Ok(Json(OkView { ok: true }))
}

#[utoipa::path(
    delete,
    path = "/api/v1/identity/groups/{id}/members/{user_id}",
    params(
        ("id" = String, Path, description = "Group id"),
        ("user_id" = String, Path, description = "User id")
    ),
    responses((status = 200, description = "Membership removed", body = OkView)),
    security(("grant" = []))
)]
async fn remove_member_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, user_id)): Path<(String, String)>,
) -> Result<Json<OkView>, ApiError> {
    require_admin(&access)?;
    if !store::remove_group_member(&state.pool, &id, &user_id)
        .await
        .map_err(|e| db_err("identity group member remove", e))?
    {
        return Err(ApiError::not_found("membership not found"));
    }
    audit(
        &state,
        &access,
        "identity.group.member.remove",
        Some(&user_id),
        "ok",
    )
    .await;
    Ok(Json(OkView { ok: true }))
}

// ---------------------------------------------------------------------------
// Clients
// ---------------------------------------------------------------------------

fn validate_client_patterns(
    redirect_uris: &[String],
    logout_uris: &[String],
) -> Result<(), ApiError> {
    if redirect_uris.is_empty() || redirect_uris.len() > 20 {
        return Err(ApiError::bad("1..=20 redirect URIs required"));
    }
    for uri in redirect_uris.iter().chain(logout_uris.iter()) {
        if !redirect::pattern_valid(uri) {
            return Err(ApiError::bad(format!(
                "unusable redirect URI pattern (Pocket ID rules): {uri}"
            )));
        }
    }
    Ok(())
}

async fn validate_groups_exist(pool: &sqlx::SqlitePool, groups: &[String]) -> Result<(), ApiError> {
    for id in groups {
        if store::get_group(pool, id)
            .await
            .map_err(|e| db_err("identity group get", e))?
            .is_none()
        {
            return Err(ApiError::bad(format!("unknown group id: {id}")));
        }
    }
    Ok(())
}

#[utoipa::path(
    get,
    path = "/api/v1/identity/clients",
    responses((status = 200, description = "OIDC clients", body = Vec<ClientView>)),
    security(("grant" = []))
)]
async fn list_clients_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
) -> Result<Json<Vec<ClientView>>, ApiError> {
    require_admin(&access)?;
    let clients = store::list_clients(&state.pool)
        .await
        .map_err(|e| db_err("identity clients list", e))?;
    Ok(Json(
        clients
            .into_iter()
            .map(|c| ClientView::from_client(c, None))
            .collect(),
    ))
}

#[utoipa::path(
    post,
    path = "/api/v1/identity/clients",
    request_body = CreateClientBody,
    responses((status = 201, description = "Client created; confidential secret shown once", body = ClientView)),
    security(("grant" = []))
)]
async fn create_client_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Json(body): Json<CreateClientBody>,
) -> Result<(axum::http::StatusCode, Json<ClientView>), ApiError> {
    require_admin(&access)?;
    if body.name.trim().is_empty() || body.name.trim().len() > 128 {
        return Err(ApiError::bad("client name is required (max 128 chars)"));
    }
    validate_client_patterns(&body.redirect_uris, &body.post_logout_redirect_uris)?;
    validate_groups_exist(&state.pool, &body.allowed_groups).await?;
    let (client, secret) = store::create_client(
        &state.pool,
        store::NewClient {
            name: body.name,
            public: body.public,
            redirect_uris: body.redirect_uris,
            post_logout_redirect_uris: body.post_logout_redirect_uris,
            allowed_groups: body.allowed_groups,
            open_to_all: body.open_to_all,
        },
    )
    .await
    .map_err(|e| db_err("identity client create", e))?;
    audit(
        &state,
        &access,
        "identity.client.create",
        Some(&client.id),
        "ok",
    )
    .await;
    Ok((
        axum::http::StatusCode::CREATED,
        Json(ClientView::from_client(client, secret)),
    ))
}

#[utoipa::path(
    get,
    path = "/api/v1/identity/clients/{id}",
    params(("id" = String, Path, description = "Client id")),
    responses((status = 200, description = "Client", body = ClientView)),
    security(("grant" = []))
)]
async fn get_client_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> Result<Json<ClientView>, ApiError> {
    require_admin(&access)?;
    let client = store::get_client(&state.pool, &id)
        .await
        .map_err(|e| db_err("identity client get", e))?
        .ok_or_else(|| ApiError::not_found("client not found"))?;
    Ok(Json(ClientView::from_client(client, None)))
}

#[utoipa::path(
    patch,
    path = "/api/v1/identity/clients/{id}",
    params(("id" = String, Path, description = "Client id")),
    request_body = UpdateClientBody,
    responses((status = 200, description = "Client updated", body = ClientView)),
    security(("grant" = []))
)]
async fn update_client_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Json(body): Json<UpdateClientBody>,
) -> Result<Json<ClientView>, ApiError> {
    require_admin(&access)?;
    let existing = store::get_client(&state.pool, &id)
        .await
        .map_err(|e| db_err("identity client get", e))?
        .ok_or_else(|| ApiError::not_found("client not found"))?;
    let redirects = body
        .redirect_uris
        .clone()
        .unwrap_or_else(|| existing.redirect_uris.clone());
    let logouts = body
        .post_logout_redirect_uris
        .clone()
        .unwrap_or_else(|| existing.post_logout_redirect_uris.clone());
    validate_client_patterns(&redirects, &logouts)?;
    if let Some(groups) = &body.allowed_groups {
        validate_groups_exist(&state.pool, groups).await?;
    }
    if body
        .name
        .as_ref()
        .is_some_and(|n| n.trim().is_empty() || n.trim().len() > 128)
    {
        return Err(ApiError::bad("client name is required (max 128 chars)"));
    }
    let patch = store::ClientPatch {
        name: body.name,
        redirect_uris: body.redirect_uris,
        post_logout_redirect_uris: body.post_logout_redirect_uris,
        allowed_groups: body.allowed_groups,
        open_to_all: body.open_to_all,
    };
    let client = store::update_client(&state.pool, &id, &patch)
        .await
        .map_err(|e| db_err("identity client update", e))?
        .ok_or_else(|| ApiError::not_found("client not found"))?;
    audit(&state, &access, "identity.client.update", Some(&id), "ok").await;
    Ok(Json(ClientView::from_client(client, None)))
}

#[utoipa::path(
    delete,
    path = "/api/v1/identity/clients/{id}",
    params(("id" = String, Path, description = "Client id")),
    responses((status = 200, description = "Client deleted", body = OkView)),
    security(("grant" = []))
)]
async fn delete_client_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> Result<Json<OkView>, ApiError> {
    require_admin(&access)?;
    if !store::delete_client(&state.pool, &id)
        .await
        .map_err(|e| db_err("identity client delete", e))?
    {
        return Err(ApiError::not_found("client not found"));
    }
    audit(&state, &access, "identity.client.delete", Some(&id), "ok").await;
    Ok(Json(OkView { ok: true }))
}

#[utoipa::path(
    post,
    path = "/api/v1/identity/clients/{id}/rotate-secret",
    params(("id" = String, Path, description = "Client id")),
    responses((status = 200, description = "New client secret, shown once", body = SecretView)),
    security(("grant" = []))
)]
async fn rotate_client_secret_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> Result<Json<SecretView>, ApiError> {
    require_admin(&access)?;
    let client = store::get_client(&state.pool, &id)
        .await
        .map_err(|e| db_err("identity client get", e))?
        .ok_or_else(|| ApiError::not_found("client not found"))?;
    if client.public {
        return Err(ApiError::bad(
            "public clients authenticate with PKCE and have no secret",
        ));
    }
    let secret = store::rotate_client_secret(&state.pool, &id)
        .await
        .map_err(|e| db_err("identity client secret rotate", e))?
        .ok_or_else(|| ApiError::not_found("client not found"))?;
    audit(
        &state,
        &access,
        "identity.client.rotate-secret",
        Some(&id),
        "ok",
    )
    .await;
    Ok(Json(SecretView { id, secret }))
}

// ---------------------------------------------------------------------------
// Sign-up setting
// ---------------------------------------------------------------------------

#[utoipa::path(
    get,
    path = "/api/v1/identity/settings/signup",
    responses((status = 200, description = "Sign-up setting", body = SignupSettingView)),
    security(("grant" = []))
)]
async fn get_signup_setting_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
) -> Result<Json<SignupSettingView>, ApiError> {
    require_admin(&access)?;
    let open = store::signup_open(&state.pool)
        .await
        .map_err(|e| db_err("identity signup setting read", e))?;
    Ok(Json(SignupSettingView { open }))
}

#[utoipa::path(
    put,
    path = "/api/v1/identity/settings/signup",
    request_body = SignupSettingBody,
    responses((status = 200, description = "Sign-up setting updated", body = SignupSettingView)),
    security(("grant" = []))
)]
async fn set_signup_setting_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Json(body): Json<SignupSettingBody>,
) -> Result<Json<SignupSettingView>, ApiError> {
    require_admin(&access)?;
    let mut conn = state
        .pool
        .acquire()
        .await
        .map_err(|e| db_err("identity signup setting acquire", e))?;
    store::set_signup_open(&mut conn, body.open)
        .await
        .map_err(|e| db_err("identity signup setting write", e))?;
    audit(
        &state,
        &access,
        "identity.signup.set",
        Some(if body.open { "open" } else { "closed" }),
        "ok",
    )
    .await;
    Ok(Json(SignupSettingView { open: body.open }))
}

// ---------------------------------------------------------------------------
// Invitations
// ---------------------------------------------------------------------------

#[utoipa::path(
    get,
    path = "/api/v1/identity/invitations",
    responses((status = 200, description = "Invitations", body = Vec<InvitationView>)),
    security(("grant" = []))
)]
async fn list_invitations_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
) -> Result<Json<Vec<InvitationView>>, ApiError> {
    require_admin(&access)?;
    let rows = store::list_invitations(&state.pool)
        .await
        .map_err(|e| db_err("identity invitations list", e))?;
    Ok(Json(rows.into_iter().map(InvitationView::from).collect()))
}

#[utoipa::path(
    post,
    path = "/api/v1/identity/invitations",
    request_body = CreateInvitationBody,
    responses((status = 201, description = "Invitation created; token shown once", body = CreatedInvitationView)),
    security(("grant" = []))
)]
async fn create_invitation_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Json(body): Json<CreateInvitationBody>,
) -> Result<(axum::http::StatusCode, Json<CreatedInvitationView>), ApiError> {
    require_admin(&access)?;
    if !body.email.is_empty()
        && (!body.email.contains('@') || body.email.contains([' ', '\r', '\n']))
    {
        return Err(ApiError::bad("email is malformed"));
    }
    validate_groups_exist(&state.pool, &body.groups).await?;
    let (inv, token) = store::create_invitation(&state.pool, &body.email, &body.name, &body.groups)
        .await
        .map_err(|e| db_err("identity invitation create", e))?;
    let invite_url = format!("{}/signup#{}", state.config.public_identity_origin(), token);
    if !inv.email.is_empty() && super::email::email_login_enabled(&state.config) {
        if let Err(e) = super::email::send_invitation(&state.config, &inv.email, &invite_url).await
        {
            tracing::warn!(error = %e, "identity invitation email failed");
        }
    }
    audit(
        &state,
        &access,
        "identity.invitation.create",
        Some(&inv.id),
        "ok",
    )
    .await;
    Ok((
        axum::http::StatusCode::CREATED,
        Json(CreatedInvitationView {
            id: inv.id,
            email: inv.email,
            name: inv.name,
            groups: inv.groups,
            created_at: inv.created_at,
            expires_at: inv.expires_at,
            token,
            invite_url,
        }),
    ))
}

#[utoipa::path(
    delete,
    path = "/api/v1/identity/invitations/{id}",
    params(("id" = String, Path, description = "Invitation id")),
    responses((status = 200, description = "Invitation revoked", body = OkView)),
    security(("grant" = []))
)]
async fn revoke_invitation_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> Result<Json<OkView>, ApiError> {
    require_admin(&access)?;
    if !store::revoke_invitation(&state.pool, &id)
        .await
        .map_err(|e| db_err("identity invitation revoke", e))?
    {
        return Err(ApiError::not_found("invitation not found"));
    }
    audit(
        &state,
        &access,
        "identity.invitation.revoke",
        Some(&id),
        "ok",
    )
    .await;
    Ok(Json(OkView { ok: true }))
}

// ---------------------------------------------------------------------------
// Signing keys
// ---------------------------------------------------------------------------

#[utoipa::path(
    get,
    path = "/api/v1/identity/signing-keys",
    responses((status = 200, description = "Signing keys (public metadata)", body = Vec<SigningKeyView>)),
    security(("grant" = []))
)]
async fn list_signing_keys_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
) -> Result<Json<Vec<SigningKeyView>>, ApiError> {
    require_admin(&access)?;
    let rows = store::list_signing_keys(&state.pool)
        .await
        .map_err(|e| db_err("identity signing keys list", e))?;
    Ok(Json(
        rows.into_iter()
            .map(|r| SigningKeyView {
                kid: r.kid,
                alg: r.alg,
                created_at: r.created_at,
                retired_at: r.retired_at,
            })
            .collect(),
    ))
}

#[utoipa::path(
    post,
    path = "/api/v1/identity/signing-keys/rotate",
    responses((status = 200, description = "New active signing key", body = RotatedKeyView)),
    security(("grant" = []))
)]
async fn rotate_signing_key_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
) -> Result<Json<RotatedKeyView>, ApiError> {
    require_admin(&access)?;
    let master = state
        .config
        .require_master_key()
        .map_err(|_| ApiError::internal("instance master key is not loaded"))?;
    let kid = jwt::rotate_signing_key(&state.pool, master)
        .await
        .map_err(|e| {
            tracing::error!(error = format!("{e:#}"), "identity signing key rotate");
            ApiError::internal("internal error")
        })?;
    audit(
        &state,
        &access,
        "identity.signing-key.rotate",
        Some(&kid),
        "ok",
    )
    .await;
    Ok(Json(RotatedKeyView { kid }))
}
