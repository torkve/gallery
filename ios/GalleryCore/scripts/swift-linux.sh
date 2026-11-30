#!/bin/sh
# Runs `swift <args>` with the toolchain in ios/.toolchain (see ios/README.md).
# On hosts where clang picks a GCC without libstdc++ headers (Ubuntu 22.04 with gcc-12
# runtime but only libstdc++-11-dev), set GALLERY_GCC_DIR to a complete GCC install.
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
tc="$here/../.toolchain/swift/usr/bin"
[ -x "$tc/swift" ] && PATH="$tc:$PATH"
gcc_dir=${GALLERY_GCC_DIR:-}
if [ -z "$gcc_dir" ] && [ -d /usr/include/c++/11 ] && [ ! -d /usr/include/c++/12 ] && [ -d /usr/lib/gcc/x86_64-linux-gnu/11 ]; then
  gcc_dir=/usr/lib/gcc/x86_64-linux-gnu/11
fi
cmd=$1; shift
cd "$here"
if [ -n "$gcc_dir" ]; then
  exec swift "$cmd" -Xcc "--gcc-install-dir=$gcc_dir" -Xcxx "--gcc-install-dir=$gcc_dir" \
    -Xswiftc -Xclang-linker -Xswiftc "--gcc-install-dir=$gcc_dir" "$@"
fi
exec swift "$cmd" "$@"
