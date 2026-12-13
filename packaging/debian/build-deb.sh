#!/bin/sh
# Builds glimmerhud_<version>_<arch>.deb from the source tree.
#   packaging/debian/build-deb.sh          # amd64
#   packaging/debian/build-deb.sh i386     # 32-bit layer, for 32-bit games
# Needs cargo, glslang-tools and dpkg-deb; i386 also needs the i686-unknown-linux-gnu
# Rust target and a 32-bit C toolchain (gcc-multilib).
#
# Both packages are Multi-Arch: same, so `glimmerhud` and `glimmerhud:i386` install side by
# side: files they share (the layer manifest, docs) are identical, and each ships its
# library under its own multiarch directory, which the manifest finds through `$LIB`.
set -eu
cd "$(dirname "$0")/../.."
arch=${1:-amd64}
case "$arch" in
    amd64) target=x86_64-unknown-linux-gnu; multiarch=x86_64-linux-gnu ;;
    i386) target=i686-unknown-linux-gnu; multiarch=i386-linux-gnu ;;
    *) echo "unsupported architecture: $arch (amd64 or i386)" >&2; exit 1 ;;
esac
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

cargo build --release --locked --target "$target"

root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
doc="$root/usr/share/doc/glimmerhud"
install -Dm755 "target/$target/release/libglimmerhud.so" "$root/usr/lib/$multiarch/glimmerhud/libglimmerhud.so"
install -Dm644 packaging/VkLayer_glimmerhud.json "$root/usr/share/vulkan/implicit_layer.d/glimmerhud.json"
install -Dm644 glimmerhud.conf.example "$doc/glimmerhud.conf.example"
install -Dm644 README.md "$doc/README.md"
install -Dm644 LICENSE "$doc/copyright"
cat assets/OFL-NotoSansMono.txt >> "$doc/copyright"
if [ "$arch" = amd64 ]; then
    install -Dm755 bin/glimmerhud "$root/usr/bin/glimmerhud"
fi

mkdir -p "$root/DEBIAN"
cat > "$root/DEBIAN/control" <<CONTROL
Package: glimmerhud
Version: $version
Architecture: $arch
Multi-Arch: same
Maintainer: WhiteAssassins
Depends: libvulkan1, libc6, libgcc-s1
Recommends: libxcb1, libxkbcommon0
Section: utils
Priority: optional
Homepage: https://github.com/WhiteAssassins/glimmerhud
Description: Lightweight, discreet frame-time overlay for Vulkan/Proton
 Vulkan layer that shows FPS, frame time and GPU/CPU sensors
 in a single discreet line. Usage: glimmerhud %command%
CONTROL

dpkg-deb --root-owner-group --build "$root" "glimmerhud_${version}_${arch}.deb"
