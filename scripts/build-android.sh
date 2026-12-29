#!/usr/bin/env bash
# Builds packages/android/build/outputs/aar/talonsearch-release.aar, for arm64 and x86-64.
#   build-android.sh          the package
#   build-android.sh --libs   only the libraries in it, for a build in Android Studio
# Needs ANDROID_HOME with an NDK, Java 17 and `rustup target add aarch64-linux-android x86_64-linux-android`.
set -euo pipefail
cd "$(dirname "$0")/.."

: "${ANDROID_HOME:?must name the folder of the Android SDK}"
# The version that packages/android/build.gradle.kts names, or the one given.
ndk="${ANDROID_NDK_HOME:-$ANDROID_HOME/ndk/$(sed -n 's/^ *ndkVersion = "\(.*\)"$/\1/p' packages/android/build.gradle.kts)}"
bin=$(echo "$ndk"/toolchains/llvm/prebuilt/*/bin)
if [[ ! -d "$bin" ]]; then
  echo "no NDK in $ndk" >&2
  exit 1
fi

for target in aarch64-linux-android:arm64-v8a x86_64-linux-android:x86_64; do
  abi="${target#*:}" target="${target%:*}"
  clang="$bin/${target}24-clang"
  linker="CARGO_TARGET_$(tr a-z- A-Z_ <<<"$target")_LINKER"
  # Newer phones have pages of 16 KB.
  env "CC_${target//-/_}=$clang" "AR_${target//-/_}=$bin/llvm-ar" "$linker=$clang" \
    cargo rustc --release --locked -p talonsearch-ffi --lib --crate-type cdylib --target "$target" \
    -- -C link-arg=-Wl,-z,max-page-size=16384
  mkdir -p "packages/android/src/main/jniLibs/$abi"
  cp "${CARGO_TARGET_DIR:-target}/$target/release/libtalonsearch_ffi.so" "packages/android/src/main/jniLibs/$abi/"
done

# The licenses of what is in the libraries go along with them.
licenses=packages/android/src/main/resources/META-INF/talonsearch
mkdir -p "$licenses"
cp LICENSE packages/LICENSE-third-party.txt "$licenses/"

if [[ "${1:-}" != "--libs" ]]; then
  packages/android/gradlew -p packages/android assembleRelease
  ls -l packages/android/build/outputs/aar/talonsearch-release.aar
fi
