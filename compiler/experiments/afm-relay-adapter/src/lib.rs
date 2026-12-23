//! A deliberately small adapter over the unmodified Atlassian Relay crate.
//! No cached compiler state, no stderr parser, and no global runtime ownership.
//! Await builds to completion: cancelling/dropping a compile future is NOT safe.
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use common::Diagnostic;
use common::DiagnosticSeverity;
use common::Location;
use common::PerfLogEvent;
use common::PerfLogger;
use relay_compiler::ArtifactValidationWriter;
use relay_compiler::FileSourceKind;
use relay_compiler::LocalPersister;
use relay_compiler::OperationPersister;
use relay_compiler::PersistConfig;
use relay_compiler::ProcessPersister;
use relay_compiler::RemotePersister;
use relay_compiler::compiler::Compiler;
use relay_compiler::config::Config;
use relay_compiler::errors::Error;
use relay_compiler::status_reporter::StatusReporter;
use serde::Serialize;
use tokio::sync::mpsc;
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, Serialize)]
pub enum Mode {
    Compile,
    Validate,
}

#[derive(Clone, Debug, Default)]
pub struct Overrides {
    /// Appended to the existing header, demonstrating a typed, non-CLI override.
    pub extra_header: Option<String>,
    pub repersist: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Outcome {
    Success,
    Failure,
    CancelledBeforeStart,
    Superseded,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Requested {
        build: u64,
        mode: Mode,
    },
    Started {
        build: u64,
    },
    Diagnostics {
        build: u64,
        diagnostics: Vec<DiagnosticRecord>,
    },
    Failed {
        build: u64,
        kind: String,
        message: String,
        data: serde_json::Value,
    },
    Finished {
        build: u64,
        outcome: Outcome,
        stop_requested: bool,
    },
    Perf {
        build: u64,
        phase: &'static str,
        field: &'static str,
        value: PerfValue,
    },
    Stopped,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum PerfValue {
    Number(usize),
    Boolean(bool),
    Text(String),
    DurationNs(u128),
    Complete,
}

/// Diagnostic is not Clone. Own an explicit snapshot for asynchronous transport;
/// the listener also receives the original borrowed objects synchronously.
#[derive(Clone, Debug, Serialize)]
pub struct DiagnosticRecord {
    pub message: String,
    pub severity: DiagnosticSeverity,
    pub location: Location,
    pub details: serde_json::Value,
}
impl From<&Diagnostic> for DiagnosticRecord {
    fn from(value: &Diagnostic) -> Self {
        Self {
            message: value.message().to_string(),
            severity: value.severity(),
            location: value.location(),
            details: serde_json::to_value(value).unwrap_or(serde_json::Value::Null),
        }
    }
}

/// Callbacks can arrive on Rayon/Tokio worker threads. Keep them quick.
/// Production transport should bound its queue and account for dropped perf events.
pub trait Listener: Send + Sync + 'static {
    fn event(&self, event: Event);
    /// The actual typed crate error, including non-serializable underlying errors.
    /// Borrowed for this call; do not retain references across callbacks.
    fn compiler_error(&self, _build: u64, _error: &Error) {}
    fn diagnostics(&self, _build: u64, _diagnostics: &[Diagnostic]) {}
}

#[derive(Clone)]
struct Reporter {
    build: u64,
    listener: Arc<dyn Listener>,
}
impl Reporter {
    fn error(&self, error: &Error) {
        self.listener.compiler_error(self.build, error);
        let data = serde_json::to_value(error).unwrap_or(serde_json::Value::Null);
        let kind = data
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("UnserializedError")
            .to_owned();
        self.listener.event(Event::Failed {
            build: self.build,
            kind,
            message: error.to_string(),
            data,
        });
    }
}
impl StatusReporter for Reporter {
    fn build_starts(&self) {
        self.listener.event(Event::Started { build: self.build });
    }
    fn build_completes(&self, diagnostics: &[Diagnostic]) {
        self.listener.diagnostics(self.build, diagnostics);
        self.listener.event(Event::Diagnostics {
            build: self.build,
            diagnostics: diagnostics.iter().map(DiagnosticRecord::from).collect(),
        });
    }
    fn build_errors(&self, error: &Error) {
        self.error(error);
    }
}

struct Logger(Reporter);
struct PerfEvent {
    reporter: Reporter,
    phase: &'static str,
}
impl PerfLogger for Logger {
    type PerfLogEvent = PerfEvent;
    fn create_event(&self, phase: &'static str) -> PerfEvent {
        PerfEvent {
            reporter: self.0.clone(),
            phase,
        }
    }
}
impl PerfEvent {
    fn emit(&self, field: &'static str, value: PerfValue) {
        self.reporter.listener.event(Event::Perf {
            build: self.reporter.build,
            phase: self.phase,
            field,
            value,
        });
    }
}
impl PerfLogEvent for PerfEvent {
    type Timer = (&'static str, Instant);
    fn number(&self, name: &'static str, value: usize) {
        self.emit(name, PerfValue::Number(value));
    }
    fn bool(&self, name: &'static str, value: bool) {
        self.emit(name, PerfValue::Boolean(value));
    }
    fn string(&self, name: &'static str, value: String) {
        self.emit(name, PerfValue::Text(value));
    }
    fn start(&self, name: &'static str) -> Self::Timer {
        (name, Instant::now())
    }
    fn stop(&self, (name, started): Self::Timer) {
        self.emit(name, PerfValue::DurationNs(started.elapsed().as_nanos()));
    }
    fn complete(self) {
        self.emit("complete", PerfValue::Complete);
    }
}

/// Sticky request to stop accepting work; it does not interrupt artifact commits.
#[derive(Clone)]
pub struct StopToken(watch::Sender<bool>);
impl Default for StopToken {
    fn default() -> Self {
        Self(watch::channel(false).0)
    }
}
impl StopToken {
    pub fn request(&self) {
        self.0.send_replace(true);
    }
    pub fn requested(&self) -> bool {
        *self.0.borrow()
    }
    pub async fn cancelled(&self) {
        let mut receiver = self.0.subscribe();
        let _ = receiver.wait_for(|value| *value).await;
    }
}

pub type Configure = Arc<dyn Fn(&mut Config) + Send + Sync>;

/// Serial ownership is intentional. A fresh Config/writer is made for EACH build.
/// In particular ArtifactValidationWriter retains prior failures if reused.
pub struct Driver {
    pub config_path: PathBuf,
    pub overrides: Overrides,
    pub configure: Option<Configure>,
    listener: Arc<dyn Listener>,
    next_build: u64,
}
impl Driver {
    pub fn new(config_path: PathBuf, listener: Arc<dyn Listener>) -> Self {
        Self {
            config_path,
            overrides: Overrides::default(),
            configure: None,
            listener,
            next_build: 0,
        }
    }

    pub fn load_config(&self, mode: Mode) -> Result<Config, Error> {
        let mut config = Config::load(self.config_path.clone())?;
        // Match relay-bin main.rs, not Config::load's empty extension defaults.
        install_standard_extensions(&mut config);
        config.file_source_config = FileSourceKind::WalkDir;
        if matches!(mode, Mode::Validate) {
            config.artifact_writer = Box::<ArtifactValidationWriter>::default();
        }
        if let Some(header) = &self.overrides.extra_header {
            config.header.push(header.clone());
        }
        if let Some(repersist) = self.overrides.repersist {
            config.repersist_operations = repersist;
        }
        if let Some(configure) = &self.configure {
            configure(&mut config);
        }
        Ok(config)
    }

    /// Graceful cancellation: skip before entry, otherwise drain fully and return
    /// the real result. stop_requested records that the caller asked during work.
    /// There is deliberately no select!/timeout around Compiler::compile().
    pub async fn run(&mut self, mode: Mode, stop: &StopToken) -> Outcome {
        self.next_build += 1;
        let build = self.next_build;
        self.listener.event(Event::Requested { build, mode });
        let reporter = Reporter {
            build,
            listener: self.listener.clone(),
        };
        let outcome = if stop.requested() {
            Outcome::CancelledBeforeStart
        } else {
            match self.load_config(mode) {
                Err(error) => {
                    reporter.error(&error);
                    Outcome::Failure
                }
                Ok(mut config) => {
                    config.status_reporter = Box::new(reporter.clone());
                    if stop.requested() {
                        Outcome::CancelledBeforeStart
                    } else {
                        match Compiler::new(Arc::new(config), Arc::new(Logger(reporter)))
                            .compile()
                            .await
                        {
                            Ok(_state) => Outcome::Success,
                            Err(Error::Cancelled) => Outcome::Superseded,
                            Err(_) => Outcome::Failure, // reporter already delivered the typed error
                        }
                    }
                }
            }
        };
        self.listener.event(Event::Finished {
            build,
            outcome,
            stop_requested: stop.requested(),
        });
        outcome
    }

    /// Host-triggered watch, using fresh full builds. It is NOT the crate's
    /// incremental Watchman loop. The host supplies invalidations and can use a
    /// bounded (capacity 1) channel to coalesce changes. EOF is also a clean stop.
    /// In-flight work always drains before shutdown; no orphan subscription task.
    pub async fn watch(&mut self, mode: Mode, mut changes: mpsc::Receiver<()>, stop: &StopToken) {
        self.run(mode, stop).await;
        loop {
            if stop.requested() {
                break;
            }
            tokio::select! {
                biased;
                _ = stop.cancelled() => break,
                change = changes.recv() => {
                    if change.is_none() { break; }
                    self.run(mode, stop).await;
                }
            }
        }
        self.listener.event(Event::Stopped);
    }
}

pub fn install_standard_extensions(config: &mut Config) {
    config.create_operation_persister = Some(Box::new(|project| {
        project
            .persist
            .as_ref()
            .map(|persist| -> Box<dyn OperationPersister + Send + Sync> {
                match persist {
                    PersistConfig::Process(value) => Box::new(ProcessPersister::new(value.clone())),
                    PersistConfig::Remote(value) => Box::new(RemotePersister::new(value.clone())),
                    PersistConfig::Local(value) => Box::new(LocalPersister::new(value.clone())),
                }
            })
    }));
    config.generate_extra_artifacts = Some(Box::new(persisted_mocks::generate_persisted_mocks));
}

/// Demo full-rebuild invalidator: no source cache, no mtime assumptions.
/// Suitable for tiny demonstrations only, not a full-AFM polling strategy.
pub async fn polling_invalidations(sender: mpsc::Sender<()>, period: Duration, stop: StopToken) {
    loop {
        tokio::select! {
            _ = stop.cancelled() => break,
            _ = tokio::time::sleep(period) => {
                if sender.is_closed() { break; }
                let _ = sender.try_send(());
            }
        }
    }
}
