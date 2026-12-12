# Changelog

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
