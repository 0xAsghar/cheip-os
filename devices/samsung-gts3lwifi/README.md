# Samsung Galaxy Tab S3 (samsung-gts3lwifi — SM-T820 / SM-T825)

> **Hardware-tested port.** Cheip OS 0.6.46 boots on a real SM-T825 through lk2nd and reaches the shell on the GPU at 2048x1536. The state below matches `device.json` (`works` / `missing`, `tested: 0.6.46`).

Port of Cheip OS for the Samsung Galaxy Tab S3:

- **SM-T820** (Wi-Fi, `gts3lwifi`, APQ8096, `qcom,msm-id = 291`).
- **SM-T825** (LTE, `gts3llte`, MSM8996, `qcom,msm-id = 246`).

One kernel and one rootfs cover both models: lk2nd picks the device tree by `qcom,msm-id` and `board-id`.

## Hardware state (tested on SM-T825, 2026-12-27)

| Part | Tested state |
|---|---|
| SoC | Qualcomm APQ8096 / MSM8996 (Snapdragon 820), Linux 7.3.1 |
| RAM / storage | 4 GB RAM, eMMC (HS400), microSD |
| Display | **Works** — 2048x1536 9.7 in Super AMOLED (`ams968hh01`), 60 Hz |
| GPU | **Works** — Adreno 530 (`freedreno`); shell on `linuxkms-femtovg` / `skia-opengl` |
| Touch | **Works** — Synaptics s5807 (RMI4); real taps verified. S Pen not yet |
| Wi-Fi / Bluetooth | **Works** — QCA6174: Wi-Fi scans and connects (5 GHz), Bluetooth controller up (BlueZ) |
| Audio playback | **Works** — via ADSP |
| Battery / charging | **Works** — SM5705 fuel gauge/charger reports |
| Flashlight | **Works** |
| Waydroid | **Works** — F-Droid / Aurora launch (slow cold start while container unfreezes) |
| Sensors / rotation | **Not yet** (in `missing`) |
| Cameras | **Not yet usable** — IMX258/S5K5E3 enumerate via libcamera, opening times out on CCI bus; minimal softisp tuning included in `pkg/` |
| Microphone | **Not yet** — ALSA routes listed, capture needs GTS3 UCM/PipeWire route |
| Suspend | **Not yet** |
| LTE modem (SM-T825) | Experimental/off upstream |
| Fingerprint | Egis ET510 — needs stock blobs and TrustZone, **not supported** |

Scale tuned on hardware: `SLINT_SCALE_FACTOR=2.5` in `pkg/shell.env` (auto 5.69 = huge, 1.5 = too small). `gts3-cpu-governor` pins all cores to `performance` with a minimum frequency floor, re-applied at boot.

Photos from the real tablet (Cheip OS 0.6.46, SM-T825 LTE):

- `01-home-cheip-os-galaxy-tab-s3.jpg` — home screen in hand with Aurora Store
- `02-about-cheip-os-0.6.46.jpg` — About tablet (rotated upright to match the others)
- `03-lockscreen-cheip-os.jpg` — lock screen

## Install

lk2nd sits in the `boot` partition and Cheip OS goes to `userdata`; Android is replaced. Full steps are in [`install.json`](install.json). The short form:

1. Back up the tablet and flash `lk2nd-gts3lwifi-odin.tar` (SM-T820) or `lk2nd-gts3llte-odin.tar` (SM-T825) with Odin, AP slot.
2. In the lk2nd fastboot: `fastboot flash boot boot.img` and `fastboot flash userdata samsung-gts3lwifi.img`.
3. `fastboot reboot`.

Back to Android: flash the stock firmware for the exact model and CSC with Odin.

## What's here

- [`device.json`](device.json): status, hardware, what works.
- [`install.json`](install.json): install steps shown by the web installer.
- [`pkg/`](pkg): `cheip-device-samsung-gts3lwifi`, OpenRC helpers that replace the systemd units of `device-samsung-gts3lwifi`. Map in [`pkg/gts3-openrc-compat.md`](pkg/gts3-openrc-compat.md).
- [`kernel/README.md`](kernel/README.md): which kernel and patches the port uses.
- [`build.sh`](build.sh): overlays device and kernel packages from [wh1ter0z3/gts3lwifi-mainline](https://github.com/wh1ter0z3/gts3lwifi-mainline) pinned to commit `2f7425911323c3261133bed6aeacfe368ff5f83a` (tarball verified by sha512), builds them with the Cheip OS packages and, with the `image` argument, installs and exports an image.

## Status

TESTED ON HARDWARE (SM-T825, Cheip OS 0.6.46, 2026-12-27): boots to the Cheip OS shell on the GPU; touch and the W9019 digitizer register and respond; Wi-Fi scans and connects; Bluetooth controller up; flashlight, battery/charging and Waydroid work; audio playback via ADSP.

Bring-up notes: `venus` firmware fails with -2 on the first boot until `gts3-firmware` copies it, and the same can happen once for the SLPI/ADSP MDT files. Wi-Fi needs `board-2.bin`, which `gts3-firmware` copies from the tablet's own partitions.

## Notes

- This repository holds no proprietary firmware and no stock images.
- Do not erase or format `efs`, `modem`, `apnhlos` or `system`: on first boot `gts3-firmware` reads firmware and calibration from them.
