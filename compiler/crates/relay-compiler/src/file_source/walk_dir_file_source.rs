/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use common::PerfLogEvent;
use common::PerfLogger;
use log::debug;
use relay_typegen::TypegenLanguage;
use walkdir::WalkDir;

use super::File;
use super::file_filter::FileFilter;
use crate::FileSourceResult;
use crate::compiler_state::CompilerState;
use crate::config::Config;
use crate::errors::Result;

#[derive(Debug)]
pub struct WalkDirFileSourceResult {
    pub files: Vec<File>,
    pub resolved_root: PathBuf,
}

pub struct WalkDirFileSource {
    pub config: Arc<Config>,
    expected_file_extensions: HashSet<&'static str>,
    output_dirs: Vec<PathBuf>,
    query_roots: Vec<PathBuf>,
}

fn get_expected_file_extensions(config: &Config) -> HashSet<&'static str> {
    let mut file_extensions = HashSet::<&str>::with_capacity(6);
    file_extensions.insert("graphql");
    file_extensions.insert("gql");

    for project in config.enabled_projects() {
        match project.typegen_config.language {
            TypegenLanguage::Flow | TypegenLanguage::JavaScript => {
                file_extensions.insert("js");
                file_extensions.insert("jsx");
            }
            TypegenLanguage::TypeScript => {
                file_extensions.insert("js");
                file_extensions.insert("jsx");
                file_extensions.insert("ts");
                file_extensions.insert("tsx");
            }
        }
    }
    file_extensions
}

impl WalkDirFileSource {
    pub fn new(config: Arc<Config>) -> Self {
        debug!(
            "Watchman server is disabled, or not available. Using GlobFileSource to find files."
        );
        let expected_file_extensions = get_expected_file_extensions(&config);
        let output_dirs = config.get_output_dir_paths();
        let query_roots = FileFilter::from_config(&config).query_roots();
        Self {
            config,
            expected_file_extensions,
            output_dirs,
            query_roots,
        }
    }

    fn should_include_file(&self, name: &Path) -> bool {
        // Like Watchman, include every file in explicitly configured output
        // directories. Extra artifacts (e.g. persisted mock JSON) need to be
        // discovered even when they don't have a source file extension, so
        // obsolete artifacts can be deleted or reported by --validate.
        if self.output_dirs.iter().any(|dir| name.starts_with(dir)) {
            return true;
        }
        matches!(
            name.extension().map(|extension| self
                .expected_file_extensions
                .contains(extension.to_str().unwrap())),
            Some(true)
        )
    }

    fn find_files(&self) -> Vec<File> {
        self.query_roots
            .iter()
            .map(|source| self.config.root_dir.join(source))
            .flat_map(WalkDir::new)
            .filter_map(|entry| {
                let dir_entry = entry.ok()?;
                if !dir_entry.file_type().is_file() {
                    return None;
                }
                let relative_path = dir_entry
                    .path()
                    .strip_prefix(self.config.root_dir.clone())
                    .ok()?
                    .to_path_buf();

                self.should_include_file(&relative_path).then_some(File {
                    name: relative_path,
                    exists: true,
                })
            })
            .collect::<Vec<_>>()
    }

    pub fn create_compiler_state(&self, perf_logger: &impl PerfLogger) -> Result<CompilerState> {
        let setup_event = perf_logger.create_event("Glob_file_source_create_compiler_state");
        let timer = setup_event.start("create_compiler_state_file_files");
        let file_source_changes = FileSourceResult::WalkDir(WalkDirFileSourceResult {
            files: self.find_files(),
            resolved_root: self.config.root_dir.clone(),
        });
        setup_event.stop(timer);
        let compiler_state = CompilerState::from_file_source_changes(
            &self.config,
            &file_source_changes,
            &setup_event,
            perf_logger,
        )?;

        setup_event.complete();

        Ok(compiler_state)
    }

    /// Query all files in the configured roots.
    /// This is used by the test file source subscription for rescanning.
    pub fn query_files(&self) -> Result<WalkDirFileSourceResult> {
        Ok(WalkDirFileSourceResult {
            files: self.find_files(),
            resolved_root: self.config.root_dir.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use graphql_test_helpers::TestDir;

    use super::*;

    #[test]
    fn only_walks_roots_relevant_to_enabled_projects() {
        let test_dir = TestDir::new();
        let mut config = Config::from_string_for_test(
            r#"{
                "sources": {"selected": "selected", "base": "base", "disabled": "disabled"},
                "projects": {
                    "selected": {"schema": "schemas/selected.graphql", "base": "base", "language": "typescript", "output": "artifacts"},
                    "base": {"schema": "schemas/base.graphql", "language": "typescript"},
                    "disabled": {"schema": "schemas/disabled.graphql", "language": "typescript", "output": "disabled-artifacts"}
                }
            }"#,
        ).unwrap();
        config.root_dir = test_dir.path().to_path_buf();
        for project in config.projects.values_mut() {
            project.enabled = project.name.to_string() == "selected";
        }
        for file in [
            "selected/Query.ts",
            "base/Fragment.ts",
            "disabled/Unused.ts",
            "schemas/selected.graphql",
            "schemas/base.graphql",
            "schemas/disabled.graphql",
            "schemas/unrelated/large.graphql",
            "artifacts/metadata.json",
            "disabled-artifacts/Unused.ts",
        ] {
            let path = test_dir.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        let source = WalkDirFileSource::new(Arc::new(config));
        let mut files: Vec<_> = source
            .find_files()
            .into_iter()
            .map(|file| file.name)
            .collect();
        files.sort();
        assert_eq!(
            files,
            [
                "artifacts/metadata.json",
                "base/Fragment.ts",
                "schemas/base.graphql",
                "schemas/selected.graphql",
                "selected/Query.ts",
            ]
            .map(PathBuf::from)
        );
    }

    #[test]
    fn discovers_output_files_regardless_of_extension() {
        let test_dir = TestDir::new();
        let mut config = Config::from_string_for_test(
            r#"{
                "sources": {"src": "test"},
                "projects": {
                    "test": {
                        "schema": "schema.graphql",
                        "language": "typescript",
                        "output": "artifacts",
                        "extraArtifactsOutput": "src/mocks"
                    }
                }
            }"#,
        )
        .unwrap();
        config.root_dir = test_dir.path().to_path_buf();

        for file in [
            "schema.graphql",
            "src/Example.ts",
            "src/unrelated.json",
            "src/mocks-sibling/unrelated.json",
            "src/mocks/ExampleQuery.json",
            "src/mocks/nested/metadata",
            "artifacts/ExampleQuery.graphql.ts",
            "artifacts/metadata.txt",
            "artifacts/nested/metadata",
        ] {
            let path = test_dir.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        fs::create_dir_all(test_dir.path().join("src/empty.ts")).unwrap();

        let file_source = WalkDirFileSource::new(Arc::new(config));
        let mut files: Vec<_> = file_source
            .find_files()
            .into_iter()
            .map(|file| file.name)
            .collect();
        files.sort();

        assert_eq!(
            files,
            [
                "artifacts/ExampleQuery.graphql.ts",
                "artifacts/metadata.txt",
                "artifacts/nested/metadata",
                "schema.graphql",
                "src/Example.ts",
                "src/mocks/ExampleQuery.json",
                "src/mocks/nested/metadata",
            ]
            .map(PathBuf::from)
        );
    }
}
