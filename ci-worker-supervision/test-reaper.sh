#!/usr/bin/env bash
# Runs only a harmless process-tree fixture on a disposable CI runner.
set -euo pipefail
test "$(ps -p 1 -o comm=)" = systemd
test -f /sys/fs/cgroup/cgroup.controllers
unit="atto-ci-reaper-fixture-${RANDOM}-$$.service"
cleanup() {
  sudo systemctl stop "$unit" >/dev/null 2>&1 || true
  sudo systemctl reset-failed "$unit" >/dev/null 2>&1 || true
}
trap cleanup EXIT
# Launcher exits while systemd independently owns the process tree.
sudo systemd-run --unit="$unit" --property=Type=exec \
  --property=RuntimeMaxSec=5s --property=TimeoutStopSec=1s \
  --property=KillMode=control-group --property=SendSIGKILL=yes \
  --property=Restart=no /bin/bash -c 'trap "" TERM; /bin/sleep 120 & wait'
cg="$(systemctl show "$unit" --property=ControlGroup --value)"
test "$cg" = "/system.slice/$unit"
test -r "/sys/fs/cgroup$cg/cgroup.procs"
# Confirm the parent and child both entered the supervised cgroup.
for _ in {1..20}; do
  if [ "$(wc -l < "/sys/fs/cgroup$cg/cgroup.procs")" -ge 2 ]; then break; fi
  sleep 0.1
done
test "$(wc -l < "/sys/fs/cgroup$cg/cgroup.procs")" -ge 2
# Wait for deadline and SIGKILL of the complete cgroup, not just its leader.
for _ in {1..100}; do
  state="$(systemctl show "$unit" --property=ActiveState --value)"
  if [ "$state" = failed ]; then break; fi
  sleep 0.1
done
test "$(systemctl show "$unit" --property=ActiveState --value)" = failed
test "$(systemctl show "$unit" --property=Result --value)" = timeout
if [ -e "/sys/fs/cgroup$cg/cgroup.events" ]; then
  grep -qx 'populated 0' "/sys/fs/cgroup$cg/cgroup.events"
fi
echo "PASS: independent runtime deadline and whole-cgroup retirement"
