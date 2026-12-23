Direct-crate Relay adapter experiment
====================================

This standalone experiment imports the real `relay-compiler` crate from this checkout. It demonstrates how a host can use typed configuration, diagnostics and extension hooks without parsing compiler stderr. It does not change `relay-bin` or any production call site.

The recommended first consumer is the existing metrics wrapper, with reusable adapter logic isolated behind a small API. A longer-lived host can consume structured events across that executable boundary before deciding whether to link the compiler directly. See [DESIGN.md](DESIGN.md) for the capability map, API gaps and migration plan.

**Benefits demonstrated**

- Load the existing configuration and apply typed Rust overrides without adding CLI flags for every host option.
- Receive the real `Error`/`Diagnostic` types and structured lifecycle/performance events; diagnostics are no longer inferred from terminal text.
- Inject file content, artifact writers, validation/transform hooks and post-write behavior while preserving standard local/remote/process persistence and extra artifacts.
- Make request IDs, outcomes, repeated-build behavior and graceful stop policy explicit and testable.

**Build and test**

From the repository root, using the tested Rust 1.100.0 toolchain:

```sh
cargo +1.100.0 test --manifest-path compiler/experiments/afm-relay-adapter/Cargo.toml \
  --locked -j 1 -- --test-threads=1
cargo +1.100.0 clippy --manifest-path compiler/experiments/afm-relay-adapter/Cargo.toml \
  --locked -j 1 --all-targets --no-deps -- -D warnings
cargo +nightly-2026-08-15 fmt --manifest-path compiler/experiments/afm-relay-adapter/Cargo.toml --check
```

Formatting uses nightly to honor the repository's unstable rustfmt settings; compilation and tests use Rust 1.100.0.

The package has its own workspace/lockfile so it does not add a production workspace member or change compiler feature resolution. It uses sibling crate paths; there are no machine-specific source paths, clones or bootstrap scripts. Cargo's normal cache can be shared, and `CARGO_TARGET_DIR` can select an existing task-owned target. The test suite requires Python 3 for the process-persister fixture and loopback networking for the HTTP-persister fixture. No live persistence service or credentials are needed.

Run the demo against a small fixture:

```sh
cargo +1.100.0 run --manifest-path compiler/experiments/afm-relay-adapter/Cargo.toml \
  --locked -- /absolute/path/relay.config.json --inspect --extra-header 'host override'
cargo +1.100.0 run --manifest-path compiler/experiments/afm-relay-adapter/Cargo.toml \
  --locked -- /absolute/path/relay.config.json --validate
```

The example emits JSONL serialized from typed callbacks. `--watch` is a tiny-fixture demo which requests a full rebuild every two seconds; it is not an efficient monorepo watcher. Programmatic hosts supply a bounded invalidation channel to `Driver::watch`. The library creates no Tokio runtime; the example binary owns it. Ctrl-C requests a graceful stop; SIGTERM is not specially handled by the demo.

The `parity.py` script compares all generated artifact, persistence-map and mock bytes across eight stages. Supply a CLI binary built from matching compiler sources, or its DotSlash manifest:

```sh
python3 compiler/experiments/afm-relay-adapter/parity.py \
  --adapter /absolute/path/afm-relay-adapter-prototype \
  --cli /absolute/path/relay \
  --output /tmp/relay-adapter-parity.json
```

Use `--cli-manifest /absolute/path/relay-compiler-x22` instead of `--cli` for DotSlash. Callers must verify source equivalence; the script cannot infer the source revision of an arbitrary executable. The CLI receives a header in JSON configuration and the adapter receives the same header as a programmatic override. It checks initial generation, no-op regeneration, validation, source addition, source deletion, invalid input, recovery and recovered validation.

**Cancellation and correctness limits**

Stop requests observed before entry produce `CancelledBeforeStart` without loading config. Requests during a build wait for `compile()` to return, preserve its real outcome and set `stop_requested=true`; later work is skipped. There is no abort/timeout around the compiler future, no transactional rollback and no hard bound for a hung hook or persister. Native SCM cancellation is reported separately as `Superseded`.

`Compiler::watch()` is not used: it currently lacks a public general shutdown contract and owns internal subscription tasks. The host-triggered loop here runs fresh full builds and owns no native subscription. `compile()` currently returns a non-Send future, so it must run on its owning thread/local executor rather than directly through `tokio::spawn`.

Each request gets a fresh Config and writer. This avoids retained failures in `ArtifactValidationWriter`. Validation can still execute persistence; it is not fully side-effect-free. A post-write failure can occur after files are committed. The source cache is intentionally absent; fresh discovery is not an atomic snapshot if inputs change during a build.

The 16 integration tests cover all three standard persisters and persisted mocks, typed failures/diagnostics, injected filesystem/writer/validation/transform hooks, post-write ordering, stop policy, repeated-build recovery, watch shutdown and native incremental SCM cancellation. One test characterizes an existing default-exclusion limitation: fresh WalkDir discovery can miss stale implicit `__generated__` files. The correctness fixture supplies explicit exclusions that permit artifact discovery; the adapter never silently changes exclusions.

This is a draft integration experiment, not a compatible replacement CLI, a production AP integration or a performance optimization. [Evidence and measurement scope](evidence/README.md) explain the checks and the separate historical process-boundary experiment.
