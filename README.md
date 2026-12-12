# glimmerhud

A lightweight, discreet frame-time overlay for Vulkan on Linux (native, DXVK, VKD3D-Proton), written in Rust.
Inspired by MangoHud, but with a different idea: a single thin line in a corner, no boxes, out of your way.

```
238 fps · 4.2 ms · GPU 97% 68° · VRAM 6.1G · CPU 23% 55° · RAM 12.3G
```

## Status

- [x] Implicit Vulkan layer that hooks `vkQueuePresentKHR` and measures frame time.
- [x] One-line `FPS · ms` HUD with a soft shadow and no background (Noto Sans Mono, scaled to the resolution).
- [x] AMD GPU sensors (usage, temperature, VRAM), CPU (usage, temperature) and RAM; config file,
  show/hide hotkey (`Shift_R+F12`) and a `glimmerhud` launch command.
- [x] Packages: `PKGBUILD` for Arch/CachyOS (`glimmerhud` + `lib32-glimmerhud` for 32-bit games)
  and a `.deb` build script for Debian/Ubuntu (64-bit).
- [ ] Publishing: AUR (`yay`) and an apt repository; 32-bit `.deb`.

## Installation

**Arch / CachyOS:** `packaging/arch/PKGBUILD` (the future AUR package). It builds two packages:
`glimmerhud` (layer in `/usr/lib/glimmerhud/`, manifest in `/usr/share/vulkan/implicit_layer.d/` and the
`glimmerhud` command) and `lib32-glimmerhud` (32-bit layer in `/usr/lib32/glimmerhud/`). Building the 32-bit
layer needs `rustup target add i686-unknown-linux-gnu` (or `lib32-rust-libs`).

**Debian / Ubuntu:** `packaging/debian/build-deb.sh` builds `glimmerhud_<version>_amd64.deb`
(requires `cargo`, `glslang-tools` and `dpkg-deb`).

## Usage

Like MangoHud, through the launch command:

```sh
glimmerhud vkcube
```

In Steam, set the game's launch options to `glimmerhud %command%`.

It can also be enabled with `GLIMMERHUD=1` and forced off with `DISABLE_GLIMMERHUD=1`.

The show/hide hotkey uses X11, so it works in Proton/Wine games (XWayland) while their window has focus;
native Wayland programs don't receive it.

## Configuration

`~/.config/glimmerhud/glimmerhud.conf` (or the path in `GLIMMERHUD_CONFIG`). See `glimmerhud.conf.example`
for every option: corner, size, opacity, shown fields, hotkey and whether it starts hidden.

Other variables: `GLIMMERHUD_LOG=/path.csv` writes the frame time of every frame;
`GLIMMERHUD_VERBOSE=1` prints the HUD line to the terminal.

## Running from source

```sh
cargo build --release
./bin/glimmerhud vkcube
```

When run from the source tree, `bin/glimmerhud` uses the freshly built layer in `target/release`.

Building requires `glslangValidator` (package `glslang`) to compile the shaders.

## Testing

```sh
cargo test                       # unit tests
cargo clippy --all-targets       # lints
MIRIFLAGS=-Zmiri-disable-isolation cargo +nightly miri test   # undefined-behaviour checks
RUSTFLAGS="--cfg loom" cargo test --release loom_tests        # thread interleavings
cargo kani                       # formal proofs
cargo mutants                    # mutation testing (exclusions in .cargo/mutants.toml)
cargo audit && cargo deny check  # dependency advisories and licenses
```

## License

MIT (see `LICENSE`). The bundled font, Noto Sans Mono, is distributed under the SIL Open Font License 1.1
(`assets/OFL-NotoSansMono.txt`).
