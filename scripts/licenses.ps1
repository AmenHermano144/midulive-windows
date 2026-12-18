# Regenera THIRD_PARTY_LICENSES.md con las licencias de todas las dependencias.
# Ejecutar tras cambiar dependencias. Requiere cargo-about:
#   cargo install --locked cargo-about --features cli
$ErrorActionPreference = 'Stop'
Set-Location (Join-Path $PSScriptRoot '..')
cargo about generate --locked -c about.toml -o THIRD_PARTY_LICENSES.md scripts\licenses.hbs
if ($LASTEXITCODE -ne 0) { throw 'cargo about falló' }
Write-Host 'THIRD_PARTY_LICENSES.md actualizado'
