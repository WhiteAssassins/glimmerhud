# Changelog

## Unreleased

- 32-bit (i386) Debian package, installable next to the 64-bit one.
- Flatpak extension `org.freedesktop.Platform.VulkanLayer.glimmerhud` for Flatpak apps such as Steam.
- Signed pacman, apt and Flatpak repositories on GitHub Pages, published by the release workflow.

### Fixed

- `vkCreateDevice` failed when another layer above glimmerhud (MangoHud, Mesa's overlay, …) looked it
  up with a null instance.
- A broken or closed stderr can no longer abort the game; a failing draw is reported once and
  turns the HUD off for that window instead of printing every frame.
- Each HUD submit now has a fence: its objects are freed only after the GPU is done with them, and
  an image's quads are rewritten only after its previous HUD draw finished.
- The HUD render pass now waits for all earlier work on the queue, so presents without wait
  semaphores (ordering by submission) can't race the game's last copy or compute pass.
- Swapchains created with deferred memory allocation get their memory up front (the HUD makes views
  of every image), and the HUD band is added to the app's damage rectangles (`VK_KHR_incremental_present`).
- The GPU sensors follow the device that presents, so an AMD iGPU no longer shows its numbers while
  an NVIDIA/Intel GPU (or another AMD card) runs the game.
- CPU temperature reads `Tdie` when present (Zen/Zen+ `Tctl` is offset by 20-27 °C) and the package
  sensor on Intel.

### Changed

- Recreating a swapchain (resize, alt-tab, mode change) reuses the device's font atlas and pipeline
  and keeps the statistics, so the HUD neither stalls the frame nor blanks.
- `GLIMMERHUD_LOG` writes one file per process (pid added before the extension) and expands `~/`;
  the last frames are written when the game closes its device. The first FPS window starts at the
  first present.
- The HUD stays off in launchers, web helpers and compositors (gamescope, steamwebhelper, EA/Epic/
  Ubisoft/GOG/Battle.net launchers…); sensors and the hotkey start on the first present, so
  processes that only create a device pay nothing.
- The config is looked up in `$XDG_CONFIG_HOME` and then `~/.config` (so Flatpak Steam finds it
  in its own config folder); a UTF-8 BOM and empty or relative `XDG_CONFIG_HOME` are handled.

## 0.1.0 - 2026-12-12

First release.

- Implicit Vulkan layer for native Vulkan, DXVK and VKD3D-Proton games, 64-bit and 32-bit.
- One-line HUD: FPS, frame time, GPU usage/temperature/VRAM (AMD), CPU usage/temperature and RAM.
- Per-image command buffers recorded once; no per-frame fences or allocations.
- HDR-aware text brightness (HDR10/PQ and scRGB).
- Config file (`~/.config/glimmerhud/glimmerhud.conf`), show/hide hotkey via xcb, `glimmerhud` launch command.
- Frame-time CSV log (`GLIMMERHUD_LOG`), written by its own thread.
- Falls back to the game's own swapchain request (HUD off) if a driver refuses the extra color-attachment usage.
- Arch (`PKGBUILD`, split `lib32-` package) and Debian packaging.
