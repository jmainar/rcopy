//! rcopy — copiador masivo de archivos para Windows.
//!
//! Biblioteca con los módulos internos; el binario `rcopy.exe` vive en `main.rs`.

pub mod cli;
pub mod copier;
pub mod paths;
pub mod progress;
pub mod report;
pub mod scanner;
pub mod storage;
