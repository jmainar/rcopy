//! Normalización de rutas Windows con soporte de rutas largas (`\\?\`)
//! y rutas de red (`\\?\UNC\servidor\recurso\...`).

use std::path::{Path, PathBuf};

/// Convierte una cadena Rust a cadena ancha UTF-16 terminada en NUL (PCWSTR).
pub fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Convierte un buffer UTF-16 (hasta el primer NUL) a String.
pub fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Devuelve la parte tras `\\?\UNC\` si la ruta usa ese prefijo, sin
/// distinguir mayúsculas (`\\?\unc\` también es válido en Win32).
fn unc_rest(s: &str) -> Option<&str> {
    if s.starts_with(r"\\?\")
        && s.get(4..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("unc\\"))
    {
        Some(&s[8..])
    } else {
        None
    }
}

/// Canonicaliza una ruta que ya trae prefijo extendido `\\?\` o `\\?\UNC\`:
/// - unifica separadores `/` -> `\` (Win32 no los traduce en rutas verbatim),
/// - normaliza el prefijo `\\?\UNC\` a mayúsculas,
/// - resuelve `.` y `..` de forma léxica sin salir de la raíz (Win32 tampoco
///   interpreta `..` en rutas verbatim).
fn normalize_verbatim(s: &str) -> PathBuf {
    if let Some(rest) = unc_rest(s) {
        let cleaned = rest.replace('/', "\\");
        let mut it = cleaned.split('\\').filter(|c| !c.is_empty() && *c != ".");
        let server = it.next().unwrap_or("");
        let share = it.next().unwrap_or("");
        let mut comps: Vec<&str> = Vec::new();
        for c in it {
            if c == ".." {
                comps.pop();
            } else {
                comps.push(c);
            }
        }
        let mut out = format!(r"\\?\UNC\{server}\{share}");
        for c in comps {
            out.push('\\');
            out.push_str(c);
        }
        return PathBuf::from(out);
    }

    let body = &s[4..]; // tras "\\?\"
    let cleaned = body.replace('/', "\\");
    let bytes = cleaned.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = &cleaned[..2];
        let mut comps: Vec<&str> = Vec::new();
        for c in cleaned[2..].split('\\') {
            if c.is_empty() || c == "." {
                continue;
            }
            if c == ".." {
                comps.pop();
                continue;
            }
            comps.push(c);
        }
        let mut out = format!(r"\\?\{drive}\");
        for (i, c) in comps.iter().enumerate() {
            if i > 0 {
                out.push('\\');
            }
            out.push_str(c);
        }
        return PathBuf::from(out);
    }

    // Prefijos verbatim desconocidos (dispositivos, etc.): conservar tal cual.
    PathBuf::from(s)
}

/// Normaliza una ruta a su forma extendida `\\?\`:
/// - Rutas relativas -> absolutas (resueltas contra el directorio actual).
/// - `C:\dir` -> `\\?\C:\dir` (soporta > 260 caracteres).
/// - `\\servidor\recurso` -> `\\?\UNC\servidor\recurso`.
/// - Si ya tiene prefijo extendido, se canonicaliza (separadores, `.`/`..`,
///   mayúsculas del prefijo UNC).
/// Rechaza rutas con NUL (Win32 las truncaría en silencio).
pub fn normalize(input: &Path) -> std::io::Result<PathBuf> {
    let s = input.to_string_lossy();
    if s.contains('\0') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "la ruta contiene un carácter NUL",
        ));
    }
    if s.starts_with(r"\\?\") {
        return Ok(normalize_verbatim(&s));
    }

    // Resolver a ruta absoluta completa con Win32 (no requiere que exista).
    let wide = to_wide(&s);
    let mut buf = vec![0u16; 32768];
    let n = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetFullPathNameW(
            wide.as_ptr(),
            buf.len() as u32,
            buf.as_mut_ptr(),
            std::ptr::null_mut(),
        )
    };
    if n == 0 {
        return Err(std::io::Error::last_os_error());
    }
    if n as usize >= buf.len() {
        buf.resize(n as usize + 1, 0);
        let n2 = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetFullPathNameW(
                wide.as_ptr(),
                buf.len() as u32,
                buf.as_mut_ptr(),
                std::ptr::null_mut(),
            )
        };
        if n2 == 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    let full = from_wide(&buf);

    if let Some(rest) = full.strip_prefix(r"\\") {
        if rest.starts_with(r"?\") || rest.starts_with(r".\") {
            // Ruta de dispositivo (\\.\C:, \\?\GLOBALROOT...): no anteponer UNC.
            return Ok(PathBuf::from(&full));
        }
        // UNC: \\servidor\recurso -> \\?\UNC\servidor\recurso
        Ok(PathBuf::from(format!(r"\\?\UNC\{rest}")))
    } else {
        Ok(PathBuf::from(format!(r"\\?\{full}")))
    }
}

/// Quita el prefijo extendido para mostrar rutas legibles al usuario.
pub fn display(p: &Path) -> String {
    let s = p.to_string_lossy();
    if let Some(rest) = unc_rest(&s) {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s.into_owned()
    }
}

/// ¿Es una ruta de red (UNC o UNC extendida)?
pub fn is_unc(p: &Path) -> bool {
    let s = p.to_string_lossy();
    unc_rest(&s).is_some() || (s.starts_with(r"\\") && !s.starts_with(r"\\?\"))
}

/// Raíz de la unidad (`C:\`) o raíz UNC (`\\servidor\recurso`) de una ruta.
pub fn root_of(p: &Path) -> Option<String> {
    let s = p.to_string_lossy();
    if let Some(rest) = unc_rest(&s) {
        let mut it = rest.splitn(3, '\\');
        let server = it.next()?;
        let share = it.next()?;
        return Some(format!(r"\\{server}\{share}"));
    }
    if s.starts_with(r"\\") && !s.starts_with(r"\\?\") {
        let rest = &s[2..];
        let mut it = rest.splitn(3, '\\');
        let server = it.next()?;
        let share = it.next()?;
        return Some(format!(r"\\{server}\{share}"));
    }
    let clean = s.strip_prefix(r"\\?\").unwrap_or(&s);
    let mut chars = clean.chars();
    let letter = chars.next()?;
    if letter.is_ascii_alphabetic() && chars.next() == Some(':') {
        Some(format!("{letter}:\\"))
    } else {
        None
    }
}

/// Componentes en minúsculas para comparar rutas como lo hace Windows
/// (sistema de archivos sin distinción de mayúsculas).
fn fold(p: &Path) -> Vec<String> {
    p.to_string_lossy()
        .split(['\\', '/'])
        .filter(|c| !c.is_empty())
        .map(|c| c.to_lowercase())
        .collect()
}

/// ¿Son la misma ruta sin distinguir mayúsculas?
pub fn same_path(a: &Path, b: &Path) -> bool {
    fold(a) == fold(b)
}

/// ¿`dst` es igual a `root` o está dentro de él, sin distinguir mayúsculas?
pub fn is_within(dst: &Path, root: &Path) -> bool {
    let (d, r) = (fold(dst), fold(root));
    !r.is_empty() && d.len() >= r.len() && d[..r.len()] == r[..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ruta_normal_absoluta() {
        let p = normalize(Path::new(r"C:\Windows\System32")).expect("normalizar");
        assert_eq!(p, PathBuf::from(r"\\?\C:\Windows\System32"));
        assert_eq!(display(&p), r"C:\Windows\System32");
    }

    #[test]
    fn ruta_larga_mas_de_260() {
        let larga = format!(r"C:\{}", "directorio_muy_largo".repeat(20)); // > 260 chars
        assert!(larga.len() > 260);
        let p = normalize(Path::new(&larga)).expect("normalizar ruta larga");
        assert!(p.to_string_lossy().starts_with(r"\\?\"));
        assert!(p.to_string_lossy().len() > 260);
        assert_eq!(display(&p), larga);
    }

    #[test]
    fn ruta_unc() {
        let p = normalize(Path::new(r"\\servidor\recurso\carpeta")).expect("normalizar UNC");
        assert_eq!(p, PathBuf::from(r"\\?\UNC\servidor\recurso\carpeta"));
        assert_eq!(display(&p), r"\\servidor\recurso\carpeta");
        assert!(is_unc(&p));
        assert_eq!(
            root_of(&p).as_deref(),
            Some(r"\\servidor\recurso")
        );
    }

    #[test]
    fn ruta_ya_extendida_se_conserva() {
        let p = normalize(Path::new(r"\\?\C:\ya\extendida")).expect("normalizar");
        assert_eq!(p, PathBuf::from(r"\\?\C:\ya\extendida"));
        let u = normalize(Path::new(r"\\?\UNC\servidor\recurso\x")).expect("normalizar");
        assert_eq!(u, PathBuf::from(r"\\?\UNC\servidor\recurso\x"));
    }

    #[test]
    fn ruta_unc_minusculas_se_canonicaliza() {
        let p = normalize(Path::new(r"\\?\unc\servidor\recurso\carpeta")).expect("normalizar");
        assert_eq!(p, PathBuf::from(r"\\?\UNC\servidor\recurso\carpeta"));
        assert_eq!(display(&p), r"\\servidor\recurso\carpeta");
        assert!(is_unc(&p));
        assert_eq!(root_of(&p).as_deref(), Some(r"\\servidor\recurso"));
        // Sin prefijo verbatim pero con UNC en minúsculas
        assert!(is_unc(Path::new(r"\\?\unc\s\sh")));
    }

    #[test]
    fn ruta_verbatim_con_barras_y_puntos_se_limpia() {
        let a = normalize(Path::new(r"\\?\C:/a/./b/../c")).expect("normalizar");
        assert_eq!(a, PathBuf::from(r"\\?\C:\a\c"));
        // ".." no puede escapar de la raíz de la unidad
        let b = normalize(Path::new(r"\\?\C:\a\..\..\b")).expect("normalizar");
        assert_eq!(b, PathBuf::from(r"\\?\C:\b"));
        // ".." no puede escapar de la raíz del recurso UNC
        let u = normalize(Path::new(r"\\?\UNC\srv\share\a\..\..\b")).expect("normalizar");
        assert_eq!(u, PathBuf::from(r"\\?\UNC\srv\share\b"));
        // Raíces
        assert_eq!(normalize(Path::new(r"\\?\C:\")).expect("raíz"), PathBuf::from(r"\\?\C:\"));
        assert_eq!(
            normalize(Path::new(r"\\?\UNC\srv\share")).expect("raíz UNC"),
            PathBuf::from(r"\\?\UNC\srv\share")
        );
    }

    #[test]
    fn ruta_con_nul_se_rechaza() {
        let r = normalize(Path::new("C:\\a\0b"));
        assert!(r.is_err(), "una ruta con NUL debe rechazarse");
    }

    #[test]
    fn ruta_relativa_se_resuelve() {
        let p = normalize(Path::new("subcarpeta")).expect("normalizar relativa");
        let s = p.to_string_lossy();
        assert!(s.starts_with(r"\\?\"));
        assert!(s.ends_with("subcarpeta"));
        assert!(s.len() > "subcarpeta".len() + 4);
    }

    #[test]
    fn raiz_de_unidad() {
        assert_eq!(
            root_of(Path::new(r"\\?\C:\algo\mas")).as_deref(),
            Some("C:\\")
        );
        assert_eq!(root_of(Path::new(r"D:\")).as_deref(), Some("D:\\"));
    }

    #[test]
    fn comparacion_sin_distinguir_mayusculas() {
        let a = PathBuf::from(r"\\?\C:\Datos\Copia");
        let b = PathBuf::from(r"\\?\c:\datos\copia\");
        let c = PathBuf::from(r"\\?\C:\Datos\Copia2");
        let d = PathBuf::from(r"\\?\C:\Datos\Copia\sub");
        assert!(same_path(&a, &b));
        assert!(!same_path(&a, &c));
        assert!(is_within(&a, &b));
        assert!(is_within(&d, &a));
        assert!(!is_within(&c, &a), "Copia2 no está dentro de Copia");
        assert!(!is_within(&PathBuf::from(r"\\?\D:\x"), &a));
    }
}
