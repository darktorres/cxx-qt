// SPDX-FileCopyrightText: 2026 Klarälvdalens Datakonsult AB, a KDAB Group company <info@kdab.com>
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Compiles the C++ sources of a crate, and skips the ones whose inputs did not change.
//!
//! The inputs of a source are its bytes, the compiler and the arguments it runs with, and every header that it reaches
//! through `#include`. Headers are found through the include directories of the arguments, then the `INCLUDE` and `CPATH`
//! environment variables, in the order the compiler searches them. A source whose key matches the key recorded for it
//! reuses the object it made last time, and only the other sources are compiled.
//!
//! Two kinds of include are followed through the text that is read:
//! - A name written out, `"x.h"` or `<x.h>`. A name that no search directory holds is part of the key as missing, so it
//!   counts when it appears later. It may sit in a branch that is never compiled.
//! - A macro name, `#include MACRO`. Its headers are the ones named by every `#define MACRO "x.h"` or `<x.h>` seen in the
//!   files reached so far, which over-includes when a macro has several definitions. A macro with no definition seen
//!   makes the source uncacheable.
//!
//! `#include_next` makes the source uncacheable: its search depends on the directory that found the includer.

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

    let mut search_dirs = include_dirs(tool.args());
    search_dirs.extend(environment_include_dirs(&tool));
    let mut scanner = Scanner::new(search_dirs);

    let mut objects: Vec<Option<PathBuf>> = vec![None; sources.len()];
    // The sources to compile: their index in `sources`, their key (`None` when uncacheable), and their record file.
    let mut stale = Vec::new();
    for (index, source) in sources.iter().enumerate() {
        let record = cache.join(format!(
            "{}.key",
            digest(&[source.as_os_str().as_encoded_bytes()])
        ));
        match scanner.key(source, &tool, &tool_identity) {
            Some(key) => match read_record(&record) {
                Some((recorded, object)) if recorded == key && object.is_file() => {
                    objects[index] = Some(object);
                }
                _ => stale.push((index, Some(key), record)),
            },
            None => {
                // Remove the record first. The object it names is about to be overwritten, so a later build must not
                // reuse it under the old key.
                let _ = fs::remove_file(&record);
                stale.push((index, None, record));
            }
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
        if let Some(key) = key {
            fs::write(record, format!("{key}\n{}", object.display())).unwrap_or_else(|error| {
                panic!(
                    "Could not record the object for {}: {error}",
                    sources[*index].display()
                )
            });
        }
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

/// The include directories of a compiler's arguments: `-I dir`, `-Idir`, `/I dir`, `/Idir`, `-isystem dir`, and
/// `/external:I dir`.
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

/// The directories that the compiler searches from its environment: `INCLUDE` (MSVC) and `CPATH` (GCC and Clang).
fn environment_include_dirs(tool: &cc::Tool) -> Vec<PathBuf> {
    tool.env()
        .iter()
        .filter(|(name, _)| {
            let name = name.to_string_lossy();
            name.eq_ignore_ascii_case("INCLUDE") || name.eq_ignore_ascii_case("CPATH")
        })
        .flat_map(|(_, value)| std::env::split_paths(value))
        .filter(|dir| !dir.as_os_str().is_empty())
        .collect()
}

/// A header named by an `#include` or a `#define`.
#[derive(Clone)]
struct Target {
    name: String,
    /// `"name"` is searched next to the file that names it, before the search directories. `<name>` is not.
    quoted: bool,
    /// The directory of the file that names the header.
    next_to: Option<PathBuf>,
}

/// What one file says about includes.
#[derive(Clone, Default)]
struct Includes {
    /// The `#include` names that are written out.
    targets: Vec<Target>,
    /// The `#include` names that are macros.
    macros: Vec<String>,
    /// The `#define MACRO "x.h"` and `#define MACRO <x.h>` lines, as (macro, header).
    defines: Vec<(String, Target)>,
}

/// Computes keys for sources. It reads each file once, so a header shared by many sources is read only once.
struct Scanner {
    /// The directories the compiler searches, in order.
    search_dirs: Vec<PathBuf>,
    /// The digest of the bytes of each file read.
    digests: HashMap<PathBuf, String>,
    /// What each file says about includes, or `None` when it has an include that cannot be followed.
    includes: HashMap<PathBuf, Option<Includes>>,
    /// The file each (name, quoted, directory) resolves to, or `None` when no search directory holds it.
    resolved: HashMap<(String, Option<PathBuf>, bool), Option<PathBuf>>,
}

impl Scanner {
    fn new(search_dirs: Vec<PathBuf>) -> Self {
        Self {
            search_dirs,
            digests: HashMap::new(),
            includes: HashMap::new(),
            resolved: HashMap::new(),
        }
    }

    /// The key of `source`, which is compiled by `tool`, or `None` when the source must be compiled on every build.
    fn key(&mut self, source: &Path, tool: &cc::Tool, tool_identity: &[u8]) -> Option<String> {
        let (headers, missing) = self.reachable(source)?;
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
        for header in headers {
            parts.push(header.as_os_str().as_encoded_bytes().to_vec());
            parts.push(self.digest_of(&header).into_bytes());
        }
        for name in missing {
            parts.push(b"missing".to_vec());
            parts.push(name.into_bytes());
        }
        Some(digest(&parts))
    }

    /// Every header that `source` reaches, in sorted order, and the names that no search directory holds. Returns
    /// `None` when an include cannot be followed.
    fn reachable(&mut self, source: &Path) -> Option<(BTreeSet<PathBuf>, BTreeSet<String>)> {
        let mut visited = BTreeSet::from([source.to_path_buf()]);
        let mut missing = BTreeSet::new();
        let mut macros = BTreeSet::new();
        let mut defines: HashMap<String, Vec<Target>> = HashMap::new();
        let mut pending = vec![source.to_path_buf()];
        loop {
            while let Some(file) = pending.pop() {
                let includes = self.includes_of(&file)?;
                for target in includes.targets {
                    self.follow(&target, &mut visited, &mut pending, &mut missing);
                }
                macros.extend(includes.macros);
                for (name, target) in includes.defines {
                    defines.entry(name).or_default().push(target);
                }
            }
            // A macro include names the headers that its definitions name. Definitions seen in files reached only now can
            // add headers, so this repeats until no new file is reached.
            let mut grew = false;
            for name in &macros {
                for target in defines.get(name).into_iter().flatten() {
                    grew |= self.follow(target, &mut visited, &mut pending, &mut missing);
                }
            }
            if !grew && pending.is_empty() {
                break;
            }
        }
        if macros.iter().any(|name| !defines.contains_key(name)) {
            return None;
        }
        visited.remove(source);
        Some((visited, missing))
    }

    /// Resolves `target`. A header that is new is added to `visited` and `pending`. Returns whether it was new.
    fn follow(
        &mut self,
        target: &Target,
        visited: &mut BTreeSet<PathBuf>,
        pending: &mut Vec<PathBuf>,
        missing: &mut BTreeSet<String>,
    ) -> bool {
        match self.resolve(target) {
            Some(path) => {
                if visited.insert(path.clone()) {
                    pending.push(path);
                    return true;
                }
            }
            None => {
                missing.insert(format!(
                    "{}{}{} from {:?}",
                    if target.quoted { '"' } else { '<' },
                    target.name,
                    if target.quoted { '"' } else { '>' },
                    target.next_to
                ));
            }
        }
        false
    }

    fn includes_of(&mut self, file: &Path) -> Option<Includes> {
        if let Some(found) = self.includes.get(file) {
            return found.clone();
        }
        let found = self.scan(file);
        self.includes.insert(file.to_path_buf(), found.clone());
        found
    }

    /// What `file` says about includes. Returns `None` for `#include_next`.
    fn scan(&mut self, file: &Path) -> Option<Includes> {
        let text = String::from_utf8_lossy(&read(file)).into_owned();
        let next_to = file.parent().map(Path::to_path_buf);
        let mut includes = Includes::default();
        for line in text.lines() {
            let Some(rest) = line.trim_start().strip_prefix('#') else {
                continue;
            };
            let rest = rest.trim_start();
            if let Some(after) = rest.strip_prefix("include") {
                if after.starts_with("_next") {
                    return None;
                }
                let after = after.trim_start();
                match parse_target(after, &next_to) {
                    Some(target) => includes.targets.push(target),
                    // Not written out: the name is a macro, and it is the first word of the rest of the line.
                    None => {
                        let name = after.split_whitespace().next().unwrap_or_default();
                        if name.is_empty() {
                            return None;
                        }
                        includes.macros.push(name.to_owned());
                    }
                }
            } else if let Some(after) = rest.strip_prefix("define") {
                let after = after.trim_start();
                let macro_name: String = after
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if let Some(target) = parse_target(after[macro_name.len()..].trim_start(), &next_to)
                {
                    includes.defines.push((macro_name, target));
                }
            }
        }
        Some(includes)
    }

    /// The file that `target` resolves to, if one of the search directories holds it. Memoized: a header is named by many
    /// sources, and each lookup costs one file-system probe per search directory.
    fn resolve(&mut self, target: &Target) -> Option<PathBuf> {
        let key = (
            target.name.clone(),
            target.quoted.then(|| target.next_to.clone()).flatten(),
            target.quoted,
        );
        if let Some(found) = self.resolved.get(&key) {
            return found.clone();
        }
        let found = target
            .next_to
            .iter()
            .filter(|_| target.quoted)
            .map(PathBuf::as_path)
            .chain(self.search_dirs.iter().map(PathBuf::as_path))
            .map(|dir| dir.join(&target.name))
            .find(|path| path.is_file());
        self.resolved.insert(key, found.clone());
        found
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

/// The header that text starts with, when it is written as `"name"` or `<name>`.
fn parse_target(text: &str, next_to: &Option<PathBuf>) -> Option<Target> {
    if let Some(quoted) = text.strip_prefix('"') {
        let (name, _) = quoted.split_once('"')?;
        Some(Target {
            name: name.to_owned(),
            quoted: true,
            next_to: next_to.clone(),
        })
    } else {
        let bracketed = text.strip_prefix('<')?;
        let (name, _) = bracketed.split_once('>')?;
        Some(Target {
            name: name.to_owned(),
            quoted: false,
            next_to: next_to.clone(),
        })
    }
}

fn read(file: &Path) -> Vec<u8> {
    fs::read(file).unwrap_or_else(|error| panic!("Could not read {}: {error}", file.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes `files` (relative path and content) under a new directory, and returns the directory.
    fn scratch(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("cxx-qt-object-cache-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (path, content) in files {
            let file = root.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, content).unwrap();
        }
        root
    }

    /// The names of the headers that `source` reaches, sorted by name, or `None` when it cannot be followed.
    fn reached(scanner: &mut Scanner, source: &Path) -> Option<Vec<String>> {
        let (headers, _) = scanner.reachable(source)?;
        let mut names: Vec<String> = headers
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        names.sort();
        Some(names)
    }

    #[test]
    fn macro_include_follows_the_definitions_seen() {
        let root = scratch(
            "macro",
            &[
                ("src/main.cpp", "#include \"defs.h\"\n#include HEADER\n"),
                ("src/defs.h", "#define HEADER <real.h>\n"),
                ("include/real.h", "int x;\n"),
            ],
        );
        let mut scanner = Scanner::new(vec![root.join("include")]);
        assert_eq!(
            reached(&mut scanner, &root.join("src/main.cpp")),
            Some(vec!["defs.h".to_owned(), "real.h".to_owned()])
        );
    }

    #[test]
    fn macro_without_a_definition_is_uncacheable() {
        let root = scratch("undefined-macro", &[("src/main.cpp", "#include NOWHERE\n")]);
        let mut scanner = Scanner::new(vec![]);
        assert_eq!(reached(&mut scanner, &root.join("src/main.cpp")), None);
    }

    #[test]
    fn include_next_is_uncacheable() {
        let root = scratch("include-next", &[("src/main.cpp", "#include_next <x.h>\n")]);
        let mut scanner = Scanner::new(vec![]);
        assert_eq!(reached(&mut scanner, &root.join("src/main.cpp")), None);
    }

    #[test]
    fn a_name_no_directory_holds_is_part_of_the_key() {
        let root = scratch(
            "missing",
            &[("src/main.cpp", "#if 0\n#include <absent.h>\n#endif\n")],
        );
        let mut scanner = Scanner::new(vec![]);
        let (headers, missing) = scanner.reachable(&root.join("src/main.cpp")).unwrap();
        assert!(headers.is_empty());
        assert_eq!(missing.len(), 1);
        assert!(missing.iter().any(|name| name.contains("absent.h")));
    }
}
