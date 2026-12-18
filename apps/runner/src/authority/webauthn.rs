//! Runner-side WebAuthn (passkey) verification, pure Rust (stack spec §4.4).
//!
//! ## Crypto choices
//!
//! A `webauthn-rs` dependency would pull dozens of transitive crates — its
//! own async ceremony state, attestation-metadata fetchers, and CA stores —
//! for what is, at its core, a synchronous byte check: `sha256(rpId)`, one
//! CBOR parse, and one signature verification over
//! `authenticatorData || sha256(clientDataJSON)`. So this module implements
//! exactly the RP-server half of WebAuthn Level 3 the runner needs, on the
//! crates the tree already carries plus one small pure-Rust dependency:
//!
//! * ES256 verifies through `p256` (pure Rust): the assertion signature on
//!   the wire is ASN.1 DER (W3C WebAuthn §6.5.6), so it is parsed to raw
//!   `r || s` first — exactly what `p256::ecdsa::Signature` consumes.
//! * EdDSA and RS256 verify through `ring` (already carried for sealed
//!   rows), both proven good on this hardware: Ed25519 by direct
//!   sign/verify, RSA by the repo's existing JWT round-trip test.
//! * `sha2`, `base64`, `serde_json` do the hashing, encoding, and
//!   `clientDataJSON` parsing.
//!
//! The accepted surface is closed by construction:
//!
//! * signature algorithms ES256 (required), EdDSA and RS256 (accepted);
//!   anything else refuses;
//! * attestation `none` only — authenticator provenance is out of scope for
//!   a self-hosted single-team runner, and the ceremony binding (challenge,
//!   origin, rpIdHash) is what authenticates the user;
//! * user verification required on every ceremony;
//! * sign-counter regression refused and audited by the caller.
//!
//! Every refusal names its failure class ([`Error`]) without echoing
//! secrets.
//!
//! [`SoftAuth`] (test-only) is the software authenticator the authority and
//! API tests drive: real keys, real `authenticatorData`/`clientDataJSON`
//! bytes, real signatures.
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine as _;
use sha2::{Digest, Sha256};

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// What the RP expects: the relying-party id and the exact allowed origin.
/// The RP ID is `BASE_DOMAIN`, so one passkey covers `api.<base>` and every
/// preview host; the origin must be exactly `https://api.<base>` (or the
/// configured dev API origin on a localhost base).
#[derive(Debug, Clone)]
pub struct Rp {
    pub rp_id: String,
    pub origin: String,
}

/// COSE algorithm labels the runner accepts.
pub const ALG_ES256: i32 = -7;
pub const ALG_EDDSA: i32 = -8;
pub const ALG_RS256: i32 = -257;

/// A verified registration: what the caller stores as the credential.
#[derive(Debug, Clone)]
pub struct Registration {
    /// Raw credential id bytes (stored base64url in the database).
    pub cred_id: Vec<u8>,
    /// COSE algorithm label (`ALG_*`).
    pub alg: i32,
    /// The exact `credentialPublicKey` COSE bytes from `authData`.
    pub cose_key: Vec<u8>,
    /// Sign counter from this ceremony.
    pub sign_count: u32,
    /// Authenticator AAGUID (opaque, informational only).
    pub aaguid: [u8; 16],
}

/// A stored credential, as the assertion path needs it.
#[derive(Debug, Clone)]
pub struct StoredKey {
    pub alg: i32,
    pub cose_key: Vec<u8>,
}

/// Why a ceremony refused. Every variant is a fixed failure class: Display
/// strings never echo the challenge, the origin under test, or key material.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    ClientDataMalformed,
    WrongCeremonyType,
    ChallengeMismatch,
    OriginMismatch,
    AttestationMalformed,
    AttestationFormatUnsupported,
    RpIdMismatch,
    UserVerificationRequired,
    AlgorithmUnsupported,
    KeyMalformed,
    SignatureInvalid,
    CounterRegression,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::ClientDataMalformed => "client data is malformed",
            Self::WrongCeremonyType => "wrong ceremony type",
            Self::ChallengeMismatch => "challenge mismatch",
            Self::OriginMismatch => "origin mismatch",
            Self::AttestationMalformed => "attestation object is malformed",
            Self::AttestationFormatUnsupported => "attestation format not supported",
            Self::RpIdMismatch => "relying-party id mismatch",
            Self::UserVerificationRequired => "user verification required",
            Self::AlgorithmUnsupported => "credential algorithm not supported",
            Self::KeyMalformed => "credential public key is malformed",
            Self::SignatureInvalid => "assertion signature invalid",
            Self::CounterRegression => "sign counter regression",
        };
        f.write_str(s)
    }
}

impl std::error::Error for Error {}

// ---------------------------------------------------------------------------
/// The CBOR subset `attestationObject` and COSE keys need: unsigned and
/// negative ints, byte and text strings, arrays, and maps. Indefinite
/// lengths, tags (unwrapped once), floats, and simple values are refused —
/// no conforming authenticator emits them here.
#[derive(Debug, Clone)]
enum Cbor<'a> {
    Uint(u64),
    Nint(i64),
    Bytes(&'a [u8]),
    Text(&'a str),
    Map(Vec<(Cbor<'a>, Cbor<'a>)>),
}

fn cbor_arg(info: u8, buf: &[u8], pos: &mut usize) -> Result<u64, Error> {
    let err = Error::AttestationMalformed;
    match info {
        n @ 0..=23 => Ok(n as u64),
        24 => {
            *pos += 1;
            buf.get(*pos - 1).map(|b| *b as u64).ok_or(err)
        }
        25 => {
            *pos += 2;
            let s = buf.get(*pos - 2..*pos).ok_or(err)?;
            Ok(u16::from_be_bytes([s[0], s[1]]) as u64)
        }
        26 => {
            *pos += 4;
            let s = buf.get(*pos - 4..*pos).ok_or(err)?;
            Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]) as u64)
        }
        27 => {
            *pos += 8;
            let s = buf.get(*pos - 8..*pos).ok_or(err)?;
            Ok(u64::from_be_bytes([
                s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
            ]))
        }
        _ => Err(err),
    }
}

fn cbor_decode<'a>(buf: &'a [u8], pos: &mut usize) -> Result<Cbor<'a>, Error> {
    let err = Error::AttestationMalformed;
    let head = *buf.get(*pos).ok_or(err)?;
    *pos += 1;
    let major = head >> 5;
    let info = head & 31;
    match major {
        0 => Ok(Cbor::Uint(cbor_arg(info, buf, pos)?)),
        1 => {
            let n = cbor_arg(info, buf, pos)? as i128;
            Ok(Cbor::Nint(-(n + 1) as i64))
        }
        2 => {
            let len = cbor_arg(info, buf, pos)? as usize;
            let s = buf.get(*pos..*pos + len).ok_or(err)?;
            *pos += len;
            Ok(Cbor::Bytes(s))
        }
        3 => {
            let len = cbor_arg(info, buf, pos)? as usize;
            let s = buf.get(*pos..*pos + len).ok_or(err)?;
            *pos += len;
            Ok(Cbor::Text(std::str::from_utf8(s).map_err(|_| err)?))
        }
        5 => {
            let len = cbor_arg(info, buf, pos)? as usize;
            let mut items = Vec::with_capacity(len.min(64));
            for _ in 0..len {
                let k = cbor_decode(buf, pos)?;
                let v = cbor_decode(buf, pos)?;
                items.push((k, v));
            }
            Ok(Cbor::Map(items))
        }
        // Tag: unwrap one level. Tags carry no security semantics here, and
        // no conforming authenticator emits them inside attestationObject.
        6 => {
            cbor_arg(info, buf, pos)?;
            cbor_decode(buf, pos)
        }
        _ => Err(err),
    }
}

fn cbor_int(value: &Cbor<'_>) -> Option<i64> {
    match value {
        Cbor::Uint(n) => i64::try_from(*n).ok(),
        Cbor::Nint(n) => Some(*n),
        _ => None,
    }
}

fn map_get<'a, 'b>(map: &'b [(Cbor<'a>, Cbor<'a>)], key: &Cbor<'_>) -> Option<&'b Cbor<'a>> {
    map.iter().find_map(|(k, v)| {
        let same = match (k, key) {
            (Cbor::Uint(a), Cbor::Uint(b)) => a == b,
            (Cbor::Nint(a), Cbor::Nint(b)) => a == b,
            (Cbor::Text(a), Cbor::Text(b)) => a == b,
            _ => false,
        };
        same.then_some(v)
    })
}

// ---------------------------------------------------------------------------
// clientDataJSON
// ---------------------------------------------------------------------------

struct ClientData {
    ceremony: String,
    challenge: Vec<u8>,
    origin: String,
}
fn b64url_lenient(s: &str) -> Result<Vec<u8>, Error> {
    if s.contains('=') {
        URL_SAFE.decode(s).map_err(|_| Error::ClientDataMalformed)
    } else {
        URL_SAFE_NO_PAD
            .decode(s)
            .map_err(|_| Error::ClientDataMalformed)
    }
}
fn parse_client_data(json: &[u8]) -> Result<ClientData, Error> {
    let value: serde_json::Value =
        serde_json::from_slice(json).map_err(|_| Error::ClientDataMalformed)?;
    let ceremony = value
        .get("type")
        .and_then(|v| v.as_str())
        .ok_or(Error::ClientDataMalformed)?;
    let challenge_b64 = value
        .get("challenge")
        .and_then(|v| v.as_str())
        .ok_or(Error::ClientDataMalformed)?;
    let origin = value
        .get("origin")
        .and_then(|v| v.as_str())
        .ok_or(Error::ClientDataMalformed)?;
    // `tokenBinding` carries no RP meaning here; `crossOrigin` is only
    // relevant to iframes, which the runner's `frame-ancestors 'none'`
    // pages never are.
    Ok(ClientData {
        ceremony: ceremony.to_string(),
        challenge: b64url_lenient(challenge_b64)?,
        origin: origin.to_string(),
    })
}

// ---------------------------------------------------------------------------
// Registration verification
// ---------------------------------------------------------------------------

const FLAG_UP: u8 = 0x01;
const FLAG_UV: u8 = 0x04;
const FLAG_AT: u8 = 0x40;

/// Maximum credential id length (WebAuthn §6.1: 1023 bytes).
const MAX_CRED_ID_LEN: usize = 1023;

fn rp_id_hash(rp_id: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(rp_id.as_bytes());
    hasher.finalize().into()
}

fn check_ceremony(
    rp: &Rp,
    client_data: &[u8],
    want_type: &str,
    challenge: &[u8],
) -> Result<(), Error> {
    let data = parse_client_data(client_data)?;
    if data.ceremony != want_type {
        return Err(Error::WrongCeremonyType);
    }
    if data.challenge.as_slice() != challenge {
        return Err(Error::ChallengeMismatch);
    }
    // Exact match, byte for byte: no normalization, no subdomain or
    // port tolerance. The dev origin is part of `Rp`, so localhost
    // development keeps working without a special case here.
    if data.origin != rp.origin {
        return Err(Error::OriginMismatch);
    }
    Ok(())
}

/// Verify a `webauthn.create` ceremony: `client_data_json` is the raw
/// `clientDataJSON`, `attestation_object` the raw CBOR. `challenge` is the
/// exact challenge bytes the server issued for this ceremony.
pub fn verify_registration(
    rp: &Rp,
    challenge: &[u8],
    client_data_json: &[u8],
    attestation_object: &[u8],
) -> Result<Registration, Error> {
    check_ceremony(rp, client_data_json, "webauthn.create", challenge)?;
    let mut pos = 0;
    let top = cbor_decode(attestation_object, &mut pos).map_err(|_| Error::AttestationMalformed)?;
    if pos != attestation_object.len() {
        return Err(Error::AttestationMalformed);
    }
    let Cbor::Map(top) = top else {
        return Err(Error::AttestationMalformed);
    };
    let fmt = map_get(&top, &Cbor::Text("fmt"))
        .and_then(|v| match v {
            Cbor::Text(s) => Some(*s),
            _ => None,
        })
        .ok_or(Error::AttestationMalformed)?;
    // Attestation is `none`: the runner keeps no provenance CA store.
    if fmt != "none" {
        return Err(Error::AttestationFormatUnsupported);
    }
    let auth_data = map_get(&top, &Cbor::Text("authData"))
        .and_then(|v| match v {
            Cbor::Bytes(b) => Some(*b),
            _ => None,
        })
        .ok_or(Error::AttestationMalformed)?;
    if auth_data.len() < 37 {
        return Err(Error::AttestationMalformed);
    }
    if auth_data[..32] != rp_id_hash(&rp.rp_id) {
        return Err(Error::RpIdMismatch);
    }
    let flags = auth_data[32];
    if flags & FLAG_UP == 0 || flags & FLAG_UV == 0 {
        return Err(Error::UserVerificationRequired);
    }
    if flags & FLAG_AT == 0 {
        return Err(Error::AttestationMalformed);
    }
    let sign_count =
        u32::from_be_bytes([auth_data[33], auth_data[34], auth_data[35], auth_data[36]]);
    let rest = &auth_data[37..];
    if rest.len() < 18 {
        return Err(Error::AttestationMalformed);
    }
    let mut aaguid = [0u8; 16];
    aaguid.copy_from_slice(&rest[..16]);
    let cred_len = u16::from_be_bytes([rest[16], rest[17]]) as usize;
    if cred_len == 0 || cred_len > MAX_CRED_ID_LEN || rest.len() < 18 + cred_len {
        return Err(Error::AttestationMalformed);
    }
    let cred_id = rest[18..18 + cred_len].to_vec();
    let cose_start = 18 + cred_len;
    let mut cpos = 0;
    let cose_value =
        cbor_decode(&rest[cose_start..], &mut cpos).map_err(|_| Error::KeyMalformed)?;
    let cose_key = rest[cose_start..cose_start + cpos].to_vec();
    let Cbor::Map(cose) = cose_value else {
        return Err(Error::KeyMalformed);
    };
    let alg = map_get(&cose, &Cbor::Uint(3))
        .and_then(cbor_int)
        .and_then(|n| i32::try_from(n).ok())
        .ok_or(Error::KeyMalformed)?;
    if !matches!(alg, ALG_ES256 | ALG_EDDSA | ALG_RS256) {
        return Err(Error::AlgorithmUnsupported);
    }
    // The key bytes must actually parse for the claimed algorithm: storing
    // an unverifiable credential would lock the principal out at login.
    parse_key_material(alg, &cose)?;
    Ok(Registration {
        cred_id,
        alg,
        cose_key,
        sign_count,
        aaguid,
    })
}

// ---------------------------------------------------------------------------
// COSE key material + signature verification (all through `ring`)
// ---------------------------------------------------------------------------

enum ParsedKey {
    Es256([u8; 65]),
    Ed25519([u8; 32]),
    Rs256 { spki: Vec<u8> },
}

fn cose_bytes<'a>(map: &'a [(Cbor<'a>, Cbor<'a>)], label: i64) -> Result<&'a [u8], Error> {
    let key = if label >= 0 {
        Cbor::Uint(label as u64)
    } else {
        Cbor::Nint(label)
    };
    match map_get(map, &key) {
        Some(Cbor::Bytes(b)) => Ok(b),
        _ => Err(Error::KeyMalformed),
    }
}

fn cose_int(map: &[(Cbor<'_>, Cbor<'_>)], label: i64) -> Result<i64, Error> {
    let key = if label >= 0 {
        Cbor::Uint(label as u64)
    } else {
        Cbor::Nint(label)
    };
    map_get(map, &key)
        .and_then(cbor_int)
        .ok_or(Error::KeyMalformed)
}

fn parse_key_material(alg: i32, cose: &[(Cbor<'_>, Cbor<'_>)]) -> Result<ParsedKey, Error> {
    match alg {
        ALG_ES256 => {
            // EC2 / P-256: {1: 2, 3: -7, -1: 1, -2: x, -3: y}.
            if cose_int(cose, 1)? != 2 || cose_int(cose, -1)? != 1 {
                return Err(Error::KeyMalformed);
            }
            let x = cose_bytes(cose, -2)?;
            let y = cose_bytes(cose, -3)?;
            if x.len() != 32 || y.len() != 32 {
                return Err(Error::KeyMalformed);
            }
            let mut point = [0u8; 65];
            point[0] = 0x04;
            point[1..33].copy_from_slice(x);
            point[33..].copy_from_slice(y);
            Ok(ParsedKey::Es256(point))
        }
        ALG_EDDSA => {
            // OKP / Ed25519: {1: 1, 3: -8, -1: 6, -2: x}.
            if cose_int(cose, 1)? != 1 || cose_int(cose, -1)? != 6 {
                return Err(Error::KeyMalformed);
            }
            let x = cose_bytes(cose, -2)?;
            if x.len() != 32 {
                return Err(Error::KeyMalformed);
            }
            let mut raw = [0u8; 32];
            raw.copy_from_slice(x);
            Ok(ParsedKey::Ed25519(raw))
        }
        ALG_RS256 => {
            // RSA: {1: 3, 3: -257, -1: n, -2: e}. Floor at 2048-bit keys:
            // a principal's own weak key is still the RP's problem to
            // refuse.
            if cose_int(cose, 1)? != 3 {
                return Err(Error::KeyMalformed);
            }
            let n = cose_bytes(cose, -1)?;
            let e = cose_bytes(cose, -2)?;
            if n.len() < 256 || n.len() > 512 || e.is_empty() || e.len() > 8 {
                return Err(Error::KeyMalformed);
            }
            Ok(ParsedKey::Rs256 {
                spki: rsa_public_key_der(n, e),
            })
        }
        _ => Err(Error::AlgorithmUnsupported),
    }
}

/// Parse a stored credential into verifiable key material.
fn parse_stored_key(key: &StoredKey) -> Result<ParsedKey, Error> {
    let mut pos = 0;
    let value = cbor_decode(&key.cose_key, &mut pos).map_err(|_| Error::KeyMalformed)?;
    if pos != key.cose_key.len() {
        return Err(Error::KeyMalformed);
    }
    let Cbor::Map(map) = value else {
        return Err(Error::KeyMalformed);
    };
    let alg = map_get(&map, &Cbor::Uint(3))
        .and_then(cbor_int)
        .and_then(|n| i32::try_from(n).ok())
        .ok_or(Error::KeyMalformed)?;
    if alg != key.alg {
        return Err(Error::KeyMalformed);
    }
    parse_key_material(alg, &map)
}

// --- tiny DER writer (RSA SPKI + ECDSA signature encoding) ---

fn der_len(out: &mut Vec<u8>, len: usize) {
    if len < 128 {
        out.push(len as u8);
    } else {
        let mut n = len;
        let mut stack = [0u8; 8];
        let mut count = 0;
        while n > 0 {
            stack[count] = (n & 0xff) as u8;
            n >>= 8;
            count += 1;
        }
        out.push(0x80 | count as u8);
        for b in stack[..count].iter().rev() {
            out.push(*b);
        }
    }
}

fn der_tlv(out: &mut Vec<u8>, tag: u8, body: &[u8]) {
    out.push(tag);
    der_len(out, body.len());
    out.extend_from_slice(body);
}

fn der_integer(out: &mut Vec<u8>, unsigned: &[u8]) {
    let mut v = unsigned;
    while v.len() > 1 && v[0] == 0 && v[1] & 0x80 == 0 {
        v = &v[1..];
    }
    let mut body = Vec::with_capacity(v.len() + 1);
    if v.first().is_some_and(|b| b & 0x80 != 0) {
        body.push(0);
    }
    body.extend_from_slice(v);
    der_tlv(out, 0x02, &body);
}

/// Bare `RSAPublicKey` DER (`SEQUENCE { n, e }`, RFC 8017): the shape
/// `ring` verifies for RSA — unlike EC/EdDSA keys, RSA keys are *not*
/// wrapped in an X.509 SPKI (see the repo's existing JWT round-trip test).
fn rsa_public_key_der(n: &[u8], e: &[u8]) -> Vec<u8> {
    let mut inner = Vec::new();
    der_integer(&mut inner, n);
    der_integer(&mut inner, e);
    let mut out = Vec::new();
    der_tlv(&mut out, 0x30, &inner);
    out
}

/// Parse an ASN.1 DER `SEQUENCE { INTEGER r, INTEGER s }` P-256 signature
/// into raw `r || s`. DER is the specified wire form (W3C WebAuthn
/// §6.5.6); `verify_with_key` additionally tolerates a 64-byte raw
/// signature, which verifies to the identical `(r, s)` through the same
/// strict `p256` parse. Only minimal DER is accepted: short or long
/// length forms, integers with no over-long padding (a proper-DER leading
/// zero absorbed, a short value zero-extended). Anything else is `None`,
/// and the caller refuses the ceremony.
fn es256_sig_from_der(der: &[u8]) -> Option<[u8; 64]> {
    fn take<'a>(der: &mut &'a [u8], tag: u8) -> Option<&'a [u8]> {
        let (t, rest) = der.split_first()?;
        if *t != tag {
            return None;
        }
        let (l, mut rest) = rest.split_first()?;
        let mut len = usize::from(*l);
        if len & 0x80 != 0 {
            let n = len & 0x7f;
            if n == 0 || n > 2 || rest.len() < n {
                return None;
            }
            len = 0;
            for _ in 0..n {
                len = (len << 8) | usize::from(rest[0]);
                rest = &rest[1..];
            }
        }
        if rest.len() < len {
            return None;
        }
        let (body, tail) = rest.split_at(len);
        *der = tail;
        Some(body)
    }
    fn integer(raw: &mut [u8; 64], at: usize, mut v: &[u8]) -> bool {
        if v.len() == 33 {
            // Proper DER pads a would-be-negative integer with a leading
            // zero; anything else 33-long is malformed.
            if v[0] != 0 || v[1] & 0x80 == 0 {
                return false;
            }
            v = &v[1..];
        }
        if v.len() > 32 {
            return false;
        }
        if v.len() > 1 && v[0] == 0 {
            // Non-minimal: proper DER never left-pads.
            return false;
        }
        raw[at + (32 - v.len())..at + 32].copy_from_slice(v);
        true
    }
    let mut outer = der;
    let mut seq = take(&mut outer, 0x30)?;
    if !outer.is_empty() {
        return None;
    }
    let r = take(&mut seq, 0x02)?;
    let s = take(&mut seq, 0x02)?;
    if !seq.is_empty() {
        return None;
    }
    let mut raw = [0u8; 64];
    if !integer(&mut raw, 0, r) || !integer(&mut raw, 32, s) {
        return None;
    }
    Some(raw)
}

fn verify_with_key(key: &ParsedKey, message: &[u8], signature: &[u8]) -> Result<(), Error> {
    use ring::signature::UnparsedPublicKey;
    match key {
        ParsedKey::Es256(point) => {
            // ES256 through `p256` (pure Rust): the assertion signature on
            // the wire is ASN.1 DER (W3C WebAuthn §6.5.6), parsed to raw
            // `r || s` first; a 64-byte raw form is accepted too, for
            // devices that send it. Anything else-shaped refuses below.
            use p256::ecdsa::signature::Verifier as _;
            let key = p256::ecdsa::VerifyingKey::from_sec1_bytes(point)
                .map_err(|_| Error::SignatureInvalid)?;
            let raw;
            let wire: &[u8] = if signature.len() == 64 {
                signature
            } else {
                raw = es256_sig_from_der(signature).ok_or(Error::SignatureInvalid)?;
                &raw
            };
            let sig =
                p256::ecdsa::Signature::try_from(wire).map_err(|_| Error::SignatureInvalid)?;
            key.verify(message, &sig)
                .map_err(|_| Error::SignatureInvalid)
        }
        ParsedKey::Ed25519(raw) => UnparsedPublicKey::new(&ring::signature::ED25519, raw)
            .verify(message, signature)
            .map_err(|_| Error::SignatureInvalid),
        ParsedKey::Rs256 { spki } => UnparsedPublicKey::new(
            &ring::signature::RSA_PKCS1_1024_8192_SHA256_FOR_LEGACY_USE_ONLY,
            spki,
        )
        .verify(message, signature)
        .map_err(|_| Error::SignatureInvalid),
    }
}

// ---------------------------------------------------------------------------
// Assertion verification
// ---------------------------------------------------------------------------

/// Verify a `webauthn.get` ceremony. Returns the new sign counter for the
/// caller to store. `stored_count` is the counter from the last verified
/// ceremony (0 when the credential never reported one).
pub fn verify_assertion(
    rp: &Rp,
    key: &StoredKey,
    stored_count: u32,
    challenge: &[u8],
    client_data_json: &[u8],
    authenticator_data: &[u8],
    signature: &[u8],
) -> Result<u32, Error> {
    check_ceremony(rp, client_data_json, "webauthn.get", challenge)?;
    if authenticator_data.len() < 37 {
        return Err(Error::AttestationMalformed);
    }
    if authenticator_data[..32] != rp_id_hash(&rp.rp_id) {
        return Err(Error::RpIdMismatch);
    }
    let flags = authenticator_data[32];
    if flags & FLAG_UP == 0 || flags & FLAG_UV == 0 {
        return Err(Error::UserVerificationRequired);
    }
    let count = u32::from_be_bytes([
        authenticator_data[33],
        authenticator_data[34],
        authenticator_data[35],
        authenticator_data[36],
    ]);
    // Counter rule: a credential that never counts (0 stays 0) is accepted;
    // anything else must strictly advance. A regression means a cloned
    // authenticator until proven otherwise.
    if (stored_count != 0 || count != 0) && count <= stored_count {
        return Err(Error::CounterRegression);
    }
    let parsed = parse_stored_key(key)?;
    let mut hasher = Sha256::new();
    hasher.update(client_data_json);
    let client_hash = hasher.finalize();
    let mut message = Vec::with_capacity(authenticator_data.len() + 32);
    message.extend_from_slice(authenticator_data);
    message.extend_from_slice(&client_hash);
    verify_with_key(&parsed, &message, signature)?;
    Ok(count)
}

// ---------------------------------------------------------------------------
// Software authenticator (tests only)
// ---------------------------------------------------------------------------

/// A software authenticator for tests: real keys, real ceremony bytes, real
/// signatures. Never compiled into the runner.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::KeyPair as _;

    const TEST_AAGUID: [u8; 16] = *b"noite-testaaguid";

    enum Keypair {
        Es256 {
            secret: [u8; 32],
            point: [u8; 65],
        },
        Ed25519 {
            pkcs8: Vec<u8>,
            public: [u8; 32],
        },
        Rs256 {
            pair: Vec<u8>,
            n: Vec<u8>,
            e: Vec<u8>,
        },
    }

    pub(crate) struct SoftAuth {
        key: Keypair,
        pub cred_id: Vec<u8>,
    }

    /// Test-only RSA-2048 private key (PKCS#8 DER). Generated once with
    /// `openssl genpkey`; committed so the RS256 path signs without a new
    /// dependency (`ring` cannot generate RSA keys, only use them).
    const RSA_TEST_KEY_DER: &[u8] = include_bytes!("testdata/webauthn_rsa_test_key.der");

    fn random_bytes(n: usize) -> Vec<u8> {
        use ring::rand::SecureRandom;
        let rng = SystemRandom::new();
        let mut out = vec![0u8; n];
        rng.fill(&mut out).expect("rng");
        out
    }

    /// Walk PKCS#8 DER to the RSA `n` and `e` (test fixtures only).
    fn rsa_ne_from_pkcs8(pkcs8: &[u8]) -> (Vec<u8>, Vec<u8>) {
        fn read_tlv(buf: &[u8], pos: &mut usize, tag: u8) -> Vec<u8> {
            assert_eq!(buf[*pos], tag, "test key DER shape");
            *pos += 1;
            let first = buf[*pos];
            *pos += 1;
            let len = if first & 0x80 == 0 {
                first as usize
            } else {
                let count = (first & 0x7f) as usize;
                let mut len = 0usize;
                for _ in 0..count {
                    len = (len << 8) | buf[*pos] as usize;
                    *pos += 1;
                }
                len
            };
            let body = buf[*pos..*pos + len].to_vec();
            *pos += len;
            body
        }
        let mut pos = 0;
        let outer = read_tlv(pkcs8, &mut pos, 0x30);
        let mut o = 0;
        let _version = read_tlv(&outer, &mut o, 0x02);
        let _alg = read_tlv(&outer, &mut o, 0x30);
        let octet = read_tlv(&outer, &mut o, 0x04);
        let mut i = 0;
        let inner = read_tlv(&octet, &mut i, 0x30);
        let mut p = 0;
        let _v = read_tlv(&inner, &mut p, 0x02);
        let n = read_tlv(&inner, &mut p, 0x02);
        let e = read_tlv(&inner, &mut p, 0x02);
        (n, e)
    }

    // Minimal CBOR writer for test key encoding: the exact shapes
    // `parse_key_material` accepts, so a passing round-trip proves both
    // halves agree. Named `cb_*` to stay clear of the production `cose_*`
    // extractors at file scope.
    fn cb_head(out: &mut Vec<u8>, major: u8, n: u64) {
        if n < 24 {
            out.push(major << 5 | n as u8);
        } else if n < 256 {
            out.push(major << 5 | 24);
            out.push(n as u8);
        } else if n < 65536 {
            out.push(major << 5 | 25);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        } else {
            out.push(major << 5 | 26);
            out.extend_from_slice(&(n as u32).to_be_bytes());
        }
    }
    fn cb_int(out: &mut Vec<u8>, n: i64) {
        if n >= 0 {
            cb_head(out, 0, n as u64);
        } else {
            cb_head(out, 1, (-(n + 1)) as u64);
        }
    }
    fn cb_bytes(out: &mut Vec<u8>, b: &[u8]) {
        cb_head(out, 2, b.len() as u64);
        out.extend_from_slice(b);
    }

    impl SoftAuth {
        pub fn p256() -> Self {
            // Deterministic test key: no RNG-trait plumbing, and `p256`
            // signatures are deterministic RFC 6979 anyway. Distinct
            // authenticators still differ by their random credential id.
            let secret = [0x11u8; 32];
            let signing = p256::ecdsa::SigningKey::from(
                p256::SecretKey::from_slice(&secret).expect("test key"),
            );
            let mut point = [0u8; 65];
            point.copy_from_slice(signing.verifying_key().to_sec1_bytes().as_ref());
            Self {
                key: Keypair::Es256 { secret, point },
                cred_id: random_bytes(32),
            }
        }

        pub fn ed25519() -> Self {
            let rng = SystemRandom::new();
            let doc =
                ring::signature::Ed25519KeyPair::generate_pkcs8(&rng).expect("ed25519 keygen");
            let pair =
                ring::signature::Ed25519KeyPair::from_pkcs8(doc.as_ref()).expect("ed25519 parse");
            let mut public = [0u8; 32];
            public.copy_from_slice(pair.public_key().as_ref());
            Self {
                key: Keypair::Ed25519 {
                    pkcs8: doc.as_ref().to_vec(),
                    public,
                },
                cred_id: random_bytes(32),
            }
        }

        pub fn rsa2048() -> Self {
            let (n, e) = rsa_ne_from_pkcs8(RSA_TEST_KEY_DER);
            assert!(n.len() >= 255, "test RSA key is 2048-bit");
            Self {
                key: Keypair::Rs256 {
                    pair: RSA_TEST_KEY_DER.to_vec(),
                    n,
                    e,
                },
                cred_id: random_bytes(32),
            }
        }

        /// COSE `credentialPublicKey` for a P-256 uncompressed point: the
        /// shape an external producer (e.g. openssl) must match for the
        /// fixture test below to mean anything.
        pub(crate) fn cose_ec2_p256(point: &[u8; 65]) -> Vec<u8> {
            let mut out = Vec::new();
            cb_head(&mut out, 5, 5);
            cb_int(&mut out, 1);
            cb_int(&mut out, 2);
            cb_int(&mut out, 3);
            cb_int(&mut out, -7);
            cb_int(&mut out, -1);
            cb_int(&mut out, 1);
            cb_int(&mut out, -2);
            cb_bytes(&mut out, &point[1..33]);
            cb_int(&mut out, -3);
            cb_bytes(&mut out, &point[33..65]);
            out
        }
        fn cose_key(&self) -> Vec<u8> {
            let mut out = Vec::new();
            match &self.key {
                Keypair::Es256 { point, .. } => return Self::cose_ec2_p256(point),
                Keypair::Ed25519 { public, .. } => {
                    cb_head(&mut out, 5, 4);
                    cb_int(&mut out, 1);
                    cb_int(&mut out, 1);
                    cb_int(&mut out, 3);
                    cb_int(&mut out, -8);
                    cb_int(&mut out, -1);
                    cb_int(&mut out, 6);
                    cb_int(&mut out, -2);
                    cb_bytes(&mut out, public);
                }
                Keypair::Rs256 { n, e, .. } => {
                    cb_head(&mut out, 5, 4);
                    cb_int(&mut out, 1);
                    cb_int(&mut out, 3);
                    cb_int(&mut out, 3);
                    cb_int(&mut out, -257);
                    cb_int(&mut out, -1);
                    cb_bytes(&mut out, n);
                    cb_int(&mut out, -2);
                    cb_bytes(&mut out, e);
                }
            }
            out
        }

        fn client_data(&self, ceremony: &str, origin: &str, challenge: &[u8]) -> Vec<u8> {
            serde_json::json!({
                "type": ceremony,
                "challenge": URL_SAFE_NO_PAD.encode(challenge),
                "origin": origin,
            })
            .to_string()
            .into_bytes()
        }

        fn sign(&self, message: &[u8]) -> Vec<u8> {
            let rng = SystemRandom::new();
            match &self.key {
                Keypair::Es256 { secret, .. } => {
                    use p256::ecdsa::signature::Signer as _;
                    let signing = p256::ecdsa::SigningKey::from(
                        p256::SecretKey::from_slice(secret).expect("test key"),
                    );
                    let sig: p256::ecdsa::Signature = signing.sign(message);
                    sig.to_bytes().to_vec()
                }
                Keypair::Ed25519 { pkcs8, .. } => {
                    let pair =
                        ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8).expect("ed25519 parse");
                    pair.sign(message).as_ref().to_vec()
                }
                Keypair::Rs256 { pair, .. } => {
                    let pair = ring::signature::RsaKeyPair::from_pkcs8(pair).expect("rsa parse");
                    let mut sig = vec![0u8; pair.public().modulus_len()];
                    pair.sign(&ring::signature::RSA_PKCS1_SHA256, &rng, message, &mut sig)
                        .expect("rsa sign");
                    sig
                }
            }
        }

        /// A full `create` ceremony. `flags` defaults to UP|UV|AT when
        /// `None`; pass explicit flags for negative tests.
        pub fn register(
            &self,
            rp_id: &str,
            origin: &str,
            challenge: &[u8],
            flags: Option<u8>,
        ) -> (Vec<u8>, Vec<u8>) {
            let client_data = self.client_data("webauthn.create", origin, challenge);
            let mut auth_data = Vec::new();
            auth_data.extend_from_slice(&rp_id_hash(rp_id));
            auth_data.push(flags.unwrap_or(FLAG_UP | FLAG_UV | FLAG_AT));
            auth_data.extend_from_slice(&0u32.to_be_bytes());
            auth_data.extend_from_slice(&TEST_AAGUID);
            auth_data.extend_from_slice(&(self.cred_id.len() as u16).to_be_bytes());
            auth_data.extend_from_slice(&self.cred_id);
            auth_data.extend_from_slice(&self.cose_key());
            // attestationObject {fmt: "none", authData, attStmt: {}}.
            let mut obj = Vec::new();
            obj.push(0xa3);
            obj.push(0x63);
            obj.extend_from_slice(b"fmt");
            obj.push(0x64);
            obj.extend_from_slice(b"none");
            obj.push(0x68);
            obj.extend_from_slice(b"authData");
            if auth_data.len() < 256 {
                obj.push(0x58);
                obj.push(auth_data.len() as u8);
            } else {
                obj.push(0x59);
                obj.extend_from_slice(&(auth_data.len() as u16).to_be_bytes());
            }
            obj.extend_from_slice(&auth_data);
            obj.push(0x67);
            obj.extend_from_slice(b"attStmt");
            obj.push(0xa0);
            (client_data, obj)
        }

        /// A full `get` ceremony at the given sign counter.
        pub fn authenticate(
            &self,
            rp_id: &str,
            origin: &str,
            challenge: &[u8],
            sign_count: u32,
        ) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
            let client_data = self.client_data("webauthn.get", origin, challenge);
            let mut auth_data = Vec::new();
            auth_data.extend_from_slice(&rp_id_hash(rp_id));
            auth_data.push(FLAG_UP | FLAG_UV);
            auth_data.extend_from_slice(&sign_count.to_be_bytes());
            let mut hasher = Sha256::new();
            hasher.update(&client_data);
            let client_hash = hasher.finalize();
            let mut message = auth_data.clone();
            message.extend_from_slice(&client_hash);
            let sig = self.sign(&message);
            (client_data, auth_data, sig)
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::test_support::SoftAuth;
    use super::*;

    fn rp() -> Rp {
        Rp {
            rp_id: "noite.now".to_string(),
            origin: "https://api.noite.now".to_string(),
        }
    }

    fn challenge() -> Vec<u8> {
        vec![7u8; 32]
    }

    #[test]
    fn es256_round_trip() {
        let auth = SoftAuth::p256();
        let rp = rp();
        let (cd, ao) = auth.register(&rp.rp_id, &rp.origin, &challenge(), None);
        let reg = verify_registration(&rp, &challenge(), &cd, &ao).expect("register");
        assert_eq!(reg.alg, ALG_ES256);
        assert_eq!(reg.cred_id, auth.cred_id);
        let key = StoredKey {
            alg: reg.alg,
            cose_key: reg.cose_key,
        };
        let (cd, ad, sig) = auth.authenticate(&rp.rp_id, &rp.origin, &challenge(), 1);
        let count = verify_assertion(&rp, &key, 0, &challenge(), &cd, &ad, &sig).expect("assert");
        assert_eq!(count, 1);
    }

    fn round_trip(auth: &SoftAuth) {
        let rp = rp();
        let (cd, ao) = auth.register(&rp.rp_id, &rp.origin, &challenge(), None);
        let reg = verify_registration(&rp, &challenge(), &cd, &ao).expect("register");
        let key = StoredKey {
            alg: reg.alg,
            cose_key: reg.cose_key,
        };
        let (cd, ad, sig) = auth.authenticate(&rp.rp_id, &rp.origin, &challenge(), 1);
        assert_eq!(
            verify_assertion(&rp, &key, 0, &challenge(), &cd, &ad, &sig),
            Ok(1)
        );
    }
    #[test]
    fn eddsa_round_trip() {
        round_trip(&SoftAuth::ed25519());
    }
    #[test]
    fn rs256_round_trip() {
        round_trip(&SoftAuth::rsa2048());
    }

    #[test]
    fn wrong_origin_refused() {
        let auth = SoftAuth::p256();
        let rp = rp();
        let (cd, ao) = auth.register(&rp.rp_id, "https://evil.example", &challenge(), None);
        assert_eq!(
            verify_registration(&rp, &challenge(), &cd, &ao).unwrap_err(),
            Error::OriginMismatch
        );
        // Registration under the right origin, assertion from the wrong one.
        let (cd, ao) = auth.register(&rp.rp_id, &rp.origin, &challenge(), None);
        let reg = verify_registration(&rp, &challenge(), &cd, &ao).expect("register");
        let key = StoredKey {
            alg: reg.alg,
            cose_key: reg.cose_key,
        };
        let (cd, ad, sig) = auth.authenticate(&rp.rp_id, "https://evil.example", &challenge(), 1);
        assert_eq!(
            verify_assertion(&rp, &key, 0, &challenge(), &cd, &ad, &sig),
            Err(Error::OriginMismatch)
        );
    }

    #[test]
    fn wrong_rp_id_hash_refused() {
        let auth = SoftAuth::p256();
        let rp = rp();
        let (cd, ao) = auth.register("other.example", &rp.origin, &challenge(), None);
        assert_eq!(
            verify_registration(&rp, &challenge(), &cd, &ao).unwrap_err(),
            Error::RpIdMismatch
        );
    }

    #[test]
    fn uv_missing_refused() {
        let auth = SoftAuth::p256();
        let rp = rp();
        // UP without UV.
        let (cd, ao) = auth.register(&rp.rp_id, &rp.origin, &challenge(), Some(FLAG_UP | FLAG_AT));
        assert_eq!(
            verify_registration(&rp, &challenge(), &cd, &ao).unwrap_err(),
            Error::UserVerificationRequired
        );
    }

    #[test]
    fn challenge_mismatch_refused() {
        let auth = SoftAuth::p256();
        let rp = rp();
        let (cd, ao) = auth.register(&rp.rp_id, &rp.origin, &challenge(), None);
        assert_eq!(
            verify_registration(&rp, &[9u8; 32], &cd, &ao).unwrap_err(),
            Error::ChallengeMismatch
        );
    }

    #[test]
    fn ceremony_type_confusion_refused() {
        // A `get` clientData presented as a registration, and vice versa.
        let auth = SoftAuth::p256();
        let rp = rp();
        let (cd_get, ad, sig) = auth.authenticate(&rp.rp_id, &rp.origin, &challenge(), 1);
        assert_eq!(
            verify_registration(&rp, &challenge(), &cd_get, &ad).unwrap_err(),
            Error::WrongCeremonyType
        );
        let (cd_create, ao) = auth.register(&rp.rp_id, &rp.origin, &challenge(), None);
        let reg = verify_registration(&rp, &challenge(), &cd_create, &ao).expect("register");
        let key = StoredKey {
            alg: reg.alg,
            cose_key: reg.cose_key,
        };
        assert_eq!(
            verify_assertion(&rp, &key, 0, &challenge(), &cd_create, &ad, &sig),
            Err(Error::WrongCeremonyType)
        );
    }

    #[test]
    fn tampered_signature_refused() {
        let auth = SoftAuth::p256();
        let rp = rp();
        let (cd, ao) = auth.register(&rp.rp_id, &rp.origin, &challenge(), None);
        let reg = verify_registration(&rp, &challenge(), &cd, &ao).expect("register");
        let key = StoredKey {
            alg: reg.alg,
            cose_key: reg.cose_key,
        };
        let (cd, ad, mut sig) = auth.authenticate(&rp.rp_id, &rp.origin, &challenge(), 1);
        sig[10] ^= 0xff;
        assert_eq!(
            verify_assertion(&rp, &key, 0, &challenge(), &cd, &ad, &sig),
            Err(Error::SignatureInvalid)
        );
        // Tampered authenticatorData (the counter byte) invalidates the
        // signature too.
        let (cd, mut ad, sig) = auth.authenticate(&rp.rp_id, &rp.origin, &challenge(), 1);
        ad[35] ^= 0xff;
        assert_eq!(
            verify_assertion(&rp, &key, 0, &challenge(), &cd, &ad, &sig),
            Err(Error::SignatureInvalid)
        );
    }

    #[test]
    fn counter_regression_refused() {
        let auth = SoftAuth::p256();
        let rp = rp();
        let (cd, ao) = auth.register(&rp.rp_id, &rp.origin, &challenge(), None);
        let reg = verify_registration(&rp, &challenge(), &cd, &ao).expect("register");
        let key = StoredKey {
            alg: reg.alg,
            cose_key: reg.cose_key,
        };
        let (cd, ad, sig) = auth.authenticate(&rp.rp_id, &rp.origin, &challenge(), 5);
        assert_eq!(
            verify_assertion(&rp, &key, 0, &challenge(), &cd, &ad, &sig),
            Ok(5)
        );
        // Replay the same counter: refused.
        assert_eq!(
            verify_assertion(&rp, &key, 5, &challenge(), &cd, &ad, &sig),
            Err(Error::CounterRegression)
        );
        // A lower counter: refused.
        let (cd, ad, sig) = auth.authenticate(&rp.rp_id, &rp.origin, &challenge(), 3);
        assert_eq!(
            verify_assertion(&rp, &key, 5, &challenge(), &cd, &ad, &sig),
            Err(Error::CounterRegression)
        );
        // Counterless authenticators (0 stays 0) keep working.
        let (cd, ad, sig) = auth.authenticate(&rp.rp_id, &rp.origin, &challenge(), 0);
        assert_eq!(
            verify_assertion(&rp, &key, 0, &challenge(), &cd, &ad, &sig),
            Ok(0)
        );
    }

    #[test]
    fn unsupported_algorithm_and_format_refused() {
        // Layout from `SoftAuth::register` with a 32-byte credential id:
        // `a3 63"f""m""t" 64"n""o""n""e" 68"authData" 58<len> authData…`.
        // authData is `rpIdHash(32) flags count(4) aaguid(16) len(2)
        // credId(32) cose…`, so the COSE alg value sits at a fixed offset.
        let auth = SoftAuth::p256();
        let rp = rp();
        let (cd, mut ao) = auth.register(&rp.rp_id, &rp.origin, &challenge(), None);
        assert_eq!(
            &ao[0..21],
            &[
                0xa3, 0x63, b'f', b'm', b't', 0x64, b'n', b'o', b'n', b'e', 0x68, b'a', b'u', b't',
                b'h', b'D', b'a', b't', b'a', 0x58, 0xa4
            ][..]
        );
        assert_eq!(&ao[111..113], &[0x03, 0x26]);
        ao.splice(112..113, [0x39, 0x03, 0xe6]);
        ao[20] += 2;
        assert_eq!(
            verify_registration(&rp, &challenge(), &cd, &ao).unwrap_err(),
            Error::AlgorithmUnsupported
        );
        let (cd, mut ao) = auth.register(&rp.rp_id, &rp.origin, &challenge(), None);
        ao.splice(6..10, *b"packed");
        ao[5] = 0x66;
        assert_eq!(
            verify_registration(&rp, &challenge(), &cd, &ao).unwrap_err(),
            Error::AttestationFormatUnsupported
        );
    }

    fn unhex(s: &str) -> Vec<u8> {
        assert!(s.len().is_multiple_of(2));
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
            .collect()
    }

    /// ES256 verification pinned to an external oracle: the signature below
    /// was produced by `openssl dgst -sha256 -sign` over the exact
    /// `authenticatorData || sha256(clientDataJSON)` bytes asserted here
    /// (key: openssl P-256, cross-checked valid with node:crypto before
    /// committing). If the verify path ever stops agreeing with independent
    /// producers — a swapped backend, a changed point encoding — this test
    /// fails while the self-generated round-trips still pass.
    #[test]
    fn es256_verifies_openssl_fixture() {
        let rp = rp();
        // Challenge bytes 0x00..0x1f, base64url without padding.
        let challenge: Vec<u8> = (0u8..32).collect();
        let challenge_b64 = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
        assert_eq!(
            URL_SAFE_NO_PAD.encode(&challenge),
            challenge_b64,
            "fixture challenge encoding"
        );
        let client_data = br#"{"type":"webauthn.get","challenge":"AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8","origin":"https://api.noite.now"}"#;
        let auth_data =
            unhex("661dd5e229a50d5f5d6964696b0eb4fd71e7a9ba2f7f417090d33cbdad32c2a90500000007");
        let point = unhex(
            "046af2e9edd62fb80c4b7b2f35e932b9e00c9863319cd4213c87f5b8a4413a72a9f89a710c6e08a77cb7fee293366bbcc4b766c136e1bdc9311e3f4403882c8fc0",
        );
        let sig = unhex(
            "5f8b5c0dfc4317286c53344eb4d4790cb4ff8d532d8018b8b560140395bed042461b5b33f38f4d28ffb3747647f5475e35815ff4e4309223e3ce4cb5625e8996",
        );
        assert_eq!(point.len(), 65);
        assert_eq!(sig.len(), 64);
        let mut point_arr = [0u8; 65];
        point_arr.copy_from_slice(&point);
        let key = StoredKey {
            alg: ALG_ES256,
            cose_key: test_support::SoftAuth::cose_ec2_p256(&point_arr),
        };
        assert_eq!(
            verify_assertion(&rp, &key, 0, &challenge, client_data, &auth_data, &sig),
            Ok(7)
        );
        // Same bytes, flipped bit: the oracle signature no longer verifies.
        let mut bad = sig.clone();
        bad[10] ^= 0xff;
        assert_eq!(
            verify_assertion(&rp, &key, 0, &challenge, client_data, &auth_data, &bad),
            Err(Error::SignatureInvalid)
        );
    }
    /// ES256 accepts the ASN.1 DER signature form (W3C WebAuthn §6.5.6):
    /// the vector below is a genuine browser login assertion (CDP virtual
    /// authenticator, recorded against the lane and cross-verified with
    /// committing): same key and message verify through `verify_assertion`
    /// in DER form and refuse when the DER is truncated.
    #[test]
    fn es256_accepts_der_signature() {
        let rp = Rp {
            rp_id: "noite.localhost".to_string(),
            origin: "http://api.noite.localhost:8190".to_string(),
        };
        let point = unhex(
            "043b253a79bbe8156ae235f5417855b45bdbf493d1f54d28a9c0c2882837c86a69\
             6513002c549a10abc52f31d390e897d69c90a51f00959ae1e5e6c6a4d363e402",
        );
        let mut point_arr = [0u8; 65];
        point_arr.copy_from_slice(&point);
        let key = StoredKey {
            alg: ALG_ES256,
            cose_key: test_support::SoftAuth::cose_ec2_p256(&point_arr),
        };
        let challenge = unhex("d04a2204f7ee03078d02f171b48c3d0b5009bcb5966ed269aab06ee067a55d7f");
        let client_data = br#"{"type":"webauthn.get","challenge":"0EoiBPfuAweNAvFxtIw9C1AJvLWWbtJpqrBu4GelXX8","origin":"http://api.noite.localhost:8190","crossOrigin":false}"#;
        let auth_data =
            unhex("98a31e7d33df5d4ec5547e8b36a577b001a3acaef18ec3150992f777146130ff0500000002");
        let sig = unhex(
            "304502200425d933279f735002ee6e3063eefdcb169bb4c640ad5531546e2b4f1625611\
             80221009a1d0089c518405529b2539dfb34fdb2997e1e3cddc4e2484809ff4bcc241dc1",
        );
        assert_eq!(sig.len(), 71, "virtual authenticator sends DER, not raw");
        assert_eq!(
            verify_assertion(&rp, &key, 0, &challenge, client_data, &auth_data, &sig),
            Ok(2)
        );
        // Truncated DER refuses instead of verifying half a signature.
        assert_eq!(
            verify_assertion(
                &rp,
                &key,
                0,
                &challenge,
                client_data,
                &auth_data,
                &sig[..sig.len() - 4]
            ),
            Err(Error::SignatureInvalid)
        );
    }

    /// 2048-bit floor: a 1024-bit RSA key refuses at import, before any
    /// ceremony can use it.
    #[test]
    fn rs256_floor_is_2048_bits() {
        fn cose_rsa(n_len: usize) -> Vec<u8> {
            // {1: 3, 3: -257, -1: h'n', -2: h'010001'}.
            let mut out = vec![0xa4, 0x01, 0x03, 0x03, 0x39, 0x01, 0x00, 0x20];
            if n_len < 256 {
                out.push(0x58);
                out.push(n_len as u8);
            } else {
                out.push(0x59);
                out.extend_from_slice(&(n_len as u16).to_be_bytes());
            }
            out.extend(std::iter::repeat_n(0x11, n_len));
            out.extend([0x21, 0x43, 0x01, 0x00, 0x01]);
            out
        }
        for len in [64usize, 128, 255] {
            let key = StoredKey {
                alg: ALG_RS256,
                cose_key: cose_rsa(len),
            };
            assert!(
                matches!(parse_stored_key(&key), Err(Error::KeyMalformed)),
                "len {len}"
            );
        }
        let key = StoredKey {
            alg: ALG_RS256,
            cose_key: cose_rsa(256),
        };
        assert!(parse_stored_key(&key).is_ok());
    }

    /// DER integers must be minimal: over-long padding refuses, even
    /// though it decodes to the same (r, s).
    #[test]
    fn der_rejects_non_minimal_integers() {
        // SEQUENCE { INTEGER [0x00, 0x01] (non-minimal), INTEGER [0x01] }.
        let padded = unhex("300802020001020101");
        assert!(es256_sig_from_der(&padded).is_none());
        // Minimal short form parses.
        let minimal = unhex("30080202010102020101");
        let raw = es256_sig_from_der(&minimal).expect("minimal");
        assert_eq!(&raw[31], &1u8);
        assert_eq!(&raw[63], &1u8);
    }
}
