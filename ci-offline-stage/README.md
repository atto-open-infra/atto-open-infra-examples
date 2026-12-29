# Verified offline compiler staging

The trusted host supplies an independently approved plan with one non-reusable attempt ID, four opaque input objects (source, dependencies, toolchain and guest root image), SHA-256 digests, exact lengths and a total byte quota. This Rust component streams each object into a new private directory, checks sizes/digests, fsyncs files and publishes READY only after all inputs verify. Reverify the entire manifest and bytes immediately before execution. Do not extract archives on the host, accept a plan from the guest, reuse a failed attempt, or treat READY as deployment authorization. Directory ownership and exclusion are trusted host prerequisites; this is not a defense against a malicious host administrator or concurrent host writers.

A release-qualified image builder must independently prove Git source/tree and dependency identities, provenance, guest image contents, and toolchain policy. This stage does not create a bootable compiler image, run Cargo or mount a guest filesystem. Blob quota is not the per-attempt filesystem quota; production must separately reserve space and enforce output limits. Crash-incomplete directories remain quarantined for trusted cleanup, not reused.

Run cargo test --locked --manifest-path ci-offline-stage/Cargo.toml. Four local tests passed. AI-assisted: ChatGPT GPT-6.2.
