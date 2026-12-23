use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use afm_relay_adapter_prototype::Driver;
use afm_relay_adapter_prototype::Event;
use afm_relay_adapter_prototype::Listener;
use afm_relay_adapter_prototype::Mode;
use afm_relay_adapter_prototype::Outcome;
use afm_relay_adapter_prototype::StopToken;
use common::Diagnostic;
use common::Location;
use relay_compiler::ArtifactWriter;
use relay_compiler::FileSystem;
use relay_compiler::StdFileSystem;
use relay_compiler::errors::BuildProjectError;
use relay_compiler::errors::Error;
use serde_json::Value;
use serde_json::json;

const GOOD: &str = "const q = graphql`query DemoQuery { viewer { id name } }`;";

struct Fixture(tempfile::TempDir);
impl Fixture {
    fn new() -> Self {
        let value = Self(tempfile::tempdir().unwrap());
        fs::create_dir(value.path("src")).unwrap();
        fs::create_dir(value.path("mocks")).unwrap();
        fs::write(
            value.path("schema.graphql"),
            "type Query { viewer: User } type User { id: ID! name: String }",
        )
        .unwrap();
        fs::write(value.path("src/Demo.ts"), GOOD).unwrap();
        fs::write(
            value.path("relay.config.json"),
            serde_json::to_vec_pretty(&json!({
                "sources":{"src":"demo"}, "noSourceControl":true,
                "excludes":["**/node_modules/**"],
                "projects":{"demo":{"schema":"schema.graphql","language":"typescript",
                    "persist":{"file":value.path("persisted.json"),"algorithm":"SHA256"},
                    "extraArtifactsOutput":"mocks"}}
            }))
            .unwrap(),
        )
        .unwrap();
        value
    }
    fn path(&self, path: &str) -> PathBuf {
        self.0.path().join(path)
    }
    fn driver(&self) -> (Driver, Arc<Records>) {
        let records = Arc::new(Records::default());
        (
            Driver::new(self.path("relay.config.json"), records.clone()),
            records,
        )
    }
    fn artifact(&self) -> String {
        fs::read_to_string(self.path("src/__generated__/DemoQuery.graphql.ts")).unwrap()
    }
    fn persist(&self, value: Value) {
        let path = self.path("relay.config.json");
        let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        config["projects"]["demo"]["persist"] = value;
        fs::write(path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    }
}

struct Records {
    events: Mutex<Vec<Event>>,
    typed_errors: AtomicUsize,
    diagnostics: AtomicUsize,
    finished: tokio::sync::watch::Sender<u64>,
}
impl Default for Records {
    fn default() -> Self {
        Self {
            events: Mutex::new(vec![]),
            typed_errors: AtomicUsize::new(0),
            diagnostics: AtomicUsize::new(0),
            finished: tokio::sync::watch::channel(0).0,
        }
    }
}
impl Listener for Records {
    fn event(&self, event: Event) {
        let finished = if let Event::Finished { build, .. } = &event {
            Some(*build)
        } else {
            None
        };
        self.events.lock().unwrap().push(event);
        if let Some(build) = finished {
            self.finished.send_replace(build);
        }
    }
    fn compiler_error(&self, _: u64, error: &Error) {
        self.typed_errors.fetch_add(1, Ordering::SeqCst);
        // Match actual Rust types, never a formatted log line.
        let diagnostics: Vec<&Diagnostic> = match error {
            Error::DiagnosticsError { errors } => errors.iter().collect(),
            Error::BuildProjectsErrors { errors } => errors
                .iter()
                .flat_map(|error| match error {
                    BuildProjectError::ValidationErrors { errors, .. } => {
                        errors.iter().collect::<Vec<_>>()
                    }
                    _ => vec![],
                })
                .collect(),
            _ => vec![],
        };
        for diagnostic in diagnostics {
            assert!(!diagnostic.message().to_string().is_empty());
            let _location = diagnostic.location();
            let _severity = diagnostic.severity();
            self.diagnostics.fetch_add(1, Ordering::SeqCst);
        }
    }
}
impl Records {
    fn outcomes(&self) -> Vec<Outcome> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| {
                if let Event::Finished { outcome, .. } = e {
                    Some(*outcome)
                } else {
                    None
                }
            })
            .collect()
    }
    async fn wait(&self, expected: u64) {
        let mut receiver = self.finished.subscribe();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            receiver.wait_for(|n| *n >= expected),
        )
        .await
        .unwrap()
        .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loads_config_overrides_persists_extra_artifacts_and_repeats() {
    let fixture = Fixture::new();
    let (mut driver, records) = fixture.driver();
    driver.overrides.extra_header = Some("adapter integration override".into());
    driver.overrides.repersist = Some(true);
    let stop = StopToken::default();
    assert_eq!(driver.run(Mode::Compile, &stop).await, Outcome::Success);
    assert!(fixture.artifact().contains("adapter integration override"));
    let persisted: Value =
        serde_json::from_slice(&fs::read(fixture.path("persisted.json")).unwrap()).unwrap();
    assert_eq!(persisted.as_object().unwrap().len(), 1);
    let mock: Value =
        serde_json::from_slice(&fs::read(fixture.path("mocks/DemoQuery.json")).unwrap()).unwrap();
    let id = mock["id"].as_str().unwrap();
    assert!(fixture.artifact().contains(id));
    assert_eq!(persisted[id], mock["operation"]);
    let before = fixture.artifact();
    assert_eq!(driver.run(Mode::Validate, &stop).await, Outcome::Success);
    assert_eq!(driver.run(Mode::Compile, &stop).await, Outcome::Success);
    assert_eq!(fixture.artifact(), before);
    assert_eq!(records.outcomes(), vec![Outcome::Success; 3]);
    assert!(records.events.lock().unwrap().iter().any(|e| matches!(
        e,
        Event::Perf {
            field: "persist_operations_time",
            ..
        }
    )));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_diagnostics_and_failure_then_recovery() {
    let fixture = Fixture::new();
    let (mut driver, records) = fixture.driver();
    fs::write(
        fixture.path("src/Demo.ts"),
        "const q = graphql`query DemoQuery { missingField }`;",
    )
    .unwrap();
    assert_eq!(
        driver.run(Mode::Compile, &StopToken::default()).await,
        Outcome::Failure
    );
    assert!(records.diagnostics.load(Ordering::SeqCst) > 0);
    assert_eq!(records.typed_errors.load(Ordering::SeqCst), 1);
    assert!(!fixture.path("mocks/DemoQuery.json").exists());
    fs::write(fixture.path("src/Demo.ts"), GOOD).unwrap();
    assert_eq!(
        driver.run(Mode::Compile, &StopToken::default()).await,
        Outcome::Success
    );
    assert_eq!(records.outcomes(), vec![Outcome::Failure, Outcome::Success]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_validation_does_not_poison_next_build() {
    let fixture = Fixture::new();
    let (mut driver, records) = fixture.driver();
    let stop = StopToken::default();
    assert_eq!(driver.run(Mode::Validate, &stop).await, Outcome::Failure);
    assert!(
        !fixture
            .path("src/__generated__/DemoQuery.graphql.ts")
            .exists()
    );
    // The validation writer does NOT make persistence read-only.
    assert!(fixture.path("persisted.json").exists());
    assert_eq!(driver.run(Mode::Compile, &stop).await, Outcome::Success);
    assert_eq!(driver.run(Mode::Validate, &stop).await, Outcome::Success);
    assert_eq!(
        records.outcomes(),
        vec![Outcome::Failure, Outcome::Success, Outcome::Success]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_before_entry_does_no_work() {
    let fixture = Fixture::new();
    let (mut driver, records) = fixture.driver();
    // Even config loading must be skipped when cancelled before entry.
    driver.config_path = fixture.path("does-not-exist.json");
    let stop = StopToken::default();
    stop.request();
    assert_eq!(
        driver.run(Mode::Compile, &stop).await,
        Outcome::CancelledBeforeStart
    );
    assert_eq!(records.typed_errors.load(Ordering::SeqCst), 0);
    assert!(
        !records
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, Event::Started { .. }))
    );
    assert!(!fixture.path("persisted.json").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_during_build_drains_commits_and_prevents_next_build() {
    let fixture = Fixture::new();
    let (mut driver, records) = fixture.driver();
    let stop = StopToken::default();
    let request = stop.clone();
    driver.configure = Some(Arc::new(move |config| {
        let request = request.clone();
        config.initialize_resources = Some(Box::new(move || request.request()));
    }));
    assert_eq!(driver.run(Mode::Compile, &stop).await, Outcome::Success);
    assert!(fixture.path("mocks/DemoQuery.json").exists());
    assert!(records.events.lock().unwrap().iter().any(|e| matches!(
        e,
        Event::Finished {
            build: 1,
            outcome: Outcome::Success,
            stop_requested: true
        }
    )));
    assert_eq!(
        driver.run(Mode::Compile, &stop).await,
        Outcome::CancelledBeforeStart
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configuration_failure_has_one_terminal_event() {
    let fixture = Fixture::new();
    let (mut driver, records) = fixture.driver();
    fs::write(fixture.path("relay.config.json"), "{broken").unwrap();
    assert_eq!(
        driver.run(Mode::Compile, &StopToken::default()).await,
        Outcome::Failure
    );
    assert_eq!(records.typed_errors.load(Ordering::SeqCst), 1);
    assert_eq!(records.outcomes(), vec![Outcome::Failure]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_watch_recovers_from_errors_and_shutdown_is_awaitable() {
    let fixture = Fixture::new();
    let (mut driver, records) = fixture.driver();
    let stop = StopToken::default();
    let worker_stop = stop.clone();
    let (send, receive) = tokio::sync::mpsc::channel(1);
    // The external-source fallback makes compile's future !Send. Drive it on its
    // owning thread, as a dedicated host worker would; do not tokio::spawn it.
    let worker = driver.watch(Mode::Compile, receive, &worker_stop);
    let control = async {
        records.wait(1).await;
        fs::write(
            fixture.path("src/Demo.ts"),
            "const q = graphql`query DemoQuery { missingField }`;",
        )
        .unwrap();
        send.send(()).await.unwrap();
        records.wait(2).await;
        fs::write(fixture.path("src/Demo.ts"), GOOD).unwrap();
        send.send(()).await.unwrap();
        records.wait(3).await;
        stop.request();
    };
    tokio::join!(worker, control);
    assert_eq!(
        records.outcomes(),
        vec![Outcome::Success, Outcome::Failure, Outcome::Success]
    );
    assert!(matches!(
        records.events.lock().unwrap().last(),
        Some(Event::Stopped)
    ));
}

#[derive(Debug)]
struct OverlayFs {
    inner: StdFileSystem,
    reads: Arc<AtomicUsize>,
}
impl FileSystem for OverlayFs {
    fn name(&self) -> &'static str {
        "test-overlay"
    }
    fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        if path == Path::new("src/Demo.ts") {
            return Ok(b"const q = graphql`query DemoQuery { nonexistentInOverlay }`;".to_vec());
        }
        self.inner.read(path)
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn injected_filesystem_controls_input_content() {
    let fixture = Fixture::new();
    let (mut driver, records) = fixture.driver();
    let reads = Arc::new(AtomicUsize::new(0));
    let count = reads.clone();
    driver.configure = Some(Arc::new(move |config| {
        config.file_system = Arc::new(OverlayFs {
            inner: StdFileSystem::new(config.root_dir.clone()),
            reads: count.clone(),
        });
    }));
    assert_eq!(
        driver.run(Mode::Compile, &StopToken::default()).await,
        Outcome::Failure
    );
    assert!(reads.load(Ordering::SeqCst) > 0);
    assert!(records.diagnostics.load(Ordering::SeqCst) > 0);
    assert_eq!(
        fs::read_to_string(fixture.path("src/Demo.ts")).unwrap(),
        GOOD
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn injected_validation_and_transform_both_run() {
    let fixture = Fixture::new();
    let (mut driver, records) = fixture.driver();
    driver.configure = Some(Arc::new(|config| {
        config.additional_validations = Some(Box::new(|_, _| {
            Err(vec![Diagnostic::error(
                "host validation rejected input".to_owned(),
                Location::generated(),
            )])
        }));
    }));
    assert_eq!(
        driver.run(Mode::Compile, &StopToken::default()).await,
        Outcome::Failure
    );
    driver.configure = Some(Arc::new(|config| {
        use relay_transforms::CustomTransform;
        use relay_transforms::CustomTransforms;
        use relay_transforms::CustomTransformsConfig;
        config.custom_transforms = Some(CustomTransformsConfig {
            common_transforms: Some(CustomTransforms {
                apply_before: vec![CustomTransform {
                    name: "host_transform",
                    transform: |_, _, _| {
                        Err(vec![Diagnostic::error(
                            "host transform rejected input".to_owned(),
                            Location::generated(),
                        )])
                    },
                }],
                apply_after: vec![],
            }),
            reader_transforms: None,
            operation_transforms: None,
            normalization_transforms: None,
            operation_text_transforms: None,
            typegen_transforms: None,
        });
    }));
    assert_eq!(
        driver.run(Mode::Compile, &StopToken::default()).await,
        Outcome::Failure
    );
    let events = serde_json::to_string(&*records.events.lock().unwrap()).unwrap();
    assert!(events.contains("host validation rejected input"));
    assert!(events.contains("host transform rejected input"));
}

struct TrackingWriter {
    inner: Box<dyn ArtifactWriter + Send + Sync>,
    writes: Arc<AtomicUsize>,
    finalized: Arc<AtomicUsize>,
}
impl ArtifactWriter for TrackingWriter {
    fn should_write(
        &self,
        path: &Path,
        content: &[u8],
        hash: Option<String>,
    ) -> Result<bool, BuildProjectError> {
        self.inner.should_write(path, content, hash)
    }
    fn write(&self, path: PathBuf, content: Vec<u8>) -> Result<(), BuildProjectError> {
        self.inner.write(path, content)?;
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn remove(&self, path: PathBuf) -> Result<(), BuildProjectError> {
        self.inner.remove(path)
    }
    fn finalize(&self) -> Result<(), Error> {
        self.inner.finalize()?;
        self.finalized.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn custom_writer_and_post_write_hook_order_and_failure() {
    let fixture = Fixture::new();
    let (mut driver, records) = fixture.driver();
    let writes = Arc::new(AtomicUsize::new(0));
    let finalized = Arc::new(AtomicUsize::new(0));
    let count = writes.clone();
    let done = finalized.clone();
    driver.configure = Some(Arc::new(move |config| {
        let inner = std::mem::replace(
            &mut config.artifact_writer,
            Box::new(relay_compiler::NoopArtifactWriter),
        );
        config.artifact_writer = Box::new(TrackingWriter {
            inner,
            writes: count.clone(),
            finalized: done.clone(),
        });
        let count = count.clone();
        let done = done.clone();
        config.post_artifacts_write = Some(Box::new(move |_| {
            assert!(count.load(Ordering::SeqCst) >= 2);
            assert_eq!(done.load(Ordering::SeqCst), 1);
            Err(std::io::Error::other("host post-write failed").into())
        }));
    }));
    assert_eq!(
        driver.run(Mode::Compile, &StopToken::default()).await,
        Outcome::Failure
    );
    assert!(fixture.path("mocks/DemoQuery.json").exists()); // not transactional rollback
    assert!(
        records
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, Event::Failed { kind, .. } if kind == "PostArtifactsError"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standard_process_persister_finalizes_and_generates_mocks() {
    let fixture = Fixture::new();
    fs::write(fixture.path("persister.py"), r#"import json, sys
with open(sys.argv[1], 'a') as log:
    for line in sys.stdin:
        request = json.loads(line)
        log.write(line); log.flush()
        response = {'type':'persisted','id':'process-persisted-id'} if request['type'] == 'persist' else {'type':'finalized'}
        print(json.dumps(response), flush=True)
"#).unwrap();
    fixture.persist(json!({"command":"/usr/bin/env","args":["python3",fixture.path("persister.py"),fixture.path("requests.jsonl")],"includeSchemaText":true}));
    let (mut driver, _) = fixture.driver();
    assert_eq!(
        driver.run(Mode::Compile, &StopToken::default()).await,
        Outcome::Success
    );
    let requests: Vec<Value> = fs::read_to_string(fixture.path("requests.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["type"], "persist");
    assert!(
        requests[0]["schemaText"]
            .as_str()
            .unwrap()
            .contains("type Query")
    );
    assert_eq!(requests[1]["type"], "finalize");
    assert!(fixture.artifact().contains("process-persisted-id"));
    assert!(
        fs::read_to_string(fixture.path("mocks/DemoQuery.json"))
            .unwrap()
            .contains("process-persisted-id")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_persistence_failure_is_typed_and_does_not_write_artifacts() {
    let fixture = Fixture::new();
    fixture.persist(json!({"command":"/nonexistent/afm-prototype-persister"}));
    let (mut driver, records) = fixture.driver();
    assert_eq!(
        driver.run(Mode::Compile, &StopToken::default()).await,
        Outcome::Failure
    );
    assert!(
        !fixture
            .path("src/__generated__/DemoQuery.graphql.ts")
            .exists()
    );
    assert!(
        records
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, Event::Failed { kind, .. } if kind == "BuildProjectsErrors"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fresh_builds_observe_add_delete_and_schema_changes() {
    let fixture = Fixture::new();
    let (mut driver, _) = fixture.driver();
    let stop = StopToken::default();
    assert_eq!(driver.run(Mode::Compile, &stop).await, Outcome::Success);
    fs::write(
        fixture.path("src/Other.ts"),
        "const q = graphql`query OtherQuery { viewer { id } }`;",
    )
    .unwrap();
    assert_eq!(driver.run(Mode::Compile, &stop).await, Outcome::Success);
    assert!(fixture.path("mocks/OtherQuery.json").exists());
    fs::remove_file(fixture.path("src/Other.ts")).unwrap();
    assert_eq!(driver.run(Mode::Compile, &stop).await, Outcome::Success);
    assert!(!fixture.path("mocks/OtherQuery.json").exists());
    assert!(
        !fixture
            .path("src/__generated__/OtherQuery.graphql.ts")
            .exists()
    );
    fs::write(
        fixture.path("schema.graphql"),
        "type Query { viewer: User } type User { id: ID! }",
    )
    .unwrap();
    assert_eq!(driver.run(Mode::Compile, &stop).await, Outcome::Failure);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standard_remote_persister_uses_config_and_returns_real_id() {
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;
    let fixture = Fixture::new();
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = server.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let (mut socket, _) = server.accept().await.unwrap();
        let mut bytes = vec![];
        let header_end = loop {
            bytes.push(socket.read_u8().await.unwrap());
            assert!(bytes.len() < 16384);
            if bytes.ends_with(b"\r\n\r\n") {
                break bytes.len();
            }
        };
        let headers = String::from_utf8_lossy(&bytes).to_lowercase();
        let length: usize = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(length < 65536);
        bytes.resize(header_end + length, 0);
        socket.read_exact(&mut bytes[header_end..]).await.unwrap();
        let body = r#"{"id":"remote-persisted-id"}"#;
        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        String::from_utf8(bytes).unwrap()
    });
    fixture.persist(json!({"url":format!("http://{address}/persist"),"headers":{"x-adapter-test":"typed-config"},"params":{"teamName":"fixture"},"concurrency":1}));
    let (mut driver, _) = fixture.driver();
    assert_eq!(
        driver.run(Mode::Compile, &StopToken::default()).await,
        Outcome::Success
    );
    let request = task.await.unwrap();
    assert!(request.contains("x-adapter-test: typed-config"));
    assert!(request.contains("teamName=fixture"));
    assert!(request.contains("text=query"));
    assert!(fixture.artifact().contains("remote-persisted-id"));
    assert!(
        fs::read_to_string(fixture.path("mocks/DemoQuery.json"))
            .unwrap()
            .contains("remote-persisted-id")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_incremental_api_cancels_for_scm_and_recovers() {
    use relay_compiler::File;
    use relay_compiler::FileSourceResult;
    use relay_compiler::WalkDirFileSourceResult;
    use relay_compiler::compiler::Compiler;
    let fixture = Fixture::new();
    let (driver, _) = fixture.driver();
    let config = Arc::new(driver.load_config(Mode::Compile).unwrap());
    let compiler = Compiler::new(config, Arc::new(common::NoopPerfLogger));
    let mut state = compiler.compile().await.unwrap();
    let before = fixture.artifact();
    fs::write(
        fixture.path("src/Demo.ts"),
        "const q = graphql`query DemoQuery { viewer { id } }`;",
    )
    .unwrap();
    let changes = || {
        FileSourceResult::WalkDir(WalkDirFileSourceResult {
            resolved_root: fixture.0.path().to_path_buf(),
            files: vec![File {
                name: PathBuf::from("src/Demo.ts"),
                exists: true,
            }],
        })
    };
    state
        .pending_file_source_changes
        .write()
        .unwrap()
        .push(changes());
    state.source_control_update_status.mark_as_started();
    assert!(matches!(
        compiler.build_with_changed_files(&mut state).await,
        Err(Error::Cancelled)
    ));
    assert_eq!(fixture.artifact(), before);
    state.source_control_update_status.set_to_default();
    state
        .pending_file_source_changes
        .write()
        .unwrap()
        .push(changes());
    compiler.build_with_changed_files(&mut state).await.unwrap();
    assert_ne!(fixture.artifact(), before);
}

/// Characterization of an upstream limit, not a promise of adapter cleanup.
/// AFM supplies explicit exclusions; generic hosts must not assume defaults
/// discover implicit generated directories in a fresh WalkDir build.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_exclusions_hide_implicit_stale_artifacts() {
    let fixture = Fixture::new();
    let path = fixture.path("relay.config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config.as_object_mut().unwrap().remove("excludes");
    fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
    let (mut driver, _) = fixture.driver();
    let stop = StopToken::default();
    fs::write(
        fixture.path("src/Other.ts"),
        "const q = graphql`query OtherQuery { viewer { id } }`;",
    )
    .unwrap();
    assert_eq!(driver.run(Mode::Compile, &stop).await, Outcome::Success);
    fs::remove_file(fixture.path("src/Other.ts")).unwrap();
    assert_eq!(driver.run(Mode::Compile, &stop).await, Outcome::Success);
    assert!(
        fixture
            .path("src/__generated__/OtherQuery.graphql.ts")
            .exists()
    );
    assert!(!fixture.path("mocks/OtherQuery.json").exists());
}
