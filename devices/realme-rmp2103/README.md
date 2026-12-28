# realme Pad (RMP2103)

Cheip OS runs on my realme Pad RMP2103. The shell starts, the panel lights up,
brightness and the hardware keys work. Touch works after setting
`touchscreen-inverted-y` (E98) and `touchscreen-inverted-x` (E99) in the
touch node. After E100 to E105 the shell runs on the Mali-G52 GPU (Panfrost
and femtovg) with CPU and GPU clocks raised, and it feels smooth. Wi-Fi and
Bluetooth (MT6631) bring up `wlan0` and `hci0` and scan in E106, but the
rootfs still lacks the user-space layer (NetworkManager, BlueZ, cheip-helper).
Auto-rotation is not available: the sensors sit behind MediaTek's SCP sensor
hub with proprietary firmware and no mainline driver. Anything listed in
`works` in `device.json` is something I saw on this tablet; everything else
is in `missing`.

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
| Wi-Fi / Bluetooth | MediaTek MT6631; works with the vendor gen4m and WMT modules ported in E106, user-space layer pending |
| Stock | Android 11, build `RMP2103_11_A.18`, kernel 4.14.186 |
| Bootloader | Unlocked (verified boot orange), rooted with Magisk v31.1 on a patched `boot` |

I read these values from the tablet with root and adb.

## What works

- **Boot**: mainline kernel 7.4.0-rc6-next starts from the `boot` partition.
  lk boots it directly, without lk2nd. The boot image is `boot.img`, with the
  board DTB and the patches in `kernel/` inside.
- **Display**: Himax HX83 panel at 1200 x 2000, 60 Hz.
- **Backlight**: brightness uses panel DCS commands 0x51 and 0x52 with the
  stock exponential LUT (max normal 3604). Off and on follow the stock Android
  11 deep sleep sequences; two off/on cycles ran clean.
- **Cheip OS shell**: cheip-shell 0.6.42 on an Alpine 3.25 aarch64 rootfs in
  the `cache` partition (400 MB, ext4), with `LIBSEAT_BACKEND=noop` and
  `SLINT_SCALE_FACTOR=2` (600 x 1000 logical pixels). The menu fits well at
  scale 2. Since E103 and E105 it renders with `linuxkms-femtovg` on the GPU,
  with CPU in `performance` and the GPU fixed at 950 MHz; the user called it
  "muy fluida! genial".
- **GPU**: Mali-G52 MC2 with Panfrost (E102), supply `mt6358_vgpu_reg`, plus
  `libLLVM.so.23.1` for Mesa gallium.
- **CPU frequency**: mediatek-cpufreq probes once the CPU and CCI nodes have
  `proc-supply` (E101).
- **Wi-Fi and Bluetooth (driver level)**: E106 loads twelve vendor modules
  and the `/etc/penny-*` tools from `/etc/cheip-conn.sh`. `wlan0` comes up
  with MAC `00:08:22:78:c5:fb` and `iw scan` lists 24 BSS from 10 networks;
  `hci0` reports HCI 5.1, BD_ADDR `00:00:46:76:63:01` and answers inquiry and
  LE scan. A cosmetic `dev_addr_check` warning appears on `wlan0 up`. The
  shell UI still cannot connect because NetworkManager, BlueZ and
  `cheip-helper` are not in the rootfs (E107).
- **Hardware keys**: Volume + and Volume - show the volume HUD. Holding Power
  for 600 ms opens the power menu (Power off, Restart, Lock, Screenshot).
- **Touch**: the driver loads `FW_HX83102E_TXD.bin` and enables sensing. The
  touch node sets `touchscreen-inverted-y` and `touchscreen-inverted-x`; with
  both, taps, swipes and icons land where I touch (E99). The test ran with an
  LD_PRELOAD trace and a raw event reader that made the shell laggy, so a
  clean run without instrumentation is still pending.

## What I tried

`experimentos.md` has the full log (E1 to E106), `reportes/` has the reports
for E71 to E106, and `progreso.md` summarizes each phase, what failed and what
is left.

- Boot bring-up (E1 to E36): lk checks the boot header and applies the dtbo
  overlays, so the DTS needs the symbols and reserved memory lk expects. After
  removing the ramoops conflict I got the USB serial gadget, the eMMC, pstore
  logs in `expdb`, DSI and OVL, then the panel and backlight.
- Display and backlight (E71 to E92): the stock firmware sets brightness through
  panel DCS 0x51. The SGM37604A never answered on I2C, so I dropped it and used
  the panel backlight. Off and on follow the stock deep sleep sequences.
- Touch (E78 to E99): I wrote the Himax HX83102E driver, put its firmware in the
  initramfs, traced libinput with an LD_PRELOAD library and measured the
  transformed coordinates. In E97 a tap reached Slint through the power menu
  scrim. E98 added `touchscreen-inverted-y` and recovered the E97 logs from
  the cache; that first boot showed no image because the repo DTS still had
  the old SGM backlight property, so E98b also synced the DTS with the tested
  E92 tree. With Y inverted the vertical axis matched but the horizontal one
  did not. E99 added `touchscreen-inverted-x`; the user then reported that
  touch works well. The driver calls `touchscreen_report_pos()`, which
  honours those properties.
- Smoothness (E100 to E105): E100 confirmed the E99 lag was the tracing. E101
  added `proc-supply` to the CPU/CCI nodes so cpufreq works; E102 enabled
  Panfrost with `mali-supply`; E103 added `libLLVM.so.23.1` so femtovg renders
  on the GPU; E104 set the CPU governor to `performance`; E105 pinned the GPU
  at 950 MHz and trimmed the rootfs. The user confirmed it feels smooth.
- Connectivity (E106): ported the vendor connectivity modules and `/etc/penny-*`
  helpers. Load order matters: `penny-wmtd-init` right after `wmt_drv`, then
  the Bluetooth and WLAN modules. Wi-Fi scans and HCI responds. `xkb` was
  restored after E105. Auto-rotation remains out of reach (SCP sensor hub).
- Next (E107): user-space Wi-Fi/Bluetooth layer for the shell UI, then USB
  networking and the standard install.

## Install

These are the steps I ran on my tablet. Back up first: they overwrite `boot`
and `cache`, and without the stock images there is no way back to Android. I
keep my stock `boot.img` and `cache.img` from before the tests.

1. Unlock the bootloader and save the stock `boot` and `cache` images
   somewhere safe.
2. `adb reboot bootloader`
3. `fastboot flash boot boot.img`
4. `fastboot flash cache cache.img`
   In my tests this was a 400 MB ext4 image with the Alpine/Cheip aarch64 rootfs
   and cheip-shell, built locally. The cloud "Port images" workflow does not
   build the aarch64 Cheip packages yet.
5. `fastboot reboot`

To go back to Android, flash the stock images again:

```sh
fastboot flash boot stock-boot.img
fastboot flash cache stock-cache.img
fastboot reboot
```

The userdata install in `install.json` (`fastboot flash userdata
realme-rmp2103.img`) has not been tested end to end. I keep it there as the
standard install for later.

## Kernel

The kernel is mainline 7.4.0-rc6 from mt6768-mainline/linux, pinned to commit
`3691632d783d102dda1b201378ad84b2cc276d45`. The tarball of that commit has
sha512 `b741a3ff56b45f6f818be7f0cacab50f20dd3ffe637d6392731094dab06b212173dad337a65d11100b318df564b014deca024327fc5e9a43c6cbc037f74dad54`.
`build.sh` fetches that commit, checks the sha512 before building, adds the
seven patches in `kernel/` and the config in
`kernel/config-realme-rmp2103.aarch64`. The hash is also in `kernel/README.md`
and in the APKBUILD.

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

- Touch works with both axes inverted (E99). The E98 and E99 runs used
  LD_PRELOAD tracing and a raw event reader; without them the lag should go
  down, but that has not been measured yet.
- Wi-Fi and Bluetooth (MT6631) have no mainline driver.
- The SGM41510 charger and the WT6670F PD controller have no mainline driver.
- Audio, GPU (Mali-G52 / Panfrost), suspend, rotation and camera are not done.
- USB networking is not tested. The USB gadget enumerates in the initramfs.
- The cloud CI build of the aarch64 Cheip packages is not green yet. My tests
  use a local aarch64 rootfs in the `cache` partition.
