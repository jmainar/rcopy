# rcopy — Copiador masivo de archivos para Windows

`rcopy.exe` es una aplicación de consola nativa para **Windows 11** (compatible con
`cmd.exe` clásico y Windows Terminal) diseñada para copiar **muchos archivos**
(millones de archivos pequeños + archivos grandes) desde un directorio de un disco
hacia otro disco, con máxima eficiencia, fiabilidad, progreso en tiempo real y
resumen final de errores. Toda la interfaz está en español.

## Requisitos

- Windows 10/11 x64.
- Para compilar: [Rust](https://rustup.rs) estable con target `x86_64-pc-windows-msvc`
  y **Visual Studio 2022 Build Tools** con la carga de trabajo
  *"Desarrollo para el escritorio con C++"* (MSVC v143 + SDK de Windows).

Instalación del toolchain si falta:

```bat
winget install --id Rustlang.Rustup -e --accept-source-agreements --accept-package-agreements
```

## Compilación

```bat
cargo test
cargo build --release
```

El binario queda en **`target\release\rcopy.exe`** (perfil release con
`opt-level = 3`, `lto = true`, `codegen-units = 1`, `strip = true`).

## Uso

```
rcopy.exe <origen> <destino> [opciones]
```

| Opción | Descripción |
|---|---|
| `--exclude <PATRON>` | Patrón glob/nombre a excluir (repetible) |
| `--verify` | Verifica cada archivo copiado con hash BLAKE3 |
| `--profile <PERFIL>` | `auto` (defecto), `nvme`, `ssd`, `hdd`, `usb`, `network` |
| `--threads <N>` | Sobrescribe el total de hilos de copia (1–64) |
| `--retries <N>` | Reintentos ante errores transitorios (defecto: 3) |
| `--retry-delay-ms <MS>` | Backoff exponencial inicial en ms (defecto: 500) |
| `--log-file <RUTA>` | Log de archivos fallidos (defecto: `rcopy_errores_<fecha>.log`) |
| `--log-format <FORMATO>` | `txt` (defecto), `csv` o `json` |
| `--no-color` | Desactiva colores/ANSI (salida ASCII limpia) |
| `-h, --help` / `-V, --version` | Ayuda y versión en español |

### Ejemplos reales en `cmd.exe`

Copia básica (autodetección de discos):

```bat
rcopy.exe D:\Datos E:\Respaldo\Datos
```

Copia con verificación de integridad BLAKE3:

```bat
rcopy.exe D:\Datos E:\Respaldo\Datos --verify
```

Excluyendo temporales y dependencias:

```bat
rcopy.exe D:\Proyecto E:\Respaldo\Proyecto --exclude "*.tmp" --exclude "node_modules" --exclude "target/**"
```

Destino en un disco mecánico (concurrencia conservadora):

```bat
rcopy.exe D:\Datos F:\Respaldo --profile hdd
```

Log de errores en JSON para procesarlo después:

```bat
rcopy.exe D:\Datos E:\Respaldo --log-format json --log-file E:\errores_copia.json
```

Unidad USB o recurso de red con reintentos pacientes:

```bat
rcopy.exe D:\Datos G:\Respaldo --profile usb --retries 5 --retry-delay-ms 1000
rcopy.exe D:\Datos \\servidor\respaldo --profile network
```

Salida limpia para redirección a archivo (sin ANSI):

```bat
rcopy.exe D:\Datos E:\Respaldo --no-color > copia.log
```

### Códigos de salida

| Código | Significado |
|---|---|
| `0` | Copia completada sin fallos |
| `1` | Hubo archivos fallidos (ver log de errores) |
| `2` | Error fatal de argumentos/rutas |
| `130` | Cancelado por el usuario (Ctrl+C) |

## Cómo funciona

### Concurrencia adaptativa al disco

El cuello de botella real es el **I/O de disco, no la CPU**: lanzar 32 hilos sobre
un HDD o un USB empeora el rendimiento (*seek thrashing*). Por eso `rcopy`
autodetecta el medio de origen y destino con Win32 (`GetDriveTypeW` +
`IOCTL_STORAGE_QUERY_PROPERTY`: *seek penalty* para HDD vs SSD y tipo de bus para
NVMe) y aplica la configuración del **medio más lento** de los dos:

| Perfil | Hilos pequeños | Hilos grandes | Buffer |
|---|---|---|---|
| `nvme` | 12 | 3 | 4 MB |
| `ssd` | 8 | 2 | 2 MB |
| `hdd` | 2 | 1 (secuencial) | 4 MB |
| `usb` | 3 | 1 | 2 MB |
| `network` | 6 | 2 | 2 MB (backoff más paciente) |

`--profile` fuerza un perfil y `--threads` fija el total de hilos (repartidos
entre las dos colas, siempre al menos 1 por cola).

### Dos colas: pequeños y grandes

Los archivos `< 1 MB` van a una cola con muchos workers; los `>= 1 MB` a otra con
pocos workers y buffers grandes. Así, un archivo de 50 GB no bloquea la copia de
miles de archivos pequeños. Las colas están acotadas (contrapresión) y cada worker
reutiliza su buffer: cero asignaciones por archivo.

### Copia incremental inteligente

- Destino inexistente → copiar.
- Mismo tamaño **y** misma fecha de modificación → omitir. En NTFS la comparación
  es exacta (100 ns); en FAT/exFAT/SMB se usa tolerancia de 2 segundos (la
  granularidad real de esos sistemas de archivos).
- Tamaño distinto o marca de tiempo diferente → sobrescribir.

### Garantías sobre el directorio de origen

- El origen se abre **solo en lectura** (`GENERIC_READ`); `rcopy` nunca escribe,
  renombra, borra ni cambia atributos ni fechas de nada que esté dentro del origen.
  Los archivos temporales `.rcopy.part`, el renombre atómico y los atributos se
  aplican únicamente en el destino.
- Se rechazan con código de salida `2` las rutas solapadas (comparando sin
  distinguir mayúsculas): origen = destino, destino dentro del origen (evita la
  copia recursiva) y **origen dentro del destino** (p. ej. `rcopy D:\a\b D:\a`),
  porque el mapeo relativo podría escribir dentro del propio origen.
- Única excepción explícita: si se indica `--log-file` apuntando dentro del origen
  y hay archivos fallidos, se crea allí el log solicitado. El log automático se
  crea en el directorio actual.

### Fiabilidad

- Escritura a `<destino>.rcopy.part` en el mismo directorio y **renombre atómico**
  (`MoveFileExW` con reemplazo): nunca queda un destino a medias.
- Preservación de fechas de **creación y modificación** con `SetFileTime`.
- Archivos de solo lectura/ocultos/sistema se manejan sin fallar innecesariamente.
- `--verify`: BLAKE3 en streaming (usa AVX2 automáticamente en el Ryzen 9 5950X)
  del origen y del temporal escrito; si no coinciden, se borra el `.part` y se reintenta.
- Reintentos con backoff exponencial ante errores transitorios
  (`ERROR_SHARING_VIOLATION`, `ERROR_LOCK_VIOLATION`, `ERROR_NETNAME_DELETED`,
  `ERROR_UNEXP_NET_ERR`, `ERROR_SEM_TIMEOUT`).
- `Ctrl+C` hace una cancelación ordenada: los workers borran sus propios
  `.rcopy.part` y los archivos ya completados no se tocan. Un **segundo `Ctrl+C`**
  fuerza la salida inmediata (código 130) por si una E/S no responde.
- Atributos del origen (solo-lectura, oculto, sistema, archivo) se propagan al
  destino; un destino previo de solo lectura se reemplaza sin fallar y, si el
  renombre fallara, se le restaura su atributo.
- Puntos de reparto: se omiten enlaces simbólicos y *junctions* (y se contabilizan);
  los archivos de OneDrive (Files On-Demand), comprimidos WOF o deduplicados **no**
  son enlaces y se copian con normalidad.
- Rutas largas `\\?\` (> 260 caracteres) y UNC `\\?\UNC\servidor\recurso\...`.
- `--exclude` acepta patrones con `/` o con `\` (`"sub\*.tmp"`), sin distinguir
  mayúsculas.

### Progreso y resumen

Un hilo de interfaz desacoplado (~10 Hz) lee contadores atómicos: barra global por
bytes, velocidad actual y media (MB/s y archivos/s), ETA, contadores (copiados,
omitidos, excluidos, enlaces, errores, reintentos) y archivo en curso. Detecta
soporte ANSI (`ENABLE_VIRTUAL_TERMINAL_PROCESSING`) y el tamaño real de la ventana:
cada línea se recorta al ancho de la consola para que un `cmd.exe` clásico de 80
columnas no haga *wrap* y descuadre el redibujado. Sin soporte ANSI, con una
ventana demasiado baja, con `--no-color` o con salida redirigida usa texto ASCII
limpio (una línea de estado cada 2 s, sin secuencias de control). Al final imprime un resumen
completo y, si hubo fallos, genera el log en `txt`, `csv` o `json` con ruta origen,
ruta destino, intentos, código de error Win32 y descripción legible.

## Estructura del código

```
src/
  main.rs      arranque, Ctrl+C, coordinación y códigos de salida
  cli.rs       argumentos en español y validación
  paths.rs     normalización \\?\ y UNC, visualización legible
  storage.rs   detección de medio (Win32) y configuración de concurrencia
  scanner.rs   FindFirstFileExW + globset + incremental + colas pequeños/grandes
  copier.rs    copia atómica, BLAKE3, reintentos, limpieza de .part
  progress.rs  interfaz ~10 Hz con atómicos, ANSI/ASCII, resumen final
  report.rs    informes txt/csv/json de archivos fallidos
tests/
  integracion.rs  tests de integración y extremo a extremo del binario
```

## Pruebas

```bat
cargo test
```

Cubre: normalización de rutas (normales, largas > 260, UNC), lógica incremental
(incluida tolerancia FAT), filtros `--exclude`, copia atómica con preservación de
timestamps y atributos, limpieza de `.rcopy.part` en fallo/cancelación (sin tocar
temporales ajenos), verificación BLAKE3, informes txt/csv/json, rutas solapadas y
comprobación de que el árbol de origen queda idéntico (tamaño, mtime, atributos y
contenido) tras una copia real con `--verify`.
