# Durable signed benchmark collection

Use the trusted collector to sign observations on the exact pinned plan and study ID with an independently provisioned Ed25519 signing key. A guest must never have that key. Open the store using the expected study plan and collector verification key, in an operator-provisioned exclusive mode-0700 directory. SQLite WAL with synchronous FULL commits one immutable observation per pair/backend/cohort and checks globally unique execution identity. On reporting, reverify all signatures and validate indexes and slots; incomplete samples cannot yield a comparative qualification.

This is a native Rust reference, not a network service. A trusted collector is still responsible for obtaining real observations, monotonic phase measurements and cache-state evidence. Key generation, custody, rotation, durable backups, anti-rollback of complete database snapshots, quota, operator authorization, and live App/host integration remain deployment gates. The key is not stored in SQLite. The directory must be private, trusted and exclusive; host administrators are outside the reference threat model. No production speedup is asserted.

Tests cover persistent completion and duplicate rejection, wrong study and signing key, mutation, database tampering and retention of failed/missing samples. Direct dependencies are pinned; lockfile and supply-chain audit are required before production.

AI-assisted: ChatGPT GPT-6.2.
