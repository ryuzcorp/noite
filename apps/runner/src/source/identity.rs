//! Project source identity on the platform Cello node.
//!
//! One Artifacts repo per project, keyed by the **immutable project id** (a
//! rename never moves objects). The namespace is fixed (`noite`); the repo
//! name derives from the id with unsafe bytes replaced, so every id maps to
//! exactly one valid Cello repo name and back.

/// The one Artifacts namespace the runner owns on the platform node.
pub const NAMESPACE: &str = "noite";

/// Bucket prefix the platform node stores every repository under.
pub const BUCKET_PREFIX: &str = "platform/";

/// Prefix every project repo name carries, so a webhook event's
/// `namespace/repo` pair maps back to a project id without a lookup table.
const REPO_PREFIX: &str = "p-";

/// The repo name for one project id. Cello names start alphanumeric and carry
/// `[A-Za-z0-9._-]`; project ids are UUIDs, so only a defensive replacement
/// runs (any other byte becomes `-`). Empty ids refuse with an empty name —
/// callers treat that as invalid input, never as a repo.
pub fn repo_name(app_id: &str) -> String {
    let mut out = String::with_capacity(REPO_PREFIX.len() + app_id.len());
    out.push_str(REPO_PREFIX);
    for c in app_id.chars() {
        if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
            out.push(c);
        } else {
            out.push('-');
        }
    }
    out
}

/// The project id behind a webhook event's repo name, or `None` when the name
/// is not one this runner minted. The id itself is never validated here (it
/// is a database lookup key, not a trust decision) — only the prefix and the
/// non-emptiness are checked.
pub fn parse_repo_name(name: &str) -> Option<&str> {
    let id = name.strip_prefix(REPO_PREFIX)?;
    if id.is_empty() {
        return None;
    }
    Some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_maps_to_prefixed_name() {
        let id = "3f9a2c1e-4b5d-4f6a-8c9d-0e1f2a3b4c5d";
        assert_eq!(repo_name(id), "p-3f9a2c1e-4b5d-4f6a-8c9d-0e1f2a3b4c5d");
    }

    #[test]
    fn unsafe_bytes_become_dashes() {
        assert_eq!(repo_name("a/b?c d"), "p-a-b-c-d");
    }

    #[test]
    fn round_trip() {
        let id = "9c8b7a6f-5e4d-4c3b-2a19-081726354433";
        assert_eq!(parse_repo_name(&repo_name(id)), Some(id));
    }

    #[test]
    fn foreign_names_refuse() {
        assert_eq!(parse_repo_name("other"), None);
        assert_eq!(parse_repo_name("p-"), None);
        assert_eq!(parse_repo_name(""), None);
    }
}
