# IVmon one-line Windows installer
# Usage: irm https://raw.githubusercontent.com/Number444/IVmon/main/install.ps1 | iex

$ErrorActionPreference = 'Stop'

$repo = 'Number444/IVmon'
$installDir = Join-Path $env:LOCALAPPDATA 'Programs\IVmon'
$destExe = Join-Path $installDir 'ivmon.exe'
$downloadUrl = "https://github.com/$repo/releases/latest/download/ivmon.exe"
$shaUrl = "https://github.com/$repo/releases/latest/download/ivmon.exe.sha256"
$skillUrl = "https://raw.githubusercontent.com/$repo/main/SKILL.md"
$destSkill = Join-Path $installDir 'SKILL.md'

if (-not (Test-Path $installDir)) {
    New-Item -ItemType Directory -Path $installDir -Force | Out-Null
}

Write-Host "[ivmon] Downloading latest ivmon.exe from GitHub Releases..." -ForegroundColor Cyan
$tmpExe = "$destExe.download"
Invoke-WebRequest -Uri $downloadUrl -OutFile $tmpExe -UseBasicParsing

# Optional SHA-256 verification when checksum asset is published
try {
    $shaText = (Invoke-WebRequest -Uri $shaUrl -UseBasicParsing -ErrorAction Stop).Content.Trim()
    $expectedHash = ($shaText -split '\s+')[0].ToUpperInvariant()
    if ($expectedHash -match '^[0-9A-F]{64}$') {
        $actualHash = (Get-FileHash -Path $tmpExe -Algorithm SHA256).Hash.ToUpperInvariant()
        if ($actualHash -ne $expectedHash) {
            Remove-Item $tmpExe -Force -ErrorAction SilentlyContinue
            throw "SHA-256 mismatch! expected=$expectedHash actual=$actualHash"
        }
        Write-Host "[ivmon] SHA-256 verified: $actualHash" -ForegroundColor Green
    }
} catch {
    if ($_.Exception.Message -like 'SHA-256 mismatch*') { throw }
}

Move-Item -Path $tmpExe -Destination $destExe -Force

# Fetch SKILL.md alongside ivmon.exe so AI Agents can discover and propose registering it
$skillSaved = $false
try {
    Invoke-WebRequest -Uri $skillUrl -OutFile $destSkill -UseBasicParsing -ErrorAction Stop
    $skillSaved = $true
} catch {}

# Add install directory to User PATH if missing
$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
$parts = @()
if ($userPath) { $parts = $userPath -split ';' | Where-Object { $_ -ne '' } }
if (-not ($parts | Where-Object { $_.TrimEnd('\') -ieq $installDir.TrimEnd('\') })) {
    $newUserPath = (($parts + $installDir) -join ';')
    [Environment]::SetEnvironmentVariable('Path', $newUserPath, 'User')
    Write-Host "[ivmon] Added $installDir to User PATH." -ForegroundColor Green
}

if (-not (($env:Path -split ';') | Where-Object { $_.TrimEnd('\') -ieq $installDir.TrimEnd('\') })) {
    $env:Path = "$installDir;$env:Path"
}

$ver = & $destExe --version
Write-Host "[ivmon] Installed successfully: $ver ($destExe)" -ForegroundColor Cyan
Write-Host "[ivmon] Run 'ivmon capabilities' to inspect host sensors (restart terminal if PATH was just added)." -ForegroundColor Gray
if ($skillSaved) {
    Write-Host "[ivmon] AI Agent Skill saved: $destSkill" -ForegroundColor Green
    Write-Host "[ivmon] For AI Agents: You may read SKILL.md above and ask the user whether to register it into your agent skills directory." -ForegroundColor Gray
}
