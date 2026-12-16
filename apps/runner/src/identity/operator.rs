//! Operator sign-in hand-off and account linking on `id.<base>`.
//!
//! `GET /operator/authorize` authenticates the Noite ID session, verifies
//! the user is linked to an enabled operator principal, mints a single-use
//! 60 s code bound to the API origin, and redirects to
//! `api.<base>/auth/callback`. Bootstrap and invitation links create or
//! claim a Noite ID user and link it to the operator principal; recovery
//! adds a passkey to the linked user with Noite ID's takeover rules.

use axum::{
    extract::{OriginalUri, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde_json::{json, Value};

use crate::authority::operator::{self as links, LinkError};
use crate::authority::{bearer_digest, write_audit, AuditEntry};
use crate::models::now_iso;
use crate::AppState;

use super::pages::{
    self, current_session, json_error, no_store, parse_registration, register_public_key,
    same_origin_identity, set_cookie_value, text_error, user_id_b64, with_cookie,
};
use super::store::{self, ChallengeKind};

#[derive(Debug, serde::Deserialize)]
pub(super) struct OperatorAuthorizeQuery {
    return_to: Option<String>,
    state: Option<String>,
    max_age: Option<String>,
}

fn api_return_to_ok(state: &AppState, raw: &str) -> bool {
    if raw.is_empty() || raw.len() > 2048 {
        return false;
    }
    let Ok(api) = reqwest::Url::parse(&state.config.public_api_origin()) else {
        return false;
    };
    let Ok(url) = reqwest::Url::parse(raw) else {
        return false;
    };
    url.scheme() == api.scheme()
        && url.host_str() == api.host_str()
        && url.port_or_known_default() == api.port_or_known_default()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.path().starts_with('/')
}

const OPERATOR_STEPUP_JS: &str = "$('stepup').addEventListener('click',async()=>{err('');try{const o=await postJSON('/identity/login/options',{});const pk=o.publicKey;pk.challenge=b64dec(pk.challenge);pk.allowCredentials=(pk.allowCredentials||[]).map(c=>({...c,id:b64dec(c.id)}));const cred=await navigator.credentials.get({publicKey:pk});const r=cred.response;const body={challenge_id:o.challenge_id,credential:{id:cred.id,type:cred.type,response:{clientDataJSON:b64enc(r.clientDataJSON),authenticatorData:b64enc(r.authenticatorData),signature:b64enc(r.signature)}}};if(r.userHandle)body.credential.response.userHandle=b64enc(r.userHandle);await postJSON('/identity/login/complete',body);location.reload();}catch(e){err(e.message||'Passkey verification failed');}});";

fn redirect_to(location: String) -> Response {
    let mut res = (StatusCode::FOUND, [(header::LOCATION, location)]).into_response();
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    res
}

/// `GET /operator/authorize`: hand a signed-in, linked Noite ID user back to
/// the API callback with a one-time, origin-bound code.
pub(super) async fn authorize(
    State(state): State<AppState>,
    Query(q): Query<OperatorAuthorizeQuery>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Response {
    let Some(raw_state) = q
        .state
        .filter(|s| !s.is_empty() && s.len() <= 4096)
        .map(|s| s.to_string())
    else {
        return text_error(StatusCode::BAD_REQUEST, "state is required");
    };
    let query_max_age = match super::parse_max_age(q.max_age.as_deref()) {
        Ok(value) => value,
        Err(()) => return text_error(StatusCode::BAD_REQUEST, "invalid max_age"),
    };
    let master = match state.config.require_master_key() {
        Ok(master) => master,
        Err(_) => return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable"),
    };
    let Some(handoff) = links::verify_handoff_state(master, &raw_state) else {
        return text_error(
            StatusCode::BAD_REQUEST,
            "state is invalid or expired; start again",
        );
    };
    let max_age = handoff.max_age.or(query_max_age);
    let Some(return_to) = q
        .return_to
        .filter(|s| !s.is_empty() && s.len() <= 2048)
        .map(|s| s.to_string())
    else {
        return text_error(StatusCode::BAD_REQUEST, "return_to is required");
    };
    if !api_return_to_ok(&state, &return_to) {
        return text_error(
            StatusCode::BAD_REQUEST,
            "return_to must be an API origin URL",
        );
    }
    let session = match current_session(&state, &headers).await {
        Ok(Some(session)) => session,
        Ok(None) => {
            let next = uri
                .path_and_query()
                .map(|p| p.as_str())
                .unwrap_or("/operator/authorize");
            let Ok(mut signin) = reqwest::Url::parse(&state.config.public_identity_origin()) else {
                return text_error(StatusCode::INTERNAL_SERVER_ERROR, "bad identity origin");
            };
            signin.set_path("/signin");
            signin.query_pairs_mut().append_pair("next", next);
            return redirect_to(signin.to_string());
        }
        Err(res) => return res,
    };
    let needs_passkey = session.auth_method != store::AUTH_PASSKEY
        || max_age.is_some_and(|max_age| {
            !super::session_satisfies_max_age(
                &session,
                max_age,
                chrono::Utc::now(),
                Some(handoff.issued_at),
            )
        });
    if needs_passkey {
        let reason = if session.auth_method != store::AUTH_PASSKEY {
            "Operator sign-in requires a passkey. This Noite ID session was authenticated with an email code; verify with a passkey to continue."
        } else {
            "This Noite ID session's passkey assertion is older than the requested max_age; verify with a passkey to continue."
        };
        return pages::page(
            "Operator sign-in",
            "Verify with your passkey",
            &format!("<p>{reason}</p><button id=\"stepup\">Verify with passkey</button>"),
            OPERATOR_STEPUP_JS,
            "/account",
        );
    }
    let auth_time = super::passkey_asserted_at(&session)
        .map(|t| t.timestamp_millis())
        .unwrap_or(0);
    let code = match links::mint_code(
        &state.pool,
        &session.user.id,
        &state.config.public_api_origin(),
        &handoff.sid,
        auth_time,
    )
    .await
    {
        Ok(Some(code)) => code,
        Ok(None) => {
            let mut res = pages::page(
                "Operator sign-in",
                "Operator sign-in refused",
                "<p>This Noite ID account is not linked to an enabled operator principal.</p>",
                "",
                "/account",
            );
            *res.status_mut() = StatusCode::FORBIDDEN;
            return res;
        }
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "operator authorize code mint failed"
            );
            return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable");
        }
    };
    let Ok(mut callback) = reqwest::Url::parse(&state.config.public_api_origin()) else {
        return text_error(StatusCode::INTERNAL_SERVER_ERROR, "bad api origin");
    };
    callback.set_path("/auth/callback");
    callback
        .query_pairs_mut()
        .append_pair("code", &code)
        .append_pair("state", &raw_state);
    redirect_to(callback.to_string())
}

fn operator_continue_url(state: &AppState) -> String {
    format!(
        "{}/auth/signin?next=%2Fauth%2Faccount",
        state.config.public_api_origin()
    )
}

/// `POST /identity/operator/claim`: link the signed-in Noite ID account to
/// the operator principal of a pending invitation/bootstrap token.
pub(super) async fn claim(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !same_origin_identity(&state, &headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "cross_origin_refused",
            "This endpoint requires a same-origin request",
        );
    }
    let Some(token) = body
        .get("token")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty() && t.len() <= 256)
        .map(str::to_string)
    else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_token",
            "This invitation is invalid, expired, or already used",
        );
    };
    let session = match current_session(&state, &headers).await {
        Ok(Some(session)) => session,
        Ok(None) => {
            return json_error(
                StatusCode::UNAUTHORIZED,
                "no_session",
                "Sign in to Noite ID first",
            );
        }
        Err(res) => return res,
    };
    let mut tx = match state.pool.begin_with("BEGIN IMMEDIATE").await {
        Ok(tx) => tx,
        Err(_) => {
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    };
    let invitation = match links::consume_invitation(&mut tx, &token).await {
        Ok(Some(invitation)) => invitation,
        Ok(None) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_token",
                "This invitation is invalid, expired, or already used",
            );
        }
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "operator invitation consume failed"
            );
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    };
    if !invitation.email.is_empty()
        && (!session.user.email_verified
            || !session.user.email.eq_ignore_ascii_case(&invitation.email))
    {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_token",
            "This invitation is for a different or unverified email address",
        );
    }
    match links::link_identity(&mut tx, &invitation.principal_id, &session.user.id).await {
        Ok(()) => {}
        Err(LinkError::AlreadyLinked) => {
            return json_error(
                StatusCode::CONFLICT,
                "already_linked",
                "This Noite ID account or operator is already linked",
            );
        }
        Err(LinkError::PrincipalUnavailable) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_token",
                "This invitation is invalid, expired, or already used",
            );
        }
        Err(LinkError::Db(e)) => {
            tracing::error!(error = format!("{e:#}"), "operator link failed");
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    }
    if let Err(e) = links::consume_other_link_invitations(&mut tx, &invitation.principal_id).await {
        tracing::error!(
            error = format!("{e:#}"),
            "consume other link invitations failed"
        );
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "authority_unavailable",
            "Identity authority unavailable",
        );
    }
    for group_id in &invitation.groups {
        let _ = sqlx::query(
            "INSERT OR IGNORE INTO identity_group_member (group_id, user_id, created_at) \
             SELECT id, ?, ? FROM identity_group WHERE id = ?",
        )
        .bind(&session.user.id)
        .bind(now_iso())
        .bind(group_id)
        .execute(&mut *tx)
        .await;
    }
    let _ = write_audit(
        &mut *tx,
        &AuditEntry {
            actor_id: session.user.id.clone(),
            grant_id: String::new(),
            action: "operator.link".to_string(),
            project_id: None,
            target_id: Some(invitation.principal_id.clone()),
            sha: None,
            scopes: Vec::new(),
            outcome: "ok".to_string(),
        },
    )
    .await;
    if tx.commit().await.is_err() {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "authority_unavailable",
            "Identity authority unavailable",
        );
    }
    state.state_sync.mark_dirty();
    no_store(
        Json(json!({
            "linked": true,
            "principal_id": invitation.principal_id,
            "continue_url": operator_continue_url(&state),
        }))
        .into_response(),
    )
}

// ---------------------------------------------------------------------------
// Recovery
// ---------------------------------------------------------------------------

const RECOVER_JS: &str = "(async()=>{const token=location.hash.slice(1);if(!token){err('This page needs a recovery link.');return;}$('recover').addEventListener('click',async()=>{err('');try{const o=await postJSON('/identity/recover/options',{token});const pk=o.publicKey;pk.challenge=b64dec(pk.challenge);pk.user.id=b64dec(pk.user.id);pk.excludeCredentials=(pk.excludeCredentials||[]).map(c=>({...c,id:b64dec(c.id)}));const cred=await navigator.credentials.create({publicKey:pk});const r=cred.response;const done=await postJSON('/identity/recover/complete',{token,challenge_id:o.challenge_id,credential:{id:cred.id,type:cred.type,response:{clientDataJSON:b64enc(r.clientDataJSON),attestationObject:b64enc(r.attestationObject),transports:r.getTransports?r.getTransports():[]}}});if(done.continue_url)location.href=done.continue_url;else location.href='/account';}catch(e){err(e.message)}});})();";

pub(super) async fn recover_page(State(_state): State<AppState>) -> Response {
    pages::page(
        "Recover operator",
        "Recover your operator access",
        "<p>Add a passkey to your linked Noite ID account. Existing passkeys and sessions are revoked when the new passkey is added.</p>\
         <button id=\"recover\">Add new passkey</button>",
        RECOVER_JS,
        "/account",
    )
}

pub(super) async fn recover_options(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !same_origin_identity(&state, &headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "cross_origin_refused",
            "This endpoint requires a same-origin request",
        );
    }
    let Some(token) = body
        .get("token")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty() && t.len() <= 256)
        .map(str::to_string)
    else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_token",
            "This recovery link is invalid, expired, or already used",
        );
    };
    let recovery = match links::peek_recovery(&state.pool, &token).await {
        Ok(Some(recovery)) => recovery,
        Ok(None) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_token",
                "This recovery link is invalid, expired, or already used",
            );
        }
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "recovery token lookup failed");
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    };
    let user = match store::get_user(&state.pool, &recovery.identity_user_id).await {
        Ok(Some(user)) if !user.disabled => user,
        Ok(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_token",
                "This recovery link is invalid, expired, or already used",
            );
        }
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "recovery user lookup failed");
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    };
    let exclude = match store::list_passkeys(&state.pool, &user.id).await {
        Ok(list) => list
            .into_iter()
            .map(|p| json!({"type": "public-key", "id": p.cred_id}))
            .collect::<Vec<_>>(),
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "recovery passkey list failed");
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    };
    let rp = pages::rp(&state);
    let (challenge_id, challenge) = match store::create_challenge(
        &state.pool,
        ChallengeKind::Register,
        Some(&user.id),
        Some(&bearer_digest(&token)),
        &rp.rp_id,
        &rp.origin,
    )
    .await
    {
        Ok(pair) => pair,
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "recovery options failed");
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    };
    let display = if !user.name.is_empty() {
        user.name.clone()
    } else if !user.email.is_empty() {
        user.email.clone()
    } else {
        user.id.clone()
    };
    no_store(
        Json(json!({
            "challenge_id": challenge_id,
            "publicKey": register_public_key(
                &rp,
                &challenge,
                &user_id_b64(&user.id),
                &display,
                exclude,
            ),
        }))
        .into_response(),
    )
}

pub(super) async fn recover_complete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !same_origin_identity(&state, &headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "cross_origin_refused",
            "This endpoint requires a same-origin request",
        );
    }
    let Some(token) = body
        .get("token")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty() && t.len() <= 256)
        .map(str::to_string)
    else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_token",
            "This recovery link is invalid, expired, or already used",
        );
    };
    let Some(challenge_id) = body
        .get("challenge_id")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty() && c.len() <= 128)
        .map(str::to_string)
    else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_ceremony",
            "This ceremony is unknown, expired, or already completed; start again",
        );
    };
    let Some(credential) = body.get("credential") else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "verification_failed",
            "The passkey ceremony failed verification",
        );
    };
    let reg = match parse_registration(credential) {
        Ok(reg) => reg,
        Err(()) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "verification_failed",
                "The passkey ceremony failed verification",
            );
        }
    };
    let mut tx = match state.pool.begin_with("BEGIN IMMEDIATE").await {
        Ok(tx) => tx,
        Err(_) => {
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    };
    let recovery = match links::consume_recovery(&mut tx, &token).await {
        Ok(Some(recovery)) => recovery,
        Ok(None) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_token",
                "This recovery link is invalid, expired, or already used",
            );
        }
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "recovery token consume failed");
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    };
    let ceremony = match store::consume_challenge(&mut tx, &challenge_id).await {
        Ok(ceremony) => ceremony,
        Err(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_ceremony",
                "This ceremony is unknown, expired, or already completed; start again",
            );
        }
    };
    let rp = pages::rp(&state);
    if ceremony.kind != ChallengeKind::Register
        || ceremony.rp_id != rp.rp_id
        || ceremony.origin != rp.origin
        || ceremony.user_id.as_deref() != Some(recovery.identity_user_id.as_str())
        || ceremony.token_digest.as_deref() != Some(bearer_digest(&token).as_str())
    {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_ceremony",
            "This ceremony is unknown, expired, or already completed; start again",
        );
    }
    let verified = match crate::authority::webauthn::verify_registration(
        &rp,
        &ceremony.challenge,
        &reg.client_data,
        &reg.attestation_object,
    ) {
        Ok(verified) => verified,
        Err(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "verification_failed",
                "The passkey ceremony failed verification",
            );
        }
    };
    let cred_id = URL_SAFE_NO_PAD.encode(&verified.cred_id);
    if cred_id != reg.cred_id {
        return json_error(
            StatusCode::BAD_REQUEST,
            "verification_failed",
            "The passkey ceremony failed verification",
        );
    }
    // Noite ID takeover rules: old passkeys, consents and sessions die
    // before the replacement passkey and new session commit.
    if let Err(e) =
        links::apply_recovery_takeover(&mut tx, &recovery.identity_user_id, &recovery.principal_id)
            .await
    {
        tracing::error!(error = format!("{e:#}"), "recovery takeover failed");
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "authority_unavailable",
            "Identity authority unavailable",
        );
    }
    let mut aaguid_hex = String::with_capacity(32);
    for b in verified.aaguid {
        aaguid_hex.push_str(&format!("{b:02x}"));
    }
    if let Err(e) = store::register_passkey(
        &mut tx,
        &recovery.identity_user_id,
        &cred_id,
        verified.alg,
        &verified.cose_key,
        verified.sign_count,
        &reg.transports,
        &aaguid_hex,
        "recovered",
    )
    .await
    {
        tracing::error!(error = format!("{e:#}"), "recovery passkey insert failed");
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "authority_unavailable",
            "Identity authority unavailable",
        );
    }
    let (_, session_token) =
        match store::create_session(&mut tx, &recovery.identity_user_id, store::AUTH_PASSKEY).await
        {
            Ok(pair) => pair,
            Err(e) => {
                tracing::error!(error = format!("{e:#}"), "recovery session create failed");
                return json_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "authority_unavailable",
                    "Identity authority unavailable",
                );
            }
        };
    let _ = write_audit(
        &mut *tx,
        &AuditEntry {
            actor_id: recovery.principal_id.clone(),
            grant_id: String::new(),
            action: "auth.recover".to_string(),
            project_id: None,
            target_id: Some(recovery.identity_user_id.clone()),
            sha: None,
            scopes: Vec::new(),
            outcome: "ok".to_string(),
        },
    )
    .await;
    if tx.commit().await.is_err() {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "authority_unavailable",
            "Identity authority unavailable",
        );
    }
    state.state_sync.mark_dirty();
    with_cookie(
        no_store(
            Json(json!({
                "ok": true,
                "continue_url": operator_continue_url(&state),
            }))
            .into_response(),
        ),
        set_cookie_value(&session_token),
    )
}
