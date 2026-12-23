//! Escáner rápido con `FindFirstFileExW` (FindExInfoBasic + LARGE_FETCH),
//! filtros glob, comparación incremental y clasificación pequeños/grandes.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use crossbeam_channel::Sender;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_NO_MORE_FILES, FILETIME, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    FindClose, FindFirstFileExW, FindNextFileW, GetFileAttributesExW, FindExInfoBasic,
    FindExSearchNameMatch, GetFileExInfoStandard, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FIND_FIRST_EX_LARGE_FETCH, WIN32_FILE_ATTRIBUTE_DATA,
    WIN32_FIND_DATAW,
};

use crate::copier::FailedFile;
use crate::paths::{display, from_wide, to_wide};
use crate::progress::Stats;

/// Umbral de clasificación: < 1 MB = pequeño.
pub const SMALL_LIMIT: u64 = 1024 * 1024;

/// Etiquetas de punto de reparto (reparse point) que representan enlaces.
const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
const IO_REPARSE_TAG_LX_SYMLINK: u32 = 0xA000_001D;

/// ¿Es un enlace simbólico o una junction (y por tanto no debe seguirse)?
///
/// `FILE_ATTRIBUTE_REPARSE_POINT` también lo llevan archivos de OneDrive
/// (Files On-Demand), archivos comprimidos con WOF, deduplicados, etc.: esos
/// NO son enlaces y deben copiarse o recorrerse con normalidad.
pub fn is_link_reparse(attrs: u32, reparse_tag: u32, is_dir: bool) -> bool {
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        return false;
    }
    match reparse_tag {
        IO_REPARSE_TAG_SYMLINK | IO_REPARSE_TAG_LX_SYMLINK => true,
        IO_REPARSE_TAG_MOUNT_POINT => is_dir,
        _ => false,
    }
}

/// Trabajo de copia encolado por el escáner.
#[derive(Clone, Debug)]
pub struct CopyJob {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub size: u64,
}

/// Decisión incremental.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Copy,
    Skip,
}

/// Regla incremental:
/// - destino inexistente -> copiar
/// - mismo tamaño Y misma fecha de modificación (con tolerancia) -> omitir
/// - cualquier otra diferencia -> sobrescribir
pub fn decide_action(src_size: u64, src_mtime: i64, dst: Option<(u64, i64)>, tolerance: i64) -> Action {
    match dst {
        None => Action::Copy,
        Some((dsize, dmtime)) => {
            if dsize == src_size && (dmtime - src_mtime).abs() <= tolerance {
                Action::Skip
            } else {
                Action::Copy
            }
        }
    }
}

/// Filtros `--exclude` compilados con globset (insensibles a mayúsculas,
/// como corresponde a Windows). Se comparan contra el nombre de la entrada
/// y contra la ruta relativa con separadores `/`.
pub struct Excluder {
    set: GlobSet,
}

impl Excluder {
    pub fn new(patterns: &[String]) -> Result<Self, String> {
        let mut builder = GlobSetBuilder::new();
        for p in patterns {
            // Las rutas relativas que se comparan usan '/' como separador:
            // aceptar también patrones escritos al estilo Windows ("sub\\*.tmp").
            let normalized = p.replace('\\', "/");
            let glob = GlobBuilder::new(&normalized)
                .case_insensitive(true)
                .build()
                .map_err(|e| format!("patrón de exclusión inválido '{p}': {e}"))?;
            builder.add(glob);
        }
        let set = builder
            .build()
            .map_err(|e| format!("no se pudieron compilar los patrones de exclusión: {e}"))?;
        Ok(Excluder { set })
    }

    pub fn is_excluded(&self, name: &str, rel: &str) -> bool {
        !self.set.is_empty() && (self.set.is_match(name) || self.set.is_match(rel))
    }
}

fn filetime_to_i64(ft: &FILETIME) -> i64 {
    ((ft.dwHighDateTime as i64) << 32) | ft.dwLowDateTime as i64
}

/// Metadatos del destino para la comparación incremental (tamaño, mtime).
fn dst_meta(path: &Path) -> Option<(u64, i64)> {
    let mut data: WIN32_FILE_ATTRIBUTE_DATA = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        GetFileAttributesExW(
            to_wide(&path.to_string_lossy()).as_ptr(),
            GetFileExInfoStandard,
            &mut data as *mut _ as *mut std::ffi::c_void,
        )
    };
    if ok == 0 {
        return None;
    }
    if data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        // Un directorio donde debería haber un archivo: que el copier lo gestione.
        return Some((u64::MAX, 0));
    }
    let size = ((data.nFileSizeHigh as u64) << 32) | data.nFileSizeLow as u64;
    Some((size, filetime_to_i64(&data.ftLastWriteTime)))
}

/// Escanea `src` en profundidad y encola los archivos a copiar.
/// Los directorios de destino se crean durante el escaneo (una vez por
/// directorio, no por archivo). Los errores de directorios se registran
/// como fallos y el escaneo continúa.
#[allow(clippy::too_many_arguments)]
pub fn scan(
    src: &Path,
    dst: &Path,
    excluder: &Excluder,
    small_tx: &Sender<CopyJob>,
    large_tx: &Sender<CopyJob>,
    stats: &Stats,
    failures: &Mutex<Vec<FailedFile>>,
    stop: &AtomicBool,
    tolerance: i64,
) -> Result<(), String> {
    std::fs::create_dir_all(dst)
        .map_err(|e| format!("no se pudo crear el destino '{}': {e}", display(dst)))?;

    let mut stack: Vec<(PathBuf, PathBuf, String)> =
        vec![(src.to_path_buf(), dst.to_path_buf(), String::new())];

    while let Some((sdir, ddir, rel)) = stack.pop() {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        if let Err(e) = std::fs::create_dir_all(&ddir) {
            record_dir_failure(failures, stats, &sdir, &ddir, e.raw_os_error().unwrap_or(0) as u32);
            continue;
        }

        let pattern = sdir.join("*");
        let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
        let h = unsafe {
            FindFirstFileExW(
                to_wide(&pattern.to_string_lossy()).as_ptr(),
                FindExInfoBasic,
                &mut data as *mut _ as *mut std::ffi::c_void,
                FindExSearchNameMatch,
                std::ptr::null(),
                FIND_FIRST_EX_LARGE_FETCH,
            )
        };
        if h == INVALID_HANDLE_VALUE || h.is_null() {
            let code = unsafe { GetLastError() };
            record_dir_failure(failures, stats, &sdir, &ddir, code);
            continue;
        }

        loop {
            if stop.load(Ordering::Relaxed) {
                unsafe {
                    FindClose(h);
                }
                return Ok(());
            }
            let name = from_wide(&data.cFileName);
            if name != "." && name != ".." {
                let attrs = data.dwFileAttributes;
                let rel_child = if rel.is_empty() {
                    name.clone()
                } else {
                    format!("{rel}/{name}")
                };

                let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
                if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0
                    && is_link_reparse(attrs, data.dwReserved0, is_dir)
                {
                    // Enlaces simbólicos y junctions: omitir por defecto.
                    // Otros puntos de reparto (OneDrive/WOF/dedup) son datos
                    // normales y siguen el flujo habitual.
                    stats.links_skipped.fetch_add(1, Ordering::Relaxed);
                } else if excluder.is_excluded(&name, &rel_child) {
                    stats.excluded.fetch_add(1, Ordering::Relaxed);
                } else if is_dir {
                    stack.push((sdir.join(&name), ddir.join(&name), rel_child));
                } else {
                    let size = ((data.nFileSizeHigh as u64) << 32) | data.nFileSizeLow as u64;
                    let mtime = filetime_to_i64(&data.ftLastWriteTime);
                    let dst_file = ddir.join(&name);
                    match decide_action(size, mtime, dst_meta(&dst_file), tolerance) {
                        Action::Skip => {
                            stats.skipped_files.fetch_add(1, Ordering::Relaxed);
                            stats.skipped_bytes.fetch_add(size, Ordering::Relaxed);
                        }
                        Action::Copy => {
                            let job = CopyJob {
                                src: sdir.join(&name),
                                dst: dst_file,
                                size,
                            };
                            stats.total_files.fetch_add(1, Ordering::Relaxed);
                            stats.total_bytes.fetch_add(size, Ordering::Relaxed);
                            let tx = if size < SMALL_LIMIT { small_tx } else { large_tx };
                            if tx.send(job).is_err() {
                                // Workers cancelados: terminar el escaneo.
                                unsafe {
                                    FindClose(h);
                                }
                                return Ok(());
                            }
                        }
                    }
                }
            }

            let ok = unsafe { FindNextFileW(h, &mut data) };
            if ok == 0 {
                let code = unsafe { GetLastError() };
                if code != ERROR_NO_MORE_FILES {
                    record_dir_failure(failures, stats, &sdir, &ddir, code);
                }
                break;
            }
        }
        unsafe {
            FindClose(h);
        }
    }
    Ok(())
}

fn record_dir_failure(
    failures: &Mutex<Vec<FailedFile>>,
    stats: &Stats,
    sdir: &Path,
    ddir: &Path,
    code: u32,
) {
    stats.errors.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut list) = failures.lock() {
        list.push(FailedFile {
            src: display(sdir),
            dst: display(ddir),
            attempts: 1,
            code,
            message: format!(
                "no se pudo enumerar el directorio: {}",
                crate::copier::win_message(code)
            ),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOL_FAT: i64 = 20_000_000; // 2 s

    #[test]
    fn incremental_nuevo_se_copia() {
        assert_eq!(decide_action(100, 1_000, None, 0), Action::Copy);
    }

    #[test]
    fn incremental_igual_se_omite() {
        assert_eq!(decide_action(100, 1_000, Some((100, 1_000)), 0), Action::Skip);
    }

    #[test]
    fn incremental_distinto_tamano_se_sobrescribe() {
        assert_eq!(decide_action(100, 1_000, Some((200, 1_000)), 0), Action::Copy);
    }

    #[test]
    fn incremental_origen_mas_nuevo_se_sobrescribe() {
        assert_eq!(
            decide_action(100, 2_000, Some((100, 1_000)), 0),
            Action::Copy
        );
    }

    #[test]
    fn tolerancia_fat_dos_segundos() {
        // Diferencia de 1,5 s: se omite en FAT/exFAT/SMB.
        assert_eq!(
            decide_action(100, 15_000_000, Some((100, 0)), TOL_FAT),
            Action::Skip
        );
        // Diferencia de 3 s: se copia incluso con tolerancia.
        assert_eq!(
            decide_action(100, 30_000_000, Some((100, 0)), TOL_FAT),
            Action::Copy
        );
        // En NTFS (tolerancia 0) cualquier diferencia se copia.
        assert_eq!(decide_action(100, 1, Some((100, 0)), 0), Action::Copy);
    }

    #[test]
    fn exclusiones_glob() {
        let ex = Excluder::new(&["*.tmp".into(), "node_modules".into(), "build/**".into()])
            .expect("compilar patrones");
        assert!(ex.is_excluded("cosa.tmp", "cosa.tmp"));
        assert!(ex.is_excluded("COSA.TMP", "sub/COSA.TMP")); // insensible a mayúsculas
        assert!(!ex.is_excluded("cosa.txt", "cosa.txt"));
        assert!(ex.is_excluded("node_modules", "profundo/node_modules"));
        assert!(ex.is_excluded("x.js", "build/x.js"));
        assert!(!ex.is_excluded("x.js", "src/x.js"));
    }

    #[test]
    fn sin_patrones_no_excluye_nada() {
        let ex = Excluder::new(&[]).expect("vacío");
        assert!(!ex.is_excluded("loquesea.tmp", "loquesea.tmp"));
    }

    #[test]
    fn patron_invalido_da_error_en_espanol() {
        let r = Excluder::new(&["[invalido".into()]);
        assert!(r.is_err());
        assert!(r.err().map(|e| e.contains("patrón")).unwrap_or(false));
    }

    #[test]
    fn exclusion_con_barras_estilo_windows() {
        let ex = Excluder::new(&[r"sub\*.tmp".into(), r"carpeta\oculto".into()])
            .expect("compilar patrones");
        assert!(ex.is_excluded("x.tmp", "sub/x.tmp"));
        assert!(!ex.is_excluded("x.tmp", "otra/x.tmp"));
        assert!(ex.is_excluded("oculto", "carpeta/oculto"));
    }

    #[test]
    fn clasificacion_de_puntos_de_reparto() {
        const RP: u32 = FILE_ATTRIBUTE_REPARSE_POINT;
        const DIR: u32 = FILE_ATTRIBUTE_DIRECTORY;
        // Enlaces simbólicos (archivo y directorio) -> omitir
        assert!(is_link_reparse(RP, IO_REPARSE_TAG_SYMLINK, false));
        assert!(is_link_reparse(RP, IO_REPARSE_TAG_SYMLINK, true));
        // Junction -> omitir
        assert!(is_link_reparse(RP | DIR, IO_REPARSE_TAG_MOUNT_POINT, true));
        // Enlace simbólico de WSL -> omitir
        assert!(is_link_reparse(RP, IO_REPARSE_TAG_LX_SYMLINK, false));
        // OneDrive / WOF / dedup (etiquetas de datos) -> NO son enlaces
        assert!(!is_link_reparse(RP, 0x9000_001A, false)); // IO_REPARSE_TAG_CLOUD
        assert!(!is_link_reparse(RP, 0x8000_0017, false)); // IO_REPARSE_TAG_WOF
        assert!(!is_link_reparse(RP | DIR, 0x9000_001A, true)); // carpeta OneDrive
        // Un archivo normal nunca es enlace
        assert!(!is_link_reparse(0x20, 0, false));
        assert!(!is_link_reparse(DIR, 0, true));
    }
}
