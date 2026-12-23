//! Interfaz de progreso desacoplada (~10 Hz) con contadores atómicos,
//! detección de soporte ANSI y fallback ASCII limpio, más resumen final.

use std::collections::VecDeque;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::System::Console::{
    GetConsoleMode, GetConsoleScreenBufferInfo, GetStdHandle, SetConsoleMode,
    CONSOLE_SCREEN_BUFFER_INFO, ENABLE_VIRTUAL_TERMINAL_PROCESSING, STD_OUTPUT_HANDLE,
};

use crate::cli::short_display;

/// Contadores compartidos. Los workers solo hacen `fetch_add` (Relaxed):
/// el hilo de interfaz nunca frena el I/O.
#[derive(Default)]
pub struct Stats {
    pub total_files: AtomicU64,
    pub total_bytes: AtomicU64,
    pub copied_files: AtomicU64,
    pub copied_bytes: AtomicU64,
    pub skipped_files: AtomicU64,
    pub skipped_bytes: AtomicU64,
    pub excluded: AtomicU64,
    pub links_skipped: AtomicU64,
    pub errors: AtomicU64,
    pub retries: AtomicU64,
    pub scan_done: AtomicBool,
    /// Ruta del archivo en copia (se actualiza con try_lock: nunca bloquea).
    pub current: Mutex<String>,
}

/// Foto instantánea de los contadores.
#[derive(Clone, Copy, Default)]
pub struct Snapshot {
    pub total_files: u64,
    pub total_bytes: u64,
    pub copied_files: u64,
    pub copied_bytes: u64,
    pub skipped_files: u64,
    pub skipped_bytes: u64,
    pub excluded: u64,
    pub links_skipped: u64,
    pub errors: u64,
    pub retries: u64,
    pub scan_done: bool,
}

impl Snapshot {
    pub fn take(s: &Stats) -> Self {
        Snapshot {
            total_files: s.total_files.load(Ordering::Relaxed),
            total_bytes: s.total_bytes.load(Ordering::Relaxed),
            copied_files: s.copied_files.load(Ordering::Relaxed),
            copied_bytes: s.copied_bytes.load(Ordering::Relaxed),
            skipped_files: s.skipped_files.load(Ordering::Relaxed),
            skipped_bytes: s.skipped_bytes.load(Ordering::Relaxed),
            excluded: s.excluded.load(Ordering::Relaxed),
            links_skipped: s.links_skipped.load(Ordering::Relaxed),
            errors: s.errors.load(Ordering::Relaxed),
            retries: s.retries.load(Ordering::Relaxed),
            scan_done: s.scan_done.load(Ordering::Relaxed),
        }
    }
}

/// Capacidades de la consola.
#[derive(Copy, Clone)]
pub struct Ui {
    pub ansi: bool,
}

/// Tamaño (columnas, filas) de la ventana de consola, o `None` si la salida
/// no es una consola real (está redirigida a archivo/tubería).
fn console_window_size() -> Option<(usize, usize)> {
    unsafe {
        let h = GetStdHandle(STD_OUTPUT_HANDLE);
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut info: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
        if GetConsoleScreenBufferInfo(h, &mut info) == 0 {
            return None;
        }
        let w = (info.srWindow.Right - info.srWindow.Left + 1).max(1) as usize;
        let hgt = (info.srWindow.Bottom - info.srWindow.Top + 1).max(1) as usize;
        Some((w, hgt))
    }
}

/// Ancho de la ventana de consola en columnas (80 si no se puede determinar).
pub fn console_width() -> usize {
    console_window_size().map(|(w, _)| w).unwrap_or(80)
}

/// Ancho máximo de línea para la salida actual: una columna menos que la
/// ventana (para no provocar wrap en cmd.exe), o sin límite si está redirigida.
fn output_width() -> usize {
    match console_window_size() {
        Some((w, _)) => w.saturating_sub(1).max(20),
        None => usize::MAX,
    }
}

/// Detecta consola real (no redirigida) y habilita VT processing.
/// Devuelve true si se pueden usar secuencias ANSI y redibujar en el sitio.
pub fn init_console(no_color: bool) -> bool {
    if no_color {
        return false;
    }
    unsafe {
        let h = GetStdHandle(STD_OUTPUT_HANDLE);
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut mode: u32 = 0;
        if GetConsoleMode(h, &mut mode) == 0 {
            return false; // salida redirigida a archivo/tubería
        }
        if SetConsoleMode(h, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) == 0 {
            return false; // consola clásica sin soporte VT
        }
    }
    // El redibujado ANSI sube 4 líneas: con una ventana más baja (o sin
    // ventana real) no hay sitio fiable para hacerlo; usar el modo ASCII.
    matches!(console_window_size(), Some((_, rows)) if rows >= 5)
}

/// Número de caracteres visibles de una cadena, ignorando secuencias ANSI
/// CSI (p. ej. `\x1b[31m`, `\x1b[0m`, `\x1b[2K`).
fn visible_len(s: &str) -> usize {
    let mut n = 0usize;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.next() == Some('[') {
                for n2 in chars.by_ref() {
                    if n2.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else {
            n += 1;
        }
    }
    n
}

/// Recorta una línea a `width` columnas visibles como máximo, añadiendo
/// "..." si se truncó. Respeta las secuencias ANSI (no las parte) y cierra
/// con reset si la línea original tenía color. Con `width >= visible_len`
/// devuelve la línea intacta.
pub fn truncate_line(s: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if visible_len(s) <= width {
        return s.to_string();
    }
    let (budget, ellipsis) = if width > 3 {
        (width - 3, "...")
    } else {
        (width, "")
    };
    let mut out = String::with_capacity(s.len());
    let mut vis = 0usize;
    let mut truncated = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            out.push(c);
            if chars.peek() == Some(&'[') {
                if let Some(b) = chars.next() {
                    out.push(b);
                }
                for n in chars.by_ref() {
                    out.push(n);
                    if n.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        if vis >= budget {
            truncated = true;
            break;
        }
        out.push(c);
        vis += 1;
    }
    if truncated {
        out.push_str(ellipsis);
    }
    if s.contains('\x1b') {
        out.push_str("\x1b[0m");
    }
    out
}

/// Formato de bytes legible (base 1024).
pub fn human_bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{b} B")
    } else {
        format!("{v:.2} {}", UNITS[u])
    }
}

/// Entero con separador de miles (estilo español: 1.234.567).
pub fn fmt_count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push('.');
        }
        out.push(c);
    }
    out
}

/// Duración como hh:mm:ss (o mm:ss si < 1 h).
pub fn fmt_duration(d: Duration) -> String {
    let secs = d.as_secs();
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

fn paint(ui: &Ui, code: &str, text: &str) -> String {
    if ui.ansi {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

fn bar(ui: &Ui, frac: f64, width: usize) -> String {
    let filled = ((frac.clamp(0.0, 1.0)) * width as f64).round() as usize;
    let body = format!("{}{}", "#".repeat(filled), "-".repeat(width - filled));
    format!("[{}]", paint(ui, "32", &body))
}

/// Hilo de progreso: ~10 actualizaciones por segundo.
pub fn spawn(stats: Arc<Stats>, ui: Ui, done: Arc<AtomicBool>) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let start = Instant::now();
        let mut samples: VecDeque<(Instant, u64, u64)> = VecDeque::new();
        let mut first = true;
        let mut last_plain = Instant::now() - Duration::from_secs(2);
        let mut current = String::new();

        loop {
            if done.load(Ordering::Relaxed) {
                break;
            }
            let snap = Snapshot::take(&stats);
            let now = Instant::now();
            samples.push_back((now, snap.copied_bytes, snap.copied_files));
            while samples.len() > 2
                && now.duration_since(samples[0].0) > Duration::from_secs(2)
            {
                samples.pop_front();
            }

            // Velocidad actual: ventana móvil de ~2 s.
            let (cur_bps, cur_fps) = if let (Some(front), Some(back)) =
                (samples.front(), samples.back())
            {
                let dt = back.0.duration_since(front.0).as_secs_f64();
                if dt > 0.05 {
                    (
                        (back.1 - front.1) as f64 / dt,
                        (back.2 - front.2) as f64 / dt,
                    )
                } else {
                    (0.0, 0.0)
                }
            } else {
                (0.0, 0.0)
            };
            let elapsed = start.elapsed().as_secs_f64().max(0.001);
            let avg_bps = snap.copied_bytes as f64 / elapsed;
            let avg_fps = snap.copied_files as f64 / elapsed;

            let frac = if snap.total_bytes > 0 {
                snap.copied_bytes as f64 / snap.total_bytes as f64
            } else if snap.scan_done {
                1.0
            } else {
                0.0
            };
            let eta = if snap.scan_done && avg_bps > 1.0 {
                let rem = snap.total_bytes.saturating_sub(snap.copied_bytes);
                fmt_duration(Duration::from_secs_f64(rem as f64 / avg_bps))
            } else {
                "--:--".to_string()
            };

            if let Ok(g) = stats.current.try_lock() {
                current = g.clone();
            }
            // Ancho útil de la salida actual: evita que una línea larga haga
            // wrap en un cmd.exe de 80 columnas y descuadre el redibujado.
            let width = output_width();
            let actual = if current.is_empty() {
                if snap.scan_done {
                    "(finalizando...)".to_string()
                } else {
                    "escaneando directorios...".to_string()
                }
            } else {
                short_display(Path::new(&current), width.saturating_sub(10))
            };

            if ui.ansi {
                let mut out = String::with_capacity(512);
                if !first {
                    out.push_str("\x1b[4F"); // subir 4 líneas
                }
                let scan_tag = if snap.scan_done { "" } else { " (escaneando...)" };
                let l1 = format!(
                    "{} {:5.1}%  {}/{}  ({}/{} archivos){}",
                    bar(&ui, frac, 30),
                    frac * 100.0,
                    human_bytes(snap.copied_bytes),
                    human_bytes(snap.total_bytes),
                    fmt_count(snap.copied_files),
                    fmt_count(snap.total_files),
                    scan_tag
                );
                let l2 = format!(
                    "Velocidad: {:.1} MB/s (media {:.1} MB/s)  |  {:.0} archivos/s  |  ETA {}",
                    cur_bps / 1_048_576.0,
                    avg_bps / 1_048_576.0,
                    cur_fps,
                    eta
                );
                let err_txt = fmt_count(snap.errors);
                let err_col = if snap.errors > 0 { "31" } else { "32" };
                let l3 = format!(
                    "Copiados: {}  Omitidos: {}  Excluidos: {}  Enlaces: {}  Errores: {}  Reintentos: {}",
                    fmt_count(snap.copied_files),
                    fmt_count(snap.skipped_files),
                    fmt_count(snap.excluded),
                    fmt_count(snap.links_skipped),
                    paint(&ui, err_col, &err_txt),
                    fmt_count(snap.retries)
                );
                let l4 = format!("Actual: {}", paint(&ui, "36", &actual));
                for line in [l1, l2, l3, l4] {
                    out.push_str("\x1b[2K");
                    out.push_str(&truncate_line(&line, width));
                    out.push('\n');
                }
                let stdout = std::io::stdout();
                let mut lock = stdout.lock();
                let _ = lock.write_all(out.as_bytes());
                let _ = lock.flush();
                first = false;
            } else if last_plain.elapsed() >= Duration::from_secs(2) {
                // Fallback ASCII limpio (redirección o --no-color / sin ANSI):
                // una línea de estado cada 2 s, sin secuencias de control.
                let linea = format!(
                    "Progreso: {:5.1}% | {}/{} | {:.1} MB/s | {:.0} arch/s | copiados {} | omitidos {} | errores {}",
                    frac * 100.0,
                    human_bytes(snap.copied_bytes),
                    human_bytes(snap.total_bytes),
                    avg_bps / 1_048_576.0,
                    avg_fps,
                    fmt_count(snap.copied_files),
                    fmt_count(snap.skipped_files),
                    fmt_count(snap.errors)
                );
                println!("{}", truncate_line(&linea, width));
                last_plain = Instant::now();
            }

            std::thread::sleep(Duration::from_millis(100));
        }
    })
}

/// Resumen final claro en español.
#[allow(clippy::too_many_arguments)]
pub fn print_summary(
    ui: &Ui,
    snap: &Snapshot,
    elapsed: Duration,
    src: &Path,
    dst: &Path,
    log_path: Option<&Path>,
    cancelled: bool,
) {
    let estado = if cancelled {
        paint(ui, "33", "CANCELADO POR EL USUARIO")
    } else if snap.errors > 0 {
        paint(ui, "31", "COMPLETADO CON ERRORES")
    } else {
        paint(ui, "32", "COMPLETADO CORRECTAMENTE")
    };
    let elapsed_secs = elapsed.as_secs_f64().max(0.001);
    println!();
    println!("==================== RESUMEN DE RCOPY ====================");
    println!("Estado:                  {estado}");
    println!("Origen:                  {}", crate::paths::display(src));
    println!("Destino:                 {}", crate::paths::display(dst));
    println!("Tiempo total:            {}", fmt_duration(elapsed));
    println!(
        "Archivos copiados:       {} ({})",
        fmt_count(snap.copied_files),
        human_bytes(snap.copied_bytes)
    );
    println!(
        "Archivos omitidos:       {} (idénticos en destino)",
        fmt_count(snap.skipped_files)
    );
    println!(
        "Archivos excluidos:      {} (por --exclude)",
        fmt_count(snap.excluded)
    );
    println!(
        "Enlaces omitidos:        {} (symlinks/junctions)",
        fmt_count(snap.links_skipped)
    );
    println!("Archivos fallidos:       {}", fmt_count(snap.errors));
    println!("Reintentos realizados:   {}", fmt_count(snap.retries));
    println!(
        "Velocidad media:         {:.1} MB/s | {:.0} archivos/s",
        snap.copied_bytes as f64 / elapsed_secs / 1_048_576.0,
        snap.copied_files as f64 / elapsed_secs
    );
    if let Some(p) = log_path {
        println!("Log de errores:          {}", crate::paths::display(p));
    }
    println!("==========================================================");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formato_bytes() {
        assert_eq!(human_bytes(999), "999 B");
        assert_eq!(human_bytes(1024), "1.00 KB");
        assert_eq!(human_bytes(5 * 1024 * 1024), "5.00 MB");
    }

    #[test]
    fn formato_miles() {
        assert_eq!(fmt_count(0), "0");
        assert_eq!(fmt_count(999), "999");
        assert_eq!(fmt_count(1000), "1.000");
        assert_eq!(fmt_count(1234567), "1.234.567");
    }

    #[test]
    fn formato_duracion() {
        assert_eq!(fmt_duration(Duration::from_secs(59)), "00:59");
        assert_eq!(fmt_duration(Duration::from_secs(3661)), "01:01:01");
    }

    #[test]
    fn recorte_impide_wrap_en_ochenta_columnas() {
        let larga = "x".repeat(200);
        let r = truncate_line(&larga, 79);
        assert_eq!(r.chars().count(), 79, "la línea debe caber en 79 columnas");
        assert!(r.ends_with("..."));
        // Una línea que ya cabe no se toca
        assert_eq!(truncate_line("corta", 79), "corta");
        // Anchos diminutos no entran en pánico
        assert_eq!(truncate_line("abcdef", 2), "ab");
        assert_eq!(truncate_line("abcdef", 0), "");
    }

    #[test]
    fn recorte_respeta_secuencias_ansi() {
        let linea = format!(
            "{}{}{}",
            paint(&Ui { ansi: true }, "32", &"a".repeat(40)),
            "b".repeat(60),
            "c".repeat(40)
        );
        let r = truncate_line(&linea, 79);
        assert_eq!(visible_len(&r), 79, "solo cuentan los caracteres visibles");
        assert!(r.ends_with("\x1b[0m"), "debe cerrar el color para no teñir el resto");
        assert!(r.contains('\x1b'), "conserva las secuencias de color iniciales");

        // Texto plano: nunca se añaden escapes
        let plano = truncate_line(&"z".repeat(100), 30);
        assert_eq!(visible_len(&plano), 30);
        assert!(!plano.contains('\x1b'));
    }

    #[test]
    fn linea_sin_color_no_genera_ansi() {
        let ui = Ui { ansi: false };
        let t = paint(&ui, "31", "ERROR");
        assert_eq!(t, "ERROR");
        assert!(!t.contains('\x1b'));
        let b = bar(&ui, 0.5, 10);
        assert!(!b.contains('\x1b'));
    }
}
