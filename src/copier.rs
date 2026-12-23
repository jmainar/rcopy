//! Motor de copia atómica y fiable: archivo temporal `.rcopy.part`,
//! preservación de tiempos, verificación BLAKE3, reintentos con backoff
//! exponencial y limpieza ante cancelación.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_CRC, ERROR_LOCK_VIOLATION,
    ERROR_NETNAME_DELETED, ERROR_PATH_NOT_FOUND, ERROR_SEM_TIMEOUT, ERROR_SHARING_VIOLATION,
    ERROR_UNEXP_NET_ERR, FILETIME, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, DeleteFileW, GetFileAttributesW, GetFileTime, MoveFileExW, ReadFile, SetFileAttributesW,
    SetFileTime, WriteFile, CREATE_ALWAYS, FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED,
    FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM, FILE_FLAG_SEQUENTIAL_SCAN, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_SHARE_DELETE, INVALID_FILE_ATTRIBUTES,
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, OPEN_EXISTING,
};

use crate::paths::{display, to_wide};
use crate::progress::Stats;
use crate::scanner::CopyJob;

/// Archivo que no se pudo copiar (para el informe final).
#[derive(Clone, Debug, Serialize)]
pub struct FailedFile {
    #[serde(rename = "origen")]
    pub src: String,
    #[serde(rename = "destino")]
    pub dst: String,
    #[serde(rename = "intentos")]
    pub attempts: u32,
    #[serde(rename = "codigo_error")]
    pub code: u32,
    #[serde(rename = "descripcion")]
    pub message: String,
}

/// Opciones del motor de copia.
#[derive(Clone, Debug)]
pub struct CopyOptions {
    pub verify: bool,
    pub retries: u32,
    pub retry_delay_ms: u64,
    pub retry_multiplier: u64,
}

/// Resultado de un intento de copia.
#[derive(Debug)]
pub enum CopyError {
    /// Error de Windows con código Win32.
    Win(u32),
    /// El hash BLAKE3 del destino no coincide con el del origen.
    VerifyMismatch,
    /// Cancelado por el usuario (Ctrl+C).
    Cancelled,
}

/// Resultado final tras reintentos.
#[derive(Debug)]
pub enum CopyFailure {
    Cancelled,
    Failed(FailedFile),
}

/// ¿Es un error transitorio que merece reintento?
pub fn is_transient(code: u32) -> bool {
    matches!(
        code,
        ERROR_SHARING_VIOLATION
            | ERROR_LOCK_VIOLATION
            | ERROR_NETNAME_DELETED
            | ERROR_UNEXP_NET_ERR
            | ERROR_SEM_TIMEOUT
    )
}

/// Descripción legible en español de un código de error Win32.
pub fn win_message(code: u32) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe {
        windows_sys::Win32::System::Diagnostics::Debug::FormatMessageW(
            windows_sys::Win32::System::Diagnostics::Debug::FORMAT_MESSAGE_FROM_SYSTEM
                | windows_sys::Win32::System::Diagnostics::Debug::FORMAT_MESSAGE_IGNORE_INSERTS,
            std::ptr::null(),
            code,
            0, // idioma del sistema (español si el Windows lo está)
            buf.as_mut_ptr(),
            buf.len() as u32,
            std::ptr::null(),
        )
    };
    if n == 0 {
        return format!("Error de Windows {code}");
    }
    crate::paths::from_wide(&buf[..n as usize])
        .trim_end_matches(['\r', '\n', ' '])
        .to_string()
}

/// Nombre simbólico del error (para el informe txt).
pub fn error_name(code: u32) -> Option<&'static str> {
    Some(match code {
        ERROR_SHARING_VIOLATION => "ERROR_SHARING_VIOLATION",
        ERROR_LOCK_VIOLATION => "ERROR_LOCK_VIOLATION",
        ERROR_NETNAME_DELETED => "ERROR_NETNAME_DELETED",
        ERROR_UNEXP_NET_ERR => "ERROR_UNEXP_NET_ERR",
        ERROR_SEM_TIMEOUT => "ERROR_SEM_TIMEOUT",
        ERROR_ACCESS_DENIED => "ERROR_ACCESS_DENIED",
        ERROR_PATH_NOT_FOUND => "ERROR_PATH_NOT_FOUND",
        ERROR_CRC => "ERROR_CRC (verificación BLAKE3)",
        _ => return None,
    })
}

/// Handle Win32 con cierre automático (RAII).
struct SafeHandle(HANDLE);
// HANDLE es un puntero opaco del sistema; es seguro enviarlo entre hilos.
unsafe impl Send for SafeHandle {}

impl SafeHandle {
    fn is_valid(&self) -> bool {
        !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE
    }
}

impl Drop for SafeHandle {
    fn drop(&mut self) {
        if self.is_valid() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

/// Guarda que borra el `.rcopy.part` si la copia no termina bien
/// (incluido Ctrl+C). Se desarma tras el renombre correcto.
struct PartGuard {
    path: Option<PathBuf>,
}

impl PartGuard {
    fn new(path: PathBuf) -> Self {
        PartGuard { path: Some(path) }
    }
    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for PartGuard {
    fn drop(&mut self) {
        if let Some(p) = &self.path {
            unsafe {
                DeleteFileW(to_wide(&p.to_string_lossy()).as_ptr());
            }
        }
    }
}

fn filetime_to_i64(ft: &FILETIME) -> i64 {
    ((ft.dwHighDateTime as i64) << 32) | ft.dwLowDateTime as i64
}

fn i64_to_filetime(v: i64) -> FILETIME {
    FILETIME {
        dwLowDateTime: v as u32,
        dwHighDateTime: (v >> 32) as u32,
    }
}

/// Tiempos (creación, último acceso, última escritura) en ticks de 100 ns.
pub fn file_times(path: &Path) -> std::io::Result<(i64, i64, i64)> {
    let h = unsafe {
        CreateFileW(
            to_wide(&path.to_string_lossy()).as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_SEQUENTIAL_SCAN,
            std::ptr::null_mut(),
        )
    };
    if h.is_null() || h == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    let h = SafeHandle(h);
    let mut c = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let mut a = c;
    let mut w = c;
    if unsafe { GetFileTime(h.0, &mut c, &mut a, &mut w) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((filetime_to_i64(&c), filetime_to_i64(&a), filetime_to_i64(&w)))
}

/// Fija tiempos de creación y/o escritura (ticks de 100 ns). Útil en tests.
pub fn set_file_times(path: &Path, creation: Option<i64>, last_write: Option<i64>) -> std::io::Result<()> {
    let h = unsafe {
        CreateFileW(
            to_wide(&path.to_string_lossy()).as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if h.is_null() || h == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    let h = SafeHandle(h);
    let c = creation.map(i64_to_filetime);
    let w = last_write.map(i64_to_filetime);
    let ok = unsafe {
        SetFileTime(
            h.0,
            c.as_ref().map(|t| t as *const _).unwrap_or(std::ptr::null()),
            std::ptr::null(),
            w.as_ref().map(|t| t as *const _).unwrap_or(std::ptr::null()),
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Hash BLAKE3 en streaming de un archivo (reutiliza el buffer del worker).
pub fn hash_file(path: &Path, buffer: &mut [u8], stop: &AtomicBool) -> Result<blake3::Hash, CopyError> {
    let h = unsafe {
        CreateFileW(
            to_wide(&path.to_string_lossy()).as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_SEQUENTIAL_SCAN,
            std::ptr::null_mut(),
        )
    };
    if h.is_null() || h == INVALID_HANDLE_VALUE {
        return Err(CopyError::Win(unsafe { GetLastError() }));
    }
    let h = SafeHandle(h);
    let mut hasher = blake3::Hasher::new();
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(CopyError::Cancelled);
        }
        let mut read: u32 = 0;
        let ok = unsafe {
            ReadFile(
                h.0,
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                &mut read,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(CopyError::Win(unsafe { GetLastError() }));
        }
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read as usize]);
    }
    Ok(hasher.finalize())
}

/// Copia un archivo con reintentos. Actualiza estadísticas y, si falla de
/// forma definitiva, devuelve el registro para el informe de errores.
pub fn copy_with_retries(
    job: &CopyJob,
    opts: &CopyOptions,
    buffer: &mut Vec<u8>,
    stats: &Stats,
    failures: &Mutex<Vec<FailedFile>>,
    stop: &AtomicBool,
) -> Result<(), CopyFailure> {
    let mut attempt: u32 = 0;
    loop {
        attempt += 1;
        match copy_once(job, opts, buffer, stop) {
            Ok(bytes) => {
                stats.copied_files.fetch_add(1, Ordering::Relaxed);
                stats.copied_bytes.fetch_add(bytes, Ordering::Relaxed);
                return Ok(());
            }
            Err(CopyError::Cancelled) => return Err(CopyFailure::Cancelled),
            Err(e) => {
                let (code, message, retryable) = match &e {
                    CopyError::Win(c) => (*c, win_message(*c), is_transient(*c)),
                    CopyError::VerifyMismatch => (
                        ERROR_CRC,
                        "verificación BLAKE3 fallida: el hash del destino no coincide con el origen".to_string(),
                        true,
                    ),
                    CopyError::Cancelled => return Err(CopyFailure::Cancelled),
                };
                if retryable && attempt <= opts.retries {
                    // Si nos cancelaron mientras tanto, no contar como error.
                    if stop.load(Ordering::Relaxed) {
                        return Err(CopyFailure::Cancelled);
                    }
                    stats.retries.fetch_add(1, Ordering::Relaxed);
                    let delay = opts
                        .retry_delay_ms
                        .saturating_mul(1u64 << (attempt - 1).min(10))
                        .saturating_mul(opts.retry_multiplier)
                        .min(30_000);
                    if !sleep_interruptible(Duration::from_millis(delay), stop) {
                        return Err(CopyFailure::Cancelled);
                    }
                    continue;
                }
                if retryable && stop.load(Ordering::Relaxed) {
                    // Cancelado justo al agotar los reintentos: no registrar un
                    // fallo espurio en el informe.
                    return Err(CopyFailure::Cancelled);
                }
                let failed = FailedFile {
                    src: display(&job.src),
                    dst: display(&job.dst),
                    attempts: attempt,
                    code,
                    message,
                };
                stats.errors.fetch_add(1, Ordering::Relaxed);
                if let Ok(mut list) = failures.lock() {
                    list.push(failed.clone());
                }
                return Err(CopyFailure::Failed(failed));
            }
        }
    }
}

/// Duerme en tramos cortos; devuelve false si se canceló durante la espera.
fn sleep_interruptible(total: Duration, stop: &AtomicBool) -> bool {
    let step = Duration::from_millis(50);
    let mut left = total;
    while left > Duration::ZERO {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let t = left.min(step);
        std::thread::sleep(t);
        left = left.saturating_sub(t);
    }
    !stop.load(Ordering::Relaxed)
}

/// Un intento de copia: origen -> `.rcopy.part` -> renombre atómico.
/// Devuelve los bytes escritos. El `.part` se limpia ante cualquier fallo.
fn copy_once(
    job: &CopyJob,
    opts: &CopyOptions,
    buffer: &mut Vec<u8>,
    stop: &AtomicBool,
) -> Result<u64, CopyError> {
    if stop.load(Ordering::Relaxed) {
        return Err(CopyError::Cancelled);
    }

    // 1) Abrir origen (compartido para lectura: no bloqueamos a otros procesos).
    let src_h = unsafe {
        CreateFileW(
            to_wide(&job.src.to_string_lossy()).as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_SEQUENTIAL_SCAN,
            std::ptr::null_mut(),
        )
    };
    if src_h.is_null() || src_h == INVALID_HANDLE_VALUE {
        return Err(CopyError::Win(unsafe { GetLastError() }));
    }
    let src_h = SafeHandle(src_h);

    // 2) Crear el temporal en el mismo directorio del destino.
    let part_path = part_path_of(&job.dst);
    let dst_h = open_part_file(&part_path, &job.dst)?;
    // El guard solo se crea cuando el `.part` ya está abierto (es nuestro):
    // si la apertura falla (p. ej. otra instancia lo tiene abierto y el
    // sistema devuelve ERROR_SHARING_VIOLATION) no se borra nada ajeno.
    let mut guard = PartGuard::new(part_path.clone());
    copy_body(job, opts, buffer, stop, &src_h, dst_h, &part_path, &mut guard)
}

/// Abre (creando o truncando) el `.rcopy.part`. Si falta el directorio padre
/// lo crea y reintenta una vez (carrera con el escáner).
fn open_part_file(part_path: &Path, dst: &Path) -> Result<SafeHandle, CopyError> {
    let open = |p: &Path| unsafe {
        CreateFileW(
            to_wide(&p.to_string_lossy()).as_ptr(),
            GENERIC_WRITE,
            0,
            std::ptr::null(),
            CREATE_ALWAYS,
            FILE_FLAG_SEQUENTIAL_SCAN,
            std::ptr::null_mut(),
        )
    };
    let h = open(part_path);
    if !h.is_null() && h != INVALID_HANDLE_VALUE {
        return Ok(SafeHandle(h));
    }
    let code = unsafe { GetLastError() };
    if code == ERROR_PATH_NOT_FOUND {
        if let Some(parent) = dst.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let h2 = open(part_path);
        if !h2.is_null() && h2 != INVALID_HANDLE_VALUE {
            return Ok(SafeHandle(h2));
        }
        return Err(CopyError::Win(unsafe { GetLastError() }));
    }
    Err(CopyError::Win(code))
}

/// Atributos que se copian del origen al destino. Se excluyen atributos
/// especiales (directorio, punto de reparto, comprimido, cifrado, disperso,
/// etc.) que Win32 no permite fijar con `SetFileAttributesW` o que no deben
/// heredarse.
pub fn copiable_attrs(src_attrs: u32) -> u32 {
    const MASK: u32 = FILE_ATTRIBUTE_READONLY
        | FILE_ATTRIBUTE_HIDDEN
        | FILE_ATTRIBUTE_SYSTEM
        | FILE_ATTRIBUTE_ARCHIVE
        | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED;
    let masked = src_attrs & MASK;
    if masked == 0 {
        FILE_ATTRIBUTE_NORMAL
    } else {
        masked
    }
}

#[allow(clippy::too_many_arguments)]
fn copy_body(
    job: &CopyJob,
    opts: &CopyOptions,
    buffer: &mut Vec<u8>,
    stop: &AtomicBool,
    src_h: &SafeHandle,
    dst_h: SafeHandle,
    part_path: &Path,
    guard: &mut PartGuard,
) -> Result<u64, CopyError> {
    // 3) Bucle de lectura/escritura con buffer reutilizable.
    let mut hasher = if opts.verify {
        Some(blake3::Hasher::new())
    } else {
        None
    };
    let mut written: u64 = 0;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(CopyError::Cancelled); // el guard borra el .part
        }
        let mut read: u32 = 0;
        let ok = unsafe {
            ReadFile(
                src_h.0,
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                &mut read,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(CopyError::Win(unsafe { GetLastError() }));
        }
        if read == 0 {
            break;
        }
        let chunk = &buffer[..read as usize];
        if let Some(h) = hasher.as_mut() {
            h.update(chunk);
        }
        // WriteFile puede escribir parcialmente: bucle hasta completar.
        let mut off = 0usize;
        while off < chunk.len() {
            if stop.load(Ordering::Relaxed) {
                return Err(CopyError::Cancelled);
            }
            let mut done: u32 = 0;
            let ok = unsafe {
                WriteFile(
                    dst_h.0,
                    chunk[off..].as_ptr(),
                    (chunk.len() - off) as u32,
                    &mut done,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(CopyError::Win(unsafe { GetLastError() }));
            }
            if done == 0 {
                return Err(CopyError::Win(ERROR_ACCESS_DENIED));
            }
            off += done as usize;
        }
        written += read as u64;
    }

    // 4) Preservar creación + último acceso + última escritura con SetFileTime.
    let mut c = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let mut a = c;
    let mut w = c;
    if unsafe { GetFileTime(src_h.0, &mut c, &mut a, &mut w) } != 0 {
        unsafe {
            SetFileTime(dst_h.0, &c, &a, &w);
        }
    }

    // 5) Cerrar el temporal y aplicar atributos heredables del origen
    //    (oculto/sistema/archivo/...); el solo-lectura se aplica al final,
    //    cuando el archivo ya está en su nombre definitivo.
    let src_attrs = unsafe { GetFileAttributesW(to_wide(&job.src.to_string_lossy()).as_ptr()) };
    drop(dst_h); // el temporal ya está completo: soltar el handle exclusivo
    if src_attrs != INVALID_FILE_ATTRIBUTES {
        let mut part_attrs = copiable_attrs(src_attrs) & !FILE_ATTRIBUTE_READONLY;
        if part_attrs == 0 {
            part_attrs = FILE_ATTRIBUTE_NORMAL;
        }
        unsafe {
            SetFileAttributesW(to_wide(&part_path.to_string_lossy()).as_ptr(), part_attrs);
        }
    }

    // 6) Verificación BLAKE3 del temporal escrito (antes del renombre).
    if let Some(h) = hasher {
        let src_hash = h.finalize();
        let dst_hash = hash_file(part_path, buffer, stop)?;
        if src_hash != dst_hash {
            return Err(CopyError::VerifyMismatch); // el guard borra el .part
        }
    }

    // 7) Preparar el destino existente: si es de solo lectura, quitarlo
    //    temporalmente para poder reemplazarlo. Se guarda el valor original
    //    para restaurarlo si el renombre falla.
    let dst_attrs = unsafe { GetFileAttributesW(to_wide(&job.dst.to_string_lossy()).as_ptr()) };
    let mut restore_dst_attrs: Option<u32> = None;
    if dst_attrs != INVALID_FILE_ATTRIBUTES {
        if dst_attrs & FILE_ATTRIBUTE_DIRECTORY != 0 {
            return Err(CopyError::Win(ERROR_ACCESS_DENIED));
        }
        if dst_attrs & FILE_ATTRIBUTE_READONLY != 0 {
            let ok = unsafe {
                SetFileAttributesW(
                    to_wide(&job.dst.to_string_lossy()).as_ptr(),
                    dst_attrs & !FILE_ATTRIBUTE_READONLY,
                )
            };
            if ok == 0 {
                return Err(CopyError::Win(unsafe { GetLastError() }));
            }
            restore_dst_attrs = Some(dst_attrs);
        }
    }

    // 8) Renombre atómico con reemplazo (mismo volumen: MoveFileExW es atómico).
    let ok = unsafe {
        MoveFileExW(
            to_wide(&part_path.to_string_lossy()).as_ptr(),
            to_wide(&job.dst.to_string_lossy()).as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        let code = unsafe { GetLastError() };
        if let Some(orig) = restore_dst_attrs {
            // No se pudo reemplazar: devolver el solo-lectura al destino previo.
            unsafe {
                SetFileAttributesW(to_wide(&job.dst.to_string_lossy()).as_ptr(), orig);
            }
        }
        return Err(CopyError::Win(code));
    }
    guard.disarm();

    // 9) Aplicar los atributos copiables del origen al destino ya renombrado
    //    (solo-lectura, oculto, sistema, archivo, no indexado).
    if src_attrs != INVALID_FILE_ATTRIBUTES {
        let wanted = copiable_attrs(src_attrs);
        unsafe {
            SetFileAttributesW(to_wide(&job.dst.to_string_lossy()).as_ptr(), wanted);
        }
    }
    Ok(written)
}

/// Ruta del temporal: `<destino>.rcopy.part` en el mismo directorio.
pub fn part_path_of(dst: &Path) -> PathBuf {
    let mut s = dst.as_os_str().to_os_string();
    s.push(".rcopy.part");
    PathBuf::from(s)
}
