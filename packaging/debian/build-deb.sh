#!/bin/sh
# Builds glimmerhud_<version>_amd64.deb from the source tree (needs cargo, glslang-tools, dpkg-deb).
#   packaging/debian/build-deb.sh
set -eu
cd "$(dirname "$0")/../.."
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
multiarch=$(dpkg-architecture -qDEB_HOST_MULTIARCH 2>/dev/null || echo x86_64-linux-gnu)

cargo build --release --locked

root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
install -Dm755 target/release/libglimmerhud.so "$root/usr/lib/$multiarch/glimmerhud/libglimmerhud.so"
install -Dm644 packaging/VkLayer_glimmerhud.json "$root/usr/share/vulkan/implicit_layer.d/glimmerhud.json"
install -Dm755 bin/glimmerhud "$root/usr/bin/glimmerhud"
install -Dm644 glimmerhud.conf.example "$root/usr/share/doc/glimmerhud/glimmerhud.conf.example"
install -Dm644 README.md "$root/usr/share/doc/glimmerhud/README.md"
install -Dm644 LICENSE "$root/usr/share/doc/glimmerhud/copyright"
cat assets/OFL-NotoSansMono.txt >> "$root/usr/share/doc/glimmerhud/copyright"

mkdir -p "$root/DEBIAN"
cat > "$root/DEBIAN/control" <<CONTROL
Package: glimmerhud
Version: $version
Architecture: amd64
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

dpkg-deb --root-owner-group --build "$root" "glimmerhud_${version}_amd64.deb"
