# Compila y empaqueta la versión de Cargo.toml para publicarla:
#
#   dist\Midulive-X.Y.Z-windows-x64.zip          la carpeta Midulive (el ejecutable y sus avisos legales)
#   dist\Midulive-X.Y.Z-windows-x64.zip.sha256   su suma
#   dist\release-notes.md                        novedades desde la versión anterior
#
# Lo usa scripts\release.ps1. Firma: si MIDULIVE_SIGN_CERT tiene la huella de un
# certificado de firma de código del almacén del usuario, el ejecutable se firma
# con signtool (con sello de tiempo) y el actualizador exigirá esa firma a las
# versiones siguientes.
$ErrorActionPreference = 'Stop'
Set-Location (Join-Path $PSScriptRoot '..')

$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.*)"' | Select-Object -First 1).Matches[0].Groups[1].Value
$zip = "dist\Midulive-$version-windows-x64.zip"
$notes = 'dist\release-notes.md'

# Sin Client ID de Twitch integrado, cada usuario pega el de su aplicación en Ajustes → Emisión.
$hasTwitch = $env:MIDULIVE_TWITCH_CLIENT_ID -or ((Test-Path .env.local) -and (Select-String -Path .env.local -Pattern '^MIDULIVE_TWITCH_CLIENT_ID=.+' -Quiet))
if (-not $hasTwitch) { Write-Warning 'Sin MIDULIVE_TWITCH_CLIENT_ID: el Client ID de Twitch se pedirá en Ajustes → Emisión.' }

cargo build --release --locked
if ($LASTEXITCODE -ne 0) { throw 'la compilación falló' }

$stage = 'dist\stage'
Remove-Item -Recurse -Force $stage, $zip, "$zip.sha256" -ErrorAction SilentlyContinue
$app = New-Item -ItemType Directory -Force (Join-Path $stage 'Midulive')
Copy-Item target\release\midulive.exe (Join-Path $app 'Midulive.exe')
Copy-Item LICENSE, NOTICE.md, TRADEMARKS.md, THIRD_PARTY_LICENSES.md $app

if ($env:MIDULIVE_SIGN_CERT) {
    $signtool = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\signtool.exe" | Sort-Object FullName | Select-Object -Last 1
    if (-not $signtool) { throw 'no se encuentra signtool.exe (Windows SDK)' }
    & $signtool.FullName sign /sha1 $env:MIDULIVE_SIGN_CERT /fd SHA256 /tr http://timestamp.digicert.com /td SHA256 (Join-Path $app 'Midulive.exe')
    if ($LASTEXITCODE -ne 0) { throw 'no se pudo firmar el ejecutable' }
} else {
    Write-Warning 'Sin MIDULIVE_SIGN_CERT el ejecutable no va firmado (SmartScreen avisará al abrirlo).'
}

Compress-Archive -Path (Join-Path $stage 'Midulive') -DestinationPath $zip
$hash = (Get-FileHash -Algorithm SHA256 $zip).Hash.ToLower()
"$hash  $(Split-Path $zip -Leaf)" | Set-Content -NoNewline -Encoding ascii "$zip.sha256"
Remove-Item -Recurse -Force $stage

# Notas: los commits desde la versión anterior, por tipo. Los de la web (scope «web»)
# no cambian la app y no salen.
# Sin etiquetas, `git describe` falla: todas las notas desde el principio.
$previous = & { $ErrorActionPreference = 'Continue'; git describe --tags --abbrev=0 --match 'v[0-9]*' --exclude "v$version" HEAD 2>$null }
$range = if ($LASTEXITCODE -eq 0 -and $previous) { "$previous..HEAD" } else { 'HEAD' }
$subjects = git log --format=%s $range
$out = New-Object System.Text.StringBuilder
foreach ($section in @(@('feat', 'New'), @('fix', 'Fixes'), @('perf', 'Performance'))) {
    $type, $title = $section
    $lines = $subjects | Where-Object { $_ -match "^$type(\(|!?:)" -and $_ -notmatch "^$type\(web\)" } |
        ForEach-Object { '- ' + ($_ -replace '^[a-z]+(\([^)]*\))?!?: ', '') }
    if ($lines) { [void]$out.Append("## $title`n`n$($lines -join "`n")`n`n") }
}
[void]$out.Append("## Install`n`nUnzip it somewhere your user can write to (for example ``%LOCALAPPDATA%\Programs``) and open ``Midulive\Midulive.exe``. Later versions install themselves from the **Update** button.`n`nRequires 64-bit Windows 10 (1903) or Windows 11 with a Direct3D 11 graphics card.`n")
[System.IO.File]::WriteAllText((Join-Path (Get-Location) $notes), $out.ToString())

Write-Host "Paquete: $zip"
Write-Host "Notas: $notes"
