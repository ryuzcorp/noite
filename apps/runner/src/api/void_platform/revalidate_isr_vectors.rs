//! Golden vectors for the ISR key helpers in this module, generated from the
//! pinned `@void/isr` by `scripts/generate-void-edge.ts` (byte-checked in CI).
//! The cohosted proxy builds keys with the same pinned package; purging here
//! must keep matching every key shape it can write.

use std::collections::HashSet;

use serde_json::Value;

use super::{isr_key_matches_paths, normalize_isr_path};

const VECTORS: &str = include_str!("../../../../void-proxy/isr-vectors.json");

fn vectors() -> Value {
    serde_json::from_str(VECTORS).expect("generated ISR vector JSON parses")
}

#[test]
fn normalize_isr_path_matches_void_isr_vectors() {
    let vectors = vectors();
    let cases = vectors["normalizeIsrPath"]
        .as_array()
        .expect("normalizeIsrPath vectors");
    assert!(!cases.is_empty(), "vector file carries cases");

    for case in cases {
        let input = case["input"].as_str().expect("input");
        let expected = case["expected"].as_str().expect("expected");
        assert_eq!(
            normalize_isr_path(input),
            expected,
            "normalizeIsrPath({input:?})"
        );
    }
}

#[test]
fn isr_cache_key_vectors_match_their_purge_path() {
    let vectors = vectors();
    let cases = vectors["isrCacheKey"]
        .as_array()
        .expect("isrCacheKey vectors");
    assert!(!cases.is_empty(), "vector file carries cases");
    let other: HashSet<String> = ["__noite_never_a_vector_path__".to_string()]
        .into_iter()
        .collect();

    for case in cases {
        let project = case["projectId"].as_str().expect("projectId");
        let key = case["expected"].as_str().expect("expected key");
        let pathname = case["pathname"].as_str().expect("pathname");

        if project != "__void_direct__" {
            continue;
        }

        let wanted: HashSet<String> = [normalize_isr_path(pathname)].into_iter().collect();
        assert!(
            isr_key_matches_paths(key, &wanted),
            "purge path {pathname:?} matches pinned key {key:?}"
        );
        assert!(
            !isr_key_matches_paths(key, &other),
            "pinned key {key:?} does not match another path"
        );
    }
}

#[test]
fn hash_vectors_are_the_pinned_variant_suffixes() {
    let vectors = vectors();
    let hash_cases = vectors["hashOriginalUrl"]
        .as_array()
        .expect("hashOriginalUrl vectors");
    let key_cases = vectors["isrCacheKey"]
        .as_array()
        .expect("isrCacheKey vectors");
    assert!(!hash_cases.is_empty(), "vector file carries hash cases");

    for hash_case in hash_cases {
        let original_url = hash_case["input"].as_str().expect("originalUrl input");
        let hash = hash_case["expected"].as_str().expect("expected hash");
        let key_case = key_cases
            .iter()
            .find(|case| case["originalUrl"].as_str() == Some(original_url))
            .expect("a variant key vector for every hashed URL");
        let key = key_case["expected"].as_str().expect("expected key");

        if original_url.is_empty() {
            // `isrCacheKey` treats a falsy `originalUrl` as a direct hit.
            assert!(
                !key.contains("#rw="),
                "pinned key {key:?} has no variant for an empty URL"
            );
        } else {
            assert!(
                key.ends_with(&format!("#rw={hash}")),
                "pinned key {key:?} ends with hash {hash:?} for {original_url:?}"
            );
        }

        let pathname = key_case["pathname"].as_str().expect("pathname");
        let wanted: HashSet<String> = [normalize_isr_path(pathname)].into_iter().collect();
        assert!(
            isr_key_matches_paths(key, &wanted),
            "variant key {key:?} matches purge path {pathname:?}"
        );
    }
}
