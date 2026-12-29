param(
    [string]$ServerHost = "",
    [switch]$ForceConfig,
    [switch]$NonInteractive,
    [switch]$FromSource,
    [string]$BinDir = "$env:LOCALAPPDATA\Microsoft\WindowsApps",
    [string]$ConfigDir = "$env:LOCALAPPDATA\opened-ai"
)

$ErrorActionPreference = "Stop"
$RepoDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$ReleaseRepo = "axtentz/opened-ai"

function Normalize-ServerRoot([string]$Raw) {
    $clean = $Raw.Trim().TrimEnd('/')
    if ($clean.EndsWith('/v1')) {
        $clean = $clean.Substring(0, $clean.Length - 3)
    }
    if ([string]::IsNullOrWhiteSpace($clean)) {
        return "http://127.0.0.1:8080"
    }
    if ($clean -match '^https?://') {
        return $clean
    }
    if ($clean.Contains(':')) {
        return "http://$clean"
    }
    return "http://${clean}:8080"
}

$DestBin = Join-Path $BinDir "oai.exe"

# Descarga oai-x86_64-pc-windows-msvc.zip del release v<version de Cargo.toml> (ver
# .github/workflows/release.yml). Devuelve $false si no hay release; el instalador compila entonces con cargo.
function Install-Prebuilt {
    $ProgressPreference = "SilentlyContinue"
    $versionLine = Select-String -Path (Join-Path $RepoDir "Cargo.toml") -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1
    if (-not $versionLine) { return $false }
    $version = $versionLine.Matches[0].Groups[1].Value
    $target = "x86_64-pc-windows-msvc"
    $asset = "oai-$target.zip"
    $base = "https://github.com/$ReleaseRepo/releases/download/v$version"
    $tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("oai-install-" + [guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $tmp | Out-Null
    try {
        Write-Host "    Descargando $base/$asset..."
        try {
            Invoke-WebRequest -UseBasicParsing -Uri "$base/$asset" -OutFile (Join-Path $tmp $asset)
        } catch {
            return $false
        }
        $sums = Join-Path $tmp "SHA256SUMS"
        try {
            Invoke-WebRequest -UseBasicParsing -Uri "$base/SHA256SUMS" -OutFile $sums
        } catch {
            $sums = $null
            Write-Warning "La release no publica SHA256SUMS; $asset se instala sin verificar."
        }
        if ($sums) {
            $expected = $null
            foreach ($line in Get-Content $sums) {
                $parts = $line.Trim() -split "\s+", 2
                if ($parts.Count -eq 2 -and $parts[1].TrimStart("*") -eq $asset) { $expected = $parts[0] }
            }
            if ($expected) {
                $actual = (Get-FileHash -Algorithm SHA256 (Join-Path $tmp $asset)).Hash
                if ($actual -ne $expected) {
                    throw "El SHA-256 de $asset no coincide con SHA256SUMS. Abortando."
                }
            } else {
                Write-Warning "SHA256SUMS no incluye $asset; se instala sin verificar."
            }
        }
        Expand-Archive -Force -Path (Join-Path $tmp $asset) -DestinationPath $tmp
        New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
        Copy-Item -Force (Join-Path $tmp "oai-$target\oai.exe") $DestBin
        Write-Host "    Binario precompilado v$version ($target) instalado." -ForegroundColor Green
        return $true
    } finally {
        Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $tmp
    }
}

function Install-FromSource {
    Write-Host "    Verificando Rust / Cargo..."
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        $cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
        if (Test-Path (Join-Path $cargoBin "cargo.exe")) {
            $env:PATH = "$cargoBin;$env:PATH"
        }
    }

    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        Write-Host "No se encontró 'cargo'. Instala Rust desde https://rustup.rs o con: winget install Rustlang.Rustup" -ForegroundColor Yellow
        exit 1
    }

    Write-Host "    Compilando opened-ai en modo release..."
    cargo build --release --manifest-path (Join-Path $RepoDir "Cargo.toml")
    if ($LASTEXITCODE -ne 0) {
        throw "Falló 'cargo build --release'."
    }
    New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
    Copy-Item -Force (Join-Path $RepoDir "target\release\oai.exe") $DestBin
}

Write-Host "==> [1/3] Instalando oai.exe en $BinDir..." -ForegroundColor Cyan
if ($FromSource) {
    Install-FromSource
} elseif (-not (Install-Prebuilt)) {
    Write-Host "    No hay binario precompilado para esta versión; se compila desde el código fuente." -ForegroundColor Yellow
    Install-FromSource
}

Write-Host "==> [2/3] Configurando $ConfigDir (skills + config.yaml)..." -ForegroundColor Cyan
$DestSkills = Join-Path $ConfigDir "skills"
New-Item -ItemType Directory -Force -Path $DestSkills | Out-Null
Copy-Item -Recurse -Force (Join-Path $RepoDir "skills\*") $DestSkills

$TargetConfig = Join-Path $ConfigDir "config.yaml"
if ((-not (Test-Path $TargetConfig)) -or $ForceConfig -or (-not [string]::IsNullOrWhiteSpace($ServerHost))) {
    if ([string]::IsNullOrWhiteSpace($ServerHost) -and (-not $NonInteractive)) {
        $ServerHost = Read-Host "IP/host del PC servidor con llama-swap (Enter para 127.0.0.1:8080, ej. 192.168.18.10)"
    }
    if ([string]::IsNullOrWhiteSpace($ServerHost)) {
        $ServerHost = "127.0.0.1:8080"
    }
    $ServerRoot = Normalize-ServerRoot $ServerHost
    $Template = Get-Content -Raw -Encoding UTF8 (Join-Path $RepoDir "config\config.yaml")
    $Rendered = $Template.Replace("http://127.0.0.1:8080", $ServerRoot)
    Set-Content -Path $TargetConfig -Value $Rendered -Encoding UTF8
    Write-Host "Configuración escrita en: $TargetConfig -> $ServerRoot/v1" -ForegroundColor Green
} else {
    Write-Host "Se conserva configuración existente en: $TargetConfig (usa -ForceConfig o -ServerHost para actualizarla)." -ForegroundColor Yellow
}

# Perfiles con nombre (config.<perfil>.yaml -> `oai --profile <perfil>`): se copian si no existen
Get-ChildItem -Path (Join-Path $RepoDir "config") -Filter "config.*.yaml" |
    # config.local* es la configuración privada de quien desarrolla y tendría prioridad sobre la global
    Where-Object { $_.Name -notlike "config.local*" } | ForEach-Object {
    $ProfileDst = Join-Path $ConfigDir $_.Name
    if ((-not (Test-Path $ProfileDst)) -or $ForceConfig) {
        Copy-Item -Force $_.FullName $ProfileDst
        Write-Host "Perfil instalado: $ProfileDst" -ForegroundColor Green
    }
}

Write-Host ""
Write-Host "==> [3/3] Instalación completada." -ForegroundColor Green
& $DestBin agents
Write-Host ""
Write-Host "Comprobando conexión al servidor LLM..." -ForegroundColor Cyan
try {
    & $DestBin status
} catch {
    Write-Host "Aviso: No se pudo conectar aún al servidor llama-swap. Verifica que esté activo y el puerto 8080 abierto." -ForegroundColor Yellow
}

