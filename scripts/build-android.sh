#!/usr/bin/env sh
# Cross-compile dialtone for Android aarch64 (aarch64-linux-android) using the Android NDK.
#
# Reads NDK location from ANDROID_NDK_HOME, ANDROID_NDK_ROOT, or the newest entry
# under $ANDROID_HOME/ndk (or $ANDROID_SDK_ROOT/ndk). No user paths are hardcoded.
#
# Usage:
#   ANDROID_NDK_HOME=/path/to/ndk/27.3.13750724 ./scripts/build-android.sh [release|dist] [api_level]
set -eu

PROFILE="${1:-release}"
API_LEVEL="${2:-${ANDROID_API_LEVEL:-34}}"

NDK_HOME="${ANDROID_NDK_HOME:-${ANDROID_NDK_ROOT:-}}"
if [ -z "$NDK_HOME" ]; then
    SDK_ROOT="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}"
    if [ -n "$SDK_ROOT" ] && [ -d "$SDK_ROOT/ndk" ]; then
        LATEST="$(ls -1 "$SDK_ROOT/ndk" | sort -V | tail -n 1 || true)"
        if [ -n "$LATEST" ]; then
            NDK_HOME="$SDK_ROOT/ndk/$LATEST"
        fi
    fi
fi

if [ -z "$NDK_HOME" ] || [ ! -d "$NDK_HOME" ]; then
    echo "error: Android NDK not found. Set ANDROID_NDK_HOME (or ANDROID_NDK_ROOT / ANDROID_HOME)." >&2
    exit 1
fi

case "$(uname -s)" in
    Linux)  HOST_TAG="linux-x86_64" ;;
    Darwin) HOST_TAG="darwin-x86_64" ;;
    *)
        echo "error: unsupported host OS $(uname -s); use scripts/build-android.ps1 on Windows." >&2
        exit 1
        ;;
esac

TOOLCHAIN_BIN="$NDK_HOME/toolchains/llvm/prebuilt/$HOST_TAG/bin"
CLANG="$TOOLCHAIN_BIN/aarch64-linux-android${API_LEVEL}-clang"
AR="$TOOLCHAIN_BIN/llvm-ar"

if [ ! -x "$CLANG" ]; then
    echo "error: NDK clang wrapper not found at $CLANG (try API level 29..34)." >&2
    exit 1
fi
if [ ! -x "$AR" ]; then
    echo "error: NDK llvm-ar not found at $AR." >&2
    exit 1
fi

export CC_aarch64_linux_android="$CLANG"
export AR_aarch64_linux_android="$AR"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$CLANG"
# Required so netdev and n0-dns-resolver can catch_unwind missing ndk_context in standalone CLI mode.
export CARGO_PROFILE_RELEASE_PANIC="unwind"
export CARGO_PROFILE_DIST_PANIC="unwind"

echo "Building dialtone (target=aarch64-linux-android, profile=$PROFILE, api=$API_LEVEL)"
echo "  NDK:    $NDK_HOME"
echo "  Linker: $CLANG"

if [ "$PROFILE" = "release" ]; then
    cargo build --release --target aarch64-linux-android
elif [ "$PROFILE" = "dist" ]; then
    cargo build --profile dist --target aarch64-linux-android
else
    echo "error: profile must be 'release' or 'dist' (got '$PROFILE')" >&2
    exit 1
fi

TARGET_DIR="${CARGO_TARGET_DIR:-target}"
OUT_BIN="$TARGET_DIR/aarch64-linux-android/$PROFILE/dialtone"
if [ -f "$OUT_BIN" ]; then
    ls -lh "$OUT_BIN"
fi
