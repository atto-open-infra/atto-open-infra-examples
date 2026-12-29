# Independent worker retirement

The reference systemd service establishes an independent cgroup lifetime, hard stop deadline, resource limits and fail-closed service identity. It is NOT installed automatically. The root-owned /usr/local/libexec/atto-ci-verified-worker executable is an explicit integration prerequisite; it must revalidate attempt ID, trusted plan, offline stage, lease epoch and approved hypervisor configuration. The dedicated account and directory layout require operator provisioning. The guest must not access host state, systemd, control sockets, GitHub credentials or signing keys. Do not use a shared worker UID as a multi-tenant security boundary.

The fixture runs a benign parent and child with TERM ignored in a transient systemd service on a disposable Linux runner. The launcher returns and systemd independently enforces the timeout; require timeout failure and empty/removed cgroup. This only qualifies the host process-tree retirement mechanism when the test runs successfully. It is not actual QEMU/KVM execution, secure image validation, test of a host reboot, quota enforcement or crash/reconciliation of a real job. The service template still requires host-specific security review and integration of worker/attempt fencing. Never publish build success based only on a unit's exit.

AI-assisted: ChatGPT GPT-6.2.
