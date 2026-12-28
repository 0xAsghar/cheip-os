# realme Pad (RMP2103)

I have Cheip OS running on my realme Pad RMP2103. The shell starts, the screen
lights up, brightness works and the hardware keys work. Touch does not work in
the interface yet: the driver reads my finger and libinput delivers the events,
but the coordinates arrive flipped. Everything under `works` in `device.json`
is something I saw on this tablet. Everything else stays in `missing`.

## The tablet

| | |
|---|---|
| Model | realme Pad RMP2103 (LTE). The Wi-Fi model is RMP2102 and will use codename `realme-rmp2102` |
| Product | RMP2103EEA (Europe, EUEX) |
| Device name | RE54C1L1 |
| SoC | MediaTek MT8786V/CA, MT6768 platform |
| CPU / GPU | 2x Cortex-A75 + 6x Cortex-A55 / Mali-G52 MC2 (Panfrost in mainline) |
| RAM / storage | 4 GB / 64 GB eMMC |
| Screen | 10.4 inch, 1200 x 2000 at 60 Hz |
| Panel | Himax HX83, stock name `hx83_hdp_dsi_vdo_txd`, video mode |
| Touch | Himax HX83102E (noflash) on SPI2, `himax,hx83102e_nf`. The vendor `gt9886` firmware files do not match the live device tree |
| Charging | SGM41510 on i2c5 0x6b, WT6670F USB PD on i2c7 0x37 |
| PMIC | mt6358 |
| Wi-Fi / Bluetooth | MediaTek MT6631, no mainline driver |
| Stock | Android 11, build `RMP2103_11_A.18`, kernel 4.14.186 |
| Bootloader | Unlocked (verified boot orange), rooted with Magisk v31.1 on a patched `boot` |

I read these values from the tablet itself with root and adb, not from a spec
sheet.

## What works

- **Boot**: mainline kernel 7.4.0-rc6-next boots from the `boot` partition. lk
  starts it directly, there is no lk2nd. The boot image is `boot.img`; the board
  DTB and the patches in `kernel/` are inside it.
- **Display**: panel Himax HX83 at 1200 x 2000, 60 Hz.
- **Backlight**: brightness goes through the panel DCS commands 0x51 and 0x52
  with the stock exponential LUT (max normal 3604). Off and on follow the stock
  Android 11 deep sleep sequences; I ran the cycle twice and both went clean.
- **Cheip OS shell**: cheip-shell 0.6.42 on an Alpine 3.25 aarch64 rootfs in the
  `cache` partition (400 MB, ext4), with `SLINT_BACKEND=linuxkms-software`,
  `LIBSEAT_BACKEND=noop` and `SLINT_SCALE_FACTOR=2` (600 x 1000 logical pixels).
  I looked at the menu on the tablet with scale 2 and it fits well.
- **Hardware keys**: Volume + and Volume - show the volume HUD. Holding Power
  for 600 ms opens the power menu (Power off, Restart, Lock, Screenshot).
- **Touch input path**: the driver loads `FW_HX83102E_TXD.bin` and enables
  sensing. libinput opens the device and receives real Touch DOWN, UP and MOTION
  events at 600 x 1000. A tap closes the full-screen power menu scrim, so Touch
  reaches Slint and runs its callbacks. The mapping is still wrong: the touch is
  read starting at the USB-C edge and the far end does nothing. Because of that
  touch stays in `missing`.

## What I tried

The full log is in `experimentos.md` (E1 to E97) and the per experiment reports
for E71 to E97 are in `reportes/`. `progreso.md` has a short summary of what I
tried, what happened, what failed and what is left.

- Boot bring-up (E1 to E36): lk checks the boot header and applies the dtbo
  overlays, so the DTS needed the symbols and reserved memory that lk expects. I
  removed the ramoops conflict, got the USB serial gadget, the eMMC, pstore logs
  in `expdb`, DSI and OVL, and then the panel and backlight.
- Display and backlight (E71 to E92): the stock firmware sets brightness through
  the panel DCS 0x51. The SGM37604A never answered on I2C, so I dropped it and
  used the panel backlight instead. Off/on follows the stock deep sleep
  sequences.
- Touch (E78 to E97): I wrote the Himax HX83102E driver, put its firmware in the
  initramfs, traced libinput with an LD_PRELOAD library and measured the
  transformed coordinates. E97 showed that a tap reaches Slint through the
  power menu scrim. The E97 logs stayed in the tablet cache and I have not
  extracted them yet.
- Next (E98): recover those logs (restore only Android boot, read the cache),
  run a controlled orientation test, and try `touchscreen-inverted-y` in the
  touch node of the DTS. If that is not it, try `touchscreen-inverted-x` or
  `touchscreen-swapped-x-y`. The driver uses `touchscreen_report_pos()`, which
  already honours those properties.

## Install

These are the steps I ran on my tablet. Back up first. They replace the contents
of `boot` and `cache`; if you lose the stock images you lose the way back to
Android. I keep my stock `boot.img` and `cache.img` from before the tests.

1. Unlock the bootloader and keep a copy of the stock `boot` and `cache`
   images somewhere safe.
2. `adb reboot bootloader`
3. `fastboot flash boot boot.img`
   The boot image for this port is called `boot.img`.
4. `fastboot flash cache cache.img`
   In my tests this was a 400 MB ext4 image with the Alpine/Cheip aarch64 rootfs
   and cheip-shell, built locally. The cloud "Port images" workflow does not
   build the aarch64 Cheip packages yet.
5. `fastboot reboot`

To go back to Android, flash the stock boot and cache images again:

```sh
fastboot flash boot stock-boot.img
fastboot flash cache stock-cache.img
fastboot reboot
```

The userdata install in `install.json` (`fastboot flash userdata
realme-rmp2103.img`) has not been tested end to end. I keep it there as the
standard install for later. This model has no lk2nd: the realme lk starts the
kernel from `boot` directly.

## Kernel

The kernel is mainline 7.4.0-rc6 from mt6768-mainline/linux, pinned to commit
`3691632d783d102dda1b201378ad84b2cc276d45`. The tarball of that commit has
sha512 `b741a3ff56b45f6f818be7f0cacab50f20dd3ffe637d6392731094dab06b212173dad337a65d11100b318df564b014deca024327fc5e9a43c6cbc037f74dad54`.
`build.sh` fetches that exact commit, checks the sha512 before building, adds
the seven patches in `kernel/` and the config in
`kernel/config-realme-rmp2103.aarch64`. The same hash is written in
`kernel/README.md` and in the APKBUILD.

## Layout

| Part | Where |
|---|---|
| Device package | `device-realme-rmp2103/` (`deviceinfo`, `kernel-cmdline.conf`, `APKBUILD`) |
| Kernel package | `pmaports/linux-realme-rmp2103/APKBUILD` |
| Kernel patches and config | `kernel/` |
| Build script | `build.sh <pmaports-dir> <repo-dir>` |
| Device data | `device.json`, `install.json` |
| Board DTS | `mt6768-realme-rmp2103.dts`, `mt6768-realme-rmp2103-lk-compat.dtsi` |
| History | `experimentos.md`, `progreso.md`, `reportes/` |
| Photos | `evidencias/` |

## Known issues

- Touch mapping is wrong (E97): touches read from the USB-C edge and the far end
  does nothing. Touch stays in `missing` until E98.
- Wi-Fi and Bluetooth (MT6631) have no mainline driver.
- The SGM41510 charger and the WT6670F PD controller have no mainline driver.
- Audio, GPU (Mali-G52 / Panfrost), suspend, rotation and camera are not done.
- USB networking is not tested. The USB gadget enumerates in the initramfs.
- The cloud CI build of the aarch64 Cheip packages is not green yet. My tests
  use a local aarch64 rootfs in the `cache` partition.
