//! Operaciones con archivos que `std` no ofrece.

use std::io;
use std::path::Path;
use windows::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

/// Intercambia lo que hay en `a` y en `b` (archivos o carpetas del mismo
/// volumen). Windows no tiene un intercambio atómico: se hace con tres
/// renombrados y, si falla a mitad, se deshace lo hecho.
pub fn swap(a: &Path, b: &Path) -> io::Result<()> {
    if !b.exists() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "no existe el destino del intercambio"));
    }
    let parked = a.with_extension(format!("swap-{}", std::process::id()));
    rename(a, &parked)?;
    if let Err(e) = rename(b, a) {
        let _ = rename(&parked, a);
        return Err(e);
    }
    if let Err(e) = rename(&parked, b) {
        let _ = rename(a, b);
        let _ = rename(&parked, a);
        return Err(e);
    }
    Ok(())
}

fn rename(from: &Path, to: &Path) -> io::Result<()> {
    let (from, to) = (wide_path(from), wide_path(to));
    // SAFETY: rutas UTF-16 terminadas en nulo que viven toda la llamada.
    unsafe {
        MoveFileExW(
            windows_core::PCWSTR(from.as_ptr()),
            windows_core::PCWSTR(to.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xFFFF))
}

fn wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

/// Si el usuario puede escribir en `path` (crear archivos dentro si es una
/// carpeta). Se comprueba creando y borrando un archivo: los permisos de NTFS
/// no se pueden deducir de los atributos.
pub fn is_writable(path: &Path) -> bool {
    if path.is_dir() {
        let probe = path.join(format!(".midulive-write-{}", std::process::id()));
        let ok = std::fs::write(&probe, b"").is_ok();
        let _ = std::fs::remove_file(&probe);
        return ok;
    }
    std::fs::OpenOptions::new().append(true).open(path).is_ok()
}

/// Bytes libres para el usuario en el volumen de `path`.
pub fn free_space(path: &Path) -> Option<u64> {
    let path = wide_path(path);
    let mut free = 0u64;
    // SAFETY: ruta terminada en nulo y salida local.
    unsafe { GetDiskFreeSpaceExW(windows_core::PCWSTR(path.as_ptr()), Some(&mut free), None, None) }.ok()?;
    Some(free)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swaps_folders() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("version"), "1").unwrap();
        std::fs::write(b.join("version"), "2").unwrap();
        swap(&a, &b).unwrap();
        assert_eq!(std::fs::read_to_string(a.join("version")).unwrap(), "2");
        assert_eq!(std::fs::read_to_string(b.join("version")).unwrap(), "1");
        assert!(swap(&a, &dir.path().join("missing")).is_err());
        assert!(is_writable(dir.path()));
        assert!(free_space(dir.path()).unwrap() > 0);
    }
}
