#!/usr/bin/env bash
set -euo pipefail
umask 077
id=$(printf '%s' "$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT" | sha256sum | cut -d' ' -f1)
root=/var/lib/atto-ci/attempts/$id
sudo install -d -o "$(id -u)" -g "$(id -g)" -m 700 "$root"
mkdir "$root/input" "$root/output"
input=$root/input
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
guest=$tmp/guest
mkdir -p "$guest/bin" "$guest/dev" "$guest/proc" "$guest/tmp" "$tmp/src" "$tmp/tool" "$tmp/deps"
cp /bin/busybox "$guest/bin/"
cp "$(command -v ld | xargs realpath)" "$tmp/tool/ld"
cp mini/target/release/atto-mini "$tmp/tool/"
for exe in "$tmp/tool/ld" "$tmp/tool/atto-mini"; do
  while read -r lib; do cp -L --parents "$lib" "$tmp/deps"; done < <(ldd "$exe" | awk '/=> \//{print $3} /^[[:space:]]*\//{print $1}')
done
printf 'fnc main(a:int,b:int)->int{return a+b;}\n' > "$tmp/src/add.atto"
cc -c mini/runtime/linux_x86_64_test_add.S -o "$tmp/src/start.o"
"$tmp/tool/atto-mini" emit-object < "$tmp/src/add.atto" > "$tmp/reference.o"
digest() { sha256sum "$1" | cut -d' ' -f1; }
for item in src:source deps:dependencies tool:toolchain; do
  tar -C "$tmp/${item%:*}" -cf "$input/${item#*:}.tar" .
done
cp "$input"/*.tar "$guest/"
cat > "$guest/init" <<'INIT'
#!/bin/busybox sh
set -eu
export PATH=/bin:/
/bin/busybox mount -t devtmpfs devtmpfs /dev
exec </dev/console >/dev/console 2>&1
/bin/busybox --install -s /bin
mount -t proc proc /proc
for archive in /source.tar /dependencies.tar /toolchain.tar; do tar -xf "$archive" -C /; done
/atto-mini emit-object </add.atto >/add.o
/ld -static -z noexecstack -o /probe /start.o /add.o
/probe
echo "ATTO_OBJECT_OK $(sha256sum /add.o | cut -d' ' -f1)"
poweroff -f
INIT
chmod 755 "$guest/init"
(cd "$guest"; find . -print0 | cpio --null -o -H newc | gzip -1) > "$input/rootfs.img"
kernel=$(find /boot -name 'vmlinuz-*-generic' | sort -V | tail -1)
test -n "$kernel"
sudo cat "$kernel" > "$input/vmlinuz"
{
  printf 'v1 %s %s 1 %s %s %s' "$id" "$GITHUB_RUN_ID" "$(($(date +%s)+180))" "$(digest "$input/vmlinuz")" "$(digest "$tmp/reference.o")"
  for f in source.tar dependencies.tar toolchain.tar rootfs.img; do
    printf ' %s %s' "$(digest "$input/$f")" "$(stat -c %s "$input/$f")"
  done
  echo
} > "$root/lease"
chmod 400 "$root/lease"
ci-offline-stage/target/debug/atto-ci-verified-worker "$id"
echo "Mini object matched sha256=$(digest "$tmp/reference.o")"
