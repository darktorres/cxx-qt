// SPDX-FileCopyrightText: CXX Authors
// SPDX-FileContributor: Andrew Hayzen <andrew.hayzen@kdab.com>
// SPDX-FileContributor: David Tolnay <dtolnay@gmail.com>
//
// SPDX-License-Identifier: MIT OR Apache-2.0

// Modified from
// https://github.com/dtolnay/cxx/blob/0608b11f31c40d6ca11abbf51395f16c4c16ad5e/gen/build/src/lib.rs#L426

use std::{ffi::OsStr, fs, path::Path};

/// Writes `contents` to `path` only when the file does not already hold exactly these bytes.
///
/// A rewrite of identical bytes still moves the file's modification time. Build-cache tools that
/// key a compile on its inputs' times then see an input written during the build, and refuse to
/// cache the object. Leaving an unchanged file alone keeps its time.
pub(crate) fn write_if_changed(path: &Path, contents: impl AsRef<[u8]>) -> std::io::Result<()> {
    let contents = contents.as_ref();
    if fs::read(path).is_ok_and(|existing| existing == contents) {
        return Ok(());
    }
    fs::write(path, contents)
}

#[cfg(test)]
mod write_if_changed_tests {
    use super::write_if_changed;
    use std::{fs, time::Duration};

    #[test]
    fn identical_contents_keep_the_modification_time() {
        let dir = std::env::temp_dir().join(format!(
            "cxx-qt-write-if-changed-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("generated.h");

        write_if_changed(&path, "first").unwrap();
        let first = fs::metadata(&path).unwrap().modified().unwrap();

        std::thread::sleep(Duration::from_millis(50));
        write_if_changed(&path, "first").unwrap();
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), first);

        write_if_changed(&path, "second").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "second");

        fs::remove_dir_all(&dir).unwrap();
    }
}

pub(crate) fn best_effort_copy_headers(
    src: &Path,
    dst: &Path,
    max_depth: usize,
    emit_rerun_if_changed: bool,
) {
    let mut dst_created = false;
    let Ok(mut entries) = fs::read_dir(src) else {
        return;
    };
    // Ensure that we rebuild if there are files added/removed
    if emit_rerun_if_changed {
        println!("cargo::rerun-if-changed={}", src.display());
    }

    while let Some(Ok(entry)) = entries.next() {
        let file_name = entry.file_name();
        if file_name.as_encoded_bytes().starts_with(b".") {
            continue;
        }
        match entry.file_type() {
            Ok(file_type) if file_type.is_dir() && max_depth > 0 => {
                let src = entry.path();
                if src.join("Cargo.toml").exists() || src.join("CACHEDIR.TAG").exists() {
                    continue;
                }
                let dst = dst.join(file_name);
                best_effort_copy_headers(&src, &dst, max_depth - 1, emit_rerun_if_changed);
            }
            Ok(file_type) if file_type.is_file() => {
                let src = entry.path();
                match src.extension().and_then(OsStr::to_str) {
                    Some("h" | "hh" | "hpp") => {}
                    _ => continue,
                }
                if !dst_created && fs::create_dir_all(dst).is_err() {
                    return;
                }

                // Ensure that we rebuild if there are changes
                if emit_rerun_if_changed {
                    println!("cargo::rerun-if-changed={}", src.display());
                }

                dst_created = true;
                let dst = dst.join(file_name);
                let _ = fs::remove_file(&dst);
                let _ = fs::copy(src, dst);
            }
            _ => {}
        }
    }
}
