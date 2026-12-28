# Progreso del port: realme Pad RMP2103

Resumen corto de lo que he intentado, lo que paso, lo que fallo y lo que queda.
El detalle esta en `experimentos.md` (E1..E97) y en `reportes/` (un informe por
experimento desde E71). Las fotos estan en `evidencias/`.

## Fases

| Fase | Experimentos | Que intente | Que paso | Estado |
|---|---|---|---|---|
| Arranque | E1..E16 | Meter un kernel mainline en `boot` con el `dtb` propio y el formato que espera `lk` | El `dtb` de fabrica pasaba y el mio no. Con `mt6768-realme-rmp2103-lk-compat.dtsi` (simbolos y reserved-memory que pide el dtbo), sin `ramoops` y con el nodo SCP en `disabled`, `lk` salta al kernel | Hecho, base del port |
| Consola y disco | E17..E23 | Ver algo del arranque y guardar el log | El PMIC necesita su IRQ de GPIO 144. Con `MUSB_PIO_ONLY` sale el COM USB (g_serial). El eMMC necesita los pines y el DVFSRC. Con `pstore_blk` en `expdb` se recupera el log completo | Hecho |
| Pantalla | E24..E26 | Enlazar DSI, OVL y el panel | `mipi_tx0` en `okay`, parche de `mtk-dvfsrc` y el panel HX83 en `panel-himax-hx83102`. `fb0` registrado y sin aviso de 60 Hz | Hecho (sin luz todavia) |
| Tactil, driver | E27..E32 | Driver Himax HX83102E en SPI2 y firmware | Faltaba `mediatek,pad-select` en `spi2`. Despues el firmware carga y el driver entrega eventos reales de toque. El evento `0xED` se recupera recargando el firmware | Hecho |
| Watchdog y rootfs | E33..E36 | Evitar el reinicio a los 31 s y arrancar desde `cache` | El watchdog se apaga con `WDIOS_DISABLECARD` y borrando el bit 16 de `MTK_WDT_REQ_MODE`. El init hace `switch_root` al rootfs ext4 de `cache` | Hecho |
| Tarjeta y otros | E37..E70 | Wi-Fi, Bluetooth, audio, carga, USB, I2C del SGM | El SGM37604A no contesta en I2C (varios buses, bit-bang, OCP, riel). La pantalla sigue negra porque el brillo no era por ahi. Wi-Fi/BT no tienen driver | Sin avance firme; se deja el SGM |
| Luz | E71..E92 | Secuencia de encendido del panel y brillo | Android 11 usa el brillo DCS del panel (0x51/0x52), no el SGM. Se anade LUT exponencial stock (max normal 3604) y las secuencias de deep sleep stock. Dos ciclos apagado/encendido limpios y la pantalla se ve | Hecho |
| Cheip OS | E93..E97 | cheip-shell 0.6.42 sobre rootfs Alpine/Cheip aarch64 en `cache` | La shell arranca, pinta a 1200x2000 y el usuario confirma que la escala 2 se ve bien. Teclas Volume y Power funcionan por evdev. El tactil recibe toques por libinput y el toque cierra el velo del menu de apagado (llega a Slint), pero la lectura empieza por el lado USB-C y el otro extremo no responde | Cheip OS carga; tactil mal orientado |

## Que fallo y por que

- El `dtb` propio no pasaba por `lk` hasta anadir los simbolos que pide el dtbo
  y quitar `ramoops` (chocaba con la reserva de `lk`).
- El PMIC `mt6358` reventaba sin la IRQ de GPIO 144.
- El SPI no creaba el hijo del tactil sin `mediatek,pad-select`.
- El SGM37604A nunca da ACK en I2C. El brillo real es DCS del panel.
- El primer `cheip-conn.sh` bloqueaba el init; se dejo en segundo plano.
- El tactil se lee al reves. El driver usa `touchscreen_report_pos()`, que
  respeta `touchscreen-inverted-x/y` y `touchscreen-swapped-x-y`, y el nodo
  tactil del patch 0007 no tiene ninguna de esas propiedades.

## Que queda

1. E98: recuperar los logs de E97 (restaurar solo el `boot` de Android, sin
   tocar `cache`, y leer el cache por `dd`).
2. Prueba controlada de orientacion y un cambio unico en el DTS:
   `touchscreen-inverted-y`. Si no, `touchscreen-inverted-x` o
   `touchscreen-swapped-x-y`.
3. USB networking (el gadget ya enumera en el initramfs), carga (SGM41510 y
   WT6670F), Wi-Fi/BT (MT6631 sin driver mainline), audio, GPU (Mali-G52 /
   Panfrost), suspend, rotacion y camara.
4. Instalacion estandar de `install.json` con la imagen de sistema, que no se
   ha probado de principio a fin. El build aarch64 en la nube todavia no esta
   verde; las pruebas usan un rootfs local en `cache`.

## Estado de la tablet

Quedo arrancada en Cheip OS con el boot E93 y el cache E97; Android sin
restaurar. Para volver a Android hace falta fastboot y flashear el `boot`
stock de mi respaldo, y el `cache` stock si hace falta.
