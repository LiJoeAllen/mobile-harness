#!/usr/bin/env bash
# Linux/macOS/Git-Bash 版 APK 构建脚本（cargo-apk 主管线）
set -euo pipefail

export ANDROID_HOME="${ANDROID_HOME:-$HOME/Android/Sdk}"
export ANDROID_SDK_ROOT="$ANDROID_HOME"
export NDK_HOME="${NDK_HOME:-$ANDROID_HOME/ndk/28.2.13676358}"
export ANDROID_NDK_ROOT="$NDK_HOME"
export JAVA_HOME="${JAVA_HOME:-}"

cd "$(dirname "$0")/.."

MODE="${1:-build}"   # build | run | release | run-release

case "$MODE" in
  run)          cargo apk run -p rustagent ;;
  run-release)  cargo apk run --release -p rustagent ;;
  release)      cargo apk build --release -p rustagent ;;
  *)            cargo apk build -p rustagent ;;
esac
