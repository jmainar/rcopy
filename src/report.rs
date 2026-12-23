//! Exportación del informe de archivos fallidos en txt, csv o json.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use serde::Serialize;

use crate::cli::LogFormat;
use crate::copier::{error_name, FailedFile};
use crate::paths::display;

#[derive(Serialize)]
struct JsonReport<'a> {
    herramienta: &'static str,
    generado: String,
    origen: String,
    destino: String,
    total_fallidos: usize,
    archivos: &'a [FailedFile],
}

/// Marca de tiempo local legible (YYYY-MM-DD HH:MM:SS).
pub fn timestamp() -> String {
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
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    )
}

/// Escribe el informe en el formato pedido.
pub fn write_report(
    path: &Path,
    format: LogFormat,
    failures: &[FailedFile],
    src: &Path,
    dst: &Path,
) -> std::io::Result<()> {
    let file = File::create(path)?;
    let mut w = BufWriter::new(file);
    let (src_s, dst_s) = (display(src), display(dst));
    match format {
        LogFormat::Txt => {
            writeln!(w, "rcopy — informe de archivos fallidos")?;
            writeln!(w, "Generado: {}", timestamp())?;
            writeln!(w, "Origen: {src_s}")?;
            writeln!(w, "Destino: {dst_s}")?;
            writeln!(w, "Total de archivos fallidos: {}", failures.len())?;
            writeln!(w)?;
            for (i, f) in failures.iter().enumerate() {
                writeln!(w, "[{}] Origen:   {}", i + 1, f.src)?;
                writeln!(w, "     Destino:  {}", f.dst)?;
                writeln!(w, "     Intentos: {}", f.attempts)?;
                match error_name(f.code) {
                    Some(name) => {
                        writeln!(w, "     Código:   {} ({name})", f.code)?
                    }
                    None => writeln!(w, "     Código:   {}", f.code)?,
                }
                writeln!(w, "     Motivo:   {}", f.message)?;
                writeln!(w)?;
            }
        }
        LogFormat::Csv => {
            writeln!(w, "origen,destino,intentos,codigo_error,descripcion")?;
            for f in failures {
                writeln!(
                    w,
                    "{},{},{},{},{}",
                    csv_escape(&f.src),
                    csv_escape(&f.dst),
                    f.attempts,
                    f.code,
                    csv_escape(&f.message)
                )?;
            }
        }
        LogFormat::Json => {
            let report = JsonReport {
                herramienta: "rcopy",
                generado: timestamp(),
                origen: src_s,
                destino: dst_s,
                total_fallidos: failures.len(),
                archivos: failures,
            };
            serde_json::to_writer_pretty(&mut w, &report)
                .map_err(std::io::Error::other)?;
            writeln!(w)?;
        }
    }
    w.flush()
}

fn csv_escape(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<FailedFile> {
        vec![FailedFile {
            src: r"C:\origen\bloqueado.dat".into(),
            dst: r"D:\destino\bloqueado.dat".into(),
            attempts: 4,
            code: 32,
            message: "El proceso no tiene acceso al archivo, está siendo usado por otro proceso.".into(),
        }]
    }

    #[test]
    fn csv_escapa_comillas_y_comas() {
        assert_eq!(csv_escape("simple"), "simple");
        assert_eq!(csv_escape("a,b"), "\"a,b\"");
        assert_eq!(csv_escape("di \"hola\""), "\"di \"\"hola\"\"\"");
    }

    #[test]
    fn reporte_txt() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("errores.log");
        write_report(&p, LogFormat::Txt, &sample(), Path::new(r"\\?\C:\origen"), Path::new(r"\\?\D:\destino"))
            .expect("escribir txt");
        let s = std::fs::read_to_string(&p).expect("leer");
        assert!(s.contains("informe de archivos fallidos"));
        assert!(s.contains(r"C:\origen\bloqueado.dat"));
        assert!(s.contains("ERROR_SHARING_VIOLATION"));
        assert!(s.contains("Intentos: 4"));
    }

    #[test]
    fn reporte_csv() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("errores.csv");
        write_report(&p, LogFormat::Csv, &sample(), Path::new(r"C:\o"), Path::new(r"D:\d"))
            .expect("escribir csv");
        let s = std::fs::read_to_string(&p).expect("leer");
        assert!(s.starts_with("origen,destino,intentos,codigo_error,descripcion"));
        assert!(s.contains(",4,32,"));
    }

    #[test]
    fn reporte_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("errores.json");
        write_report(&p, LogFormat::Json, &sample(), Path::new(r"C:\o"), Path::new(r"D:\d"))
            .expect("escribir json");
        let s = std::fs::read_to_string(&p).expect("leer");
        let v: serde_json::Value = serde_json::from_str(&s).expect("json válido");
        assert_eq!(v["total_fallidos"], 1);
        assert_eq!(v["archivos"][0]["codigo_error"], 32);
        assert_eq!(v["archivos"][0]["intentos"], 4);
        assert!(v["archivos"][0]["origen"].as_str().is_some());
    }
}
