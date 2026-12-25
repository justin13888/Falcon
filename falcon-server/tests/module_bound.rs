//! No module in the workspace is over the line bound (adr/0084), so one that
//! outgrows it is split in the change that grows it.
//!
//! A module's lines are its file's, less every inline `#[cfg(test)] mod`.
//! Files that are tests throughout are not measured: anything under a
//! `tests` directory, `tests.rs`, and `*_tests.rs`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io;
use std::path::{Path, PathBuf};

/// The most lines a module may have, tests apart.
const BOUND: usize = 400;

/// Modules allowed over the bound, by their path from the workspace root,
/// each with the reason it is better whole. An entry whose module is within
/// the bound, or gone, fails the test: remove it.
const EXCEPTIONS: &[(&str, &str)] = &[];

/// Lines of `source` outside its inline test modules. Relies on rustfmt's
/// layout: a top-level item starts and closes in the first column.
fn module_lines(source: &str) -> usize {
    let mut lines = source.lines().peekable();
    let mut count = 0;
    while let Some(line) = lines.next() {
        if !(line.starts_with("#[cfg(test") || line.starts_with("#[cfg(all(test")) {
            count += 1;
            continue;
        }
        let mut attributes = 1;
        while lines.next_if(|line| line.starts_with("#[")).is_some() {
            attributes += 1;
        }
        let opens_a_module = |line: &&str| line.contains("mod ") && line.ends_with('{');
        if lines.next_if(opens_a_module).is_some() {
            lines.by_ref().find(|line| *line == "}");
        } else {
            count += attributes;
        }
    }
    count
}

/// Whether the file at `path`, relative to the workspace root, is measured.
fn is_module(path: &Path) -> bool {
    let name = path.file_name().unwrap().to_str().unwrap();
    path.extension().is_some_and(|extension| extension == "rs")
        && name != "tests.rs"
        && !name.ends_with("_tests.rs")
        && !path.iter().any(|component| component == "tests")
}

/// `result`, or `None` where the entry it names is gone: `mise run check`
/// rebuilds the docs site and the ops UI while this test walks the checkout.
fn unless_gone<T>(result: io::Result<T>) -> Option<T> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        result => Some(result.unwrap()),
    }
}

/// Directories that hold no source of ours: build output and dependencies.
const SKIPPED: &[&str] = &["target", "dist", "node_modules"];

/// Every measured file under `dir`, relative to `root`.
fn modules(root: &Path, dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in unless_gone(std::fs::read_dir(dir)).into_iter().flatten() {
        let Some(entry) = unless_gone(entry) else {
            continue;
        };
        let name = entry.file_name();
        let name = name.to_str().expect("file names are UTF-8");
        let path = entry.path();
        let Some(kind) = unless_gone(entry.file_type()) else {
            continue;
        };
        if kind.is_dir() {
            if !name.starts_with('.') && !SKIPPED.contains(&name) {
                modules(root, &path, found);
            }
        } else if is_module(path.strip_prefix(root).unwrap()) {
            found.push(path.strip_prefix(root).unwrap().to_path_buf());
        }
    }
}

/// What is wrong with a tree of `modules` (path, lines) given `exceptions`.
fn violations(modules: &[(String, usize)], exceptions: &[(&str, &str)]) -> Vec<String> {
    let over = |path: &str| {
        modules
            .iter()
            .any(|(module, lines)| module == path && *lines > BOUND)
    };
    let excepted = |path: &str| exceptions.iter().any(|(exception, _)| *exception == path);
    let too_long = modules
        .iter()
        .filter(|(path, lines)| *lines > BOUND && !excepted(path))
        .map(|(path, lines)| format!("{path} has {lines} lines, over {BOUND}: split it"));
    let stale = exceptions
        .iter()
        .filter(|(path, _)| !over(path))
        .map(|(path, _)| format!("{path} is not over {BOUND} lines: drop its exception"));
    too_long.chain(stale).collect()
}

#[test]
fn every_module_is_within_the_bound() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the workspace root");
    let mut paths = Vec::new();
    modules(root, root, &mut paths);
    assert!(
        paths.contains(&PathBuf::from("falcon-core/src/lib.rs")),
        "the walk misses the workspace's modules"
    );
    let measured: Vec<_> = paths
        .iter()
        .filter_map(|path| {
            let source = unless_gone(std::fs::read_to_string(root.join(path)))?;
            Some((path.to_str().unwrap().to_owned(), module_lines(&source)))
        })
        .collect();
    let found = violations(&measured, EXCEPTIONS);
    assert!(found.is_empty(), "{}", found.join("\n"));
}

#[test]
fn the_walk_skips_build_output_and_what_is_gone() {
    let checkout = tempfile::tempdir().unwrap();
    let root = checkout.path();
    for dir in ["a/src", "site/dist", "target", "ui/node_modules", ".git"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
        std::fs::write(root.join(dir).join("b.rs"), "").unwrap();
    }
    let mut found = Vec::new();
    modules(root, root, &mut found);
    modules(root, &root.join("gone"), &mut found);
    assert_eq!(found, [PathBuf::from("a/src/b.rs")]);
}

#[test]
fn inline_test_modules_are_not_counted() {
    let source = "\
use a::b;

#[cfg(test)]
pub(crate) fn helper() {}

#[cfg(test)]
#[allow(clippy::panic)]
mod tests {
    fn nested() {
    }
}

fn after() {}
";
    assert_eq!(module_lines(source), 7);
    assert_eq!(module_lines("#[cfg(test)]\nmod tests;\n"), 2);
}

#[test]
fn a_module_over_the_bound_is_refused_unless_excepted() {
    let tree = |lines| vec![("a/src/b.rs".to_owned(), lines)];
    assert!(violations(&tree(BOUND), &[]).is_empty());
    assert_eq!(violations(&tree(BOUND + 1), &[]).len(), 1);

    let exceptions = [("a/src/b.rs", "one table")];
    assert!(violations(&tree(BOUND + 1), &exceptions).is_empty());
    assert_eq!(violations(&tree(BOUND), &exceptions).len(), 1);
    assert_eq!(violations(&[], &exceptions).len(), 1);
}

#[test]
fn only_files_that_are_tests_throughout_are_skipped() {
    for module in ["a/src/lib.rs", "a/src/testing.rs", "a/examples/x.rs"] {
        assert!(is_module(Path::new(module)), "{module}");
    }
    for skipped in [
        "a/src/b/tests.rs",
        "a/src/b/tests/c.rs",
        "a/src/b/slot_tests.rs",
        "a/tests/smoke.rs",
        "a/README.md",
    ] {
        assert!(!is_module(Path::new(skipped)), "{skipped}");
    }
}
