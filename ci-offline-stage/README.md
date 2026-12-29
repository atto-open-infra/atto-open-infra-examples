# Verified offline compiler staging

The trusted host supplies an independently approved plan with one non-reusable attempt ID, four opaque input objects (source, dependencies, toolchain and guest root image), SHA-256 digests, exact lengths and a total byte quota. This Rust component streams each object into a new private directory, checks sizes/digests, fsyncs files and publishes READY only after all inputs verify. Reverify the entire manifest and bytes immediately before execution. Do not extract archives on the host, accept a plan from the guest, reuse a failed attempt, or treat READY as deployment authorization. Directory ownership and exclusion are trusted host prerequisites; this is not a defense against a malicious host administrator or concurrent host writers.

A release-qualified image builder must independently prove Git source/tree and dependency identities, provenance, guest image contents, and toolchain policy. This stage does not create a bootable compiler image, run Cargo or mount a guest filesystem. Blob quota is not the per-attempt filesystem quota; production must separately reserve space and enforce output limits. Crash-incomplete directories remain quarantined for trusted cleanup, not reused.

Run cargo test --locked --manifest-path ci-offline-stage/Cargo.toml. Four local tests passed. AI-assisted: ChatGPT GPT-6.2.

## Direct boot and artifact comparison

The Mini fixture uses a synthetic admission and a real SQLite claim. A pinned host-built Mini compiler runs in a network-disabled QEMU TCG guest. The guest compiles, links and executes the addition probe. A single hexadecimal frame carries up to 128 KiB of object bytes. The worker checks frame uniqueness, encoding, size and SHA-256, writes a private file and the host compares the file byte-for-byte with its separate reference. The lease is cancelled and stale completion must fail. Treat all guest outputs as untrusted. The comparison does not prove how the guest produced the bytes or establish release provenance. A filesystem quota must bound output during execution.

[Run 52628766390](https://github.com/atto-open-infra/atto-open-infra-examples/actions/runs/52628766390) verified 656 bytes at revision dff9da4b922481b4e8bec170df438198997647b7. Dedicated KVM qualification, full compiler rebuild, signed artifact collection and live App integration remain open.
