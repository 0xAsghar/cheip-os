# E109 - Horizontal por defecto con sensor IIO simulado

- Fecha: 2026-12-28
- Autor: @vicentolabs
- Datos: work-e109/logs/
- Montaje: boot E102 + cache work-e109/cache-e109.img (sha256
  691d1466e04c1c550912367b6f50ba71b42c9cb8af62908d2c6b5df12fa414ad).
- Base: cache E108; cambios solo en el rootfs local, sin recompilar
  cheip-shell ni tocar el repo.

## Cambio funcional
- Raiz /usr/share/cheip-rmp2103/iio/iio:device0 con in_accel_x_raw=-1000,
  in_accel_y_raw=0, in_accel_z_raw=0 y name=rmp2103_fake_accel.
- /usr/local/bin/start-cheip.sh monta esa carpeta con bind sobre
  /sys/bus/iio/devices si no esta montada, y siembra
  /.local/share/cheip/data.json y /root/.local/share/cheip/data.json con
  prefs.autorotate=1 (y app_order, w_hero=1, widgets vacio) si no existen.
  Anade log de HOME, uid, nodos IIO y data.json.
- /etc/cheip-conn.sh E109 = E108 sin matar NetworkManager y con monitor en
  segundo plano cada 20 s (/var/log/e109-monitor.log, 60 iteraciones).
- La shell no se recompila: usa su ruta de autorrotacion existente. Con el
  sensor siempre a 90 grados y autorotate=1, el ajuste "Auto-rotate screen"
  queda como interruptor manual horizontal (on) / vertical (off).

## Resultado
- Arranque correcto: gadget USB 0525:a4a7 a los 15 s; backend
  linuxkms-femtovg, escala 2, Rendering at 1200x2000.
- mount: /dev/mmcblk0p45 /sys/bus/iio/devices ext4 rw,relatime; el shell
  encontro el sensor en /sys/bus/iio/devices/iio:device0.
- /var/log/cheip-shell.log: rotate: accelerometer at
  /sys/bus/iio/devices/iio:device0, rotate: x -1000 y 0 z 0 -> Some(90),
  rotate: screen at 90 grados. El giro a horizontal si ocurrio en la shell.
- Mas tarde, por inactividad (~30 s), la pantalla se apago y el log registro
  rotate: screen at 0 grados. No se llego a despertar la tablet, asi que no se
  observo la vuelta a 90 grados.
- /.local/share/cheip/data.json actualizado por la shell (577 B) conserva
  autorotate:"1" y anade qs_612:"1", ringer:"0", volume:"0.733", alarms:[] y
  cities:[]. La copia de /root quedo intacta (no se usa).
- Conectividad: NetworkManager, BlueZ y wpa_supplicant arrancaron y siguieron
  vivos; wlan0 disconnected, solo lo activo, sin conexiones NM y sin
  dispositivos BT emparejados. El monitor llego a i=5 (t=102 s).
- Usuario: no probo la orientacion ("no me fije") y luego dejo la tablet en
  fastboot. No hay confirmacion visual de horizontal, ni de que el tactil
  coincida, ni del interruptor "Auto-rotate screen"; tampoco se probo una
  conexion WPA real ni un emparejamiento BT.
- Avisos cosmeticos iguales que E108: WARN dev_addr_check al registrar
  wlan0/wlan1 y "python3: not found" en la linea 886 de cheip-helper.
- Espacio: 7229 bloques libres (28.2 MiB), e2fsck -fn rc=0. Para construir la
  imagen se libero en una copia el inodo 12 (orphan file de E108) antes de
  debugfs; e2fsck -fy limpio el bit 12 y el arbol nuevo quedo intacto.
- Android restaurado: boot E72, boot_completed=1 a los 12 s. Cache con el
  rootfs E109.

## Pendiente
- Confirmar en la tablet: horizontal al arrancar, tactil alineado y el ajuste
  Auto-rotate screen pasando de horizontal a vertical y viceversa.
- Probar conexion Wi-Fi real con contrasena escrita solo en la tablet y
  emparejamiento Bluetooth real.
- Autorotacion automatica real sigue sin driver mainline para el SCP de MTK.
