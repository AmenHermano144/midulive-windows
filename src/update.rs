//! Actualizaciones de la app: busca la última versión publicada en GitHub, la
//! descarga, comprueba que es la que dice ser y pone su carpeta en el sitio de
//! la que está abierta.
//!
//! La versión se publica como un zip con la carpeta `Midulive` (el ejecutable
//! y lo que lo acompaña). El SHA-256 de la release detecta descargas corruptas
//! y la versión del ejecutable descargado tiene que ser la anunciada. Si la app
//! abierta está firmada (Authenticode), la nueva tiene que llevar la misma
//! firma: así una release manipulada no se instala aunque cuadre su SHA-256.

use crate::i18n::tr;
use crate::twitch::http;
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Repositorio de GitHub del que salen las versiones.
pub const REPO: &str = "AmenHermano144/midulive-windows";
/// Carpeta de la app y su ejecutable dentro del zip de cada versión.
const APP_NAME: &str = "Midulive";
const EXE_NAME: &str = "Midulive.exe";
/// La app comprimida ocupa unos 15 MB: el límite sólo evita llenar la memoria.
const MAX_DOWNLOAD: usize = 256 * 1024 * 1024;

/// Versión `X.Y.Z`, con un sufijo opcional (`-beta.1`) que va antes de la final.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    numbers: [u64; 3],
    pre: Option<String>,
}

impl Version {
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim().trim_start_matches('v');
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) => (core, Some(pre.to_string())),
            None => (text, None),
        };
        let mut parts = core.split('.').map(|n| n.parse::<u64>().ok());
        let numbers = [parts.next()??, parts.next()??, parts.next()??];
        parts.next().is_none().then_some(Self { numbers, pre })
    }

    pub fn current() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION")).expect("versión de Cargo.toml")
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Con los mismos números, la versión final va después de sus betas.
        self.numbers.cmp(&other.numbers).then_with(|| match (&self.pre, &other.pre) {
            (None, None) => std::cmp::Ordering::Equal,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(_), None) => std::cmp::Ordering::Less,
            (Some(a), Some(b)) => a.cmp(b),
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [major, minor, patch] = self.numbers;
        write!(f, "{major}.{minor}.{patch}")?;
        if let Some(pre) = &self.pre {
            write!(f, "-{pre}")?;
        }
        Ok(())
    }
}

/// Una versión publicada.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    /// Notas de la release, en Markdown.
    pub notes: String,
    /// Página de la release en GitHub.
    pub page: String,
    zip_url: String,
    sha256_url: String,
}

impl Release {
    /// Una versión de ejemplo para las pruebas de la interfaz.
    #[cfg(test)]
    pub fn sample(version: &str, notes: &str) -> Self {
        Self {
            version: Version::parse(version).expect("versión"),
            notes: notes.into(),
            page: format!("https://github.com/{REPO}/releases/tag/v{version}"),
            zip_url: String::new(),
            sha256_url: String::new(),
        }
    }
}

#[derive(serde::Deserialize)]
struct GitHubRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(serde::Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
}

/// La última versión publicada, si es más nueva que `current`.
pub fn check(current: &Version) -> Result<Option<Release>> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let resp = http::request("GET", &url, &[("X-GitHub-Api-Version", "2022-11-28")], http::Body::None)
        .context(tr("No se pudo consultar la última versión", "Could not look up the latest version"))?;
    if !resp.ok() {
        bail!("{}", trf!("GitHub respondió {}: {}", "GitHub answered {}: {}", resp.status, resp.error_message()));
    }
    newer_release(resp.json()?, current)
}

fn newer_release(release: GitHubRelease, current: &Version) -> Result<Option<Release>> {
    let version = Version::parse(&release.tag_name)
        .ok_or_else(|| anyhow!(trf!("Versión no válida: {}", "Invalid version: {}", release.tag_name)))?;
    if release.draft || release.prerelease || version <= *current {
        return Ok(None);
    }
    let zip_name = format!("Midulive-{version}-windows-x64.zip");
    let asset = |name: &str| release.assets.iter().find(|a| a.name == name).map(|a| a.browser_download_url.clone());
    let missing = || anyhow!(trf!("La versión {version} no trae {zip_name}", "Version {version} has no {zip_name}"));
    Ok(Some(Release {
        zip_url: asset(&zip_name).ok_or_else(missing)?,
        sha256_url: asset(&format!("{zip_name}.sha256")).ok_or_else(missing)?,
        notes: release.body.unwrap_or_default().trim().to_string(),
        page: release.html_url,
        version,
    }))
}

/// Lo que trae una versión, según las notas de su release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Changes {
    pub version: Version,
    /// Página de la release en GitHub.
    pub page: String,
    /// Día de publicación (`AAAA-MM-DD`).
    pub date: Option<String>,
    /// Apartados de las notas (`New`, `Fixes`…) con sus puntos.
    pub sections: Vec<(String, Vec<String>)>,
}

/// Las versiones publicadas después de `from` y hasta `to` (incluida), de la
/// más nueva a la más antigua.
pub fn changes_between(from: &Version, to: &Version) -> Result<Vec<Changes>> {
    let url = format!("https://api.github.com/repos/{REPO}/releases?per_page=100");
    let resp = http::request("GET", &url, &[("X-GitHub-Api-Version", "2022-11-28")], http::Body::None)
        .context(tr("No se pudieron leer las novedades", "Could not read what's new"))?;
    if !resp.ok() {
        bail!("{}", trf!("GitHub respondió {}: {}", "GitHub answered {}: {}", resp.status, resp.error_message()));
    }
    Ok(select_changes(resp.json()?, from, to))
}

fn select_changes(releases: Vec<GitHubRelease>, from: &Version, to: &Version) -> Vec<Changes> {
    let mut changes: Vec<Changes> = releases
        .into_iter()
        .filter(|release| !release.draft && !release.prerelease)
        .filter_map(|release| {
            let version = Version::parse(&release.tag_name)?;
            (version > *from && version <= *to).then(|| Changes {
                sections: note_sections(release.body.as_deref().unwrap_or_default()),
                date: release.published_at.and_then(|date| date.get(..10).map(str::to_string)),
                page: release.html_url,
                version,
            })
        })
        .collect();
    changes.sort_by(|a, b| b.version.cmp(&a.version));
    changes
}

/// Los puntos de las notas de una release, por apartado (`## New`, `## Fixes`…).
/// El de instalación no cuenta: no es una novedad.
pub fn note_sections(notes: &str) -> Vec<(String, Vec<String>)> {
    let mut sections: Vec<(String, Vec<String>)> = Vec::new();
    let mut title = String::new();
    for line in notes.lines().map(str::trim) {
        if let Some(heading) = line.strip_prefix("## ") {
            title = heading.trim().to_string();
            continue;
        }
        let Some(item) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) else { continue };
        if title.eq_ignore_ascii_case("install") || item.trim().is_empty() {
            continue;
        }
        match sections.last_mut() {
            Some((last, items)) if *last == title => items.push(item.trim().to_string()),
            _ => sections.push((title.clone(), vec![item.trim().to_string()])),
        }
    }
    sections
}

/// La carpeta de la app que está abierta (la de `Midulive.exe`), o `None` si
/// no se ejecuta desde una versión empaquetada (`cargo run` da `midulive.exe`
/// dentro de `target`).
pub fn running_app() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    (exe.file_name()? == EXE_NAME).then(|| exe.parent().map(Path::to_path_buf)).flatten()
}

/// Por qué no se puede instalar encima de `app`; `None` si se puede. En esos
/// casos sólo queda descargarla a mano desde la página de la release.
pub fn install_blocker(app: Option<&Path>) -> Option<&'static str> {
    let Some(app) = app else {
        return Some(tr("Midulive no se está ejecutando desde su carpeta.", "Midulive isn't running from its folder."));
    };
    let parent = app.parent().unwrap_or(app);
    if !::platform::fs::is_writable(parent) || !::platform::fs::is_writable(app) {
        return Some(tr(
            "Tu usuario no tiene permiso para cambiar la carpeta de la app (p. ej. en Archivos de programa).",
            "Your user isn't allowed to change the app's folder (e.g. in Program Files).",
        ));
    }
    None
}

/// Carpeta donde se prepara la versión nueva: junto a la app, en el mismo
/// volumen, para poder intercambiarlas con un renombrado.
fn staging_dir(app: &Path) -> PathBuf {
    app.parent().unwrap_or(app).join(".Midulive-update")
}

/// Descarga `release`, comprueba que es íntegra y que es la versión anunciada
/// (con la misma firma que la abierta, si ésta la tiene) y la deja lista junto
/// a `app` para [`install_when_closed`]. `progress(recibido, total)` informa de
/// la descarga.
pub fn prepare(release: &Release, app: &Path, progress: &mut dyn FnMut(usize, Option<usize>)) -> Result<PathBuf> {
    let zip = http::download_with_progress(&release.zip_url, MAX_DOWNLOAD, progress)?;
    let expected = http::download(&release.sha256_url)?;
    let expected = String::from_utf8_lossy(&expected);
    let expected = expected.split_whitespace().next().unwrap_or_default();
    ensure!(
        expected.eq_ignore_ascii_case(&sha256_hex(&zip)),
        "{}",
        tr("La descarga no coincide con su SHA-256", "The download doesn't match its SHA-256")
    );

    let stage = staging_dir(app);
    clean(&stage);
    std::fs::create_dir_all(&stage)?;
    let zip_path = stage.join("Midulive.zip");
    std::fs::write(&zip_path, &zip)?;
    let unzipped = stage.join("app");
    std::fs::create_dir_all(&unzipped)?;
    // `tar` viene con Windows 10 (1803) y descomprime zip. Con su ruta: otro
    // `tar` del PATH (Git, MSYS) no entiende zip.
    let system = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    run(Command::new(system.join("System32").join("tar.exe")).arg("-xf").arg(&zip_path).arg("-C").arg(&unzipped))
        .context(tr("No se pudo descomprimir la versión nueva", "Could not unzip the new version"))?;
    let _ = std::fs::remove_file(&zip_path);
    let entries: Vec<_> = std::fs::read_dir(&unzipped)?.filter_map(|e| e.ok()).map(|e| e.file_name()).collect();
    ensure!(
        entries == [APP_NAME],
        "{}",
        tr("El zip no contiene sólo la carpeta Midulive", "The zip doesn't contain only the Midulive folder")
    );
    let new_app = unzipped.join(APP_NAME);
    verify(&new_app, &release.version, std::env::current_exe().ok().as_deref())?;
    Ok(new_app)
}

/// Comprueba que `app` es Midulive `version` y, si `current` (el ejecutable
/// abierto) está firmado, que la nueva lleva la misma firma.
fn verify(app: &Path, version: &Version, current: Option<&Path>) -> Result<()> {
    let exe = app.join(EXE_NAME);
    let found = ::platform::trust::file_version(&exe).unwrap_or_default();
    ensure!(
        Version::parse(&found).is_some_and(|found| found.numbers == version.numbers),
        "{}",
        trf!("La app descargada es la versión {found}, no la {version}", "The downloaded app is version {found}, not {version}")
    );
    if let Some(signer) = current.and_then(::platform::trust::signer) {
        ensure!(
            ::platform::trust::signer(&exe).as_deref() == Some(signer.as_str()),
            "{}",
            trf!("La app descargada no está firmada por {signer}", "The downloaded app isn't signed by {signer}")
        );
    }
    Ok(())
}

/// Argumento con el que la app se lanza a sí misma para terminar de instalar.
pub const FINISH_FLAG: &str = "--finish-update";
/// Tiempo máximo que se espera a que se cierre la app para instalar.
const WAIT_FOR_EXIT: Duration = Duration::from_secs(120);

/// Deja programada la instalación de `new_app` (de [`prepare`]): en cuanto se
/// cierre este proceso, otro ([`finish`]) pone su carpeta en el sitio de `app` y la abre.
///
/// Windows no deja renombrar una carpeta con un ejecutable en marcha: quien
/// instala es una copia del ejecutable nuevo, fuera de las dos carpetas.
pub fn install_when_closed(new_app: &Path, app: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    /// `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP`: sin consola y sin que le
    /// lleguen los Ctrl+C de la app.
    const DETACHED: u32 = 0x0000_0008 | 0x0000_0200;
    let stage = staging_dir(app);
    let installer = stage.join("install.exe");
    std::fs::copy(new_app.join(EXE_NAME), &installer)
        .context(tr("No se pudo preparar la instalación", "Could not prepare the installation"))?;
    Command::new(installer)
        .arg(FINISH_FLAG)
        .arg(std::process::id().to_string())
        .arg(new_app)
        .arg(app)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(DETACHED)
        .spawn()
        .context(tr("No se pudo programar la instalación", "Could not schedule the installation"))?;
    Ok(())
}

/// `Midulive.exe --finish-update <pid> <app nueva> <app>`: espera a que se
/// cierre la app `pid`, intercambia las dos carpetas y abre la nueva. Si algo
/// falla, abre la de antes y lo deja anotado para que lo cuente al abrirse.
pub fn finish(args: &[String]) -> i32 {
    let at = args.iter().position(|a| a == FINISH_FLAG).unwrap_or(0);
    let (Some(pid), Some(new_app), Some(app)) =
        (args.get(at + 1).and_then(|p| p.parse::<u32>().ok()), args.get(at + 2), args.get(at + 3))
    else {
        log::error!("{FINISH_FLAG}: argumentos no válidos: {args:?}");
        return 2;
    };
    let (new_app, app) = (Path::new(new_app), Path::new(app));
    // Sólo se trabaja dentro de la carpeta de actualizaciones de esa app.
    let stage = staging_dir(app);
    if !new_app.starts_with(&stage) || new_app.file_name() != Some(APP_NAME.as_ref()) {
        log::error!("{FINISH_FLAG}: {} no está en {}", new_app.display(), stage.display());
        return 2;
    }
    let deadline = std::time::Instant::now() + WAIT_FOR_EXIT;
    while ::platform::process::is_alive(pid) {
        if std::time::Instant::now() > deadline {
            log::warn!("Midulive no se ha cerrado: la actualización se descarta");
            return 1;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    // El ejecutable puede tardar un momento en soltarse tras cerrarse el proceso.
    let mut swapped = ::platform::fs::swap(new_app, app);
    for _ in 0..10 {
        if swapped.is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
        swapped = ::platform::fs::swap(new_app, app);
    }
    match swapped {
        Ok(()) => log::info!("Versión nueva instalada en {}", app.display()),
        Err(error) => {
            log::error!("No se pudo reemplazar {}: {error}", app.display());
            if let Some(marker) = failure_marker() {
                let _ = std::fs::write(marker, trf!("No se pudo reemplazar la app: {error}", "Could not replace the app: {error}"));
            }
        }
    }
    // La app se vuelve a abrir con el mismo entorno (perfil y carpeta de
    // registro); la carpeta de la actualización la borra ella al arrancar.
    match Command::new(app.join(EXE_NAME)).current_dir(app).spawn() {
        Ok(_) => 0,
        Err(error) => {
            log::error!("No se pudo abrir {}: {error}", app.display());
            1
        }
    }
}

fn failure_marker() -> Option<PathBuf> {
    Some(dirs::cache_dir()?.join("Midulive/update-failed.txt"))
}

/// Por qué falló la última instalación, si falló (sólo se cuenta una vez).
pub fn take_failure() -> Option<String> {
    let marker = failure_marker()?;
    let text = std::fs::read_to_string(&marker).ok()?;
    let _ = std::fs::remove_file(&marker);
    Some(text)
}

/// Borra lo que quedara de una actualización a medias. La carpeta sólo se usa
/// mientras se prepara una versión nueva.
pub fn clean_leftovers(app: &Path) {
    clean(&staging_dir(app));
}

fn clean(stage: &Path) {
    if stage.exists() {
        let _ = std::fs::remove_dir_all(stage);
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// Ejecuta una herramienta del sistema; si falla, el error lleva lo que dijo.
fn output(command: &mut Command) -> Result<String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let out = command.stdin(Stdio::null()).output().with_context(|| program.clone())?;
    if !out.status.success() {
        bail!("{program}: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn run(command: &mut Command) -> Result<()> {
    output(command).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    #[test]
    fn compares_versions() {
        assert!(v("0.3.0") > v("0.2.9"));
        assert!(v("v0.10.0") > v("0.9.1"));
        assert!(v("1.0.0") > v("1.0.0-beta.2"));
        assert!(v("1.0.0-beta.2") > v("1.0.0-beta.1"));
        assert_eq!(v("v1.2.3"), v("1.2.3"));
        assert_eq!(v("1.2.3-rc.1").to_string(), "1.2.3-rc.1");
        for bad in ["", "1.2", "1.2.3.4", "a.b.c", "first-live-stream"] {
            assert!(Version::parse(bad).is_none(), "{bad}");
        }
        assert_eq!(Version::current().to_string(), env!("CARGO_PKG_VERSION"));
    }

    fn github(tag: &str, assets: &[&str]) -> GitHubRelease {
        GitHubRelease {
            tag_name: tag.into(),
            html_url: format!("https://github.com/{REPO}/releases/tag/{tag}"),
            body: Some("## New\n\n- something\n".into()),
            draft: false,
            prerelease: false,
            published_at: Some(format!("2026-12-1{}T20:00:00Z", tag.len() % 10)),
            assets: assets
                .iter()
                .map(|name| GitHubAsset { name: name.to_string(), browser_download_url: format!("https://example.com/{name}") })
                .collect(),
        }
    }

    #[test]
    fn picks_newer_releases_with_their_zip() {
        let zip = ["Midulive-0.4.0-windows-x64.zip", "Midulive-0.4.0-windows-x64.zip.sha256"];
        let release = newer_release(github("v0.4.0", &zip), &v("0.3.0")).unwrap().unwrap();
        assert_eq!(release.version, v("0.4.0"));
        assert_eq!(release.zip_url, "https://example.com/Midulive-0.4.0-windows-x64.zip");
        assert_eq!(release.sha256_url, "https://example.com/Midulive-0.4.0-windows-x64.zip.sha256");
        assert_eq!(release.notes, "## New\n\n- something");
        assert!(newer_release(github("v0.4.0", &zip), &v("0.4.0")).unwrap().is_none(), "la misma");
        assert!(newer_release(github("v0.4.0", &zip), &v("0.5.0")).unwrap().is_none(), "una anterior");
        assert!(newer_release(github("v0.4.0", &zip[..1]), &v("0.3.0")).is_err(), "sin su SHA-256");
        let mut pre = github("v0.4.0", &zip);
        pre.prerelease = true;
        assert!(newer_release(pre, &v("0.3.0")).unwrap().is_none(), "las betas no se ofrecen");
    }

    #[test]
    fn parses_the_github_answer() {
        let json = r#"{"tag_name":"v0.3.0","html_url":"https://github.com/AmenHermano144/midulive-windows/releases/tag/v0.3.0",
            "draft":false,"prerelease":false,"body":null,"assets":[
            {"name":"Midulive-0.3.0-windows-x64.zip","browser_download_url":"https://x/z"},
            {"name":"Midulive-0.3.0-windows-x64.zip.sha256","browser_download_url":"https://x/s"}]}"#;
        let release: GitHubRelease = serde_json::from_str(json).unwrap();
        assert_eq!(newer_release(release, &v("0.2.0")).unwrap().unwrap().notes, "");
    }

    #[test]
    fn reads_release_notes_by_section() {
        let notes = "## New\n\n- stream to Facebook\n- redesign Settings\n\n## Fixes\n\n* fix the chat\n\n\
                     ## Install\n\n- not a change\n```sh\nbrew install\n```";
        assert_eq!(
            note_sections(notes),
            [
                ("New".to_string(), vec!["stream to Facebook".to_string(), "redesign Settings".to_string()]),
                ("Fixes".to_string(), vec!["fix the chat".to_string()]),
            ]
        );
        assert!(note_sections("Sin lista").is_empty());
    }

    #[test]
    fn collects_the_versions_in_between() {
        let releases = ["v0.1.0", "v0.4.0", "v0.2.0", "v0.3.0", "v0.5.0", "first-live-stream"].map(|tag| github(tag, &[]));
        let versions = |from: &str, to: &str| {
            select_changes(releases.iter().map(|r| github(&r.tag_name, &[])).collect(), &v(from), &v(to))
                .into_iter()
                .map(|c| c.version.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(versions("0.1.0", "0.4.0"), ["0.4.0", "0.3.0", "0.2.0"], "de la más nueva a la más antigua");
        assert_eq!(versions("0.3.0", "0.4.0"), ["0.4.0"]);
        assert!(versions("0.4.0", "0.4.0").is_empty());
        let changes = select_changes(vec![github("v0.4.0", &[])], &v("0.3.0"), &v("0.4.0"));
        assert_eq!(changes[0].date.as_deref(), Some("2026-12-16"));
        assert_eq!(changes[0].sections, [("New".to_string(), vec!["something".to_string()])]);
    }

    #[test]
    fn knows_where_it_cannot_install() {
        assert!(install_blocker(None).is_some());
        assert!(install_blocker(Some(Path::new(r"C:\Windows\System32\Midulive"))).is_some());
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join(APP_NAME);
        std::fs::create_dir_all(&app).unwrap();
        assert_eq!(install_blocker(Some(&app)), None);
        assert_eq!(staging_dir(&app), dir.path().join(".Midulive-update"));
    }

    #[test]
    fn hashes() {
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}

#[cfg(test)]
mod network_tests {
    use super::*;

    /// Descarga y verifica la última versión publicada, como antes de instalarla.
    /// `cargo test -- --ignored downloads_and_verifies_the_latest_release` (necesita red).
    #[test]
    #[ignore]
    fn downloads_and_verifies_the_latest_release() {
        let release = check(&v0()).unwrap().expect("hay versiones publicadas");
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join(APP_NAME);
        std::fs::create_dir_all(&app).unwrap();
        let mut last = (0, None);
        let new_app = prepare(&release, &app, &mut |got, total| last = (got, total)).unwrap();
        println!("{} → {} ({last:?})", release.version, new_app.display());
        assert_eq!(Some(last.0), last.1, "el progreso llega al total");
        // Otra versión ya no pasa la verificación.
        assert!(verify(&new_app, &v0(), None).is_err());
        clean_leftovers(&app);
    }

    fn v0() -> Version {
        Version::parse("0.0.0").unwrap()
    }
}
