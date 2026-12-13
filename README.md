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
  and `.deb` packages for Debian/Ubuntu (amd64 and i386); a Flatpak extension.
- [x] Signed pacman, apt (amd64 + i386) and Flatpak repositories, built on every release.
- [ ] AUR package.

## Installation

Signed package repositories for pacman, apt and Flatpak are published at
**https://whiteassassins.github.io/glimmerhud/**, with copy-paste setup instructions.
Once added, glimmerhud updates with the rest of the system (`pacman -Syu` / `yay`, `apt upgrade`,
`flatpak update`).

**Arch / CachyOS:** add the `[glimmerhud]` repository from the page above and install
`glimmerhud` (and `lib32-glimmerhud` for 32-bit games). Or build it from source:

```sh
git clone https://github.com/WhiteAssassins/glimmerhud
cd glimmerhud/packaging/arch && makepkg -si
```

**Debian / Ubuntu:** add the apt repository from the page above and install `glimmerhud`
(and `glimmerhud:i386` for 32-bit games), or download the `.deb` files from the
[latest release](https://github.com/WhiteAssassins/glimmerhud/releases/latest).
`packaging/debian/build-deb.sh [amd64|i386]` builds them from source
(requires `cargo`, `glslang-tools` and `dpkg-deb`).

**Flatpak (e.g. Steam from Flathub):** install the `org.freedesktop.Platform.VulkanLayer.glimmerhud`
extension from the Flatpak repository on the page above, then use `GLIMMERHUD=1 %command%` as the
game's launch options. Flatpak Steam can't see `~/.config`: put the config file in
`~/.var/app/com.valvesoftware.Steam/config/glimmerhud/glimmerhud.conf`, and point `GLIMMERHUD_LOG`
at a folder the sandbox can write (e.g. `~/.var/app/com.valvesoftware.Steam/frames.csv`).

## Usage

Like MangoHud, through the launch command:

```sh
glimmerhud vkcube
```

In Steam, set the game's launch options to `glimmerhud %command%`.

It can also be enabled with `GLIMMERHUD=1` and forced off with `DISABLE_GLIMMERHUD=1`.

The HUD stays off in processes that aren't the game but create Vulkan devices: game launchers
(EA, Epic, Ubisoft, GOG, Battle.net), Steam's web helper and compositors such as gamescope, so
`glimmerhud gamescope -- %command%` draws it once, in the game.

The show/hide hotkey uses X11, so it works in Proton/Wine games (XWayland) while their window has focus;
native Wayland programs don't receive it.

## Configuration

`$XDG_CONFIG_HOME/glimmerhud/glimmerhud.conf`, then `~/.config/glimmerhud/glimmerhud.conf` (or only
the path in `GLIMMERHUD_CONFIG`). See `glimmerhud.conf.example`
for every option: corner, size, opacity, shown fields, hotkey and whether it starts hidden.

Other variables: `GLIMMERHUD_LOG=/path/frames.csv` writes the frame time of every frame, one file per
process with its pid added (`/path/frames-12345.csv`; `~/` is expanded, use an absolute path since
Proton games run from their own folder);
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
