#!/bin/sh
# Rebuilds only Embedded/Build/Frameworks/DshSystem.framework/DshSystem, with the clang line of build.py.
set -eu
E=$(cd "$(dirname "$0")/../.." && pwd)
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
unzip -oq ~/Library/Caches/dsh-local-runtime/nodejs-mobile-ios-24.22.1-0.zip 'include/*' -d "$T"
SDK=$(xcrun --sdk iphoneos --show-sdk-path)
( cd "$E/native/search" && CARGO_TARGET_DIR="$E/../.build/search" IPHONEOS_DEPLOYMENT_TARGET=17.0 cargo build --locked --release --lib --target aarch64-apple-ios -q )
xcrun --sdk iphoneos clang -target arm64-apple-ios17.0 -isysroot "$SDK" -dynamiclib -fobjc-arc -O2 -I "$T/include/node" \
  -F "$E/Build/Frameworks" -framework Foundation -framework ImageIO -framework CoreGraphics -framework Security -framework NodeMobile \
  -install_name @rpath/DshSystem.framework/DshSystem $(ls "$E"/native/*.[cm] | sort) "$E/../.build/search/aarch64-apple-ios/release/libdsh_search.a" \
  -o "$E/Build/Frameworks/DshSystem.framework/DshSystem"
# An app build compares the engine with its sources (embed.sh): native/ is current again.
( cd "$E" && python3 -c "from engine_inputs import native_remade; native_remade()" )
echo built
