Adapter capability map and proposed migration
============================================

Direct use of the crate is valuable because it provides typed configuration and extension hooks inside the compiler lifecycle. The first deployment should keep an executable boundary while moving reusable configuration and event adaptation into a library. Removing a process alone is not the reason to adopt this design.

The experiment is based on `main-atl` at `91e4d063c398fa44df9a36b23e3ab4d68c40a683`. Its entire `compiler/` tree matches the AFM x22 pin `c6e80d612d51a40d3be496ce1fa2ab0ab2a004b7`. Candidate `08dd0767dd0c098fb81a830443d030bc002ef899` additionally exposes Manifest sources and has other compiler changes; upgrading to that candidate is a separate decision. `main-atl` is no longer the older pre-x22 branch described in the first investigation notes.

**Existing capabilities and limits**

| Surface | Available today | What needs an adapter or crate change |
|---|---|---|
| [Config](../../crates/relay-compiler/src/config.rs) | Load/search existing JSON or JS config, then mutate typed fields and per-project options before wrapping in Arc. Closures can capture host state. | No stable public builder/override-validation API. Revalidate path/root changes. `from_string_for_test` skips validation and is not a production loader. |
| [JS loading](../../crates/js-config-loader/src/loader.rs) | Existing JS/CJS/MJS config remains usable. | Still invokes Node synchronously with inherited environment, with panic paths for launch/malformed output. Add evaluated-config input and dependency tracking if a host needs cached config; never mutate process CWD/environment concurrently. |
| [Compiler](../../crates/relay-compiler/src/compiler.rs) | `new`, one-shot `compile`, native `watch`; logger is generic. `compile` returns CompilerState. | Retaining Compiler alone does not cache source state. The compile future is non-Send: External fallback borrows an Error across await, while PersistError contains a Send-only boxed error. Use an owning executor or fix these bounds. |
| Incremental state | Public `build_with_changed_files`, pending changes and typed FileSourceResult. | Explicitly documented “Exposed for testing.” Needs a supported session/snapshot/delta contract before production hosts depend on mutable internals. |
| [FileSystem](../../crates/relay-compiler/src/file_system.rs) | Inject root-relative content reads for sources/schemas through a Send + Sync backend. | No listing, metadata, hash or watch methods. Config path validation, discovery, persistence and artifact access still use the real filesystem. This is not a complete virtual filesystem. |
| [Source providers](../../crates/relay-compiler/src/file_source.rs) | Closed Watchman/WalkDir/External/Test enum and typed results. Candidate-only Manifest supports externally extracted inputs. | No arbitrary source-provider trait. Add snapshot identity, ordered deltas, deletion/reset/overflow events and lifecycle ownership. The test provider is not a supported production interface. |
| [SourceReader](../../crates/relay-compiler/src/file_source/extract_graphql.rs) | Custom diagnostic source rendering through public helpers. | Separate from input FileSystem. Render diagnostics from the same immutable snapshot, accounting for embedded GraphQL source locations. |
| [ArtifactWriter](../../crates/relay-compiler/src/build_project/artifact_writer.rs) | Replace/decorate should_write/write/remove/finalize/reset and content_matches_last_write; validation and Unix deferred implementations exist. | Concurrent calls require a thread-safe writer. No transaction/rollback contract. Validation writer retains prior differences; use a fresh one. Default exclusions can hide implicit stale artifacts from fresh WalkDir discovery. |
| [Persisters](../../crates/relay-compiler/src/config.rs) | Async per-project factory; persist, previous-ID reuse, finalize. Standard Local, Remote and Process implementations. | Config loading leaves the factory unset. Restore the same wiring as relay-bin. Validation still executes persistence. Define deadlines and cancellation/reaping semantics before promising bounded shutdown. |
| [Extra artifacts](../../crates/persisted-mocks/src/lib.rs) | Persisted-mock generator composes the standard extra generator and uses IDs assigned by persistence. | Also not installed by Config loading. Preserve the composed hook and output ordering when adding host behavior. |
| [Additional validations](../../crates/relay-compiler/src/build_project/validate.rs) | Synchronous typed Program/ProjectConfig closure returning DiagnosticsResult. | Already sufficient for ordinary host rules; external async validation needs a distinct contract. |
| [Custom transforms](../../crates/relay-transforms/src/apply_custom_transforms.rs) | Named before/after transforms at common, reader, operation, normalization, operation-text and typegen phases. | Function pointers, not arbitrary capturing closures. Add explicit context if required. IR/phase ordering is release-coupled. |
| Resource/post-write hooks | Synchronous initialize_resources before discovery; post_artifacts_write after writer finalize. | Not async, despite a resource-hook comment. Post hook has no changed-artifact list and may fail after output is committed. |
| [StatusReporter](../../crates/relay-compiler/src/status_reporter.rs) | Typed start, successful diagnostics and borrowed Error callbacks. | Adapter adds IDs and terminal outcomes, including config-load failures. Error serialization skips some fields, so preserve direct typed access and define a versioned transport DTO. Diagnostic is not Clone; copy an explicit owned snapshot for transport. |
| [PerfLogger](../../crates/common/src/perf_logger.rs) | Typed numeric/boolean/string fields and timers without parsing terminal text. | Phase/field names are string conventions rather than a stable schema. Timings overlap. Bound queues, count drops and redact/allowlist telemetry. Callbacks must not panic. |
| Native watch/cancellation | Incremental Watchman builds, SCM supersession, resets and daemon-specific restart behavior. | No general shutdown token/handle. WalkDir, External and Manifest subscriptions panic as unsupported. Dropping watch/compile futures does not join every internal task; stdin handling can also own a thread. |

**Adapter placement**

| Location | Value | Tradeoff |
|---|---|---|
| Only in the metrics wrapper | Small initial call-path change, existing CLI policy and executable isolation. | Hard to reuse; fork wiring, telemetry and environment policy become coupled. |
| Reusable library, initially called by wrapper | One implementation of CLI-equivalent defaults, overrides, events and tests; multiple frontends can share it. | Requires a narrow API and an explicit release owner. Recommended. Keep compiler-dependent wiring near the fork and consumer telemetry/auth/signal policy in the wrapper. |
| Link into a long-lived host immediately | Potential future sharing of input snapshots, diagnostics and artifact notifications. | Wider crash boundary, thread-pool contention, retained memory and unresolved shutdown. Defer until those contracts are tested. Structured IPC can provide most event-integration benefits first. |

The host must own Tokio. CPU-heavy compilation should not monopolize an interactive runtime, and a dedicated worker/local executor may be needed because the future is non-Send. Tokio plus Rayon needs an explicit thread budget; a library must not reinitialize a global pool. Serialize compilation for a given output root. Measure long-running memory retention, including interners and caches, rather than assuming dropping Config frees everything.

Rust thread isolation is not process isolation. A host built with `panic = "abort"` cannot recover with catch_unwind; OOM/native faults can also terminate it. With unwinding, partial outputs, poisoned state and child-task failures still need handling. The reusable adapter should make sessions disposable and keep a process fallback.

This crate is version `0.0.0` and depends on many internal path crates. There is no stable SemVer or dynamic-library ABI promise. Pin source/toolchain/lockfile and couple compiler, wrapper, artifact format and saved-state/cache format releases. The candidate experiment resolves 272 packages including dev dependencies, 33 local packages including the adapter; this is not a lightweight standalone dependency. Existing host dependencies may share some cost, but feature unification and release-link effects need separate measurement.

**Caching requirements**

The prototype has no source cache. A production source provider must establish an immutable snapshot, complete file inventory and gap-free ordered changes. Git HEAD alone omits dirty/untracked inputs; mtime/size alone misses content changes. Extraction keys need content identity plus extractor/compiler revision and options, including full-source hooks and source offsets.

Manifest pre-extracted features are trusted: an empty features array bypasses reading and means “no features,” while missing features fall back to extraction. A stale record can silently hide edits. The format does not validate source content hashes. Baseline/artifact-map mode also trusts the baseline tree and outputs. The CLI can consume this format too, so potential cache benefits are not exclusive to embedding.

Invalidate/rebuild on stream gaps/overflow, fresh watcher instances, SCM transitions, root changes, source create/update/delete/rename, schemas/extensions, config and transitive JS imports, relevant environment/options, and externally changed/deleted artifacts. Bind saved state and artifact maps to the exact input/config/compiler snapshot. Config dependency tracking must be complete, or config must be reevaluated conservatively. Test identical-mtime edits, untracked files, branch switches, missed events and compiler self-writes before shipping caching.

**Migration gates**

1. Establish fixture and real-project CLI parity at the production pin: outputs, persistence, modes, diagnostics and repeated failures/recovery. This experiment provides the small-fixture starting point.
2. Extract a reusable adapter contract: typed overrides, CLI-default hook wiring, IDs, versioned events and explicit validation/commit semantics. Keep the existing executable fallback.
3. Opt the metrics wrapper into supported one-shot/validate paths. Preserve config/auth environment, argument handling, output modes, exit/signal semantics, watcher registration and telemetry draining. Extract shared CLI option resolution rather than maintaining a drifting parser.
4. Add a supported native session shutdown API: cancellation token, drain/cancel-pending policy, stdin opt-out, child-task tracking/joins, persistence deadlines and defined commit-phase behavior. Test idle/busy shutdown, subscription errors, stalled persistence and repeated start/stop without surviving work.
5. Add source snapshot/change-stream injection and supported incremental driving. Treat cache correctness as its own change with explicit invalidation tests.
6. Let a long-lived host consume structured events across the executable boundary first. Link directly only after runtime, panic, memory and release coupling are accepted and tested.
7. Roll out one-shot and native watch separately. Every optimization needs its own equivalent randomized before/after workload and correctness checks; keep cold/warm preparation, wall time, CPU and RSS separate. No startup or full-build speedup is claimed by this draft.
