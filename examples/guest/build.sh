#!/bin/sh
# Builds guest.elf into the directory given as $1. Needs an x86-64 Linux gcc.
set -eu
src=$(dirname "$0")
out=$1
mkdir -p "$out"
gcc -shared -fPIC -nostdlib -o "$out/libhost.so" "$src/host_stub.c"
gcc -O1 -ffreestanding -fno-stack-protector -fcf-protection=none -fno-tree-vectorize \
    -fpie -pie -nostdlib -Wl,-z,now -o "$out/guest.elf" "$src/guest.c" -L"$out" -lhost