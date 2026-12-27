# E97 - traza con reloj + DRM + hilos: un toque cierra el menu de apagado; el tactil se lee desde el lado USB-C

- Fecha: 2026-12-27 (lanzado de noche) / 2026-12-28 (respuesta del usuario y cierre)
- Agente: B (pantalla/backlight/tactil), para Agente A
- Datos: **no extraidos**. La tablet quedo arrancada en Cheip OS; sin fastboot ni adb.
- Montaje: boot E93 (`eb80d1b8...`) + cache E97 (`9975c30a...` = cache-e75 limpio
  + `/etc/cheip-conn.sh` E97 + `/usr/lib/cheip-input-trace.so` v3 +
  `start-cheip.sh` con `LD_PRELOAD` y **SLINT_SCALE_FACTOR=2**).
- Cambio funcional: **ninguno**. Solo instrumentacion LD_PRELOAD pasiva:
  reloj CLOCK_MONOTONIC en ms, muestreo de eventos libinput (Touch 500/501/502/503,
  teclas 300) y de x/y_transformed, hook `ioctl` para DRM PAGE_FLIP (0xB0),
  DIRTYFB (0xB1) y ATOMIC (0xBC) hasta 6000 lineas, sondeo cada 1 s de
  `/proc/<pid>/task/*/comm` (hilo `haptic`), snapshots t0/10/20/32/final,
  captura de `/dev/input/event1` a `tactil.raw` (2000 eventos), sync cada 5 s,
  fin a n=40. Se mantiene la escala 2 validada en E96.
- `cheip-conn-e97.sh` verificado con `sh -n` y leido del inode; el bug de pid de
  E96 queda corregido (`pid="${p#/proc/}"`).

## Ejecucion
- `adb reboot bootloader` -> fastboot; `fastboot flash boot` E93 OKAY (0.73 s),
  `fastboot flash cache` E97 OKAY (sparse 3/3, 18.0 s), `fastboot reboot` OKAY.
- Gadget USB 0525 (CDC ACM) detectado a los 14 s del reinicio.
- El script trabaja ~48 s desde el arranque (t40) y termina.
- El usuario respondio despues; la tablet **sigue en Cheip OS** (no paso a fastboot).
- **No se leyo cache-e97-leido.img ni ninguno de los logs** (`e97-trace.log`,
  `e97-hilos.log`, `e97-estado-*.txt`, `e97-resumen.txt`, `tactil.raw`,
  `tactil.ddlog`, `dmesg.log`). Siguen en la particion cache de la tablet.
  Se pueden recuperar restaurando solo `boot` Android (el cache no se toca),
  esperando Android con root y haciendo `dd` del cache como en E94-E96.

## Respuesta del usuario (textual)
> "cheip os ya carga ... pero el tactil sigue sin ir, si toco un boton, aparece lo de
> reiniciar , apagar etc, y si toco arriba se quita el menu, es lo unico que se, y la
> lectura empieza de abajo , es decir donde esta su puerto tipo C, hacia el otro lado,
> el otro extremo no funciona nada."

Ademas: "hoy vamos a parar ya por aqui" y pide documentar y subir todo lo logrado.

## Lectura de la observacion
### Lo que si funciona (prueba nueva)
- "Lo de reiniciar, apagar etc" es el menu de apagado de cheip-shell
  (`shell/ui/main.slint:974-1012`: Apagar / Reiniciar / Bloquear / Captura).
  Se abre con la pulsacion larga del boton Power fisico (600 ms en `keys.rs` ->
  `controller.rs` `Key::PowerLong` -> `set_power_menu(true)`) o con el boton de
  encendido del panel de controles rapidos (`screens.slint:2281-2282`).
- Ese menu solo se cierra: (a) por el `TouchArea` a pantalla completa del velo
  (`main.slint:976`: `clicked => { Shell.power-menu = false; }`), (b) por el
  `TouchArea` de una pildora, o (c) con el boton Power otra vez
  (`controller.rs` `Key::Power`). No hay temporizador que lo cierre.
- Si el usuario lo cerro tocando la pantalla ("si toco arriba se quita el menu"),
  ese toque (DOWN + UP) llego a Slint, hizo hit-test sobre el velo y ejecuto un
  callback. **La cadena libinput -> i-slint-core Touch -> TouchArea -> callback
  funciona.** Esto descarta la hipotesis de E96 de que el despacho Touch estuviera
  roto o perdido en i-slint-core.
  (Salvedad: si "toco un boton" fue un toque en pantalla, no un boton fisico, y
  "arriba" era el panel de controles, la conclusion es la misma o mas fuerte.)

### Lo que sigue mal: orientacion / mapeo
- "La lectura empieza de abajo, es decir donde esta su puerto tipo C, hacia el otro
  lado; el otro extremo no funciona nada": el tactil solo parece responder en la
  zona baja de la pantalla (lado USB-C); hacia el otro extremo no reacciona.
- Tocar iconos del inicio no abre nada.
- **Hipotesis principal: el eje Y del tactil esta invertido respecto a la pantalla.**
  Con Y invertida:
  - tocar fisicamente la zona baja (USB-C) cae en la parte alta de la UI (reloj,
    widgets, iconos), que si tiene TouchArea -> "la lectura empieza de abajo";
  - tocar fisicamente la parte alta cae en la zona baja del inicio, vacia -> "el
    otro extremo no funciona nada";
  - el velo del menu de apagado cubre toda la pantalla -> tocar en cualquier sitio
    lo cierra (coherente con lo observado).
- Alternativas no descartadas: eje X invertido, ejes intercambiados o zona activa
  desplazada. La traza E97 y una prueba controlada lo distinguen.

## Evidencia en el codigo del port
- Driver tactil `kernel/0006-input-touchscreen-himax-hx83102e.patch`,
  `himax_process_event_point()`: lee `x` e `y` crudos del paquete y llama a
  `touchscreen_report_pos(ts->input_dev, &ts->props, x, y, true)`. Esa funcion
  del nucleo aplica `touchscreen-inverted-x`, `touchscreen-inverted-y` y
  `touchscreen-swapped-x-y` si estan en el DT.
- Nodo tactil (`kernel/0007-arm64-dts-mediatek-add-realme-rmp2103.patch`):
  `touchscreen-size-x = <1200>; touchscreen-size-y = <2000>;` y **ninguna**
  propiedad de inversion.
- DT de fabrica (`realme Pad RMP2103/dts/fabrica.dts`, touch@0):
  `touchpanel,panel-coords = 1200x2000`, `display-coords = 1200x2000`, sin
  propiedades de inversion; la orientacion la aplica alli el driver/framework de
  Android.
- Datos previos: E93 `tactil.raw` X 23..1174, Y 46..1826; E96 libinput con
  w=600 h=1000 dio x 184.5..587.5, y 11.0..996.0. Los eventos llegan y cubren
  todo el rango; lo que falta es comprobar a que extremo fisico corresponde cada
  valor (y=0 / y=max).

## Conclusion
- Cheip OS carga en la tablet con el rootfs Cheip/Alpine y la interfaz a escala 2.
- El toque llega a Slint y ejecuta callbacks (el menu de apagado se cierra al tocar).
- El fallo que queda es de **mapeo/orientacion** del tactil respecto a la pantalla
  (o una zona activa parcial), no del despacho libinput -> Slint.
- Los logs de E97 (reloj, DRM, hilo `haptic`, `tactil.raw` con tiempos) no se
  leyeron; quedan en el cache de la tablet.

## Siguiente (E98, para la proxima sesion)
1. Recuperar los logs de E97: restaurar solo `boot` Android E72
   (`backups/realme Pad RMP2103/respaldos-e72/boot-antes-e72.img`), NO tocar cache,
   esperar `sys.boot_completed=1`, `dd` del cache con root y extraer con
   `debugfs`. Ver en la traza: toques con reloj, ioctls DRM, hilo `haptic`,
   `tactil.raw`. Confirmar el cierre del power-menu.
2. Prueba controlada de orientacion: con la traza puesta, tocar puntos conocidos
   (p.ej. esquina superior derecha y esquina inferior izquierda) y comparar la
   coordenada cruda de `event1` y la transformada con la posicion fisica.
3. Cambio unico probable: `touchscreen-inverted-y;` en el nodo tactil del DTS
   (patch 0007 / dtb-custom) -> compilar boot, mismo cache, probar iconos del
   inicio. Si no, probar `touchscreen-inverted-x` o `touchscreen-swapped-x-y`.
4. No tocar hardware; mantener `SLINT_SCALE_FACTOR=2`.

## Nota de estado de la tablet
- Queda con boot E93 (Cheip OS) y cache E97 puestos. Para volver a Android:
  pasar a fastboot (Power + Vol -) y `fastboot flash boot` con el boot Android E72;
  el cache E97 se conserva hasta sobrescribirlo.
