/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use graphql_test_helpers::TestDir;
use serde_json::json;

const SOURCE: &str = "src/Foo.ts";
const ARTIFACT: &str = "src/__generated__/FooQuery.graphql.ts";
const MOVED: &str = "src/sub/Foo.ts";

type Tree = BTreeMap<PathBuf, Vec<u8>>;

fn snapshot(root: &Path) -> Tree {
    fn visit(root: &Path, dir: &Path, tree: &mut Tree) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit(root, &path, tree);
            } else {
                tree.insert(
                    path.strip_prefix(root).unwrap().into(),
                    fs::read(path).unwrap(),
                );
            }
        }
    }
    let mut tree = Tree::new();
    visit(root, root, &mut tree);
    tree
}

fn copy_tree(tree: &Tree) -> TestDir {
    let copy = TestDir::new();
    for (name, bytes) in tree {
        let path = copy.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
    copy
}

fn compile(root: &Path, args: &[&str], expected_code: i32) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_relay"))
        .args(args)
        .current_dir(root)
        .env("FORCE_NO_WATCHMAN", "1")
        .output()
        .unwrap();
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(expected_code), "{args:?}: {log}");
    log
}

fn checkpoint(excludes: &[&str]) -> TestDir {
    let dir = TestDir::new();
    let root = dir.path();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("relay.config.json"),
        json!({
            "sources": {"src": "app"}, "excludes": excludes,
            "projects": {"app": {"schema": "schema.graphql", "language": "typescript"}}
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        root.join("schema.graphql"),
        "type Query { hello: String world: String }",
    )
    .unwrap();
    fs::write(
        root.join(SOURCE),
        "const q = graphql`query FooQuery { hello }`;",
    )
    .unwrap();
    fs::write(
        root.join("src/Bar.ts"),
        "const q = graphql`query BarQuery { hello }`;",
    )
    .unwrap();
    compile(root, &["--save-state", "state.bin"], 0);
    dir
}

// Both validation arms and both generation arms start from identical bytes,
// including the same checkpoint. Never use one arm's repaired outputs as inputs.
fn compare(root: &Path, changed: &[&str], issue: Option<(&str, &str)>, check_warm: bool) {
    let manifest: Vec<_> = changed
        .iter()
        .map(|name| json!({"name": name, "exists": root.join(name).is_file()}))
        .collect();
    fs::write(
        root.join("changes.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    let proposed = snapshot(root);
    let mut generated = Vec::new();
    for incremental in [false, true] {
        let args: &[&str] = if incremental {
            &[
                "--load-saved-state",
                "state.bin",
                "--changed-files",
                "changes.json",
            ]
        } else {
            &[]
        };
        let validation = copy_tree(&proposed);
        let log = compile(
            validation.path(),
            &[args, &["--validate"]].concat(),
            i32::from(issue.is_some()),
        );
        if let Some((kind, path)) = issue {
            // The diagnostic prints a Debug-formatted native path.
            assert!(
                log.contains(kind) && log.replace(r"\\", "/").contains(path),
                "{log}"
            );
            if kind != "Extra:" {
                assert!(!log.contains("Extra:"), "{log}");
            }
        }
        if check_warm {
            let counts = if incremental {
                "1 reader, 1 normalization"
            } else {
                "2 reader, 2 normalization"
            };
            assert!(log.contains(counts), "{log}");
        }
        assert_eq!(
            snapshot(validation.path()),
            proposed,
            "validation mutated inputs"
        );

        let generation = copy_tree(&proposed);
        compile(generation.path(), args, 0);
        generated.push(snapshot(generation.path()));
    }
    assert_eq!(
        generated[0], generated[1],
        "generated paths or bytes differ"
    );
}

#[test]
fn missing_and_modified_excluded_outputs_rebuild_the_owner() {
    let dir = checkpoint(&["**/__generated__/**"]);
    let root = dir.path();
    fs::remove_file(root.join(ARTIFACT)).unwrap();
    compare(root, &[ARTIFACT], Some(("Missing:", ARTIFACT)), false);
    fs::write(root.join(ARTIFACT), "// tampered").unwrap();
    compare(root, &[ARTIFACT], Some(("Out of date:", ARTIFACT)), false);
}

#[test]
fn excluded_old_output_is_not_extra_when_owner_changes() {
    let dir = checkpoint(&["**/__generated__/**"]);
    let root = dir.path();
    fs::create_dir(root.join("src/sub")).unwrap();
    fs::rename(root.join(SOURCE), root.join(MOVED)).unwrap();
    compare(
        root,
        &[SOURCE, MOVED],
        Some(("Missing:", "src/sub/__generated__/FooQuery.graphql.ts")),
        false,
    );
    fs::remove_file(root.join(MOVED)).unwrap();
    compare(root, &[SOURCE], None, false);
    fs::write(root.join(SOURCE), "export const noQuery = true;").unwrap();
    compare(root, &[SOURCE], None, false);
}

#[test]
fn unowned_excluded_changes_are_not_inputs_or_extra_outputs() {
    let dir = checkpoint(&["**/__generated__/**", "**/excluded/**"]);
    let root = dir.path();
    let orphan = "src/__generated__/GhostQuery.graphql.ts";
    fs::copy(root.join(ARTIFACT), root.join(orphan)).unwrap();
    fs::create_dir(root.join("src/excluded")).unwrap();
    let ignored_source = "src/excluded/Ghost.ts";
    fs::write(
        root.join(ignored_source),
        "const q = graphql`query GhostQuery { unknownField }`;",
    )
    .unwrap();
    compare(root, &[orphan, ignored_source], None, false);
}

#[test]
fn discoverable_old_output_is_still_extra() {
    let dir = checkpoint(&[]);
    let root = dir.path();
    fs::remove_file(root.join(SOURCE)).unwrap();
    compare(root, &[SOURCE], Some(("Extra:", ARTIFACT)), false);
}

#[test]
fn valid_excluded_output_and_source_edit_stay_incremental() {
    let dir = checkpoint(&["**/__generated__/**"]);
    let root = dir.path();
    fs::write(
        root.join(SOURCE),
        "const q = graphql`query FooQuery { world }`;",
    )
    .unwrap();
    compile(root, &[], 0);
    compare(root, &[SOURCE, ARTIFACT], None, true);
}
