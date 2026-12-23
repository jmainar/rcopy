//! Definición de argumentos CLI (100 % en español) y validación.

use std::path::{Path, PathBuf};

use clap::{ArgAction, Parser, ValueEnum};

use crate::paths;

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum Profile {
    /// Detecta automáticamente el tipo de disco de origen y destino
    Auto,
    /// SSD NVMe: máxima concurrencia
    Nvme,
    /// SSD SATA
    Ssd,
    /// Disco mecánico: concurrencia mínima, buffers grandes
    Hdd,
    /// Unidad USB / extraíble
    Usb,
    /// Recurso de red (SMB)
    Network,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum LogFormat {
    Txt,
    Csv,
    Json,
}

#[derive(Parser, Debug)]
#[command(
    name = "rcopy",
    version,
    about = "Copia masiva de archivos entre discos con progreso en tiempo real, reintentos y verificación BLAKE3.",
    disable_help_flag = true,
    disable_version_flag = true,
    help_template = "{name} {version}\n{about}\n\nUSO:\n    {usage}\n\nARGUMENTOS:\n{positionals}\n\nOPCIONES:\n{options}\n"
)]
pub struct Args {
    /// Directorio de origen (disco A)
    pub origen: PathBuf,

    /// Directorio de destino (disco B); se crea si no existe
    pub destino: PathBuf,

    /// Patrón glob/nombre a excluir (repetible; ej. --exclude "*.tmp" --exclude "node_modules")
    #[arg(long, value_name = "PATRON")]
    pub exclude: Vec<String>,

    /// Verifica la integridad de cada archivo copiado con hash BLAKE3
    #[arg(long)]
    pub verify: bool,

    /// Perfil de E/S: auto, nvme, ssd, hdd, usb o network (por defecto: auto)
    #[arg(
        long,
        value_enum,
        default_value = "auto",
        value_name = "PERFIL",
        hide_possible_values = true,
        hide_default_value = true
    )]
    pub profile: Profile,

    /// Sobrescribe el número total de hilos de copia (1-64)
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..=64))]
    pub threads: Option<u32>,

    /// Reintentos ante errores transitorios o archivos bloqueados, 0-10 (por defecto: 3)
    #[arg(long, default_value_t = 3, value_name = "N", hide_default_value = true, value_parser = clap::value_parser!(u32).range(0..=10))]
    pub retries: u32,

    /// Espera inicial del backoff exponencial entre reintentos, en ms (por defecto: 500)
    #[arg(long, default_value_t = 500, value_name = "MS", hide_default_value = true, value_parser = clap::value_parser!(u64).range(0..=60000))]
    pub retry_delay_ms: u64,

    /// Ruta del log de archivos fallidos (por defecto: rcopy_errores_<fecha>.log en el directorio actual)
    #[arg(long, value_name = "RUTA")]
    pub log_file: Option<PathBuf>,

    /// Formato del log de errores: txt, csv o json (por defecto: txt)
    #[arg(
        long,
        value_enum,
        default_value = "txt",
        value_name = "FORMATO",
        hide_possible_values = true,
        hide_default_value = true
    )]
    pub log_format: LogFormat,

    /// Desactiva colores y secuencias ANSI (salida ASCII limpia)
    #[arg(long)]
    pub no_color: bool,

    /// Muestra esta ayuda
    #[arg(short = 'h', long = "help", action = ArgAction::Help)]
    pub help: Option<bool>,

    /// Muestra la versión
    #[arg(short = 'V', long = "version", action = ArgAction::Version)]
    pub version: Option<bool>,
}

/// Rutas validadas y normalizadas (con prefijo extendido `\\?\`).
pub struct Validated {
    pub src: PathBuf,
    pub dst: PathBuf,
}

/// Valida origen/destino y normaliza las rutas. Devuelve mensajes en español.
pub fn validate(args: &Args) -> Result<Validated, String> {
    let src = paths::normalize(&args.origen)
        .map_err(|e| format!("no se pudo normalizar la ruta de origen: {e}"))?;
    let dst = paths::normalize(&args.destino)
        .map_err(|e| format!("no se pudo normalizar la ruta de destino: {e}"))?;

    let meta = std::fs::metadata(&src)
        .map_err(|e| format!("no se puede acceder al origen '{}': {e}", paths::display(&src)))?;
    if !meta.is_dir() {
        return Err(format!(
            "el origen '{}' no es un directorio",
            paths::display(&src)
        ));
    }

    // Comparación sin distinguir mayúsculas: Windows no las distingue, y un
    // destino "dentro" del origen con otro uso de mayúsculas provocaría una
    // copia recursiva sobre sí misma.
    if paths::same_path(&src, &dst) {
        return Err("el origen y el destino son el mismo directorio".to_string());
    }
    if paths::is_within(&dst, &src) {
        return Err(format!(
            "el destino '{}' está dentro del origen '{}': copia recursiva no permitida",
            paths::display(&dst),
            paths::display(&src)
        ));
    }
    // Origen dentro del destino (p. ej. destino = carpeta padre del origen):
    // el mapeo relativo puede hacer que el destino de un archivo caiga dentro
    // del propio origen y lo modifique. Se rechaza cualquier solapamiento.
    if paths::is_within(&src, &dst) {
        return Err(format!(
            "el origen '{}' está dentro del destino '{}': rutas solapadas no permitidas (el origen no debe modificarse)",
            paths::display(&src),
            paths::display(&dst)
        ));
    }

    std::fs::create_dir_all(&dst)
        .map_err(|e| format!("no se pudo crear el destino '{}': {e}", paths::display(&dst)))?;

    Ok(Validated { src, dst })
}

/// Nombre automático del log: rcopy_errores_<YYYYMMDD_HHMMSS>.log
pub fn auto_log_name() -> String {
    let mut st = windows_sys::Win32::Foundation::SYSTEMTIME {
        wYear: 0,
        wMonth: 0,
        wDayOfWeek: 0,
        wDay: 0,
        wHour: 0,
        wMinute: 0,
        wSecond: 0,
        wMilliseconds: 0,
    };
    unsafe {
        windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut st);
    }
    format!(
        "rcopy_errores_{:04}{:02}{:02}_{:02}{:02}{:02}.log",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    )
}

/// Utilidad para acortar rutas mostradas en el progreso.
pub fn short_display(p: &Path, max: usize) -> String {
    let s = paths::display(p);
    if s.chars().count() <= max {
        return s;
    }
    let tail: String = s
        .chars()
        .rev()
        .take(max.saturating_sub(3))
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("...{tail}")
}
