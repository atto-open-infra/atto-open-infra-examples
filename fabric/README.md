# Recover one Atto Fabric order

This standalone Rust sample needs stable Cargo, a C compiler and protoc. Run from the fabric directory on a disposable Ubuntu 24.04 host with current apt indexes, openssl and free loopback ports 12371–12373 and 12381–12383.

```sh
cargo test --locked
cargo build --locked
bash tests/recovery.sh
```

The script extracts etcd packages in a temporary directory, issues disposable client and peer certificates, and removes the cluster at exit. It sends SIGKILL only to processes it started. No cloud credentials or payment provider are used.

## What the drill establishes

1. Submit creates a SQLite inbox entry and pending outbox effect. One conditional create publishes the logical snapshot with the ownership guard. Until this succeeds the order is uncommitted.
2. The mock receiver conditionally creates a single payment record for the order and effect ID. A lost response is reconciled by comparing the stored bytes. The drill kills the worker before its acknowledgement and stops the elected etcd leader.
3. After eight seconds without a guard change the standby tries a conditional transfer. Only a winning guard permits settlement. A timeout alone confers no authority. The old guard must fail. Redelivery must leave the payment modification revision unchanged.
4. With two members down, a linearizable verification must fail. After quorum returns a fresh process restores from each restarted member and verifies one inbox result with no pending effect.
5. A healthy order stays at epoch 1. A second failure after ownership transfer but before publishing a new snapshot recovers at epoch 3.

## Separate hosts

Use a dedicated test cluster with three voting members on separate machines, mutually authenticated peer and client traffic, a cluster-specific CA and a trusted cluster ID from provisioning. Build with `cargo build --release --locked` and deploy the same release binary to each worker. Use a fresh namespace per order. Each worker needs a private writable temporary directory and a locally provisioned environment like this one.

```sh
export ATTO_ENDPOINTS=https://one.example:2379,https://two.example:2379,https://three.example:2379
export ATTO_CLUSTER_ID=123456789
export ATTO_NAMESPACE=shop-drill-001
export ATTO_CA=/etc/fabric/client-ca.pem
export ATTO_CERT=/etc/fabric/worker.pem
export ATTO_KEY=/etc/fabric/worker.key
```

Replace the example endpoints and ID. Restrict each client to its namespace under `/atto/v1/<cluster-id>/<namespace>/` and protect its private key. Use read-only access on the verifier. A cluster ID check cannot undo writes to a wrongly provisioned endpoint.

- On A run `fabric-order submit` for normal operation. For a crash drill use `fabric-order pause-after-payment` instead and stop that process after the durable payment message.
- On B run `fabric-order standby`. For unattended retries install the sample service with a root-owned environment file containing the six settings above without the export keywords. Install the binary at `/usr/local/bin/fabric-order`, give the unprivileged `fabric` user read access to its own credentials, and start `fabric-standby.service` around submission. The unit retries failed attempts after 10 seconds and stops after 20 starts in five minutes. If B fails after claiming, a fresh standby reads the committed guard again. Test this window with `pause-after-claim` on B and a replacement standby on C.
- On a fresh host run `fabric-order verify`. This reconstructs disposable SQLite state and reads the remote record again without writing to the cluster. Expect epoch 1 for a normal run, 2 after one takeover or 3 after two.

After an ambiguous write inspect the namespace before resubmitting. If the order exists run standby. Only resubmit after confirming absence with quorum. A failed verification during quorum loss is inconclusive. Clean up the dedicated test namespace only after stopping all clients.

## Boundaries

This is a trusted, one-order exercise. All writers have authority to transfer. The fixed progress deadline may preempt a slow worker. The simulated payment **is** the conditional write. An external charge requires durable receiver-side idempotency. There is no atomic transaction spanning arbitrary external services. SQLite snapshots include delivered markers, and position 2 means one input plus one acknowledgement only for this workload. Keep the complete JSON authority record below 256 KiB. No shared worker disk, heap migration, cloud bucket or automatic membership replacement is assumed. The CI cluster runs on one machine.
