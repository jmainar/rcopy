//! rcopy — arranque, parsing CLI, Ctrl+C, coordinación y código de salida.
//!
//! Códigos de salida: 0 = OK, 1 = hubo archivos fallidos,
//! 2 = error fatal de argumentos/rutas, 130 = cancelado por el usuario.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use clap::Parser;
use crossbeam_channel::{bounded, Receiver};

use rcopy::cli::{self, Args, Profile};
use rcopy::copier::{self, CopyFailure, CopyOptions, FailedFile};
use rcopy::progress::{self, Stats, Ui};
use rcopy::scanner::{self, CopyJob, Excluder};
use rcopy::storage::{self, MediaKind};
use rcopy::{paths, report};

fn main() {
    let args = Args::parse();
    let code = run(args);
    std::process::exit(code);
}

fn run(args: Args) -> i32 {
    // ---- Validación de argumentos y rutas (errores fatales -> 2) ----
    let v = match cli::validate(&args) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("Error: {e}");
            return 2;
        }
    };
    let excluder = match Excluder::new(&args.exclude) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("Error: {e}");
            return 2;
        }
    };

    let ui = Ui {
        ansi: progress::init_console(args.no_color),
    };

    // ---- Perfil de E/S: autodetección o el pedido por el usuario ----
    let src_kind = storage::detect(&v.src);
    let dst_kind = storage::detect(&v.dst);
    let kind = match args.profile {
        Profile::Auto => storage::slower(src_kind, dst_kind),
        Profile::Nvme => MediaKind::Nvme,
        Profile::Ssd => MediaKind::Ssd,
        Profile::Hdd => MediaKind::Hdd,
        Profile::Usb => MediaKind::Usb,
        Profile::Network => MediaKind::Network,
    };
    let mut cfg = storage::config_for(kind);
    if let Some(t) = args.threads {
        storage::apply_threads_override(&mut cfg, t);
    }
    let tolerance = storage::fs_tolerance(&v.dst);

    println!(
        "rcopy {} — {} ({}) -> {} ({})",
        env!("CARGO_PKG_VERSION"),
        paths::display(&v.src),
        src_kind.nombre(),
        paths::display(&v.dst),
        dst_kind.nombre()
    );
    println!(
        "Perfil: {} | Hilos: {} pequeños + {} grandes | Buffer: {} | BLAKE3: {} | Reintentos: {}",
        kind.nombre(),
        cfg.small_threads,
        cfg.large_threads,
        progress::human_bytes(cfg.buffer_size as u64),
        if args.verify { "sí" } else { "no" },
        args.retries
    );
    println!();

    // ---- Estado compartido ----
    let stats = Arc::new(Stats::default());
    let stop = Arc::new(AtomicBool::new(false));
    let render_done = Arc::new(AtomicBool::new(false));
    let failures: Arc<Mutex<Vec<FailedFile>>> = Arc::new(Mutex::new(Vec::new()));

    {
        let stop_handler = Arc::clone(&stop);
        if let Err(e) = ctrlc::set_handler(move || {
            // Primer Ctrl+C: cancelación ordenada (los workers borran sus
            // `.rcopy.part` y no se tocan los archivos ya completados).
            // Segundo Ctrl+C: salida forzada inmediata (por si un worker está
            // bloqueado en una E/S que no responde, p. ej. una red caída).
            if stop_handler.swap(true, Ordering::Relaxed) {
                eprintln!("\nCancelación forzada por el usuario.");
                std::process::exit(130);
            }
            eprintln!("\nCancelando... (pulse Ctrl+C de nuevo para forzar la salida)");
        }) {
            eprintln!("Aviso: no se pudo instalar el manejador de Ctrl+C: {e}");
        }
    }

    let opts = CopyOptions {
        verify: args.verify,
        retries: args.retries,
        retry_delay_ms: args.retry_delay_ms,
        retry_multiplier: cfg.retry_multiplier,
    };

    // ---- Colas con contrapresión (acotadas) ----
    let (small_tx, small_rx) = bounded::<CopyJob>(4096);
    let (large_tx, large_rx) = bounded::<CopyJob>(256);

    let start = Instant::now();

    // ---- Workers de copia ----
    let mut workers = Vec::new();
    for _ in 0..cfg.small_threads {
        workers.push(spawn_worker(
            small_rx.clone(),
            opts.clone(),
            cfg.buffer_size.min(1024 * 1024), // los pequeños son < 1 MB
            Arc::clone(&stats),
            Arc::clone(&failures),
            Arc::clone(&stop),
        ));
    }
    for _ in 0..cfg.large_threads {
        workers.push(spawn_worker(
            large_rx.clone(),
            opts.clone(),
            cfg.buffer_size,
            Arc::clone(&stats),
            Arc::clone(&failures),
            Arc::clone(&stop),
        ));
    }
    drop(small_rx);
    drop(large_rx);

    // ---- Hilo de progreso (desacoplado, ~10 Hz) ----
    let progress_handle = progress::spawn(Arc::clone(&stats), ui, Arc::clone(&render_done));

    // ---- Escáner (productor) ----
    let scan_result = {
        let stats = Arc::clone(&stats);
        let failures = Arc::clone(&failures);
        let stop = Arc::clone(&stop);
        let src = v.src.clone();
        let dst = v.dst.clone();
        let handle = std::thread::spawn(move || {
            scanner::scan(
                &src, &dst, &excluder, &small_tx, &large_tx, &stats, &failures, &stop, tolerance,
            )
        });
        match handle.join() {
            Ok(r) => r,
            Err(_) => Err("el hilo de escaneo terminó de forma inesperada".to_string()),
        }
    };
    stats.scan_done.store(true, Ordering::Relaxed);

    if let Err(e) = scan_result {
        // Error fatal de escaneo (p. ej. destino inaccesible).
        stop.store(true, Ordering::Relaxed);
        for w in workers {
            let _ = w.join();
        }
        render_done.store(true, Ordering::Relaxed);
        let _ = progress_handle.join();
        eprintln!("Error fatal: {e}");
        return 2;
    }

    // ---- Esperar a los workers (las colas se cierran al soltar los senders) ----
    for w in workers {
        let _ = w.join();
    }
    render_done.store(true, Ordering::Relaxed);
    let _ = progress_handle.join();

    let cancelled = stop.load(Ordering::Relaxed);
    let snap = progress::Snapshot::take(&stats);
    let failed_list: Vec<FailedFile> = failures
        .lock()
        .map(|mut g| std::mem::take(&mut *g))
        .unwrap_or_default();

    // ---- Informe de errores ----
    let mut log_path: Option<std::path::PathBuf> = None;
    if !failed_list.is_empty() {
        let path = args
            .log_file
            .clone()
            .unwrap_or_else(|| std::path::PathBuf::from(cli::auto_log_name()));
        match report::write_report(&path, args.log_format, &failed_list, &v.src, &v.dst) {
            Ok(()) => log_path = Some(path),
            Err(e) => eprintln!(
                "Aviso: no se pudo escribir el log de errores '{}': {e}",
                paths::display(&path)
            ),
        }
    }

    // ---- Resumen final y código de salida ----
    progress::print_summary(
        &ui,
        &snap,
        start.elapsed(),
        &v.src,
        &v.dst,
        log_path.as_deref(),
        cancelled,
    );

    if cancelled {
        130
    } else if !failed_list.is_empty() {
        1
    } else {
        0
    }
}

fn spawn_worker(
    rx: Receiver<CopyJob>,
    opts: CopyOptions,
    buffer_size: usize,
    stats: Arc<Stats>,
    failures: Arc<Mutex<Vec<FailedFile>>>,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        // Buffer reutilizable por hilo: sin asignaciones por archivo.
        let mut buffer = vec![0u8; buffer_size.max(64 * 1024)];
        for job in rx.iter() {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            if let Ok(mut g) = stats.current.try_lock() {
                *g = paths::display(&job.src);
            }
            match copier::copy_with_retries(&job, &opts, &mut buffer, &stats, &failures, &stop) {
                Ok(()) => {}
                Err(CopyFailure::Cancelled) => break,
                Err(CopyFailure::Failed(_)) => {} // ya registrado en `failures`
            }
        }
        if let Ok(mut g) = stats.current.try_lock() {
            g.clear();
        }
    })
}
