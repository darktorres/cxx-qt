// SPDX-FileCopyrightText: 2026 Klarälvdalens Datakonsult AB, a KDAB Group company <info@kdab.com>
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Content keys for the tool outputs a build keeps in `OUT_DIR`.
//!
//! A tool runs again only when its key changes or one of its outputs is missing. A key is a digest of everything the
//! output depends on: the input's bytes, the arguments, and the tool's identity. The key is kept in a stamp file next to
//! the outputs, and it is written only after the tool has succeeded, so a stamp never describes a failed run.

use std::{
    collections::hash_map::DefaultHasher,
    fs,
    hash::Hasher,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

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

/// The digest of a file's bytes, or `None` when the file cannot be read.
pub fn digest_file(path: &Path) -> Option<String> {
    fs::read(path).ok().map(|bytes| digest(&[bytes]))
}

/// Whether `stamp` holds `key`, every output exists, and every dependency recorded in the stamp still has the digest it
/// had when the stamp was written. The outputs are then the ones `key` produced from the current dependencies.
///
/// A stamp is text: its first line is the key, and each further line is a dependency: its digest, a tab, and its path.
pub fn is_fresh(stamp: &Path, key: &str, outputs: &[&Path]) -> bool {
    let Ok(text) = fs::read_to_string(stamp) else {
        return false;
    };
    let mut lines = text.lines();
    if lines.next() != Some(key) || !outputs.iter().all(|output| output.exists()) {
        return false;
    }
    lines.all(|line| {
        line.split_once('\t').is_some_and(|(recorded, path)| {
            digest_file(Path::new(path)).as_deref() == Some(recorded)
        })
    })
}

/// Records that the outputs now hold what `key` produced, from the files in `deps`. Call it only after the tool has
/// succeeded. If a dependency cannot be read, no stamp is kept, so the next build runs the tool again.
pub fn record(stamp: &Path, key: &str, deps: &[PathBuf]) {
    let mut text = key.to_owned();
    for dep in deps {
        let Some(digest) = digest_file(dep) else {
            let _ = fs::remove_file(stamp);
            return;
        };
        text.push_str(&format!("\n{digest}\t{}", dep.display()));
    }
    fs::write(stamp, text).unwrap_or_else(|error| {
        panic!(
            "Could not write the cache stamp {}: {error}",
            stamp.display()
        )
    });
}

/// The prerequisites of a Make-style dependency file, as `moc --output-dep-file` writes it. Lines continued with a
/// trailing backslash are joined first.
pub fn parse_dep_file(text: &str) -> Vec<PathBuf> {
    let joined = text.replace("\\\r\n", " ").replace("\\\n", " ");
    // The target is followed by ": ". A drive letter's colon is followed by a path separator, so it does not match.
    let Some((_, prerequisites)) = joined.split_once(": ") else {
        return Vec::new();
    };
    prerequisites
        .split_whitespace()
        .map(PathBuf::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dep_file_prerequisites_follow_the_target_and_join_continuations() {
        let text = "C:\\out\\moc_a.cpp: C:\\src\\a.h \\\r\n  C:/Qt/include/QtCore/qobject.h \\\n  C:/src/meta.json\n";
        assert_eq!(
            parse_dep_file(text),
            vec![
                PathBuf::from("C:\\src\\a.h"),
                PathBuf::from("C:/Qt/include/QtCore/qobject.h"),
                PathBuf::from("C:/src/meta.json"),
            ]
        );
    }

    #[test]
    fn a_stamp_is_stale_when_a_recorded_dependency_changes() {
        let dir = std::env::temp_dir().join(format!("qt-build-utils-cache-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dep = dir.join("dep.h");
        let output = dir.join("out.cpp");
        let stamp = dir.join("out.cpp.key");
        fs::write(&dep, "one").unwrap();
        fs::write(&output, "code").unwrap();

        record(&stamp, "key-1", std::slice::from_ref(&dep));
        assert!(is_fresh(&stamp, "key-1", &[&output]));
        assert!(!is_fresh(&stamp, "key-2", &[&output]));

        fs::write(&dep, "two").unwrap();
        assert!(!is_fresh(&stamp, "key-1", &[&output]));
    }
}
