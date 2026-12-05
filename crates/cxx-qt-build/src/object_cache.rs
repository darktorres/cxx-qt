// SPDX-FileCopyrightText: 2026 Klarälvdalens Datakonsult AB, a KDAB Group company <info@kdab.com>
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Compiles the C++ sources of a crate, and skips the ones whose inputs did not change.
//!
//! The inputs of a source are its bytes, the compiler and the arguments it runs with, and every header that it reaches
//! through `#include`. Headers are found with the include directories of those arguments. A source whose key matches the
//! key recorded for it reuses the object it made last time, and only the other sources are compiled.
//!
//! Limits: a header included through a macro is not followed, and `#include_next` is not followed, so a change to such
//! a header does not rebuild its source. Headers from the compiler's own environment (such as `INCLUDE`) are not read;
//! the environment is part of the key, but not their content.

use crate::dir;
use qt_build_utils::{digest, exe_identity};
use std::{
    collections::{BTreeSet, HashMap},
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
};

/// Where the cached objects and their keys are kept. This is in OUT_DIR, outside `dir::crate_target()`, which is cleaned
/// on every build.
fn cache_dir() -> PathBuf {
    dir::out().join("cxx-qt-objects")
}

/// Compiles the files already in `builder`, and the `sources`, which reuse their last object when their key is unchanged.
/// Returns the objects of every file: the files of `builder` first, then `sources`, in the order given.
pub(crate) fn compile_objects(builder: &cc::Build, sources: &[PathBuf]) -> Vec<PathBuf> {
    let tool = builder.get_compiler();
    let tool_identity = exe_identity(tool.path());
    let cache = cache_dir();
    fs::create_dir_all(&cache).expect("Could not create the object cache directory");

    let mut scanner = Scanner::new(include_dirs(tool.args()));
    let mut objects: Vec<Option<PathBuf>> = vec![None; sources.len()];
    // The sources to compile: their index in `sources`, their key, and the file that records the key.
    let mut stale = Vec::new();
    for (index, source) in sources.iter().enumerate() {
        let key = scanner.key(source, &tool, &tool_identity);
        let record = cache.join(format!(
            "{}.key",
            digest(&[source.as_os_str().as_encoded_bytes()])
        ));
        match read_record(&record) {
            Some((recorded, object)) if recorded == key && object.is_file() => {
                objects[index] = Some(object);
            }
            _ => stale.push((index, key, record)),
        }
    }

    let user_count = builder.get_files().count();
    let mut batch = builder.clone();
    batch.files(stale.iter().map(|(index, _, _)| &sources[*index]));
    let compiled = if user_count + stale.len() == 0 {
        Vec::new()
    } else {
        batch.compile_intermediates()
    };
    let (user_objects, stale_objects) = compiled.split_at(user_count);

    for ((index, key, record), object) in stale.iter().zip(stale_objects) {
        fs::write(record, format!("{key}\n{}", object.display())).unwrap_or_else(|error| {
            panic!(
                "Could not record the object for {}: {error}",
                sources[*index].display()
            )
        });
        objects[*index] = Some(object.clone());
    }

    user_objects
        .iter()
        .cloned()
        .chain(
            objects
                .into_iter()
                .map(|object| object.expect("Every source has an object after compiling")),
        )
        .collect()
}

/// The key and the object recorded for a source, if it was recorded.
fn read_record(record: &Path) -> Option<(String, PathBuf)> {
    let text = fs::read_to_string(record).ok()?;
    let (key, object) = text.split_once('\n')?;
    Some((key.to_owned(), PathBuf::from(object)))
}

/// The include directories of a compiler's arguments: `-I dir`, `-Idir`, `/I dir`, `/Idir`, and `-isystem dir`.
fn include_dirs(args: &[OsString]) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let text = arg.to_string_lossy();
        if matches!(text.as_ref(), "-I" | "/I" | "-isystem" | "/external:I") {
            if let Some(dir) = args.next() {
                dirs.push(PathBuf::from(dir));
            }
        } else if let Some(dir) = text.strip_prefix("-I").or_else(|| text.strip_prefix("/I")) {
            dirs.push(PathBuf::from(dir));
        }
    }
    dirs
}

/// Computes keys for sources. It reads each file once, so a header shared by many sources is read only once.
struct Scanner {
    include_dirs: Vec<PathBuf>,
    /// The digest of the bytes of each file read.
    digests: HashMap<PathBuf, String>,
    /// The files that each file includes, as the paths they resolve to.
    includes: HashMap<PathBuf, Vec<PathBuf>>,
}

impl Scanner {
    fn new(include_dirs: Vec<PathBuf>) -> Self {
        Self {
            include_dirs,
            digests: HashMap::new(),
            includes: HashMap::new(),
        }
    }

    /// The key of `source`, which is compiled by `tool`.
    fn key(&mut self, source: &Path, tool: &cc::Tool, tool_identity: &[u8]) -> String {
        let mut parts: Vec<Vec<u8>> = vec![
            b"cxx-qt-object".to_vec(),
            tool_identity.to_vec(),
            source.as_os_str().as_encoded_bytes().to_vec(),
            self.digest_of(source).into_bytes(),
        ];
        for (name, value) in tool.env() {
            parts.push(name.as_encoded_bytes().to_vec());
            parts.push(value.as_encoded_bytes().to_vec());
        }
        parts.extend(
            tool.args()
                .iter()
                .map(|arg| arg.as_encoded_bytes().to_vec()),
        );
        for header in self.reachable(source) {
            parts.push(header.as_os_str().as_encoded_bytes().to_vec());
            parts.push(self.digest_of(&header).into_bytes());
        }
        digest(&parts)
    }

    /// Every header that `source` reaches through `#include`, in sorted order.
    fn reachable(&mut self, source: &Path) -> BTreeSet<PathBuf> {
        let mut seen = BTreeSet::new();
        let mut pending = vec![source.to_path_buf()];
        while let Some(file) = pending.pop() {
            for include in self.includes_of(&file) {
                if seen.insert(include.clone()) {
                    pending.push(include);
                }
            }
        }
        seen
    }

    /// The files that `file` includes directly, resolved to paths that exist.
    fn includes_of(&mut self, file: &Path) -> Vec<PathBuf> {
        if let Some(found) = self.includes.get(file) {
            return found.clone();
        }
        let text = String::from_utf8_lossy(&read(file)).into_owned();
        let mut found = Vec::new();
        for line in text.lines() {
            let Some(rest) = line.trim_start().strip_prefix('#') else {
                continue;
            };
            let Some(rest) = rest.trim_start().strip_prefix("include") else {
                continue;
            };
            let rest = rest.trim_start();
            // A quoted name is looked up next to the including file first, then in the include directories.
            let (name, next_to_file) = if let Some(quoted) = rest.strip_prefix('"') {
                (quoted.split('"').next(), file.parent())
            } else if let Some(bracketed) = rest.strip_prefix('<') {
                (bracketed.split('>').next(), None)
            } else {
                continue;
            };
            let Some(name) = name else {
                continue;
            };
            if let Some(path) = self.resolve(name, next_to_file) {
                found.push(path);
            }
        }
        self.includes.insert(file.to_path_buf(), found.clone());
        found
    }

    fn resolve(&self, name: &str, next_to_file: Option<&Path>) -> Option<PathBuf> {
        next_to_file
            .into_iter()
            .chain(self.include_dirs.iter().map(PathBuf::as_path))
            .map(|dir| dir.join(name))
            .find(|path| path.is_file())
    }

    fn digest_of(&mut self, file: &Path) -> String {
        if let Some(found) = self.digests.get(file) {
            return found.clone();
        }
        let found = digest(&[read(file)]);
        self.digests.insert(file.to_path_buf(), found.clone());
        found
    }
}

fn read(file: &Path) -> Vec<u8> {
    fs::read(file).unwrap_or_else(|error| panic!("Could not read {}: {error}", file.display()))
}
