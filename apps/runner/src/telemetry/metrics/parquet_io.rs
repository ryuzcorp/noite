//! Parquet primitives shared by the telemetry ingest and compaction.
//!
//! Cello's telemetry schema is flat primitives (see `cello`'s
//! `telemetry.rs`), so the native record API is enough: the `arrow` feature
//! would pull the whole arrow stack into the runner image for no benefit.
//! Every read projects only the columns its caller uses, which keeps a row
//! group's decode bounded by the object size instead of the object's size
//! times the schema width.

use anyhow::Context;
use bytes::Bytes;
use parquet::file::reader::SerializedFileReader;
use parquet::record::Field;
use parquet::schema::types::Type;

use crate::config::Config;
use crate::host::s3;

/// Largest telemetry object the ingest will decode. A flush is one object per
/// signal per node (`CELLO_OTEL_FLUSH_MS`, 30 s by default); even a firehose
/// node's 30 s of spans sits far below this, so a bigger object means a
/// corrupt or foreign file, and buffering it whole would be the only way to
/// read it. Skipping it with a warning keeps the tick bounded; the skip is
/// logged, never silent. Compaction never publishes a folded file above this
/// cap ([`super::compact`] checks the real output size), so a compacted object
/// is always readable.
///
/// The cap scales with the box: 64 MiB at or below 4 GiB, 128 MiB at or below
/// 8 GiB, else 256 MiB. Decoding holds the whole object in memory, so a small
/// install must not buffer a 256 MiB file per concurrent tick.
const MIB: usize = 1024 * 1024;
const SMALL_OBJECT_BYTES: usize = 64 * MIB;
const MEDIUM_OBJECT_BYTES: usize = 128 * MIB;
const LARGE_OBJECT_BYTES: usize = 256 * MIB;
const SMALL_BOX_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MEDIUM_BOX_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// The largest telemetry object [`fetch`] will decode on a box with
/// `total_bytes` of memory (unreadable memory keeps the 256 MiB default).
pub(super) fn max_object_bytes(total_bytes: Option<u64>) -> usize {
    match total_bytes {
        Some(total) if total <= SMALL_BOX_BYTES => SMALL_OBJECT_BYTES,
        Some(total) if total <= MEDIUM_BOX_BYTES => MEDIUM_OBJECT_BYTES,
        _ => LARGE_OBJECT_BYTES,
    }
}

/// One fetched object: a body, a key that vanished between the listing and
/// the read, or one too large to decode.
pub(super) enum Fetched {
    Body(Bytes),
    Missing,
    TooLarge(u64),
}

/// Fetch one telemetry object through the runner's S3 client. A HEAD first
/// means an oversized object is refused before its body is buffered at all;
/// the streaming cap inside [`s3::s3_get_object`] covers a store that reports
/// the wrong length.
pub(super) async fn fetch(cfg: &Config, key: &str) -> anyhow::Result<Fetched> {
    let cap = max_object_bytes(crate::fleet::memory::total_bytes());
    if let Some(head) = s3::s3_head_object(cfg, &cfg.s3_bucket, key).await {
        if head.size > cap as i64 {
            return Ok(Fetched::TooLarge(head.size as u64));
        }
    }
    match s3::s3_get_object(cfg, key, cap).await? {
        Some(body) => Ok(Fetched::Body(body)),
        None => Ok(Fetched::Missing),
    }
}

/// `parquet`'s reader over an in-memory object. The buffer stays alive for the
/// whole scan (its column chunks are decoded from it on demand), which is why
/// the object cap bounds the read's memory.
pub(super) fn open(body: Bytes) -> anyhow::Result<SerializedFileReader<Bytes>> {
    SerializedFileReader::new(body).context("parquet open")
}

/// The file's root schema as a projection of `wanted`, in `wanted` order.
/// Columns a file does not carry (pre-0.6.1 logs have no `severity_text`) are
/// simply absent — the caller reads fields by name, never by position.
/// `None` means the file carries none of them and can be skipped whole.
pub(super) fn project(root: &Type, wanted: &[&str]) -> anyhow::Result<Option<Type>> {
    let fields: Vec<_> = wanted
        .iter()
        .filter_map(|name| {
            root.get_fields()
                .iter()
                .find(|field| field.name() == *name)
                .cloned()
        })
        .collect();
    if fields.is_empty() {
        return Ok(None);
    }
    // The projection root keeps the file's own schema name: `RowIter::project`
    // calls `check_contains`, and two schemas only match when their names do.
    let projected = Type::group_type_builder(root.name())
        .with_fields(fields)
        .build()
        .context("parquet projection")?;
    Ok(Some(projected))
}

/// UTF-8 text of a string column, whether the writer annotated it as `STRING`
/// or a store round-trip left it as plain `BYTE_ARRAY`.
pub(super) fn text(field: &Field) -> Option<&str> {
    match field {
        Field::Str(value) => Some(value),
        Field::Bytes(value) => std::str::from_utf8(value.data()).ok(),
        _ => None,
    }
}

/// One signed integer column, whatever width the writer used.
pub(super) fn long(field: &Field) -> Option<i64> {
    match field {
        Field::Long(value) | Field::TimestampMicros(value) => Some(*value),
        Field::Int(value) => Some(i64::from(*value)),
        Field::Short(value) => Some(i64::from(*value)),
        Field::Byte(value) => Some(i64::from(*value)),
        // A column annotated `UTINYINT`/`USMALLINT` (Cello's `kind`,
        // `http_status`) comes back unsigned; a compacted file preserves the
        // annotation, so the helper accepts both shapes.
        Field::UByte(value) => Some(i64::from(*value)),
        Field::UShort(value) => Some(i64::from(*value)),
        Field::UInt(value) => Some(i64::from(*value)),
        Field::ULong(value) => i64::try_from(*value).ok(),
        _ => None,
    }
}

/// One boolean column (`ok` on a span).
pub(super) fn boolean(field: &Field) -> Option<bool> {
    match field {
        Field::Bool(value) => Some(*value),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_cap_scales_with_total_memory() {
        let gib = 1024 * 1024 * 1024;
        assert_eq!(max_object_bytes(Some(2 * gib)), SMALL_OBJECT_BYTES);
        assert_eq!(max_object_bytes(Some(4 * gib)), SMALL_OBJECT_BYTES);
        assert_eq!(max_object_bytes(Some(4 * gib + 1)), MEDIUM_OBJECT_BYTES);
        assert_eq!(max_object_bytes(Some(8 * gib)), MEDIUM_OBJECT_BYTES);
        assert_eq!(max_object_bytes(Some(8 * gib + 1)), LARGE_OBJECT_BYTES);
        assert_eq!(max_object_bytes(None), LARGE_OBJECT_BYTES);
    }
}
