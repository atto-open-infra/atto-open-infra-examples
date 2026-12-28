# Three-process durable actor example

Run cargo test --all-targets. The integration test spawns one loopback TCP authority process plus three separate worker processes. Workers create and commit state, transfer ownership, reject old epochs, kill a worker and the authority process, reopen the same on-disk SQLite database, recover on a third process, hibernate and reactivate with a fresh epoch. It uses pinned merged infrastructure components.

Interactive demo: cargo run --example is not needed; run cargo run -- server /tmp/atto-demo.db 127.0.0.1:9000 in one terminal and cargo run -- worker 127.0.0.1:9000 n1 in another. Worker commands: create 0, commit 41, read, take n1 1 1 (from another worker), sleep, wake, quit. Use a new scratch database. Stop server after use and remove only that scratch database.

This is a single-host, local TCP, unauthenticated and coordinator-trusted demonstration, restricted to loopback. Never expose it to untrusted clients. Quiescence is explicit in the serial command-driven example; it is not a substitute for concurrent Atto actor scheduler integration. Actual multi-host consensus, partition failover, persistent mailbox integration, power-loss guarantees, and cross-compiler actor restoration are not qualified. The process test uses real file-backed SQLite and actual process termination, not three physical machines.
