//! OIDC signing keys and compact JWS (ES256 / P-256).
//!
//! Private keys are generated on first use and sealed with the instance
//! master key (`identity-oidc-signing` context, AAD = kid) before touching
//! SQLite; rotation retires the previous key while keeping its public half
//! in the JWKS so outstanding tokens still verify. Public keys are
//! published as JWK (`kty: EC`, `crv: P-256`).

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use p256::ecdsa::{
    signature::{Signer as _, Verifier as _},
    Signature, SigningKey, VerifyingKey,
};
use sqlx::SqlitePool;

use crate::credentials::master_key::{self, MasterKey};

use super::store::{self, SigningKeyRow};

const SEAL_CONTEXT: &str = "identity-oidc-signing";

pub struct ActiveKey {
    pub kid: String,
    signing: SigningKey,
}

pub struct GeneratedKey {
    pub kid: String,
    pub secret: [u8; 32],
    pub public_jwk: String,
}

pub fn generate_key() -> GeneratedKey {
    for _ in 0..8 {
        let secret: [u8; 32] = rand::random();
        let Ok(secret_key) = p256::SecretKey::from_slice(&secret) else {
            continue;
        };
        let signing = SigningKey::from(secret_key);
        let point = signing.verifying_key().to_sec1_bytes();
        if point.len() != 65 || point[0] != 4 {
            continue;
        }
        let x = URL_SAFE_NO_PAD.encode(&point[1..33]);
        let y = URL_SAFE_NO_PAD.encode(&point[33..65]);
        let kid = format!("kid_{}", URL_SAFE_NO_PAD.encode(rand::random::<[u8; 9]>()));
        let jwk = serde_json::json!({
            "kty": "EC",
            "crv": "P-256",
            "alg": "ES256",
            "use": "sig",
            "kid": kid,
            "x": x,
            "y": y,
        });
        return GeneratedKey {
            kid,
            secret,
            public_jwk: jwk.to_string(),
        };
    }
    unreachable!("random bytes always form a valid P-256 scalar with overwhelming probability")
}

fn seal_key(master: &MasterKey, kid: &str, secret: &[u8]) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
    let sealed = master_key::seal(master, SEAL_CONTEXT, kid, secret)?;
    Ok((sealed.nonce.to_vec(), sealed.ciphertext))
}

fn open_key(master: &MasterKey, row: &SigningKeyRow) -> anyhow::Result<ActiveKey> {
    let nonce: [u8; 12] = row
        .nonce
        .as_slice()
        .try_into()
        .map_err(|_| anyhow::anyhow!("signing key nonce is malformed"))?;
    let sealed = master_key::Sealed {
        nonce,
        ciphertext: row.sealed_private.clone(),
    };
    let plain = master_key::open(master, SEAL_CONTEXT, &row.kid, &sealed)?;
    let secret_key = p256::SecretKey::from_slice(&plain)
        .map_err(|_| anyhow::anyhow!("signing key material is malformed"))?;
    Ok(ActiveKey {
        kid: row.kid.clone(),
        signing: SigningKey::from(secret_key),
    })
}

/// Generate and publish a new active signing key (retiring any previous
/// active key; older public keys stay in the JWKS).
pub async fn rotate_signing_key(pool: &SqlitePool, master: &MasterKey) -> anyhow::Result<String> {
    let generated = generate_key();
    let (nonce, sealed) = seal_key(master, &generated.kid, &generated.secret)?;
    store::insert_signing_key(pool, &generated.kid, &nonce, &sealed, &generated.public_jwk).await?;
    Ok(generated.kid)
}

/// Load the active signing key, creating the first one if the table is
/// empty.
pub async fn ensure_signing_key(
    pool: &SqlitePool,
    master: &MasterKey,
) -> anyhow::Result<ActiveKey> {
    if let Some(row) = store::active_signing_key(pool).await? {
        return open_key(master, &row);
    }
    rotate_signing_key(pool, master).await?;
    let row = store::active_signing_key(pool)
        .await?
        .ok_or_else(|| anyhow::anyhow!("signing key was not persisted"))?;
    open_key(master, &row)
}

/// The public JWKS document (`{"keys":[…]}`) including every non-deleted
/// key, retired ones included so old tokens still verify.
pub async fn jwks(pool: &SqlitePool) -> Result<serde_json::Value, sqlx::Error> {
    let rows = store::list_signing_keys(pool).await?;
    let keys: Vec<serde_json::Value> = rows
        .into_iter()
        .filter_map(|r| serde_json::from_str::<serde_json::Value>(&r.public_jwk).ok())
        .collect();
    Ok(serde_json::json!({ "keys": keys }))
}

/// Sign a JSON claims object as a compact JWS (`ES256`) with the active
/// key's `kid`.
pub fn sign_jwt(key: &ActiveKey, claims: &serde_json::Value) -> anyhow::Result<String> {
    let header = serde_json::json!({
        "alg": "ES256",
        "typ": "JWT",
        "kid": key.kid,
    });
    let header_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header)?);
    let payload_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims)?);
    let signing_input = format!("{header_b64}.{payload_b64}");
    let sig: Signature = key.signing.sign(signing_input.as_bytes());
    let sig_b64 = URL_SAFE_NO_PAD.encode(sig.to_bytes());
    Ok(format!("{signing_input}.{sig_b64}"))
}

/// Verify a compact JWS against a JWKS document and return its payload.
/// Signature-only (callers check `exp`/`iss`/`aud`/`nonce` as their flow
/// requires).
pub fn verify_jwt(jwks: &serde_json::Value, token: &str) -> Result<serde_json::Value, String> {
    let mut parts = token.split('.');
    let header_b64 = parts.next().ok_or("missing header")?;
    let payload_b64 = parts.next().ok_or("missing payload")?;
    let sig_b64 = parts.next().ok_or("missing signature")?;
    if parts.next().is_some() {
        return Err("too many segments".into());
    }
    let header_bytes = URL_SAFE_NO_PAD
        .decode(header_b64)
        .map_err(|_| "bad header encoding")?;
    let header: serde_json::Value =
        serde_json::from_slice(&header_bytes).map_err(|_| "bad header json")?;
    if header.get("alg").and_then(|v| v.as_str()) != Some("ES256") {
        return Err("unsupported alg".into());
    }
    let kid = header
        .get("kid")
        .and_then(|v| v.as_str())
        .ok_or("missing kid")?;
    let keys = jwks
        .get("keys")
        .and_then(|v| v.as_array())
        .ok_or("missing keys")?;
    let jwk = keys
        .iter()
        .find(|k| k.get("kid").and_then(|v| v.as_str()) == Some(kid))
        .ok_or("unknown kid")?;
    let x = URL_SAFE_NO_PAD
        .decode(jwk.get("x").and_then(|v| v.as_str()).ok_or("missing x")?)
        .map_err(|_| "bad x")?;
    let y = URL_SAFE_NO_PAD
        .decode(jwk.get("y").and_then(|v| v.as_str()).ok_or("missing y")?)
        .map_err(|_| "bad y")?;
    if x.len() != 32 || y.len() != 32 {
        return Err("bad point".into());
    }
    let mut sec1 = Vec::with_capacity(65);
    sec1.push(4);
    sec1.extend_from_slice(&x);
    sec1.extend_from_slice(&y);
    let verifying = VerifyingKey::from_sec1_bytes(&sec1).map_err(|_| "bad point")?;
    let sig_bytes = URL_SAFE_NO_PAD
        .decode(sig_b64)
        .map_err(|_| "bad signature encoding")?;
    let sig = Signature::from_slice(&sig_bytes).map_err(|_| "bad signature")?;
    let signing_input = format!("{header_b64}.{payload_b64}");
    verifying
        .verify(signing_input.as_bytes(), &sig)
        .map_err(|_| "signature invalid")?;
    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .map_err(|_| "bad payload encoding")?;
    serde_json::from_slice(&payload_bytes).map_err(|_| "bad payload json".into())
}
