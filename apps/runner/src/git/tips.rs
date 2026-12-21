//! Push-driven tip channel (T2.2): the Git smart-HTTP adapter and web
//! commits already know when a ref moves, so they notify the reconcile loop
//! directly instead of making it poll S3. The `head_*` sweep stays as the
//! fallback for bundles written behind the runner's back.
//!
//! A tip is per ref, not per app: `refs/heads/main` deploys production, and
//! `refs/heads/<branch>` deploys that branch's environment.

/// The tip bundle for one ref: the S3 key the push wrote and the sha it
/// carries.
#[derive(Debug, Clone)]
pub struct TipBundle {
    pub key: String,
    pub sha: String,
}

/// One moved tip: which app, which ref, and the fetch descriptor + sha the
/// write produced.
#[derive(Debug, Clone)]
pub struct TipNotify {
    pub app_id: String,
    /// Full ref name; the loop resolves what (if anything) tracks it.
    pub git_ref: String,
    pub tip: TipBundle,
}

pub type TipSender = tokio::sync::mpsc::UnboundedSender<TipNotify>;
pub type TipReceiver = tokio::sync::mpsc::UnboundedReceiver<TipNotify>;

pub fn channel() -> (TipSender, TipReceiver) {
    tokio::sync::mpsc::unbounded_channel()
}

