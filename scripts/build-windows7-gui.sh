#!/usr/bin/env sh
set -eu

# The x86_64-win7-windows-gnu target selects Rust's Windows 7 compatibility
# paths (including RtlGenRandom instead of Windows 10's ProcessPrng).
# build-std is required because the distributed std for x86_64-pc-windows-gnu
# targets Windows 10 and later.
export CC_x86_64_win7_windows_gnu=x86_64-w64-mingw32-gcc
export CXX_x86_64_win7_windows_gnu=x86_64-w64-mingw32-g++
export AR_x86_64_win7_windows_gnu=x86_64-w64-mingw32-ar

cargo -Z build-std=std,panic_abort build \
    --release \
    --target x86_64-win7-windows-gnu \
    --workspace \
    --features sdl3/build-from-source-static
