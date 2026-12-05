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
    path::Path,
    time::{Duration, UNIX_EPOCH},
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

/// The modification time of a file, as bytes for a key, or nothing when it has none. rcc writes each listed file's time
/// into its output, so a key that holds this makes rcc run again when a file is touched, even if its bytes are unchanged.
pub fn mtime_identity(path: &Path) -> Vec<u8> {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|since| since.as_nanos().to_le_bytes().to_vec())
        .unwrap_or_default()
}

/// Writes `contents` to `path` only when the file does not already hold exactly these bytes, so an unchanged file keeps
/// its modification time. Use it for every generated file that is a tool input, such as a qrc or a qmldir.
pub fn write_if_changed(path: &Path, contents: impl AsRef<[u8]>) -> std::io::Result<()> {
    let contents = contents.as_ref();
    if fs::read(path).is_ok_and(|existing| existing == contents) {
        return Ok(());
    }
    fs::write(path, contents)
}

/// The modification time of a generated file that rcc embeds, after 2000-01-01 UTC. A clean build then writes the same
/// time as an incremental one, so the resource does not depend on when the file was made.
pub const GENERATED_MTIME: Duration = Duration::from_secs(946_684_800);

/// Writes a generated file that rcc embeds: as [write_if_changed], then sets its time to [GENERATED_MTIME].
pub fn write_generated(path: &Path, contents: impl AsRef<[u8]>) -> std::io::Result<()> {
    write_if_changed(path, contents)?;
    let time = UNIX_EPOCH + GENERATED_MTIME;
    let file = fs::OpenOptions::new().write(true).open(path)?;
    if file.metadata()?.modified()? != time {
        file.set_modified(time)?;
    }
    Ok(())
}

/// Whether `stamp` holds `key` and every output exists, so the outputs are the ones `key` produced.
///
/// A stamp is text holding the key on its first line.
pub fn is_fresh(stamp: &Path, key: &str, outputs: &[&Path]) -> bool {
    fs::read_to_string(stamp).is_ok_and(|text| text.lines().next() == Some(key))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_stamp_is_fresh_only_for_its_key_and_its_outputs() {
        let dir = std::env::temp_dir().join(format!("qt-build-utils-cache-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let output = dir.join("out.cpp");
        let stamp = dir.join("out.cpp.key");
        fs::write(&output, "code").unwrap();

        record(&stamp, "key-1");
        assert!(is_fresh(&stamp, "key-1", &[&output]));
        assert!(!is_fresh(&stamp, "key-2", &[&output]));

        fs::remove_file(&output).unwrap();
        assert!(!is_fresh(&stamp, "key-1", &[&output]));
    }

    #[test]
    fn a_changed_modification_time_changes_the_identity_and_not_the_bytes() {
        let dir = std::env::temp_dir().join(format!("qt-build-utils-mtime-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("listed.qml");
        fs::write(&file, "same bytes").unwrap();

        let before = mtime_identity(&file);
        let later = fs::metadata(&file).unwrap().modified().unwrap() + Duration::from_secs(3600);
        fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(later)
            .unwrap();

        assert_ne!(mtime_identity(&file), before);
        assert_eq!(fs::read_to_string(&file).unwrap(), "same bytes");
    }

    #[test]
    fn a_generated_file_has_a_fixed_modification_time_and_keeps_it_when_unchanged() {
        let dir =
            std::env::temp_dir().join(format!("qt-build-utils-generated-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("qmldir");
        let fixed = UNIX_EPOCH + GENERATED_MTIME;

        write_generated(&file, "module a").unwrap();
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), fixed);

        write_generated(&file, "module a").unwrap();
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), fixed);

        write_generated(&file, "module b").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "module b");
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), fixed);
    }
}
