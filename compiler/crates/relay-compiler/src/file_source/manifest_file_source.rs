/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Atlassian: a file source driven by an externally produced manifest.
//!
//! The Watchman and WalkDir sources discover files and then read and scan every
//! JS/TS source for `graphql` tags. In a large monorepo that discovery and
//! extraction dominates a compile. A build tool that already indexes the
//! repository (for example by Git blob hash) can do that work once per blob and
//! hand the compiler the result.
//!
//! The manifest lists the files of a tree. A source file may carry its
//! pre-extracted features, in which case the compiler neither reads nor scans
//! it; a file without features is read natively, so a missing record degrades
//! to today's behaviour rather than to a wrong answer.
//!
//! With `changes` and an artifact map the manifest also describes a baseline:
//! `files` is a tree whose artifacts are known to be up to date, `changes` is
//! what differs from it, and the artifact map is the baseline's definition to
//! output mapping. The compiler then runs its existing incremental build, with
//! no serialized `CompilerState` involved.

use std::collections::BTreeMap;
use std::fs::File as FsFile;
use std::io::BufReader;
use std::io::BufWriter;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use common::PerfLogEvent;
use common::PerfLogger;
use dashmap::DashMap;
use docblock_syntax::DocblockSource;
use fnv::FnvHashMap;
use graphql_syntax::GraphQLSource;
use relay_config::ProjectName;
use serde::Deserialize;
use serde::Serialize;

use super::File;
use super::FileGroup;
use super::LocatedDocblockSource;
use super::LocatedGraphQLSource;
use super::LocatedJavascriptSourceFeatures;
use super::categorize_files;
use crate::FileSourceResult;
use crate::artifact_map::ArtifactMap;
use crate::artifact_map::ArtifactRecord;
use crate::artifact_map::ArtifactSourceKey;
use crate::compiler_state::ArtifactMapKind;
use crate::compiler_state::CompilerState;
use crate::compiler_state::ProjectArtifactMap;
use crate::config::Config;
use crate::errors::Error;
use crate::errors::Result;

const MANIFEST_VERSION: u32 = 1;
const ARTIFACT_MAP_VERSION: u32 = 1;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Manifest {
    version: u32,
    /// The files of the tree to compile, or of the baseline when `changes` is set.
    files: Vec<ManifestFile>,
    /// Files that differ from `files`. A removed file has `exists: false`; a
    /// source file that no longer has features has an empty `features` list.
    #[serde(default)]
    changes: Option<Vec<ManifestFile>>,
    /// Artifact map written by `--write-artifact-map` for the tree in `files`.
    #[serde(default)]
    artifact_map: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestFile {
    name: PathBuf,
    #[serde(default = "default_exists")]
    exists: bool,
    /// In source order, exactly as `extract_graphql::extract` returns them.
    /// Absent means the compiler reads and scans the file itself.
    #[serde(default)]
    features: Option<Vec<ManifestFeature>>,
}

fn default_exists() -> bool {
    true
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct ManifestFeature {
    /// `g` for a `graphql` tag, `d` for a `@RelayResolver` docblock.
    k: ManifestFeatureKind,
    /// Zero-based line of the feature's first character.
    l: usize,
    /// Zero-based column of the feature's first character.
    c: usize,
    /// The text between the delimiters.
    t: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy)]
enum ManifestFeatureKind {
    #[serde(rename = "g")]
    GraphQL,
    #[serde(rename = "d")]
    Docblock,
}

#[derive(Debug)]
pub struct ManifestFileSourceResult {
    pub files: Vec<File>,
    pub resolved_root: PathBuf,
    features: FnvHashMap<PathBuf, Vec<ManifestFeature>>,
}

impl ManifestFileSourceResult {
    fn new(manifest_files: Vec<ManifestFile>, resolved_root: PathBuf) -> Self {
        let mut files = Vec::with_capacity(manifest_files.len());
        let mut features = FnvHashMap::default();
        for file in manifest_files {
            if let Some(file_features) = file.features {
                features.insert(file.name.clone(), file_features);
            }
            files.push(File {
                name: file.name,
                exists: file.exists,
            });
        }
        Self {
            files,
            resolved_root,
            features,
        }
    }

    /// The features supplied for `name`, or `None` when the compiler must read the file.
    pub fn pre_extracted(&self, name: &Path) -> Option<LocatedJavascriptSourceFeatures> {
        let features = self.features.get(name)?;
        let mut result = LocatedJavascriptSourceFeatures::default();
        for (index, feature) in features.iter().enumerate() {
            match feature.k {
                ManifestFeatureKind::GraphQL => result.graphql_sources.push(LocatedGraphQLSource {
                    index,
                    graphql_source: GraphQLSource::new(feature.t.as_str(), feature.l, feature.c),
                }),
                ManifestFeatureKind::Docblock => {
                    result.docblock_sources.push(LocatedDocblockSource {
                        index,
                        docblock_source: DocblockSource::new(
                            feature.t.as_str(),
                            feature.l,
                            feature.c,
                        ),
                    })
                }
            }
        }
        Some(result)
    }
}

pub struct ManifestFileSource {
    manifest_path: PathBuf,
    pub config: Arc<Config>,
}

impl ManifestFileSource {
    pub fn new(manifest_path: PathBuf, config: Arc<Config>) -> Self {
        Self {
            manifest_path,
            config,
        }
    }

    pub fn create_compiler_state(&self, perf_logger: &impl PerfLogger) -> Result<CompilerState> {
        let setup_event = perf_logger.create_event("manifest_file_source_create_compiler_state");
        let manifest: Manifest =
            setup_event.time("manifest_read_time", || read_json(&self.manifest_path))?;
        if manifest.version != MANIFEST_VERSION {
            return Err(Error::ExternalSourceParseError {
                reason: format!(
                    "Unsupported sources manifest version {} (expected {MANIFEST_VERSION}).",
                    manifest.version
                ),
            });
        }
        let root_dir = self.config.root_dir.clone();
        setup_event.number("manifest_files", manifest.files.len());
        let files = FileSourceResult::Manifest(ManifestFileSourceResult::new(
            manifest.files,
            root_dir.clone(),
        ));
        let mut compiler_state = CompilerState::from_file_source_changes(
            &self.config,
            &files,
            &setup_event,
            perf_logger,
        )?;

        if let Some(changes) = manifest.changes {
            let changes =
                FileSourceResult::Manifest(ManifestFileSourceResult::new(changes, root_dir));
            // Schema and extension files are read from disk, so the baseline
            // above already holds their current contents and the compiler could
            // not tell that they changed. The caller must send a full manifest.
            if categorize_files(&self.config, &changes)
                .keys()
                .any(|group| {
                    matches!(
                        group,
                        FileGroup::Schema { .. } | FileGroup::Extension { .. }
                    )
                })
            {
                return Err(incremental_manifest_error(
                    "it lists a schema or schema extension file in `changes`",
                ));
            }
            // An incremental build needs every project's artifact map: a project
            // left `Unconnected` would have each artifact it does not regenerate
            // deleted.
            let Some(artifact_map_path) = &manifest.artifact_map else {
                return Err(incremental_manifest_error("it has no `artifactMap`"));
            };
            let Some(baseline_artifacts) = setup_event.time("artifact_map_read_time", || {
                read_artifact_map(artifact_map_path, &self.config)
            })?
            else {
                return Err(incremental_manifest_error(
                    "its artifact map does not cover every enabled project",
                ));
            };
            compiler_state.artifacts = baseline_artifacts;
            // The baseline tree was compiled in full, so every project counts as built.
            compiler_state.complete_compilation(self.config.projects.values(), |_| true);
            compiler_state
                .pending_file_source_changes
                .write()
                .unwrap()
                .push(changes);
            compiler_state.merge_file_source_changes(&self.config, perf_logger, true)?;
        }

        setup_event.complete();
        Ok(compiler_state)
    }
}

fn incremental_manifest_error(reason: &str) -> Error {
    Error::ExternalSourceParseError {
        reason: format!("The sources manifest cannot drive an incremental build because {reason}."),
    }
}

#[derive(Serialize, Deserialize)]
struct ArtifactMapFile {
    version: u32,
    projects: FnvHashMap<ProjectName, Vec<(ArtifactSourceKey, Vec<ArtifactRecord>)>>,
}

/// Writes the definition to output mapping of a completed compile, for a later
/// run to use as the baseline of an incremental build from a sources manifest.
pub fn write_artifact_map(artifacts: &ProjectArtifactMap, path: &Path) -> Result<()> {
    let mut projects = FnvHashMap::default();
    for (project_name, artifact_map) in &artifacts.0 {
        if let ArtifactMapKind::Mapping(artifact_map) = artifact_map.as_ref() {
            let mut entries: Vec<_> = artifact_map
                .0
                .iter()
                .map(|entry| {
                    let mut records = entry.value().clone();
                    records.sort_by(|a, b| a.path.cmp(&b.path));
                    (entry.key().clone(), records)
                })
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            projects.insert(*project_name, entries);
        }
    }
    let file = FsFile::create(path).map_err(|source| Error::WriteFileError {
        file: path.to_path_buf(),
        source,
    })?;
    serde_json::to_writer(
        BufWriter::new(file),
        &ArtifactMapFile {
            version: ARTIFACT_MAP_VERSION,
            projects,
        },
    )
    .map_err(|source| Error::SerdeError {
        file: path.to_path_buf(),
        source,
    })
}

/// Writes every source file's extracted features, keyed by path, in the shape a
/// sources manifest supplies them. Comparing this from a crawled compile with a
/// manifest shows whether an external extractor agrees with the compiler's.
pub fn write_extracted_sources(compiler_state: &CompilerState, path: &Path) -> Result<()> {
    let mut files: BTreeMap<&Path, BTreeMap<usize, ManifestFeature>> = BTreeMap::new();
    for sources in compiler_state.graphql_sources.values() {
        for (name, graphql_sources) in sources.get_all() {
            let features = files.entry(name).or_default();
            for source in graphql_sources {
                let text_source = source.graphql_source.text_source();
                features.insert(
                    source.index,
                    ManifestFeature {
                        k: ManifestFeatureKind::GraphQL,
                        l: text_source.line_index,
                        c: text_source.column_index,
                        t: text_source.text.clone(),
                    },
                );
            }
        }
    }
    for sources in compiler_state.docblocks.values() {
        for (name, docblock_sources) in sources.get_all() {
            let features = files.entry(name).or_default();
            for source in docblock_sources {
                let text_source = source.docblock_source.text_source();
                features.insert(
                    source.index,
                    ManifestFeature {
                        k: ManifestFeatureKind::Docblock,
                        l: text_source.line_index,
                        c: text_source.column_index,
                        t: text_source.text.clone(),
                    },
                );
            }
        }
    }
    let files: BTreeMap<&Path, Vec<ManifestFeature>> = files
        .into_iter()
        .filter(|(_, features)| !features.is_empty())
        .map(|(name, features)| (name, features.into_values().collect()))
        .collect();
    let file = FsFile::create(path).map_err(|source| Error::WriteFileError {
        file: path.to_path_buf(),
        source,
    })?;
    serde_json::to_writer(BufWriter::new(file), &files).map_err(|source| Error::SerdeError {
        file: path.to_path_buf(),
        source,
    })
}

/// Returns `None` when the file does not cover every enabled project.
fn read_artifact_map(path: &Path, config: &Config) -> Result<Option<ProjectArtifactMap>> {
    let file: ArtifactMapFile = read_json(path)?;
    if file.version != ARTIFACT_MAP_VERSION {
        return Ok(None);
    }
    let mut artifacts = ProjectArtifactMap::default();
    for (project_name, entries) in file.projects {
        let artifact_map = DashMap::with_capacity(entries.len());
        for (source_key, records) in entries {
            artifact_map.insert(source_key, records);
        }
        artifacts.0.insert(
            project_name,
            Arc::new(ArtifactMapKind::Mapping(ArtifactMap(artifact_map))),
        );
    }
    let is_complete = config
        .enabled_projects()
        .all(|project| artifacts.0.contains_key(&project.name));
    Ok(is_complete.then_some(artifacts))
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    let file = FsFile::open(path).map_err(|source| Error::ReadFileError {
        file: path.to_path_buf(),
        source,
    })?;
    serde_json::from_reader(BufReader::with_capacity(1 << 20, file)).map_err(|source| {
        Error::SerdeError {
            file: path.to_path_buf(),
            source,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> serde_json::Result<Manifest> {
        serde_json::from_str(json)
    }

    #[test]
    fn features_keep_their_position_among_all_features_of_the_file() {
        let manifest = parse(
            r#"{"version":1,"files":[
                {"name":"a/A.tsx","features":[
                    {"k":"g","l":3,"c":8,"t":"fragment A on User { id }"},
                    {"k":"d","l":9,"c":2,"t":"* @RelayResolver"},
                    {"k":"g","l":20,"c":4,"t":"query AQuery { me { id } }"}]},
                {"name":"a/B.tsx"}]}"#,
        )
        .unwrap();
        let result = ManifestFileSourceResult::new(manifest.files, PathBuf::from("/repo"));

        let features = result.pre_extracted(Path::new("a/A.tsx")).unwrap();
        let graphql: Vec<_> = features
            .graphql_sources
            .iter()
            .map(|source| {
                let text_source = source.graphql_source.text_source();
                (
                    source.index,
                    text_source.line_index,
                    text_source.column_index,
                )
            })
            .collect();
        assert_eq!(graphql, vec![(0, 3, 8), (2, 20, 4)]);
        assert_eq!(features.docblock_sources.len(), 1);
        assert_eq!(features.docblock_sources[0].index, 1);
    }

    #[test]
    fn a_file_without_features_is_left_to_the_compiler() {
        let manifest = parse(
            r#"{"version":1,"files":[
                {"name":"a/B.tsx"},
                {"name":"a/C.tsx","features":[]},
                {"name":"a/D.tsx","exists":false}]}"#,
        )
        .unwrap();
        let result = ManifestFileSourceResult::new(manifest.files, PathBuf::from("/repo"));

        assert!(result.pre_extracted(Path::new("a/B.tsx")).is_none());
        // An empty list is an answer: the file was scanned and has no features.
        let empty = result.pre_extracted(Path::new("a/C.tsx")).unwrap();
        assert!(empty.graphql_sources.is_empty() && empty.docblock_sources.is_empty());
        assert_eq!(
            result
                .files
                .iter()
                .map(|file| file.exists)
                .collect::<Vec<_>>(),
            vec![true, true, false]
        );
    }

    #[test]
    fn unknown_fields_are_rejected() {
        // A newer producer must not have part of its manifest silently ignored.
        assert!(parse(r#"{"version":1,"files":[],"baseline":"x"}"#).is_err());
        assert!(parse(r#"{"version":1,"files":[{"name":"a","hash":"x"}]}"#).is_err());
    }
}
