Validation and performance scope
===============================

The original standalone adapter passed 16 integration tests against both AFM's pinned `c6e80d612d51a40d3be496ce1fa2ab0ab2a004b7` compiler and candidate `08dd0767dd0c098fb81a830443d030bc002ef899`. Eight stages against the shipped pinned CLI produced byte-identical generated artifacts, persistence maps and mock JSON, with matching success/failure exits. The draft PR reruns these checks using the sibling crates in its own worktree; the PR description records those results.

The small fixtures cover local, process and loopback HTTP persistence without live services or credentials. The example's stdout is serialized from real typed callbacks; no stderr parsing is used by the adapter. One characterization test deliberately records the existing default-exclusion/stale-artifact limitation rather than silently changing discovery semantics.

The two JSON files are **historical controlled measurements**, not a performance benchmark of this PR. Machine-specific paths have been removed; samples and summaries are otherwise retained. Both paths in each pair ran the same executable and real compiler, configuration, validation writer and standard hooks. A synchronous parent either entered the compiler or launched one identical child before any runtime was created; both modes created exactly one compiler runtime. Pair order was randomized.

| Workload | Paired samples | Direct median | Extra-process median | Median paired wall delta, bootstrap 95% interval |
|---|---:|---:|---:|---:|
| Warm small validation fixture | 200 after 10 warmups | 7.885 ms | 11.937 ms | 3.961 ms [3.874, 4.063] |
| Full monorepo validation | 6 after 1 warmup | 22.900 s | 23.839 s | 524 ms [-2572, +3415] |

All measured executions succeeded. Bootstrap intervals use 5,000 resampled paired medians with seed 23. Differences of marginal medians are not paired medians. Full-workload wall-minus-internal-work delta was also noisy: 10.295 ms [-4.134, +13.421]. These measurements do not establish a reliable full-build improvement.

The older 8–9 ms figure measured aggregate wrapper overhead, not isolated import/subprocess savings. It must not be used as evidence for crate-import savings. Typed integration is the adoption case for this draft. If a later PR claims an optimization, measure that PR independently under equivalent compiler revision, outputs, persistence, flags, thread settings and config environment; include cold/warm cost and memory.
