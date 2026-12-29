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
echo ATTO_STEP_boot
/bin/busybox mount -t proc proc /proc
/bin/busybox --install -s /bin
echo ATTO_STEP_unpack
for archive in /source.tar /dependencies.tar /toolchain.tar; do tar -xf "$archive" -C /; done
echo ATTO_STEP_compile
/atto-mini emit-object </add.atto >/add.o
echo ATTO_STEP_link
/ld -static -z noexecstack -o /probe /start.o /add.o
echo ATTO_STEP_execute
/probe
printf 'ATTO_OBJECT_HEX '
hexdump -v -e '1/1 "%02x"' /add.o
echo
poweroff -f
INIT
chmod 755 "$guest/init"
(cd "$guest"; find . -print0 | cpio --null -o -H newc | gzip -1) > "$input/rootfs.img"
kernel=$(find /boot -maxdepth 1 -type f -name 'vmlinuz-*-generic' | sort -V | tail -1)
test -n "$kernel"
sudo cat "$kernel" > "$input/vmlinuz"
cp "$tmp/reference.o" "$root/reference.o"
if ! cargo run --manifest-path ci-controller/Cargo.toml --example mini_claim -- "$id"; then
  for step in boot unpack compile link execute; do
    if grep -q "^ATTO_STEP_$step" "$root/output/serial.log" 2>/dev/null; then echo "Reached $step"; fi
  done
  exit 1
fi
cmp "$root/reference.o" "$root/output/guest.o"
echo "Host byte comparison passed"
echo "Mini object matched sha256=$(digest "$tmp/reference.o")"
