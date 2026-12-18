/// Ajustes que se incrustan al compilar (los leen `option_env!`). No van en el
/// código: cada build usa los suyos, del entorno o de `.env.local` (ignorado por git).
const BUILD_SETTINGS: [&str; 3] =
    ["MIDULIVE_TWITCH_CLIENT_ID", "MIDULIVE_YOUTUBE_CLIENT_ID", "MIDULIVE_YOUTUBE_CLIENT_SECRET"];

fn main() {
    let root = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    embed_resources(&root);

    // Lo que ya viene en el entorno manda sobre `.env.local`. Si el archivo no
    // existe no se vigila (Cargo recompilaría siempre): tras crearlo, toca build.rs.
    for key in BUILD_SETTINGS {
        println!("cargo:rerun-if-env-changed={key}");
    }
    let env_file = root.join(".env.local");
    let Ok(text) = std::fs::read_to_string(&env_file) else { return };
    println!("cargo:rerun-if-changed={}", env_file.display());
    for line in text.lines().map(str::trim).filter(|l| !l.starts_with('#')) {
        let Some((key, value)) = line.split_once('=') else { continue };
        let (key, value) = (key.trim(), value.trim().trim_matches('"'));
        if BUILD_SETTINGS.contains(&key) && !value.is_empty() && std::env::var_os(key).is_none() {
            println!("cargo:rustc-env={key}={value}");
        }
    }
}

/// Icono y versión del ejecutable (el actualizador lee esa versión para
/// comprobar lo que descarga). El manifiesto lo incrusta GPUI (ver
/// vendor/gpui-pre/MIDULIVE.md).
fn embed_resources(root: &std::path::Path) {
    let version = env!("CARGO_PKG_VERSION");
    let numbers: Vec<u16> = version.split(['.', '-']).take(3).map(|n| n.parse().unwrap_or(0)).collect();
    let [major, minor, patch] = [0, 1, 2].map(|i| numbers.get(i).copied().unwrap_or(0));
    let resources = root.join("resources");
    let rc = format!(
        r#"#pragma code_page(65001)
#include <winver.h>
1 ICON "{icon}"
VS_VERSION_INFO VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILEOS VOS_NT_WINDOWS32
FILETYPE VFT_APP
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904b0"
    BEGIN
      VALUE "CompanyName", "Midulive"
      VALUE "FileDescription", "Midulive"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "Midulive"
      VALUE "LegalCopyright", "Based on Midulive by midudev. GPL-3.0-only"
      VALUE "OriginalFilename", "Midulive.exe"
      VALUE "ProductName", "Midulive"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#,
        icon = resources.join("Midulive.ico").display().to_string().replace('\\', "\\\\"),
    );
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("midulive.rc");
    std::fs::write(&out, rc).expect("midulive.rc");
    println!("cargo:rerun-if-changed={}", resources.join("Midulive.ico").display());
    embed_resource::compile(&out, embed_resource::NONE).manifest_optional().unwrap();
}
