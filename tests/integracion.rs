//! Tests de integración: copia atómica, timestamps, verificación BLAKE3,
//! limpieza de `.rcopy.part`, cancelación y ejecución real del binario.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use rcopy::copier::{self, CopyFailure, CopyOptions, FailedFile};
use rcopy::progress::Stats;
use rcopy::scanner::CopyJob;
use tempfile::tempdir;

fn opts(verify: bool) -> CopyOptions {
    CopyOptions {
        verify,
        retries: 1,
        retry_delay_ms: 10,
        retry_multiplier: 1,
    }
}

fn job(src: PathBuf, dst: PathBuf) -> CopyJob {
    let size = std::fs::metadata(&src).map(|m| m.len()).unwrap_or(0);
    CopyJob { src, dst, size }
}

fn part_of(dst: &Path) -> PathBuf {
    copier::part_path_of(dst)
}

#[test]
fn copia_nueva_preserva_contenido_y_tiempos() {
    let dir = tempdir().expect("tempdir");
    let src = dir.path().join("origen.dat");
    let dst = dir.path().join("destino.dat");
    let contenido: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&src, &contenido).expect("escribir origen");

    // Fijar creación y modificación conocidas en el origen.
    let creacion: i64 = 130_000_000_000_000_000;
    let escritura: i64 = 132_000_000_000_000_000;
    copier::set_file_times(&src, Some(creacion), Some(escritura)).expect("fijar tiempos");

    let stats = Stats::default();
    let failures: Mutex<Vec<FailedFile>> = Mutex::new(Vec::new());
    let stop = AtomicBool::new(false);
    let mut buffer = vec![0u8; 64 * 1024];

    copier::copy_with_retries(
        &job(src.clone(), dst.clone()),
        &opts(false),
        &mut buffer,
        &stats,
        &failures,
        &stop,
    )
    .expect("copiar");

    assert_eq!(std::fs::read(&dst).expect("leer destino"), contenido);
    assert!(!part_of(&dst).exists(), "no debe quedar .rcopy.part");
    assert_eq!(stats.copied_files.load(Ordering::Relaxed), 1);
    assert_eq!(stats.copied_bytes.load(Ordering::Relaxed), contenido.len() as u64);

    let (c, _a, w) = copier::file_times(&dst).expect("tiempos destino");
    assert_eq!(c, creacion, "debe preservarse la fecha de creación");
    assert_eq!(w, escritura, "debe preservarse la fecha de modificación");
}

#[test]
fn verificacion_blake3_correcta() {
    let dir = tempdir().expect("tempdir");
    let src = dir.path().join("datos.bin");
    let dst = dir.path().join("datos_copia.bin");
    let contenido: Vec<u8> = (0..300_000u32).map(|i| (i * 7 % 256) as u8).collect();
    std::fs::write(&src, &contenido).expect("escribir origen");

    let stats = Stats::default();
    let failures: Mutex<Vec<FailedFile>> = Mutex::new(Vec::new());
    let stop = AtomicBool::new(false);
    let mut buffer = vec![0u8; 32 * 1024];

    copier::copy_with_retries(
        &job(src.clone(), dst.clone()),
        &opts(true),
        &mut buffer,
        &stats,
        &failures,
        &stop,
    )
    .expect("copiar con --verify");

    // El hash streaming del origen y del destino deben coincidir.
    let h1 = copier::hash_file(&src, &mut buffer, &stop).expect("hash origen");
    let h2 = copier::hash_file(&dst, &mut buffer, &stop).expect("hash destino");
    assert_eq!(h1, h2);
    assert!(!part_of(&dst).exists());
}

#[test]
fn fallo_limpia_el_part_y_registra_error() {
    let dir = tempdir().expect("tempdir");
    let src = dir.path().join("archivo.txt");
    std::fs::write(&src, b"contenido de prueba").expect("escribir origen");

    // El destino es un DIRECTORIO: el reemplazo debe fallar.
    let dst = dir.path().join("destino_es_directorio");
    std::fs::create_dir(&dst).expect("crear directorio destino");

    // Simular un .part residual de una ejecución anterior interrumpida.
    let part = part_of(&dst);
    std::fs::write(&part, b"basura residual").expect("crear part residual");

    let stats = Stats::default();
    let failures: Mutex<Vec<FailedFile>> = Mutex::new(Vec::new());
    let stop = AtomicBool::new(false);
    let mut buffer = vec![0u8; 4096];

    let r = copier::copy_with_retries(
        &job(src, dst.clone()),
        &opts(false),
        &mut buffer,
        &stats,
        &failures,
        &stop,
    );
    assert!(matches!(r, Err(CopyFailure::Failed(_))));
    assert!(!part.exists(), "el .part debe limpiarse tras el fallo");
    assert!(dst.is_dir(), "el directorio destino no debe corromperse");
    let list = failures.lock().expect("lock");
    assert_eq!(list.len(), 1);
    assert!(list[0].attempts >= 1);
    assert!(list[0].code != 0);
    assert!(!list[0].message.is_empty());
}

#[test]
fn cancelacion_limpia_el_part_en_curso() {
    let dir = tempdir().expect("tempdir");
    let src = dir.path().join("grande.bin");
    let dst = dir.path().join("grande_copia.bin");
    // Archivo grande + buffer diminuto para garantizar muchas iteraciones.
    let bloque: Vec<u8> = (0..64 * 1024u32).map(|i| (i % 256) as u8).collect();
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&src).expect("crear origen");
        for _ in 0..1024 {
            f.write_all(&bloque).expect("escribir bloque"); // 64 MB
        }
    }

    let stats = Stats::default();
    let failures: Mutex<Vec<FailedFile>> = Mutex::new(Vec::new());
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let stop_hilo = std::sync::Arc::clone(&stop);
    let activador = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(10));
        stop_hilo.store(true, Ordering::Relaxed);
    });

    let mut buffer = vec![0u8; 4096];
    let r = copier::copy_with_retries(
        &job(src, dst.clone()),
        &opts(false),
        &mut buffer,
        &stats,
        &failures,
        &stop,
    );
    activador.join().expect("join activador");

    assert!(matches!(r, Err(CopyFailure::Cancelled)), "resultado: {r:?}");
    assert!(!part_of(&dst).exists(), "el .part en curso debe borrarse al cancelar");
    assert!(!dst.exists(), "no debe quedar archivo destino a medias");
}

#[test]
fn sobrescritura_de_destino_existente() {
    let dir = tempdir().expect("tempdir");
    let src = dir.path().join("fuente.txt");
    let dst = dir.path().join("existente.txt");
    std::fs::write(&src, b"version nueva y mas larga").expect("origen");
    std::fs::write(&dst, b"vieja").expect("destino previo");

    let stats = Stats::default();
    let failures: Mutex<Vec<FailedFile>> = Mutex::new(Vec::new());
    let stop = AtomicBool::new(false);
    let mut buffer = vec![0u8; 4096];

    copier::copy_with_retries(
        &job(src, dst.clone()),
        &opts(true),
        &mut buffer,
        &stats,
        &failures,
        &stop,
    )
    .expect("sobrescribir");
    assert_eq!(std::fs::read(&dst).expect("leer"), b"version nueva y mas larga");
    assert!(!part_of(&dst).exists());
}

#[test]
fn fin_a_fin_binario_incremental_y_exclusiones() {
    let dir = tempdir().expect("tempdir");
    let src = dir.path().join("origen");
    let dst = dir.path().join("destino");
    std::fs::create_dir_all(src.join("sub")).expect("dirs");
    std::fs::create_dir_all(src.join("node_modules")).expect("dirs");
    std::fs::write(src.join("pequeno1.txt"), b"hola mundo").expect("f1");
    std::fs::write(src.join("sub").join("pequeno2.dat"), vec![7u8; 5000]).expect("f2");
    std::fs::write(src.join("grande.bin"), vec![42u8; 2 * 1024 * 1024]).expect("f3");
    std::fs::write(src.join("basura.tmp"), b"no copiar").expect("f4");
    std::fs::write(src.join("node_modules").join("x.js"), b"no copiar").expect("f5");

    let exe = env!("CARGO_BIN_EXE_rcopy");
    let salida = std::process::Command::new(exe)
        .arg(&src)
        .arg(&dst)
        .arg("--verify")
        .arg("--no-color")
        .arg("--exclude")
        .arg("*.tmp")
        .arg("--exclude")
        .arg("node_modules")
        .output()
        .expect("ejecutar rcopy");
    assert_eq!(
        salida.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&salida.stderr)
    );
    assert!(dst.join("pequeno1.txt").exists());
    assert!(dst.join("sub").join("pequeno2.dat").exists());
    assert_eq!(
        std::fs::metadata(dst.join("grande.bin")).expect("meta").len(),
        2 * 1024 * 1024
    );
    assert!(!dst.join("basura.tmp").exists(), "--exclude *.tmp");
    assert!(!dst.join("node_modules").exists(), "--exclude node_modules");

    // Segunda pasada: todo idéntico -> omitidos, nada copiado.
    let salida2 = std::process::Command::new(exe)
        .arg(&src)
        .arg(&dst)
        .arg("--no-color")
        .arg("--exclude")
        .arg("*.tmp")
        .arg("--exclude")
        .arg("node_modules")
        .output()
        .expect("ejecutar rcopy 2");
    assert_eq!(salida2.status.code(), Some(0));
    let txt = String::from_utf8_lossy(&salida2.stdout);
    assert!(txt.contains("Archivos omitidos:       3"), "salida: {txt}");
    assert!(txt.contains("Archivos copiados:       0"), "salida: {txt}");

    // Modificar un archivo -> debe sobrescribirse.
    std::fs::write(src.join("pequeno1.txt"), b"contenido actualizado").expect("modificar");
    let salida3 = std::process::Command::new(exe)
        .arg(&src)
        .arg(&dst)
        .arg("--verify")
        .arg("--no-color")
        .arg("--exclude")
        .arg("*.tmp")
        .arg("--exclude")
        .arg("node_modules")
        .output()
        .expect("ejecutar rcopy 3");
    assert_eq!(salida3.status.code(), Some(0));
    assert_eq!(
        std::fs::read(dst.join("pequeno1.txt")).expect("leer"),
        b"contenido actualizado"
    );
}

#[test]
fn fin_a_fin_origen_inexistente_codigo_2() {
    let dir = tempdir().expect("tempdir");
    let exe = env!("CARGO_BIN_EXE_rcopy");
    let salida = std::process::Command::new(exe)
        .arg(dir.path().join("no_existe"))
        .arg(dir.path().join("destino"))
        .arg("--no-color")
        .output()
        .expect("ejecutar rcopy");
    assert_eq!(salida.status.code(), Some(2));
    let err = String::from_utf8_lossy(&salida.stderr);
    assert!(err.contains("Error:"), "mensaje en español: {err}");
}

#[test]
fn archivo_oculto_y_sistema_conserva_atributos() {
    use std::os::windows::fs::MetadataExt;
    use rcopy::paths::to_wide;
    use windows_sys::Win32::Storage::FileSystem::{
        SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM,
    };

    let dir = tempdir().expect("tempdir");
    let src = dir.path().join("oculto.dat");
    let dst = dir.path().join("oculto_copia.dat");
    std::fs::write(&src, b"contenido oculto").expect("origen");
    let wanted = FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM;
    let ok = unsafe { SetFileAttributesW(to_wide(&src.to_string_lossy()).as_ptr(), wanted) };
    assert_ne!(ok, 0, "no se pudieron fijar atributos del origen");

    let stats = Stats::default();
    let failures: Mutex<Vec<FailedFile>> = Mutex::new(Vec::new());
    let stop = AtomicBool::new(false);
    let mut buffer = vec![0u8; 4096];
    copier::copy_with_retries(
        &job(src, dst.clone()),
        &opts(false),
        &mut buffer,
        &stats,
        &failures,
        &stop,
    )
    .expect("copiar archivo oculto");

    let attrs = std::fs::metadata(&dst).expect("meta destino").file_attributes();
    assert_ne!(attrs & FILE_ATTRIBUTE_HIDDEN, 0, "debe conservar OCULTO");
    assert_ne!(attrs & FILE_ATTRIBUTE_SYSTEM, 0, "debe conservar SISTEMA");
}

#[test]
fn no_borra_el_part_de_otra_copia_en_curso() {
    let dir = tempdir().expect("tempdir");
    let src = dir.path().join("origen.txt");
    let dst = dir.path().join("destino.txt");
    std::fs::write(&src, b"datos nuevos").expect("origen");
    let part = copier::part_path_of(&dst);
    std::fs::write(&part, b"soy de otra instancia").expect("part ajeno");

    // Otra instancia mantiene abierto el .part (compartido lectura/escritura/borrado).
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&part)
        .expect("abrir part ajeno");

    let stats = Stats::default();
    let failures: Mutex<Vec<FailedFile>> = Mutex::new(Vec::new());
    let stop = AtomicBool::new(false);
    let mut buffer = vec![0u8; 4096];
    let r = copier::copy_with_retries(
        &job(src, dst.clone()),
        &opts(false),
        &mut buffer,
        &stats,
        &failures,
        &stop,
    );
    match r {
        Err(CopyFailure::Failed(f)) => assert_eq!(f.code, 32, "debe ser ERROR_SHARING_VIOLATION"),
        other => panic!("se esperaba fallo por bloqueo, llegó {other:?}"),
    }
    drop(held);
    assert!(part.exists(), "no debe borrarse el .part de otra instancia");
    assert_eq!(
        std::fs::read(&part).expect("leer part"),
        b"soy de otra instancia"
    );
}

#[test]
fn fin_a_fin_destino_dentro_de_origen_codigo_2() {
    let dir = tempdir().expect("tempdir");
    let src = dir.path().join("origen");
    std::fs::create_dir_all(&src).expect("crear origen");
    let exe = env!("CARGO_BIN_EXE_rcopy");
    let salida = std::process::Command::new(exe)
        .arg(&src)
        .arg(src.join("dentro"))
        .arg("--no-color")
        .output()
        .expect("ejecutar rcopy");
    assert_eq!(salida.status.code(), Some(2));
}

#[test]
fn destino_dentro_de_origen_sin_distinguir_mayusculas_codigo_2() {
    let dir = tempdir().expect("tempdir");
    let src = dir.path().join("OrigenMayus");
    std::fs::create_dir_all(&src).expect("crear origen");
    // En un sistema de archivos sin distinción de mayúsculas esta ruta es
    // el mismo directorio que `src`; si no se detecta, la copia se vuelve
    // recursiva sobre sí misma.
    let dst = dir.path().join("origenmayus").join("dentro");
    let exe = env!("CARGO_BIN_EXE_rcopy");
    let salida = std::process::Command::new(exe)
        .arg(&src)
        .arg(&dst)
        .arg("--no-color")
        .output()
        .expect("ejecutar rcopy");
    assert_eq!(salida.status.code(), Some(2));
    let err = String::from_utf8_lossy(&salida.stderr);
    assert!(err.contains("dentro del origen"), "stderr: {err}");
    assert!(
        !src.join("dentro").exists(),
        "no debe haberse creado nada dentro del origen"
    );
}

#[test]
fn sobrescribe_destino_solo_lectura_y_conserva_solo_lectura() {
    use std::os::windows::fs::MetadataExt;
    use rcopy::paths::to_wide;
    use windows_sys::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_READONLY};

    let dir = tempdir().expect("tempdir");
    let src = dir.path().join("fuente.txt");
    let dst = dir.path().join("destino.txt");
    std::fs::write(&src, b"version nueva").expect("origen");
    std::fs::write(&dst, b"vieja").expect("destino previo");
    let ok = unsafe { SetFileAttributesW(to_wide(&dst.to_string_lossy()).as_ptr(), FILE_ATTRIBUTE_READONLY) };
    assert_ne!(ok, 0, "fijar solo-lectura en destino");
    let ok = unsafe { SetFileAttributesW(to_wide(&src.to_string_lossy()).as_ptr(), FILE_ATTRIBUTE_READONLY) };
    assert_ne!(ok, 0, "fijar solo-lectura en origen");

    let stats = Stats::default();
    let failures: Mutex<Vec<FailedFile>> = Mutex::new(Vec::new());
    let stop = AtomicBool::new(false);
    let mut buffer = vec![0u8; 4096];
    copier::copy_with_retries(
        &job(src.clone(), dst.clone()),
        &opts(true),
        &mut buffer,
        &stats,
        &failures,
        &stop,
    )
    .expect("sobrescribir destino de solo lectura");
    assert_eq!(std::fs::read(&dst).expect("leer destino"), b"version nueva");
    let attrs = std::fs::metadata(&dst).expect("meta destino").file_attributes();
    assert_ne!(
        attrs & FILE_ATTRIBUTE_READONLY,
        0,
        "el solo-lectura del origen debe conservarse en el destino"
    );
    assert!(!part_of(&dst).exists());

    // Limpiar para que tempdir pueda borrar sin problemas.
    let _ = unsafe { SetFileAttributesW(to_wide(&dst.to_string_lossy()).as_ptr(), 0x80) };
    let _ = unsafe { SetFileAttributesW(to_wide(&src.to_string_lossy()).as_ptr(), 0x80) };
}

#[test]
fn ruta_larga_mas_de_260_fin_a_fin() {
    let dir = tempdir().expect("tempdir");
    let src = dir.path().join("origen_largo");
    let dst = dir.path().join("destino_largo");
    // Tres niveles de nombre largo: la ruta del archivo supera los 260 chars.
    let mut rel = PathBuf::new();
    for i in 0..3 {
        rel.push(format!("directorio_{i}_{}", "x".repeat(82)));
    }
    let long_src = rcopy::paths::normalize(&src.join(&rel).join("archivo_largo.bin"))
        .expect("normalizar ruta larga");
    assert!(
        long_src.to_string_lossy().len() > 300,
        "la ruta debe superar MAX_PATH"
    );
    std::fs::create_dir_all(long_src.parent().expect("padre")).expect("crear dirs largos");
    std::fs::write(&long_src, b"datos en ruta larga").expect("escribir archivo largo");

    let exe = env!("CARGO_BIN_EXE_rcopy");
    let salida = std::process::Command::new(exe)
        .arg(&src)
        .arg(&dst)
        .arg("--verify")
        .arg("--no-color")
        .output()
        .expect("ejecutar rcopy");
    assert_eq!(
        salida.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&salida.stderr)
    );
    let copied = rcopy::paths::normalize(&dst.join(&rel).join("archivo_largo.bin"))
        .expect("normalizar destino");
    assert_eq!(
        std::fs::read(&copied).expect("leer archivo copiado"),
        b"datos en ruta larga"
    );
    let (c, _a, w) = copier::file_times(&long_src).expect("tiempos origen");
    let (c2, _a2, w2) = copier::file_times(&copied).expect("tiempos destino");
    assert_eq!((c, w), (c2, w2), "deben conservarse creación y modificación");
}

#[test]
fn junction_se_omite_y_se_contabiliza() {
    let dir = tempdir().expect("tempdir");
    let src = dir.path().join("origen");
    let dst = dir.path().join("destino");
    let real = src.join("real");
    std::fs::create_dir_all(&real).expect("dir real");
    std::fs::write(real.join("dato.txt"), b"contenido real").expect("archivo real");

    // Crear una junction (no requiere privilegios de administrador).
    let link = src.join("acceso_directo");
    let creada = std::process::Command::new("cmd")
        .arg("/C")
        .arg("mklink")
        .arg("/J")
        .arg(&link)
        .arg(&real)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
        && link.exists();
    if !creada {
        eprintln!("aviso: no se pudo crear la junction en este entorno; test omitido");
        return;
    }

    let exe = env!("CARGO_BIN_EXE_rcopy");
    let salida = std::process::Command::new(exe)
        .arg(&src)
        .arg(&dst)
        .arg("--no-color")
        .output()
        .expect("ejecutar rcopy");
    assert_eq!(
        salida.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&salida.stderr)
    );
    let out = String::from_utf8_lossy(&salida.stdout);
    assert!(dst.join("real").join("dato.txt").exists());
    assert!(
        !dst.join("acceso_directo").exists(),
        "la junction no debe copiarse ni seguirse"
    );
    assert!(
        out.contains("Enlaces omitidos:        1"),
        "salida: {out}"
    );
}

#[test]
fn muchos_archivos_con_cola_acotada_sin_perdida() {
    let dir = tempdir().expect("tempdir");
    let src = dir.path().join("origen");
    let dst = dir.path().join("destino");
    std::fs::create_dir_all(&src).expect("dir origen");
    // Más archivos que la capacidad de la cola de pequeños (4096): obliga a
    // que el escáner se bloquee con contrapresión y ningún mensaje se pierda.
    const N: usize = 4200;
    for i in 0..N {
        std::fs::write(src.join(format!("f{i:05}.txt")), format!("archivo {i}")).expect("archivo");
    }

    let exe = env!("CARGO_BIN_EXE_rcopy");
    let salida = std::process::Command::new(exe)
        .arg(&src)
        .arg(&dst)
        .arg("--no-color")
        .arg("--threads")
        .arg("2")
        .output()
        .expect("ejecutar rcopy");
    assert_eq!(
        salida.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&salida.stderr)
    );
    let out = String::from_utf8_lossy(&salida.stdout);
    assert!(
        out.contains("Archivos copiados:       4.200"),
        "salida: {out}"
    );
    assert!(out.contains("Archivos fallidos:       0"), "salida: {out}");
    for i in [0usize, 1, N / 2, N - 1] {
        assert_eq!(
            std::fs::read_to_string(dst.join(format!("f{i:05}.txt"))).expect("leer copia"),
            format!("archivo {i}")
        );
    }
    let restos = std::fs::read_dir(&dst)
        .expect("listar destino")
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".rcopy.part"))
        .count();
    assert_eq!(restos, 0, "no deben quedar .rcopy.part residuales");
}

#[test]
fn fin_a_fin_fallo_genera_log_json_y_codigo_1() {
    let dir = tempdir().expect("tempdir");
    let src = dir.path().join("origen");
    let dst = dir.path().join("destino");
    std::fs::create_dir_all(&src).expect("dir origen");
    std::fs::write(src.join("ok.txt"), b"bien").expect("archivo ok");
    std::fs::write(src.join("bloqueado.txt"), b"no se puede copiar").expect("archivo bloqueado");
    // Un directorio ocupando el nombre del destino hace fallar la copia.
    std::fs::create_dir_all(dst.join("bloqueado.txt")).expect("directorio conflictivo");

    let log = dir.path().join("errores.json");
    let exe = env!("CARGO_BIN_EXE_rcopy");
    let salida = std::process::Command::new(exe)
        .arg(&src)
        .arg(&dst)
        .arg("--no-color")
        .arg("--log-format")
        .arg("json")
        .arg("--log-file")
        .arg(&log)
        .arg("--retries")
        .arg("0")
        .output()
        .expect("ejecutar rcopy");
    assert_eq!(
        salida.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&salida.stderr)
    );
    let out = String::from_utf8_lossy(&salida.stdout);
    assert!(out.contains("COMPLETADO CON ERRORES"), "salida: {out}");
    assert!(out.contains("Archivos fallidos:       1"), "salida: {out}");
    assert!(dst.join("ok.txt").exists());

    let contenido = std::fs::read_to_string(&log).expect("leer log");
    let v: serde_json::Value = serde_json::from_str(&contenido).expect("json válido");
    assert_eq!(v["total_fallidos"], 1);
    let origen = v["archivos"][0]["origen"].as_str().expect("origen");
    assert!(origen.ends_with("bloqueado.txt"), "origen: {origen}");
    assert_ne!(v["archivos"][0]["codigo_error"].as_u64().expect("código"), 0);
    assert!(
        v["archivos"][0]["descripcion"].as_str().is_some_and(|s| !s.is_empty()),
        "debe incluir descripción legible"
    );
}

#[test]
fn origen_dentro_de_destino_codigo_2_y_origen_intacto() {
    // Caso peligroso: destino = padre del origen. El mapeo relativo hace que
    // src\b\file.txt se destine a dst\b\file.txt == src\file.txt, es decir,
    // dentro del propio origen. Debe rechazarse antes de tocar nada.
    let dir = tempdir().expect("tempdir");
    let dst = dir.path().join("padre");
    let src = dst.join("b");
    std::fs::create_dir_all(src.join("b")).expect("crear origen");
    std::fs::write(src.join("file.txt"), b"original en la raiz").expect("archivo raiz");
    std::fs::write(src.join("b").join("file.txt"), b"contenido de la subcarpeta").expect("archivo sub");

    let exe = env!("CARGO_BIN_EXE_rcopy");
    let salida = std::process::Command::new(exe)
        .arg(&src)
        .arg(&dst)
        .arg("--no-color")
        .output()
        .expect("ejecutar rcopy");
    assert_eq!(
        salida.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&salida.stderr)
    );
    let err = String::from_utf8_lossy(&salida.stderr);
    assert!(err.contains("dentro del destino"), "stderr: {err}");

    // El origen queda exactamente igual: nada sobrescrito ni creado.
    assert_eq!(
        std::fs::read(src.join("file.txt")).expect("leer raiz"),
        b"original en la raiz"
    );
    assert_eq!(
        std::fs::read(src.join("b").join("file.txt")).expect("leer sub"),
        b"contenido de la subcarpeta"
    );
    assert!(!src.join("file.txt.rcopy.part").exists());
}

#[test]
fn el_origen_no_sufre_cambios_ni_borrados() {
    use std::os::windows::fs::MetadataExt;
    use rcopy::paths::to_wide;
    use windows_sys::Win32::Storage::FileSystem::{
        SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY,
    };

    // Instantánea del árbol: ruta relativa, tamaño, mtime, atributos y bytes.
    type Entry = (String, u64, u64, u32, Vec<u8>);
    fn snapshot(root: &Path) -> Vec<Entry> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<Entry>) {
            for e in std::fs::read_dir(dir).expect("leer dir") {
                let e = e.expect("entrada");
                let p = e.path();
                let m = e.metadata().expect("meta");
                if m.is_dir() {
                    walk(root, &p, out);
                } else {
                    let rel = p
                        .strip_prefix(root)
                        .expect("relativa")
                        .to_string_lossy()
                        .replace('\\', "/");
                    out.push((
                        rel,
                        m.len(),
                        m.last_write_time(),
                        m.file_attributes(),
                        std::fs::read(&p).expect("leer archivo"),
                    ));
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    let dir = tempdir().expect("tempdir");
    let src = dir.path().join("origen");
    let dst = dir.path().join("destino");
    std::fs::create_dir_all(src.join("sub")).expect("dirs origen");
    std::fs::write(src.join("normal.txt"), b"normal").expect("normal");
    std::fs::write(src.join("sub").join("bin.dat"), vec![9u8; 300_000]).expect("grande");
    std::fs::write(src.join("oculto.dat"), b"oculto").expect("oculto");
    std::fs::write(src.join("solo_lectura.txt"), b"solo lectura").expect("ro");
    assert_ne!(
        unsafe { SetFileAttributesW(to_wide(&src.join("oculto.dat").to_string_lossy()).as_ptr(), FILE_ATTRIBUTE_HIDDEN) },
        0
    );
    assert_ne!(
        unsafe { SetFileAttributesW(to_wide(&src.join("solo_lectura.txt").to_string_lossy()).as_ptr(), FILE_ATTRIBUTE_READONLY) },
        0
    );

    let antes = snapshot(&src);
    let exe = env!("CARGO_BIN_EXE_rcopy");
    let salida = std::process::Command::new(exe)
        .arg(&src)
        .arg(&dst)
        .arg("--verify")
        .arg("--no-color")
        .output()
        .expect("ejecutar rcopy");
    assert_eq!(
        salida.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&salida.stderr)
    );
    let despues = snapshot(&src);

    assert_eq!(
        antes.len(),
        despues.len(),
        "no debe aparecer ni desaparecer ningún archivo en el origen"
    );
    assert_eq!(antes, despues, "tamaño, mtime, atributos y contenido del origen deben ser idénticos");

    // Limpiar atributos para que tempdir pueda eliminar el árbol.
    let _ = unsafe { SetFileAttributesW(to_wide(&src.join("oculto.dat").to_string_lossy()).as_ptr(), FILE_ATTRIBUTE_NORMAL) };
    let _ = unsafe { SetFileAttributesW(to_wide(&src.join("solo_lectura.txt").to_string_lossy()).as_ptr(), FILE_ATTRIBUTE_NORMAL) };
}
