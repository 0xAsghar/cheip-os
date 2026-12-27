# Samsung Galaxy Tab S3 (`samsung-gts3lwifi` — SM-T820 / SM-T825)

> **In progress.** The mainline kernel and an OpenRC console boot on the
> SM-T825 (LTE) through lk2nd. Cheip OS has not run on the tablet yet, so
> nothing is listed as working.

Port of Cheip OS for the Samsung Galaxy Tab S3:

- **SM-T820** (Wi-Fi, `gts3lwifi`, APQ8096, `qcom,msm-id = 291`).
- **SM-T825** (LTE, `gts3llte`, MSM8996, `qcom,msm-id = 246`).

One kernel and one rootfs cover both models: lk2nd picks the device tree by
`qcom,msm-id` and `board-id`.

## Hardware

| Part | Chip | Mainline kernel |
|---|---|---|
| SoC | Qualcomm APQ8096 / MSM8996 (Snapdragon 820) | Supported, Linux 7.3.1 |
| RAM / storage | 4 GB RAM, eMMC (HS400), microSD | Works |
| Display | 2048×1536 9.7 in Super AMOLED (`ams968hh01`, split MIPI-DSI) | Works |
| GPU | Adreno 530 (`freedreno`, OpenGL ES 3.1) | Works |
| Touch / S Pen | RMI4 over I²C / Wacom W9019 (`wacom_w9000`) | Works |
| Wi-Fi / Bluetooth | QCA6174 (`ath10k`, `hci_qca`) | Works, firmware from `system` and `efs` |
| Audio | WCD9335 and four RT5508 speakers | Works |
| Battery / charging | SM5705 fuel gauge and charger, S2MM005 USB-C PD | Works |
| Sensors | Accelerometer, gyroscope, magnetometer, light (`iio-sensor-proxy`) | Works |
| Cameras | IMX258 13 MP rear / S5K5E3 5 MP front (`camss`, libcamera) | Works on SM-T820 |
| Suspend | `s2idle` with RPM vmin | Works |
| LTE modem (SM-T825) | MSS / IPA v2.x | Experimental |
| Fingerprint | Egis ET510 | Needs stock blobs and TrustZone, not supported |

## Install

lk2nd sits in the `boot` partition and Cheip OS goes to `userdata`; Android
is replaced. Full steps are in [`install.json`](install.json). The short
form:

1. Back up the tablet and flash `lk2nd-gts3lwifi-odin.tar` (SM-T820) or
   `lk2nd-gts3llte-odin.tar` (SM-T825) with Odin, AP slot.
2. In the lk2nd fastboot: `fastboot flash boot boot.img` and
   `fastboot flash userdata samsung-gts3lwifi.img`.
3. `fastboot reboot`.

Back to Android: flash the stock firmware for the exact model and CSC with
Odin.

## What's here

- [`device.json`](device.json): status, hardware, what works.
- [`install.json`](install.json): install steps shown by the web installer.
- [`pkg/`](pkg): `cheip-device-samsung-gts3lwifi`, OpenRC helpers that
  replace the systemd units of `device-samsung-gts3lwifi`. The full map is
  in [`pkg/gts3-openrc-compat.md`](pkg/gts3-openrc-compat.md).
- [`kernel/README.md`](kernel/README.md): which kernel and patches the port
  uses.
- [`build.sh`](build.sh): overlays the device and kernel packages from
  [wh1ter0z3/gts3lwifi-mainline](https://github.com/wh1ter0z3/gts3lwifi-mainline),
  builds them with the Cheip OS packages and, with the `image` argument,
  installs and exports an image.

## Status

Mainline Linux 7.3.1 (`linux-postmarketos-qcom-msm8996` 7.3.1-r33) boots to
an OpenRC console on the SM-T825 over lk2nd: display (`msm_mdp`), touch
(Wacom W9019), USB networking with SSH and Bluetooth come up. Not tested yet
with Cheip OS: the shell, touch in the UI, Wi-Fi, GPU rendering, audio,
sensors, charging, cameras, suspend and modem. `works` stays empty until
they are tested on hardware.

Bring-up notes: `venus` firmware fails with -2 on the first boot until
`gts3-firmware` copies it, and the same can happen once for the SLPI/ADSP
MDT files. Wi-Fi needs `board-2.bin`, which `gts3-firmware` copies from the
tablet's own partitions.

## Notes

- This repository holds no proprietary firmware and no stock images.
- Do not erase or format `efs`, `modem`, `apnhlos` or `system`: on first boot
  `gts3-firmware` reads firmware and calibration from them.
