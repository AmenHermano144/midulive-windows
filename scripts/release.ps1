# Publica una versión nueva de Midulive para Windows.
#
#   .\scripts\release.ps1 0.5.0
#
# Pone la versión en Cargo.toml, hace el commit «chore(release): v0.5.0»,
# empaqueta la app con scripts\package.ps1, sube el commit con la etiqueta
# v0.5.0 y crea la release de GitHub con el zip, su SHA-256 y las notas de los
# commits desde la versión anterior. Si algo falla antes de subir nada, deshace
# el commit. Necesita `gh` con la sesión iniciada y permiso de escritura.
param([Parameter(Mandatory = $true)][string]$Version)
$ErrorActionPreference = 'Stop'
Set-Location (Join-Path $PSScriptRoot '..')

if ($Version -notmatch '^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$') { throw "versión no válida: $Version" }
$tag = "v$Version"
if (git status --porcelain) { throw 'hay cambios sin commit' }
if ((git rev-parse --abbrev-ref HEAD) -ne 'main') { throw 'las releases salen de main' }
git fetch --quiet --tags origin main
git merge-base --is-ancestor origin/main HEAD
if ($LASTEXITCODE -ne 0) { throw 'main va por detrás de origin/main' }
if (git rev-parse -q --verify "refs/tags/$tag") { throw "la versión $tag ya está publicada" }
gh auth status *> $null
if ($LASTEXITCODE -ne 0) { throw 'gh no tiene la sesión iniciada (gh auth login)' }

$manifest = Get-Content -Raw Cargo.toml
$updated = [regex]::Replace($manifest, '(?m)^version = ".*"', "version = `"$Version`"", 1)
Set-Content -NoNewline -Encoding utf8 Cargo.toml $updated
cargo update --workspace --quiet
git commit --quiet -am "chore(release): $tag"
try {
    & .\scripts\package.ps1
} catch {
    git reset --quiet --hard HEAD~1
    throw
}

$zip = "dist\Midulive-$Version-windows-x64.zip"
git tag $tag
git push --quiet origin main $tag
gh release create $tag $zip "$zip.sha256" --title "Midulive $Version" --notes-file dist\release-notes.md
Write-Host "Publicada $tag"
