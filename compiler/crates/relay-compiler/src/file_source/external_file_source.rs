/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fs::File as FsFile;
use std::io::BufReader;
use std::path::PathBuf;
use std::sync::Arc;

use common::PerfLogger;
use fnv::FnvHashMap;
use fnv::FnvHashSet;
use rayon::prelude::*;
use relay_config::ProjectName;
use serde::Deserialize;

use super::File;
use crate::FileSourceResult;
use crate::artifact_map::ArtifactSourceKey;
use crate::compiler_state::ArtifactMapKind;
use crate::compiler_state::CompilerState;
use crate::config::Config;
use crate::errors::Error;
use crate::errors::Result;

/// The purpose of this module is to handle saved state and list of changed files
/// from the external source, and not from the watchman
pub struct ExternalFileSource {
    changed_files_list: PathBuf,
    pub config: Arc<Config>,
}

#[derive(Debug)]
pub struct ExternalFileSourceResult {
    pub files: Vec<File>,
    pub resolved_root: PathBuf,
}

impl ExternalFileSourceResult {
    fn read_from_fs(path: &PathBuf, resolved_root: PathBuf) -> Result<Self> {
        let file = FsFile::open(path).map_err(|err| Error::ReadFileError {
            file: path.clone(),
            source: err,
        })?;

        #[derive(Deserialize)]
        struct FilePartialMetadata {
            name: PathBuf,
            exists: Option<bool>,
        }
        let files: Vec<FilePartialMetadata> = serde_json::from_reader(BufReader::new(file))
            .map_err(|err| Error::SerdeError {
                file: path.clone(),
                source: err,
            })?;

        Ok(Self {
            files: files
                .into_par_iter()
                .map(|file| {
                    let exists = file.exists.unwrap_or_else(|| {
                        std::fs::metadata(&file.name)
                            .map(|m| m.is_file())
                            .unwrap_or(false)
                    });

                    File {
                        name: file.name,
                        exists,
                    }
                })
                .collect(),
            resolved_root,
        })
    }
}

impl ExternalFileSource {
    pub fn new(changed_files_list: PathBuf, config: Arc<Config>) -> Self {
        Self {
            config,
            changed_files_list,
        }
    }

    pub fn create_compiler_state(&self, perf_logger: &impl PerfLogger) -> Result<CompilerState> {
        let load_saved_state_file = self.config.load_saved_state_file.as_ref().unwrap();
        let mut compiler_state = CompilerState::deserialize_from_file(load_saved_state_file)?;
        if std::env::var("RELAY_COMPILER_IGNORE_SAVED_STATE_VERSION").is_err()
            && compiler_state.saved_state_version != self.config.saved_state_version
        {
            return Err(Error::SavedStateVersionMismatch {
                saved_state_version: compiler_state.saved_state_version,
                config_version: self.config.saved_state_version.clone(),
            });
        }

        let changes = ExternalFileSourceResult::read_from_fs(
            &self.changed_files_list,
            self.config.root_dir.clone(),
        )?;
        let owned_outputs = self.changed_owned_outputs(&compiler_state, &changes.files)?;
        compiler_state
            .pending_file_source_changes
            .write()
            .unwrap()
            .push(FileSourceResult::External(changes));

        compiler_state.merge_file_source_changes(&self.config, perf_logger, true)?;

        // Discovery excludes don't exempt an expected output from verification.
        // Merge after categorization so ordinary generated-file dirtiness is retained.
        for (path, project) in owned_outputs {
            compiler_state
                .dirty_artifact_paths
                .entry(project)
                .or_default()
                .insert(path);
        }
        Ok(compiler_state)
    }

    fn changed_owned_outputs(
        &self,
        state: &CompilerState,
        files: &[File],
    ) -> Result<FnvHashMap<PathBuf, ProjectName>> {
        let changed: FnvHashSet<_> = files.iter().map(|file| &file.name).collect();
        let mut owned = FnvHashMap::default();
        if changed.is_empty() {
            return Ok(owned);
        }
        for project in self.config.enabled_projects() {
            let Some(ArtifactMapKind::Mapping(map)) =
                state.artifacts.0.get(&project.name).map(AsRef::as_ref)
            else {
                return Err(Error::IncompleteArtifactOwnership {
                    project: project.name,
                });
            };
            for entry in map.0.iter() {
                for record in entry.value() {
                    if !changed.contains(&record.path) {
                        continue;
                    }
                    // Dirty-path resolution rebuilds one executable owner. Use the
                    // existing full-query fallback if that isn't sufficient.
                    if !matches!(entry.key(), ArtifactSourceKey::ExecutableDefinition(_))
                        || owned.insert(record.path.clone(), project.name).is_some()
                    {
                        return Err(Error::IncompleteArtifactOwnership {
                            project: project.name,
                        });
                    }
                }
            }
        }
        Ok(owned)
    }
}
