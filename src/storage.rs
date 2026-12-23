//! Detección del tipo de medio (Win32) y cálculo de la configuración de
//! concurrencia / buffer según el perfil más lento entre origen y destino.

use std::path::Path;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, GetDriveTypeW, GetVolumeInformationW, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows_sys::Win32::System::WindowsProgramming::{
    DRIVE_CDROM, DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOTE, DRIVE_REMOVABLE,
};
use windows_sys::Win32::System::Ioctl::{
    DEVICE_SEEK_PENALTY_DESCRIPTOR, IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery,
    STORAGE_DEVICE_DESCRIPTOR, STORAGE_PROPERTY_QUERY, StorageDeviceProperty,
    StorageDeviceSeekPenaltyProperty,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

use crate::paths::{is_unc, root_of, to_wide};

/// Valores de `STORAGE_DEVICE_DESCRIPTOR.BusType` (STORAGE_BUS_TYPE).
const BUS_TYPE_USB: i32 = 7;
const BUS_TYPE_NVME: i32 = 17;

/// Tolerancia de 2 s en unidades de 100 ns (granularidad de FAT/exFAT/SMB).
const DOS_SEGUNDOS: i64 = 20_000_000;

/// Tipo de medio de almacenamiento.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Nvme,
    Ssd,
    Hdd,
    Usb,
    Network,
}

impl MediaKind {
    /// Nombre legible en español.
    pub fn nombre(self) -> &'static str {
        match self {
            MediaKind::Nvme => "NVMe",
            MediaKind::Ssd => "SSD",
            MediaKind::Hdd => "HDD",
            MediaKind::Usb => "USB",
            MediaKind::Network => "red",
        }
    }

    /// Orden de lentitud: a mayor valor, más lento / más sensible a la concurrencia.
    fn rank(self) -> u8 {
        match self {
            MediaKind::Nvme => 0,
            MediaKind::Ssd => 1,
            MediaKind::Hdd => 2,
            MediaKind::Usb => 3,
            MediaKind::Network => 4,
        }
    }
}

/// Elige el medio más lento de los dos (el cuello de botella real).
pub fn slower(a: MediaKind, b: MediaKind) -> MediaKind {
    if a.rank() >= b.rank() {
        a
    } else {
        b
    }
}

/// Configuración de copia derivada del perfil.
#[derive(Copy, Clone, Debug)]
pub struct CopyConfig {
    pub small_threads: usize,
    pub large_threads: usize,
    pub buffer_size: usize,
    /// Multiplicador del backoff (la red es más paciente).
    pub retry_multiplier: u64,
}

const MB: usize = 1024 * 1024;

pub fn config_for(kind: MediaKind) -> CopyConfig {
    match kind {
        MediaKind::Nvme => CopyConfig {
            small_threads: 12,
            large_threads: 3,
            buffer_size: 4 * MB,
            retry_multiplier: 1,
        },
        MediaKind::Ssd => CopyConfig {
            small_threads: 8,
            large_threads: 2,
            buffer_size: 2 * MB,
            retry_multiplier: 1,
        },
        MediaKind::Hdd => CopyConfig {
            small_threads: 2,
            large_threads: 1,
            buffer_size: 4 * MB,
            retry_multiplier: 1,
        },
        MediaKind::Usb => CopyConfig {
            small_threads: 3,
            large_threads: 1,
            buffer_size: 2 * MB,
            retry_multiplier: 1,
        },
        MediaKind::Network => CopyConfig {
            small_threads: 6,
            large_threads: 2,
            buffer_size: 2 * MB,
            retry_multiplier: 2,
        },
    }
}

/// Aplica `--threads N` como total de hilos: se reserva una parte para
/// archivos grandes (máx. la del perfil) y el resto para pequeños.
/// Siempre queda al menos 1 hilo por cola (con N=1 se usa 1+1 para que
/// ninguna de las dos colas quede sin consumidor).
pub fn apply_threads_override(cfg: &mut CopyConfig, total: u32) {
    let total = total.max(2) as usize;
    let large = cfg.large_threads.min(total / 4).max(1).min(total - 1);
    cfg.large_threads = large;
    cfg.small_threads = total - large;
}

/// Detecta el tipo de medio de una ruta (ya normalizada o no).
pub fn detect(path: &Path) -> MediaKind {
    if is_unc(path) {
        return MediaKind::Network;
    }
    let root = match root_of(path) {
        Some(r) => r,
        None => return MediaKind::Hdd, // conservador
    };
    if root.starts_with(r"\\") {
        return MediaKind::Network;
    }
    let drive_type = unsafe { GetDriveTypeW(to_wide(&root).as_ptr()) };
    match drive_type {
        DRIVE_REMOTE => MediaKind::Network,
        DRIVE_REMOVABLE | DRIVE_CDROM => MediaKind::Usb,
        DRIVE_RAMDISK => MediaKind::Nvme,
        DRIVE_FIXED => probe_fixed(&root),
        _ => MediaKind::Hdd, // desconocido: conservador
    }
}

/// Clasifica el medio a partir de lo que respondieron las IOCTL:
/// - `bus_type`: `BusType` del descriptor, o `None` si la consulta falló.
/// - `seek_penalty`: `Some(true)` = mecánico, `Some(false)` = sin penalización,
///   `None` = la consulta falló (se asume HDD, conservador).
///
/// El bus manda para USB y NVMe: una unidad USB (aunque el firmware la
/// presente como disco fijo o sin penalización de búsqueda) o un NVMe (aunque
/// la consulta de penalización falle) se detectan igualmente.
pub fn classify_bus(bus_type: Option<i32>, seek_penalty: Option<bool>) -> MediaKind {
    match bus_type {
        Some(BUS_TYPE_USB) => return MediaKind::Usb,
        Some(BUS_TYPE_NVME) => return MediaKind::Nvme,
        _ => {}
    }
    match seek_penalty {
        Some(true) => MediaKind::Hdd,
        Some(false) => MediaKind::Ssd,
        None => MediaKind::Hdd,
    }
}

/// Consulta al volumen físico: descriptor de bus (USB/NVMe/...) y
/// penalización de búsqueda (HDD vs SSD).
fn probe_fixed(root: &str) -> MediaKind {
    let letter = root.chars().next().unwrap_or('C');
    let volume = format!(r"\\.\{letter}:");
    let h = unsafe {
        CreateFileW(
            to_wide(&volume).as_ptr(),
            0, // sin acceso de lectura/escritura: basta para las IOCTL de consulta
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE || h.is_null() {
        // Sin permisos o sin handle de volumen (p. ej. sin privilegios,
        // unidades virtuales raras): perfil conservador de HDD.
        return MediaKind::Hdd;
    }
    let result = unsafe { query_media(h) };
    unsafe {
        CloseHandle(h);
    }
    result
}

unsafe fn query_media(h: HANDLE) -> MediaKind {
    // 1) Tipo de bus: basta por sí solo para USB y NVMe.
    let bus = query_bus_type(h);
    if bus == Some(BUS_TYPE_USB) || bus == Some(BUS_TYPE_NVME) {
        return classify_bus(bus, None);
    }
    // 2) Para el resto (SATA, SAS, RAID, virtual...): penalización de búsqueda.
    let penalty = query_seek_penalty(h);
    classify_bus(bus, penalty)
}

/// Devuelve `STORAGE_DEVICE_DESCRIPTOR.BusType`, o `None` si la IOCTL falla
/// (por ejemplo, por falta de permisos sobre el volumen).
unsafe fn query_bus_type(h: HANDLE) -> Option<i32> {
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    // Buffer alineado a u32 con holgura para el descriptor y sus cadenas.
    let mut buf = [0u32; 256];
    let mut returned: u32 = 0;
    let ok = DeviceIoControl(
        h,
        IOCTL_STORAGE_QUERY_PROPERTY,
        &query as *const _ as *const std::ffi::c_void,
        std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
        buf.as_mut_ptr() as *mut std::ffi::c_void,
        std::mem::size_of_val(&buf) as u32,
        &mut returned,
        std::ptr::null_mut(),
    );
    if ok == 0 || (returned as usize) < std::mem::size_of::<STORAGE_DEVICE_DESCRIPTOR>() {
        return None;
    }
    let desc = &*(buf.as_ptr() as *const STORAGE_DEVICE_DESCRIPTOR);
    Some(desc.BusType as i32)
}

/// `Some(true)` si el dispositivo declara penalización de búsqueda (HDD),
/// `Some(false)` si no (SSD), `None` si la IOCTL falla.
unsafe fn query_seek_penalty(h: HANDLE) -> Option<bool> {
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceSeekPenaltyProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    let mut seek = DEVICE_SEEK_PENALTY_DESCRIPTOR {
        Version: 0,
        Size: 0,
        IncursSeekPenalty: 0,
    };
    let mut returned: u32 = 0;
    let ok = DeviceIoControl(
        h,
        IOCTL_STORAGE_QUERY_PROPERTY,
        &query as *const _ as *const std::ffi::c_void,
        std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
        &mut seek as *mut _ as *mut std::ffi::c_void,
        std::mem::size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() as u32,
        &mut returned,
        std::ptr::null_mut(),
    );
    if ok == 0 {
        return None;
    }
    Some(seek.IncursSeekPenalty != 0)
}

/// Tolerancia de comparación de mtime para un nombre de sistema de archivos.
/// FAT/exFAT guardan marcas con granularidad de 2 s; NTFS/ReFS son exactos.
pub fn tolerance_for_fs(fs_name: &str) -> i64 {
    match fs_name.to_ascii_uppercase().as_str() {
        "FAT" | "FAT12" | "FAT16" | "FAT32" | "EXFAT" => DOS_SEGUNDOS,
        _ => 0,
    }
}

/// Tolerancia de comparación de mtime en unidades de 100 ns para la ruta de
/// destino: 2 s si es FAT/exFAT o un recurso de red (UNC o unidad mapeada),
/// 0 (exacta) en NTFS/ReFS.
pub fn fs_tolerance(path: &Path) -> i64 {
    if is_unc(path) {
        return DOS_SEGUNDOS;
    }
    let root = match root_of(path) {
        Some(r) => r,
        None => return DOS_SEGUNDOS,
    };
    if root.starts_with(r"\\") {
        return DOS_SEGUNDOS;
    }
    // Una unidad de red mapeada (p. ej. Z:\ -> \\servidor\recurso) también es SMB.
    let drive_type = unsafe { GetDriveTypeW(to_wide(&root).as_ptr()) };
    if drive_type == DRIVE_REMOTE {
        return DOS_SEGUNDOS;
    }
    let mut fs_name = [0u16; 64];
    let ok = unsafe {
        GetVolumeInformationW(
            to_wide(&root).as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    };
    if ok == 0 {
        return DOS_SEGUNDOS; // conservador
    }
    tolerance_for_fs(&crate::paths::from_wide(&fs_name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn el_mas_lento_gana() {
        assert_eq!(slower(MediaKind::Nvme, MediaKind::Hdd), MediaKind::Hdd);
        assert_eq!(slower(MediaKind::Ssd, MediaKind::Network), MediaKind::Network);
        assert_eq!(slower(MediaKind::Usb, MediaKind::Hdd), MediaKind::Usb);
        assert_eq!(slower(MediaKind::Nvme, MediaKind::Nvme), MediaKind::Nvme);
    }

    #[test]
    fn configuraciones_conservadoras() {
        let hdd = config_for(MediaKind::Hdd);
        assert!(hdd.small_threads <= 2);
        assert_eq!(hdd.large_threads, 1);
        assert!(hdd.buffer_size >= 4 * MB);

        let nvme = config_for(MediaKind::Nvme);
        assert!(nvme.small_threads >= 12);
        assert!(nvme.large_threads >= 2);

        let usb = config_for(MediaKind::Usb);
        assert!(usb.small_threads <= 3);
        assert_eq!(usb.large_threads, 1);

        let net = config_for(MediaKind::Network);
        assert!(net.retry_multiplier > 1);
    }

    #[test]
    fn override_de_hilos() {
        let mut cfg = config_for(MediaKind::Nvme);
        apply_threads_override(&mut cfg, 8);
        assert_eq!(cfg.small_threads + cfg.large_threads, 8);
        assert!(cfg.large_threads >= 1);

        let mut cfg = config_for(MediaKind::Hdd);
        apply_threads_override(&mut cfg, 1);
        assert_eq!(cfg.small_threads, 1);
        assert_eq!(cfg.large_threads, 1);
    }

    #[test]
    fn clasificacion_por_bus_y_penalizacion() {
        // USB: manda el bus, aunque el firmware diga "disco fijo" o no
        // declare penalización de búsqueda.
        assert_eq!(classify_bus(Some(BUS_TYPE_USB), Some(false)), MediaKind::Usb);
        assert_eq!(classify_bus(Some(BUS_TYPE_USB), Some(true)), MediaKind::Usb);
        assert_eq!(classify_bus(Some(BUS_TYPE_USB), None), MediaKind::Usb);
        // NVMe: aunque la consulta de penalización falle.
        assert_eq!(classify_bus(Some(BUS_TYPE_NVME), None), MediaKind::Nvme);
        // SATA (11) y otros: decide la penalización de búsqueda.
        assert_eq!(classify_bus(Some(11), Some(false)), MediaKind::Ssd);
        assert_eq!(classify_bus(Some(11), Some(true)), MediaKind::Hdd);
        // Sin datos o consulta fallida: conservador (HDD).
        assert_eq!(classify_bus(None, None), MediaKind::Hdd);
        assert_eq!(classify_bus(Some(14), None), MediaKind::Hdd); // virtual sin datos
        assert_eq!(classify_bus(Some(14), Some(false)), MediaKind::Ssd);
        assert_eq!(classify_bus(Some(8), Some(false)), MediaKind::Ssd); // RAID de SSD
    }

    #[test]
    fn tolerancia_segun_sistema_de_archivos() {
        assert_eq!(tolerance_for_fs("FAT32"), DOS_SEGUNDOS);
        assert_eq!(tolerance_for_fs("fat"), DOS_SEGUNDOS);
        assert_eq!(tolerance_for_fs("exFAT"), DOS_SEGUNDOS);
        assert_eq!(tolerance_for_fs("NTFS"), 0);
        assert_eq!(tolerance_for_fs("ReFS"), 0);
    }

    #[test]
    fn tolerancia_red_y_local() {
        // UNC y UNC extendida -> 2 s siempre
        assert_eq!(fs_tolerance(Path::new(r"\\servidor\recurso\dir")), DOS_SEGUNDOS);
        assert_eq!(
            fs_tolerance(Path::new(r"\\?\UNC\servidor\recurso\dir")),
            DOS_SEGUNDOS
        );
        // Unidad local del sistema (NTFS normalmente): exacta o conservadora,
        // pero nunca falla.
        let t = fs_tolerance(Path::new(r"C:\Windows"));
        assert!(t == 0 || t == DOS_SEGUNDOS);
    }

    #[test]
    fn deteccion_no_falla_en_unidad_del_sistema() {
        // En cualquier máquina Windows debe devolver algo sin pánico.
        let k = detect(Path::new(r"C:\Windows"));
        assert!(matches!(
            k,
            MediaKind::Nvme | MediaKind::Ssd | MediaKind::Hdd | MediaKind::Usb | MediaKind::Network
        ));
        assert_eq!(detect(Path::new(r"\\servidor\recurso")), MediaKind::Network);
        assert_eq!(
            detect(Path::new(r"\\?\UNC\servidor\recurso\x")),
            MediaKind::Network
        );
        assert_eq!(
            detect(Path::new(r"\\?\unc\servidor\recurso\x")),
            MediaKind::Network
        );
    }
}
