# Paired shadow CI benchmark reference

No production CI performance claim is made. The in-memory Rust model validates collector observations before computing comparative statistics. It uses no external dependencies; run `rustc --edition=2021 --test -D warnings ci-benchmark/src/lib.rs -o /tmp/ci-benchmark-test && /tmp/ci-benchmark-test`.

Freeze the study identity and planned count before execution: repository ID, immutable Git revision and tree, lock digest, pipeline, toolchain, normalized resource profile, cache policy. Collect 20 or more matched pairs in each cold and warm cohort. Alternate randomized provider order, hold workload and resources constant, clear caches between cold trials, prime only the declared cache for warm trials. Record distinct collector-derived execution identities and all terminal outcomes; do not discard failures or retry into the same slot. A new study is necessary for changed input or a retry experiment.

Measure nonoverlapping queue, provisioning, staging, execution, collecting and reporting phases with trusted monotonic measurements; use milliseconds and reconcile the total. Record provider-specific hardware and environment separately; record failure counts and missing slots. Nearest-rank p50/p95 and median per-pair hosted/Atto duration ratio are available only for complete successful cohorts. Both cohorts must qualify before an overall comparison. The included test ratios are synthetic fixtures, not observed performance.

The standalone model is not persistent, does not attest observations, does not run jobs, and cannot prove cache temperature or normalized resource equivalence. Production must use a trusted durable collector, pre-register study slots, persist evidence and execution IDs, validate provenance, audit costs and cache state, and retain failed attempts. No credentials, source, logs or artifact contents should enter the public report. The pilot remains opt-in/non-required and no deployment is authorized.

AI-assisted: ChatGPT GPT-6.2.

The [signed SQLite store](STORE.md) persists and verifies observations. Run `cargo test --locked --manifest-path ci-benchmark/Cargo.toml` to include the storage tests.
