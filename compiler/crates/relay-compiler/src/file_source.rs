/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! This module provides functionality for working with file sources in the Relay compiler.
//!
//! A file source represents a source code file that contains GraphQL code, such as files with `.graphql` or `.js` extensions (the
//! extension can be set in the relay compiler config). The `FileSource` struct represents a connection to a file source,
//! and provides methods for reading and parsing the contents of the file.
mod external_file_source;
mod extract_graphql;
mod file_categorizer;
mod file_filter;
mod file_group;
mod manifest_file_source;
mod read_file_to_string;
mod source_control_update_status;
mod walk_dir_file_source;
mod watchman_file_source;
mod watchman_query_builder;

use std::path::PathBuf;
use std::sync::Arc;

use common::PerfLogEvent;
use common::PerfLogger;
use external_file_source::ExternalFileSource;
pub use file_categorizer::FileCategorizer;
pub use file_categorizer::categorize_files;
pub use file_group::FileGroup;
use graphql_watchman::WatchmanFileSourceResult;
use graphql_watchman::WatchmanFileSourceSubscription;
use graphql_watchman::WatchmanFileSourceSubscriptionNextChange;
use log::warn;
pub use read_file_to_string::read_file_to_bytes;
pub use read_file_to_string::read_file_to_string;
use serde::Deserialize;
use serde_bser::value::Value;
pub use source_control_update_status::SourceControlUpdateStatus;
use tokio::sync::broadcast;
pub use watchman_client::prelude::Clock;
pub use watchman_file_source::ChangesSinceQuery;
use watchman_file_source::WatchmanFileSource;
pub use watchman_file_source::query_changes_since;

pub use self::external_file_source::ExternalFileSourceResult;
pub use self::extract_graphql::FsSourceReader;
pub use self::extract_graphql::LocatedDocblockSource;
pub use self::extract_graphql::LocatedGraphQLSource;
pub use self::extract_graphql::LocatedJavascriptSourceFeatures;
pub use self::extract_graphql::SourceReader;
pub use self::extract_graphql::extract_javascript_features_from_file;
pub use self::extract_graphql::source_for_location;
use self::manifest_file_source::ManifestFileSource;
pub use self::manifest_file_source::ManifestFileSourceResult;
pub use self::manifest_file_source::write_artifact_map;
pub use self::manifest_file_source::write_extracted_sources;
use self::walk_dir_file_source::WalkDirFileSource;
pub use self::walk_dir_file_source::WalkDirFileSourceResult;
use crate::compiler_state::CompilerState;
use crate::config::Config;
use crate::config::FileSourceKind;
use crate::config::TestFileSourceEvent;
use crate::errors::Error;
use crate::errors::Result;

pub enum FileSource {
    Watchman(WatchmanFileSource),
    External(ExternalFileSource),
    WalkDir(WalkDirFileSource),
    Test(TestFileSource),
    Manifest(ManifestFileSource),
}

/// Test file source for testing the daemon (watch mode) without Watchman.
///
/// This file source uses WalkDir for initial query and channel-based
/// notifications for subscriptions, allowing tests control notification of file changes.
pub struct TestFileSource {
    config: Arc<Config>,
    walk_dir_source: WalkDirFileSource,
}

impl FileSource {
    pub async fn connect(
        config: &Arc<Config>,
        perf_logger_event: &impl PerfLogEvent,
    ) -> Result<FileSource> {
        match &config.file_source_config {
            FileSourceKind::Watchman => Ok(Self::Watchman(
                WatchmanFileSource::connect(config, perf_logger_event).await?,
            )),
            FileSourceKind::External(changed_files_list) => {
                // ExternalFileSource needs both the saved-state path and the
                // changed-files list. The saved-state path lives in Config's
                // consume-once mutex; take it here at the call site so the
                // External source itself doesn't reach into Config's mutex state.
                // Mutex poison would indicate a panic in another consumer of
                // this slot, which we explicitly want surfaced rather than
                // silently coerced — a poisoned slot is a programming bug.
                let saved_state_path = config
                    .load_saved_state_file
                    .lock()
                    .expect("load_saved_state_file mutex was poisoned by an earlier panic")
                    .take()
                    .ok_or_else(|| Error::ConfigError {
                        details:
                            "FileSourceKind::External requires load_saved_state_file to be set"
                                .to_string(),
                    })?;
                Ok(Self::External(ExternalFileSource::new(
                    saved_state_path,
                    changed_files_list.to_path_buf(),
                    Arc::clone(config),
                )))
            }
            FileSourceKind::WalkDir => {
                Ok(Self::WalkDir(WalkDirFileSource::new(Arc::clone(config))))
            }
            FileSourceKind::Test(_) => Ok(Self::Test(TestFileSource {
                config: Arc::clone(config),
                walk_dir_source: WalkDirFileSource::new(Arc::clone(config)),
            })),
            FileSourceKind::Manifest(manifest) => Ok(Self::Manifest(ManifestFileSource::new(
                manifest.to_path_buf(),
                Arc::clone(config),
            ))),
        }
    }

    pub async fn query(
        &self,
        perf_logger_event: &impl PerfLogEvent,
        perf_logger: &impl PerfLogger,
    ) -> Result<CompilerState> {
        match self {
            Self::Watchman(file_source) => file_source.query(perf_logger_event, perf_logger).await,
            Self::External(file_source) => {
                let result = file_source.create_compiler_state(perf_logger);
                if let Err(err) = &result {
                    perf_logger_event.string(
                        "external_file_source_create_compiler_state_error",
                        format!("{err:?}"),
                    );
                    // Atlassian: a failed saved-state / external load must degrade
                    // to a *full* compile, and the fallback itself must never
                    // become a hard failure. Prefer Watchman only when it looks
                    // usable; but if Watchman is explicitly disabled
                    // (FORCE_NO_WATCHMAN), missing, or present-but-unusable (the
                    // connect or full query fails), fall through to a full WalkDir
                    // crawl, which performs the same complete, correct scan with no
                    // daemon. Previously a full Watchman query was forced
                    // unconditionally, so a `should_use_watchman()` false positive
                    // (e.g. an installed-but-broken daemon) turned a recoverable
                    // bad checkpoint into a fatal error.
                    if should_use_watchman() {
                        warn!(
                            "Unable to create state from external source: {err:?}. Attempting a full watchman query..."
                        );
                        let watchman_state = async {
                            let watchman_file_source =
                                WatchmanFileSource::connect(&file_source.config, perf_logger_event)
                                    .await?;
                            watchman_file_source
                                .full_query(perf_logger_event, perf_logger)
                                .await
                        }
                        .await;
                        match watchman_state {
                            Ok(compiler_state) => Ok(compiler_state),
                            Err(watchman_err) => {
                                warn!(
                                    "Watchman fallback failed ({watchman_err:?}); falling back to a full WalkDir crawl..."
                                );
                                WalkDirFileSource::new(Arc::clone(&file_source.config))
                                    .create_compiler_state(perf_logger)
                            }
                        }
                    } else {
                        warn!(
                            "Unable to create state from external source: {err:?}. Watchman is disabled or unavailable; falling back to a full WalkDir crawl..."
                        );
                        WalkDirFileSource::new(Arc::clone(&file_source.config))
                            .create_compiler_state(perf_logger)
                    }
                } else {
                    result
                }
            }
            Self::WalkDir(file_source) => file_source.create_compiler_state(perf_logger),
            Self::Test(file_source) => file_source
                .walk_dir_source
                .create_compiler_state(perf_logger),
            Self::Manifest(file_source) => file_source.create_compiler_state(perf_logger),
        }
    }

    pub async fn subscribe(
        self,
        perf_logger_event: &impl PerfLogEvent,
        perf_logger: &impl PerfLogger,
    ) -> Result<(CompilerState, FileSourceSubscription)> {
        match self {
            Self::Watchman(file_source) => {
                let (compiler_state, watchman_subscription) = file_source
                    .subscribe(perf_logger_event, perf_logger)
                    .await?;
                Ok((
                    compiler_state,
                    FileSourceSubscription::Watchman(watchman_subscription),
                ))
            }
            Self::Test(file_source) => {
                // Use WalkDir for initial state
                let compiler_state = file_source
                    .walk_dir_source
                    .create_compiler_state(perf_logger)?;

                let receiver = match &file_source.config.file_source_config {
                    FileSourceKind::Test(config) => config.subscribe(),
                    _ => unreachable!("TestFileSource must have FileSourceKind::Test config"),
                };
                let walk_dir_source = WalkDirFileSource::new(Arc::clone(&file_source.config));

                Ok((
                    compiler_state,
                    FileSourceSubscription::Test(TestFileSourceSubscription {
                        receiver,
                        walk_dir_source,
                    }),
                ))
            }
            Self::External(_) | Self::WalkDir(_) | Self::Manifest(_) => {
                unimplemented!(
                    "watch-mode (subscribe) is not available for non-watchman file sources."
                )
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct File {
    pub name: PathBuf,
    pub exists: bool,
}

impl File {
    pub fn absolute_path(&self, resolved_root: PathBuf) -> PathBuf {
        let mut absolute_path = resolved_root;
        absolute_path.push(&self.name);
        absolute_path
    }
}

#[derive(Debug)]
pub enum FileSourceResult {
    Watchman(Box<WatchmanFileSourceResult>),
    External(ExternalFileSourceResult),
    WalkDir(WalkDirFileSourceResult),
    Manifest(ManifestFileSourceResult),
}

impl FileSourceResult {
    /// Atlassian: the manifest behind this result, when it has one. Its files
    /// may carry pre-extracted features that make reading them unnecessary.
    pub fn pre_extracted(&self) -> Option<&ManifestFileSourceResult> {
        match self {
            Self::Manifest(manifest) => Some(manifest),
            _ => None,
        }
    }

    pub fn clock(&self) -> Option<Clock> {
        match self {
            Self::Watchman(file_source) => Some(file_source.clock.clone()),
            Self::External(_) => None,
            Self::WalkDir(_) => None,
            Self::Manifest(_) => None,
        }
    }

    pub fn resolved_root(&self) -> PathBuf {
        match self {
            Self::Watchman(file_source_result) => file_source_result.resolved_root.path(),
            Self::External(file_source_result) => file_source_result.resolved_root.clone(),
            Self::WalkDir(file_source_result) => file_source_result.resolved_root.clone(),
            Self::Manifest(file_source_result) => file_source_result.resolved_root.clone(),
        }
    }

    pub fn saved_state_info(&self) -> Option<&Value> {
        match self {
            Self::Watchman(file_source_result) => file_source_result.saved_state_info.as_ref(),
            Self::External(_) => unimplemented!(),
            Self::WalkDir(_) => unimplemented!(),
            Self::Manifest(_) => unimplemented!(),
        }
    }

    pub fn size(&self) -> usize {
        match self {
            Self::Watchman(file_source_result) => file_source_result.files.len(),
            Self::External(file_source_result) => file_source_result.files.len(),
            Self::WalkDir(file_source_result) => file_source_result.files.len(),
            Self::Manifest(file_source_result) => file_source_result.files.len(),
        }
    }
}

pub enum FileSourceSubscription {
    Watchman(WatchmanFileSourceSubscription), // Oss(OssFileSourceSubscription),
    Test(TestFileSourceSubscription),
}

/// Test file source subscription for watch mode testing.
///
/// This subscription receives typed events from a broadcast channel,
/// allowing tests to simulate file changes and source control events.
/// On `FileChanged`, it does a WalkDir rescan to find changed files.
/// Source control events are forwarded to the compiler's event handling.
pub struct TestFileSourceSubscription {
    receiver: broadcast::Receiver<TestFileSourceEvent>,
    walk_dir_source: WalkDirFileSource,
}

impl FileSourceSubscription {
    pub async fn next_change(&mut self) -> Result<FileSourceSubscriptionNextChange> {
        match self {
            Self::Watchman(file_source_subscription) => {
                file_source_subscription.next_change().await.map_or_else(
                    |err| Err(Error::from(err)),
                    |next_change| {
                        Ok(FileSourceSubscriptionNextChange::Watchman(Box::new(
                            next_change,
                        )))
                    },
                )
            }
            Self::Test(test_subscription) => {
                match test_subscription.receiver.recv().await {
                    Ok(TestFileSourceEvent::FileChanged) => {
                        let result = test_subscription.walk_dir_source.query_files()?;
                        Ok(FileSourceSubscriptionNextChange::Test(result))
                    }
                    Ok(TestFileSourceEvent::SourceControlUpdateEnter) => {
                        Ok(FileSourceSubscriptionNextChange::TestSourceControlUpdateEnter)
                    }
                    Ok(TestFileSourceEvent::SourceControlUpdateLeave) => {
                        Ok(FileSourceSubscriptionNextChange::TestSourceControlUpdateLeave)
                    }
                    Ok(TestFileSourceEvent::SourceControlUpdate) => {
                        Ok(FileSourceSubscriptionNextChange::TestSourceControlUpdate)
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        // The receiver fell behind and missed messages because the
                        // broadcast channel's fixed capacity was exceeded. Unlikely
                        // in tests, but recover by doing a full WalkDir rescan to
                        // pick up the current disk state.
                        let result = test_subscription.walk_dir_source.query_files()?;
                        Ok(FileSourceSubscriptionNextChange::Test(result))
                    }
                    Err(broadcast::error::RecvError::Closed) => Err(Error::ConfigError {
                        details: "Test broadcast channel closed".to_string(),
                    }),
                }
            }
        }
    }
}

#[derive(Debug)]
pub enum FileSourceSubscriptionNextChange {
    Watchman(Box<WatchmanFileSourceSubscriptionNextChange>),
    /// Test file source notification with rescanned files
    Test(WalkDirFileSourceResult),
    /// Test: source control update started (mirrors watchman hg.update enter)
    TestSourceControlUpdateEnter,
    /// Test: source control update finished, no base revision change
    TestSourceControlUpdateLeave,
    /// Test: source control update finished with new base revision (triggers watch loop restart)
    TestSourceControlUpdate,
}

/// Atlassian: crate-internal mirror of the relay-bin `should_use_watchman`
/// check, so fallbacks inside the compiler (e.g. a failed external/saved-state
/// load) honour `FORCE_NO_WATCHMAN` and Watchman availability instead of always
/// forcing a Watchman crawl.
fn should_use_watchman() -> bool {
    if std::env::var("FORCE_NO_WATCHMAN").is_ok() {
        return false;
    }
    std::process::Command::new("watchman")
        .args(["list-capabilities"])
        .output()
        .is_ok()
}
