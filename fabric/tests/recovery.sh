#!/usr/bin/env bash
# Cluster setup adapted from atto-consensus.rs 8b45cbff, tests/cluster.sh
set -euo pipefail
umask 077
work=$(mktemp -d)
export ATTO_FIXTURES=$work
declare -A pids=()
relays=()
connect_peers() {
 for i in 1 2 3; do
   setsid socat "TCP4-LISTEN:1238$i,bind=127.0.0.1,reuseaddr,fork" "TCP4:127.0.0.1:1239$i" &
   relays+=("$!")
 done
}
disconnect_peers() {
 for relay in "${relays[@]}"; do
   kill -TERM -- "-$relay" || true
   wait "$relay" || true
 done
 relays=()
}
cleanup() {
  disconnect_peers
  for job in $(jobs -pr); do kill "$job" 2>/dev/null || true; done
  for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
  wait || true
  rm -rf "$work"
}
trap cleanup EXIT
(
 cd "$work"
 apt-get download etcd-server etcd-client
 for package in ./*.deb; do dpkg-deb -x "$package" bin; done
 for group in client peer; do
   openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj "/CN=$group-ca" -keyout "$group-ca.key" -out "$group-ca.pem" 2>/dev/null
 done
 issue() {
   local name=$1 group=$2 usage=$3
   openssl req -newkey rsa:2048 -nodes -subj "/CN=$name" -keyout "$name.key" -out "$name.csr" 2>/dev/null
   printf 'subjectAltName=IP:127.0.0.1,DNS:localhost\nextendedKeyUsage=%s\n' "$usage" > extension
   openssl x509 -req -in "$name.csr" -CA "$group-ca.pem" -CAkey "$group-ca.key" -CAcreateserial -days 1 -extfile extension -out "$name.pem"
 }
 issue probe client clientAuth
 for i in 1 2 3; do
   issue "node$i" client serverAuth
   issue "peer$i" peer serverAuth,clientAuth
 done
)
export PATH="$work/bin/usr/bin:$PATH"
export ETCDCTL_API=3
cluster=n1=https://127.0.0.1:12381,n2=https://127.0.0.1:12382,n3=https://127.0.0.1:12383
start() {
 local i=$1 c="https://127.0.0.1:1237$1" p="https://127.0.0.1:1238$1"
 etcd --name "n$i" --data-dir "$work/db$i" --initial-cluster "$cluster" \
   --listen-client-urls "$c" --advertise-client-urls "$c" --listen-peer-urls "https://127.0.0.1:1239$i" --initial-advertise-peer-urls "$p" \
   --client-cert-auth --trusted-ca-file "$work/client-ca.pem" --cert-file "$work/node$i.pem" --key-file "$work/node$i.key" \
   --peer-client-cert-auth --peer-trusted-ca-file "$work/peer-ca.pem" --peer-cert-file "$work/peer$i.pem" --peer-key-file "$work/peer$i.key" >"$work/n$i.log" 2>&1 &
 pids[$i]=$!
}
stop() {
 kill -KILL "${pids[$1]}"
 wait "${pids[$1]}" || true
 unset "pids[$1]"
}
ctl() {
 local i=$1
 shift
 etcdctl --endpoints="https://127.0.0.1:1237$i" --cacert="$work/client-ca.pem" --cert="$work/probe.pem" --key="$work/probe.key" --dial-timeout=2s --command-timeout=3s "$@"
}
ready() {
 for attempt in {1..20}; do
   if ctl "$1" endpoint health >/dev/null 2>&1; then return; fi
   sleep 1
 done
 tail -20 "$work/n$1.log"
 return 1
}
command -v socat
connect_peers
for i in 1 2 3; do start "$i"; done
for i in 1 2 3; do ready "$i"; done
if etcdctl --endpoints=https://127.0.0.1:12371 --cacert="$work/client-ca.pem" --command-timeout=3s get unauthorized; then exit 1; fi
for i in 1 2 3; do
 status=$(ctl "$i" endpoint status -w json)
 export ATTO_CLUSTER_ID=$(echo "$status" | grep -oE '"cluster_id":[0-9]+' | cut -d: -f2)
 member=$(echo "$status" | grep -oE '"member_id":[0-9]+' | cut -d: -f2)
 elected=$(echo "$status" | grep -oE '"leader":[0-9]+' | cut -d: -f2)
 if [[ "$member" == "$elected" ]]; then leader=$i; fi
done
export ATTO_CA="$work/client-ca.pem" ATTO_CERT="$work/probe.pem" ATTO_KEY="$work/probe.key"
export TMPDIR="$work"
export ATTO_NAMESPACE=orders
worker=target/debug/fabric-order
export ATTO_ENDPOINTS=https://127.0.0.1:1237$leader
"$worker" pause-after-payment >"$work/a" &
a=$!
await_line() {
 for attempt in {1..250}; do
   if grep -q "$2" "$work/$1"; then return; fi
   sleep 0.1
 done
 cat "$work/$1"
 return 1
}
await_line a 'payment durable'
for i in 1 2 3; do
 if [[ "$i" != "$leader" ]]; then follower=$i; fi
done
export ATTO_ENDPOINTS=https://127.0.0.1:1237$follower
receipt="/atto/v1/$ATTO_CLUSTER_ID/orders/payments/shop/order-42/charge-42"
before=$(ctl "$follower" get "$receipt" -w json | grep -oE '"mod_revision":[0-9]+')
"$worker" standby >"$work/b" &
b=$!
await_line b 'watching a'
kill -KILL "$a"
rc=0
wait "$a" || rc=$?
test "$rc" = 137
stop "$leader"
ready "$follower"
wait "$b"
cat "$work/b"
grep -q 'payment created=false' "$work/b"
after=$(ctl "$follower" get "$receipt" -w json | grep -oE '"mod_revision":[0-9]+')
test "$before" = "$after"
for i in "${!pids[@]}"; do
 if [[ "$i" != "$follower" ]]; then other=$i; fi
done
stop "$other"
sleep 3
if "$worker" verify >"$work/minority" 2>&1; then exit 1; fi
grep -q 'cluster unavailable' "$work/minority"
start "$leader"
ready "$leader"
ATTO_ENDPOINTS=https://127.0.0.1:1237$leader "$worker" verify
start "$other"
ready "$other"
ATTO_ENDPOINTS=https://127.0.0.1:1237$other "$worker" verify

# A healthy submission needs no ownership change.
export ATTO_NAMESPACE=healthy
"$worker" submit
"$worker" standby
"$worker" verify | grep 'epoch 1$'

# The next standby must handle a snapshot older than its current owner.
export ATTO_NAMESPACE=double-failure
"$worker" pause-after-payment >"$work/first" &
first=$!
await_line first 'payment durable'
kill -KILL "$first"
wait "$first" || test "$?" = 137
"$worker" pause-after-claim >"$work/second" &
second=$!
await_line second 'claim durable'
kill -KILL "$second"
wait "$second" || test "$?" = 137
"$worker" standby
"$worker" verify | grep 'epoch 3$'

# Isolate all peer channels while keeping every client listener and process alive.
export ATTO_NAMESPACE=partition
export ATTO_FIXTURE_DB="$work/receiver.db"
"$worker" fixture-init
rc=0
ATTO_DROP_RECEIPT=1 "$worker" submit || rc=$?
test "$rc" = 75
export ATTO_EXPECT_RECEIVER=$("$worker" fixture-id)
original=$("$worker" fixture-read)
# A missing backend must fail before the standby can claim or make a payment.
if env -u ATTO_FIXTURE_DB "$worker" standby; then exit 1; fi
ATTO_FIXTURE_DB="$work/wrong.db" "$worker" fixture-init
if ATTO_FIXTURE_DB="$work/wrong.db" "$worker" standby; then exit 1; fi
disconnect_peers
sleep 4
for i in 1 2 3; do
 kill -0 "${pids[$i]}"
 ctl "$i" endpoint status -w json >/dev/null
 if ctl "$i" get /atto/ >/dev/null; then exit 1; fi
done
"$worker" supervise >"$work/watch" 2>&1 &
supervisor=$!
await_line watch 'standby attempt 2 failed'
kill -0 "$supervisor"
test "$original" = "$("$worker" fixture-read)"
connect_peers
for i in 1 2 3; do ready "$i"; done
wait "$supervisor" || { cat "$work/watch"; exit 1; }
grep 'standby attempt' "$work/watch"
grep 'settled epoch 2' "$work/watch"
for i in 1 2 3; do
 ATTO_ENDPOINTS=https://127.0.0.1:1237$i "$worker" verify | grep 'epoch 2$'
done
test "$original" = "$("$worker" fixture-read)"
echo 'Partition healed with the original receiver version'
