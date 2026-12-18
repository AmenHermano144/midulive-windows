//! Identidad de un ejecutable: su versión y quién lo firmó (Authenticode).

use std::path::Path;
use windows::Win32::Foundation::HWND;
use windows::Win32::Security::Cryptography::{CERT_NAME_SIMPLE_DISPLAY_TYPE, CertGetNameStringW};
use windows::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO, WTD_CHOICE_FILE,
    WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE, WTHelperGetProvSignerFromChain,
    WTHelperProvDataFromStateData, WinVerifyTrust,
};
use windows::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW};

fn wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

/// Versión del recurso VERSIONINFO del ejecutable («0.4.0»).
pub fn file_version(path: &Path) -> Option<String> {
    let wide = wide_path(path);
    let file = windows_core::PCWSTR(wide.as_ptr());
    // SAFETY: ruta terminada en nulo; el búfer tiene el tamaño que pide el
    // sistema y `info` apunta dentro de él mientras vive.
    unsafe {
        let size = GetFileVersionInfoSizeW(file, None);
        if size == 0 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        GetFileVersionInfoW(file, None, size, data.as_mut_ptr().cast()).ok()?;
        let mut info = std::ptr::null_mut();
        let mut len = 0u32;
        let root = crate::wide("\\");
        if !VerQueryValueW(data.as_ptr().cast(), windows_core::PCWSTR(root.as_ptr()), &mut info, &mut len).as_bool()
            || info.is_null()
            || (len as usize) < size_of::<VS_FIXEDFILEINFO>()
        {
            return None;
        }
        let fixed = &*info.cast::<VS_FIXEDFILEINFO>();
        let (ms, ls) = (fixed.dwFileVersionMS, fixed.dwFileVersionLS);
        Some(format!("{}.{}.{}", ms >> 16, ms & 0xFFFF, ls >> 16))
    }
}

/// Quién firmó `path` («Midulive Project»), si tiene una firma Authenticode
/// válida y de confianza. `None` si no está firmado o la firma no vale.
pub fn signer(path: &Path) -> Option<String> {
    let wide = wide_path(path);
    let mut file = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: windows_core::PCWSTR(wide.as_ptr()),
        ..Default::default()
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut file },
        dwStateAction: WTD_STATEACTION_VERIFY,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: estructuras locales que viven toda la función; el estado que abre
    // WinVerifyTrust se cierra siempre con WTD_STATEACTION_CLOSE. Los punteros
    // del proveedor se leen sólo entre medias.
    unsafe {
        let status = WinVerifyTrust(HWND(-1isize as *mut _), &mut action, std::ptr::from_mut(&mut data).cast());
        let name = (status == 0).then(|| {
            let provider = WTHelperProvDataFromStateData(data.hWVTStateData);
            if provider.is_null() {
                return None;
            }
            let signer = WTHelperGetProvSignerFromChain(provider, 0, false, 0);
            if signer.is_null() || (*signer).pasCertChain.is_null() {
                return None;
            }
            let cert = (*(*signer).pasCertChain).pCert;
            let mut buf = [0u16; 256];
            let len = CertGetNameStringW(cert, CERT_NAME_SIMPLE_DISPLAY_TYPE, 0, None, Some(&mut buf));
            (len > 1).then(|| crate::from_wide(&buf))
        });
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        let _ = WinVerifyTrust(HWND(-1isize as *mut _), &mut action, std::ptr::from_mut(&mut data).cast());
        name.flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_system_binaries() {
        let notepad = Path::new(r"C:\Windows\System32\notepad.exe");
        if notepad.is_file() {
            assert!(file_version(notepad).is_some_and(|v| v.split('.').count() == 3));
        }
        // Los binarios del sistema van firmados por catálogo, no dentro del
        // archivo; uno sin firma da `None`.
        assert!(signer(&std::env::current_exe().unwrap()).is_none());
    }
}
