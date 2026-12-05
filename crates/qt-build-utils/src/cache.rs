// SPDX-FileCopyrightText: 2026 Klarälvdalens Datakonsult AB, a KDAB Group company <info@kdab.com>
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Content keys for the tool outputs a build keeps in `OUT_DIR`.
//!
//! A tool runs again only when its key changes or one of its outputs is missing. A key is a digest of everything the
//! output depends on: the input's bytes, the arguments, and the tool's identity. The key is kept in a stamp file next to
//! the outputs, and it is written only after the tool has succeeded, so a stamp never describes a failed run.

use std::{collections::hash_map::DefaultHasher, fs, hash::Hasher, path::Path, time::UNIX_EPOCH};

/// A 128-bit digest, as 32 hex digits, of `parts`. Each part is length-prefixed, so `["ab", "c"]` and `["a", "bc"]` differ.
/// Two hashes with different seeds run over the same bytes, so one collision alone does not make two keys equal.
pub fn digest<P: AsRef<[u8]>>(parts: &[P]) -> String {
    let mut first = DefaultHasher::new();
    let mut second = DefaultHasher::new();
    second.write_u8(1);
    for part in parts {
        let bytes = part.as_ref();
        first.write_usize(bytes.len());
        first.write(bytes);
        second.write_usize(bytes.len());
        second.write(bytes);
    }
    format!("{:016x}{:016x}", first.finish(), second.finish())
}

/// The identity of a tool executable, as bytes for a key: its path, its size, and its modification time. A new Qt
/// install changes the path or the time, so the outputs made by the old tool are not reused.
pub fn exe_identity(path: &Path) -> Vec<u8> {
    let mut identity = path.as_os_str().as_encoded_bytes().to_vec();
    if let Ok(meta) = fs::metadata(path) {
        identity.extend(meta.len().to_le_bytes());
        if let Some(nanos) = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|since| since.as_nanos())
        {
            identity.extend(nanos.to_le_bytes());
        }
    }
    identity
}

/// Whether `stamp` holds `key` and every output exists: the outputs are then the ones `key` produced.
pub fn is_fresh(stamp: &Path, key: &str, outputs: &[&Path]) -> bool {
    fs::read_to_string(stamp).is_ok_and(|recorded| recorded == key)
        && outputs.iter().all(|output| output.exists())
}

/// Records that the outputs now hold what `key` produced. Call it only after the tool has succeeded.
pub fn record(stamp: &Path, key: &str) {
    fs::write(stamp, key).unwrap_or_else(|error| {
        panic!(
            "Could not write the cache stamp {}: {error}",
            stamp.display()
        )
    });
}
