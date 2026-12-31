[CmdletBinding()]
param(
    [switch]$RebuildIcons,
    [switch]$SkipInstaller,
    [switch]$AllowUsernameSubstr,
    [string]$IsccPath
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
Set-Location $repoRoot

function Read-WorkspaceVersion {
    param([string]$CargoTomlPath)
    $raw = Get-Content -Raw -Path $CargoTomlPath
    if ($raw -match '(?ms)\[workspace\.package\].*?^\s*version\s*=\s*"([^"]+)"') {
        return $Matches[1]
    }
    throw "Failed to parse [workspace.package].version from $CargoTomlPath"
}

function Read-PluginVersion {
    param([string]$PluginTomlPath)
    if (-not (Test-Path -LiteralPath $PluginTomlPath)) {
        return "0.1.0"
    }
    foreach ($line in (Get-Content -Path $PluginTomlPath)) {
        $trimmed = $line.Trim()
        if ($trimmed.StartsWith("[")) {
            break
        }
        if ($trimmed -match '^version\s*=\s*"([^"]+)"') {
            return $Matches[1]
        }
    }
    return "0.1.0"
}

function Update-CatalogRegistry {
    param(
        [string]$RegistryPath,
        [string]$AppVersion,
        [System.Collections.Generic.List[object]]$PluginArtifacts
    )

    if (-not (Test-Path -LiteralPath $RegistryPath) -or $PluginArtifacts.Count -eq 0) {
        return
    }

    $utf8NoBom = [System.Text.UTF8Encoding]::new($false)
    $raw = [System.IO.File]::ReadAllText($RegistryPath, $utf8NoBom)

    $artifactById = @{}
    foreach ($art in $PluginArtifacts) {
        $artifactById[$art.Id] = $art
    }

    $itemsKeyMatch = [regex]::Match($raw, '"items"\s*:\s*\[')
    if (-not $itemsKeyMatch.Success) {
        throw "Could not find 'items' array in $RegistryPath"
    }

    $scanStart = $itemsKeyMatch.Index + $itemsKeyMatch.Length
    $inString = $false
    $escaped = $false
    $depth = 0
    $objStart = -1
    $cursor = 0
    $sb = [System.Text.StringBuilder]::new($raw.Length + 256)
    $updatedIds = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)

    for ($i = $scanStart; $i -lt $raw.Length; $i++) {
        $ch = $raw[$i]
        if ($inString) {
            if ($escaped) {
                $escaped = $false
            } elseif ($ch -eq '\') {
                $escaped = $true
            } elseif ($ch -eq '"') {
                $inString = $false
            }
            continue
        }

        if ($ch -eq '"') {
            $inString = $true
        } elseif ($ch -eq '{') {
            if ($depth -eq 0) {
                $objStart = $i
            }
            $depth++
        } elseif ($ch -eq '}') {
            $depth--
            if ($depth -eq 0 -and $objStart -ge 0) {
                $objLen = $i - $objStart + 1
                $objText = $raw.Substring($objStart, $objLen)
                $idMatch = [regex]::Match($objText, '"id"\s*:\s*"([^"]+)"')
                if ($idMatch.Success) {
                    $itemId = $idMatch.Groups[1].Value
                    if ($artifactById.ContainsKey($itemId)) {
                        $art = $artifactById[$itemId]
                        $releaseUrl = "https://github.com/opvs-app/opvs/releases/download/v$AppVersion/$($art.File)"
                        $patched = $objText
                        $patched = [regex]::Replace($patched, '("version"\s*:\s*)"[^"]*"', "`${1}`"$($art.Version)`"", 1)
                        $patched = [regex]::Replace($patched, '("url"\s*:\s*)"[^"]*"', "`${1}`"$releaseUrl`"", 1)
                        $patched = [regex]::Replace($patched, '("sha256"\s*:\s*)"[^"]*"', "`${1}`"$($art.Sha256)`"", 1)
                        $patched = [regex]::Replace($patched, '("size_bytes"\s*:\s*)\d+', "`${1}$($art.SizeBytes)", 1)

                        $null = $sb.Append($raw.Substring($cursor, $objStart - $cursor))
                        $null = $sb.Append($patched)
                        $cursor = $i + 1
                        $null = $updatedIds.Add($itemId)
                    }
                }
                $objStart = -1
            }
        } elseif ($ch -eq ']' -and $depth -eq 0) {
            break
        }
    }

    $null = $sb.Append($raw.Substring($cursor))
    $updated = $sb.ToString()

    $todayUtc = [DateTime]::UtcNow.ToString("yyyy-MM-dd")
    $updated = [regex]::Replace($updated, '("updated_at"\s*:\s*)"[^"]*"', "`${1}`"$todayUtc`"", 1)

    # Validate resulting JSON and verify every built plugin was synced
    $parsed = $updated | ConvertFrom-Json
    foreach ($art in $PluginArtifacts) {
        if (-not $updatedIds.Contains($art.Id)) {
            throw "Plugin '$($art.Id)' was not found in $RegistryPath"
        }
        $entry = $parsed.items | Where-Object { $_.id -eq $art.Id } | Select-Object -First 1
        if (-not $entry -or $entry.sha256 -ne $art.Sha256 -or [int64]$entry.size_bytes -ne [int64]$art.SizeBytes) {
            throw "Catalog registry sync verification failed for plugin '$($art.Id)'"
        }
    }

    if ($updated -cne $raw) {
        [System.IO.File]::WriteAllText($RegistryPath, $updated, $utf8NoBom)
        Write-Host "      Synced plugin checksums & sizes into data\catalog\registry.json" -ForegroundColor Green
    } else {
        Write-Host "      data\catalog\registry.json is already up to date." -ForegroundColor DarkGray
    }
}

function Add-RemapPrefix {
    param(
        [System.Collections.Generic.List[string]]$Flags,
        [System.Collections.Generic.HashSet[string]]$Seen,
        [string]$From,
        [string]$To
    )
    if ([string]::IsNullOrWhiteSpace($From)) {
        return
    }
    $trimmed = $From.TrimEnd('\', '/')
    if ([string]::IsNullOrWhiteSpace($trimmed)) {
        return
    }
    $variants = @(
        $trimmed,
        $trimmed.Replace('\', '/'),
        $trimmed.ToLowerInvariant(),
        $trimmed.ToLowerInvariant().Replace('\', '/')
    )
    foreach ($v in $variants) {
        $pair = "$v=$To"
        if ($Seen.Add($pair)) {
            $Flags.Add("--remap-path-prefix")
            $Flags.Add($pair)
        }
    }
}

function Find-BinaryLeaks {
    param(
        [string]$BinaryPath,
        [string]$RepoRoot,
        [string]$UserProfile,
        [string]$UserName,
        [bool]$FailOnBareUsername
    )
    $bytes = [System.IO.File]::ReadAllBytes($BinaryPath)
    $asciiText = [System.Text.Encoding]::ASCII.GetString($bytes)
    $utf16Text = [System.Text.Encoding]::Unicode.GetString($bytes)

    $hardNeedles = [System.Collections.Generic.List[string]]::new()
    if (-not [string]::IsNullOrWhiteSpace($RepoRoot)) {
        $hardNeedles.Add($RepoRoot)
        $hardNeedles.Add($RepoRoot.Replace('\', '/'))
    }
    if (-not [string]::IsNullOrWhiteSpace($UserProfile)) {
        $hardNeedles.Add($UserProfile)
        $hardNeedles.Add($UserProfile.Replace('\', '/'))
    }
    if (-not [string]::IsNullOrWhiteSpace($UserName)) {
        $hardNeedles.Add("Users\$UserName")
        $hardNeedles.Add("Users/$UserName")
    }

    $leaksFound = $false
    foreach ($needle in ($hardNeedles | Select-Object -Unique)) {
        foreach ($enc in @(
            @{ Name = "ASCII"; Text = $asciiText },
            @{ Name = "UTF-16LE"; Text = $utf16Text }
        )) {
            $idx = $enc.Text.IndexOf($needle, [System.StringComparison]::OrdinalIgnoreCase)
            if ($idx -ge 0) {
                $start = [Math]::Max(0, $idx - 24)
                $len = [Math]::Min(120, $enc.Text.Length - $start)
                $snippet = ($enc.Text.Substring($start, $len) -replace '[^\x20-\x7E]', '.')
                Write-Host "[LEAK][$($enc.Name)] Found '$needle' -> ...$snippet..." -ForegroundColor Red
                $leaksFound = $true
            }
        }
    }

    if (-not [string]::IsNullOrWhiteSpace($UserName) -and $UserName.Length -ge 4) {
        foreach ($enc in @(
            @{ Name = "ASCII"; Text = $asciiText },
            @{ Name = "UTF-16LE"; Text = $utf16Text }
        )) {
            $idx = $enc.Text.IndexOf($UserName, [System.StringComparison]::OrdinalIgnoreCase)
            if ($idx -ge 0) {
                $start = [Math]::Max(0, $idx - 24)
                $len = [Math]::Min(120, $enc.Text.Length - $start)
                $snippet = ($enc.Text.Substring($start, $len) -replace '[^\x20-\x7E]', '.')
                if ($FailOnBareUsername) {
                    Write-Host "[LEAK][$($enc.Name)] Found username '$UserName' -> ...$snippet..." -ForegroundColor Red
                    $leaksFound = $true
                } else {
                    Write-Host "[WARN][$($enc.Name)] Substring '$UserName' found (ignored by -AllowUsernameSubstr) -> ...$snippet..." -ForegroundColor Yellow
                }
            }
        }
    }

    if ($leaksFound) {
        throw "Privacy check failed: local paths or username leaked into $BinaryPath"
    }
}

function Resolve-IsccCandidate {
    param([string]$PathOrDir)
    if ([string]::IsNullOrWhiteSpace($PathOrDir)) {
        return $null
    }
    $cleaned = $PathOrDir.Trim().Trim('"')
    if (Test-Path -LiteralPath $cleaned) {
        $item = Get-Item -LiteralPath $cleaned
        if ($item.PSIsContainer) {
            $exe = Join-Path $item.FullName "ISCC.exe"
            if (Test-Path -LiteralPath $exe) {
                return (Resolve-Path -LiteralPath $exe).Path
            }
        } elseif ($item.Name -ieq "ISCC.exe") {
            return $item.FullName
        }
    }
    return $null
}

function Find-InnoSetupCompiler {
    param([string]$ExplicitPath)

    if (-not [string]::IsNullOrWhiteSpace($ExplicitPath)) {
        $resolved = Resolve-IsccCandidate -PathOrDir $ExplicitPath
        if (-not $resolved) {
            throw "Explicit -IsccPath not found or invalid: $ExplicitPath"
        }
        return $resolved
    }

    if (-not [string]::IsNullOrWhiteSpace($env:ISCC)) {
        $resolved = Resolve-IsccCandidate -PathOrDir $env:ISCC
        if ($resolved) {
            return $resolved
        }
    }

    $cmd = Get-Command "ISCC.exe" -ErrorAction SilentlyContinue
    if ($cmd -and $cmd.Source) {
        return $cmd.Source
    }

    $candidates = [System.Collections.Generic.List[string]]::new()
    foreach ($ver in @("7", "6")) {
        if (-not [string]::IsNullOrWhiteSpace(${env:ProgramFiles(x86)})) {
            $candidates.Add((Join-Path ${env:ProgramFiles(x86)} "Inno Setup $ver\ISCC.exe"))
        }
        if (-not [string]::IsNullOrWhiteSpace($env:ProgramFiles)) {
            $candidates.Add((Join-Path $env:ProgramFiles "Inno Setup $ver\ISCC.exe"))
        }
        if (-not [string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
            $candidates.Add((Join-Path $env:LOCALAPPDATA "Programs\Inno Setup $ver\ISCC.exe"))
        }
    }

    foreach ($cand in $candidates) {
        $resolved = Resolve-IsccCandidate -PathOrDir $cand
        if ($resolved) {
            return $resolved
        }
    }

    # Check Windows Uninstall registry keys (prefers Inno Setup 7 over 6 via descending sort)
    $uninstallParents = @(
        "HKCU:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
        "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
        "HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall"
    )
    foreach ($parent in $uninstallParents) {
        if (-not (Test-Path -LiteralPath $parent)) {
            continue
        }
        $subkeys = @(Get-ChildItem -LiteralPath $parent -ErrorAction SilentlyContinue | Sort-Object -Property PSChildName -Descending)
        foreach ($sk in $subkeys) {
            $entry = Get-ItemProperty -LiteralPath $sk.PSPath -ErrorAction SilentlyContinue
            if (-not $entry) {
                continue
            }
            $props = $entry.PSObject.Properties
            $displayName = if ($props["DisplayName"]) { [string]$entry.DisplayName } else { "" }
            if ($displayName -notmatch "Inno Setup") {
                continue
            }
            foreach ($field in @("Inno Setup: App Path", "InstallLocation", "DisplayIcon")) {
                if ($props[$field] -and -not [string]::IsNullOrWhiteSpace([string]$entry.$field)) {
                    $rawVal = ([string]$entry.$field).Split(',')[0].Trim().Trim('"')
                    $dir = if (Test-Path -LiteralPath $rawVal) {
                        $item = Get-Item -LiteralPath $rawVal
                        if ($item.PSIsContainer) { $item.FullName } else { $item.DirectoryName }
                    } else {
                        $null
                    }
                    $resolved = Resolve-IsccCandidate -PathOrDir $dir
                    if ($resolved) {
                        return $resolved
                    }
                }
            }
        }
    }

    # Fallback: .iss file association compile command
    $classKeys = @(
        "HKCU:\SOFTWARE\Classes\InnoSetupScriptFile\shell\compile\command",
        "HKLM:\SOFTWARE\Classes\InnoSetupScriptFile\shell\compile\command"
    )
    foreach ($ck in $classKeys) {
        if (-not (Test-Path -LiteralPath $ck)) {
            continue
        }
        $p = Get-ItemProperty -LiteralPath $ck -ErrorAction SilentlyContinue
        if ($p -and $p.PSObject.Properties["(default)"]) {
            $cmdLine = [string]$p."(default)"
            if ($cmdLine -match '^"([^"]+)"') {
                $exeDir = Split-Path -Path $Matches[1] -Parent
                $resolved = Resolve-IsccCandidate -PathOrDir $exeDir
                if ($resolved) {
                    return $resolved
                }
            }
        }
    }

    return $null
}

$version = Read-WorkspaceVersion -CargoTomlPath (Join-Path $repoRoot "Cargo.toml")
$baseSemver = ($version -split '-')[0]
$numericVersion = "$baseSemver.0"
Write-Host "=== OPVS Release Build v$version ===" -ForegroundColor Cyan

# 1. Ensure icons are generated
$appIcoPath = Join-Path $repoRoot "assets\opvs.ico"
$iconPackDllPath = Join-Path $repoRoot "assets\opvs_icons.dll"
if ($RebuildIcons -or -not (Test-Path -LiteralPath $appIcoPath) -or -not (Test-Path -LiteralPath $iconPackDllPath)) {
    Write-Host "[1/5] Generating application icon & Icon Pack DLL..." -ForegroundColor Yellow
    & cargo run -p opvs-app --bin gen-icons
    if ($LASTEXITCODE -ne 0) {
        throw "gen-icons failed with exit code $LASTEXITCODE"
    }
} else {
    Write-Host "[1/5] Using existing opvs.ico and opvs_icons.dll (pass -RebuildIcons to regenerate)." -ForegroundColor DarkGray
}

# 2. Build anonymized release binary
Write-Host "[2/5] Building anonymized release binary (opvs.exe)..." -ForegroundColor Yellow
$flags = [System.Collections.Generic.List[string]]::new()
$seen = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)

$cargoHome = if (-not [string]::IsNullOrWhiteSpace($env:CARGO_HOME)) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE ".cargo" }
$rustupHome = if (-not [string]::IsNullOrWhiteSpace($env:RUSTUP_HOME)) { $env:RUSTUP_HOME } else { Join-Path $env:USERPROFILE ".rustup" }

# Order matters in rustc: last matching prefix wins (general first, specific last)
Add-RemapPrefix -Flags $flags -Seen $seen -From "C:\Users" -To "/u"
Add-RemapPrefix -Flags $flags -Seen $seen -From $env:USERPROFILE -To "/u"
Add-RemapPrefix -Flags $flags -Seen $seen -From $repoRoot -To "/opvs"
Add-RemapPrefix -Flags $flags -Seen $seen -From $rustupHome -To "/rustup"
Add-RemapPrefix -Flags $flags -Seen $seen -From $cargoHome -To "/cargo"
$flags.Add("-C")
$flags.Add("link-arg=/PDBALTPATH:%_PDB%")

# Strip absolute paths from __FILE__ in C/C++ crates compiled by MSVC (e.g. luau0-src)
$cargoTrimPrefix = "$($cargoHome.TrimEnd('\', '/'))\"
$msvcTrimFlag = if ($cargoTrimPrefix -match '\s') {
    "/d1trimfile:`"$cargoTrimPrefix`""
} else {
    "/d1trimfile:$cargoTrimPrefix"
}

$prevEncoded = $env:CARGO_ENCODED_RUSTFLAGS
$prevRustflags = $env:RUSTFLAGS
$prevCflags = $env:CFLAGS
$prevCxxflags = $env:CXXFLAGS
try {
    $env:RUSTFLAGS = $null
    $env:CARGO_ENCODED_RUSTFLAGS = ($flags -join ([string][char]0x1f))
    $env:CFLAGS = if ([string]::IsNullOrWhiteSpace($prevCflags)) { $msvcTrimFlag } else { "$prevCflags $msvcTrimFlag" }
    $env:CXXFLAGS = if ([string]::IsNullOrWhiteSpace($prevCxxflags)) { $msvcTrimFlag } else { "$prevCxxflags $msvcTrimFlag" }
    & cargo build --release -p opvs-app --bin opvs
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build --release failed with exit code $LASTEXITCODE"
    }
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS = $prevEncoded
    $env:RUSTFLAGS = $prevRustflags
    $env:CFLAGS = $prevCflags
    $env:CXXFLAGS = $prevCxxflags
}

$exePath = Join-Path $repoRoot "target\release\opvs.exe"
if (-not (Test-Path -LiteralPath $exePath)) {
    throw "Expected release binary not found at $exePath"
}

# 3. Privacy check on compiled binary
Write-Host "[3/5] Scanning opvs.exe for local path & username leaks..." -ForegroundColor Yellow
Find-BinaryLeaks `
    -BinaryPath $exePath `
    -RepoRoot $repoRoot `
    -UserProfile $env:USERPROFILE `
    -UserName $env:USERNAME `
    -FailOnBareUsername (-not $AllowUsernameSubstr)
$exeSizeMb = [Math]::Round(((Get-Item -LiteralPath $exePath).Length / 1MB), 2)
Write-Host "      Clean! opvs.exe size: $exeSizeMb MB" -ForegroundColor Green

# 4. Assemble clean staging tree, sync catalog registry, pack Portable ZIP & plugin ZIPs
Write-Host "[4/5] Staging release files, syncing catalog registry and packing Portable ZIP..." -ForegroundColor Yellow
$distDir = Join-Path $repoRoot "dist"
$stageDir = Join-Path $distDir "stage"
$portableStageDir = Join-Path $distDir "portable_stage"
$catalogDistDir = Join-Path $distDir "catalog"
$portableZipPath = Join-Path $distDir "OPVS-v$version-portable-win64.zip"
$setupExePath = Join-Path $distDir "OPVS_Setup_v$version.exe"

New-Item -ItemType Directory -Force -Path $distDir | Out-Null
if (Test-Path -LiteralPath $stageDir) { Remove-Item -LiteralPath $stageDir -Recurse -Force }
if (Test-Path -LiteralPath $portableStageDir) { Remove-Item -LiteralPath $portableStageDir -Recurse -Force }
if (Test-Path -LiteralPath $catalogDistDir) { Remove-Item -LiteralPath $catalogDistDir -Recurse -Force }
if (Test-Path -LiteralPath $portableZipPath) { Remove-Item -LiteralPath $portableZipPath -Force }
if (Test-Path -LiteralPath $setupExePath) { Remove-Item -LiteralPath $setupExePath -Force }

New-Item -ItemType Directory -Force -Path (Join-Path $stageDir "assets") | Out-Null
New-Item -ItemType Directory -Force -Path $catalogDistDir | Out-Null

Copy-Item -LiteralPath $exePath -Destination (Join-Path $stageDir "opvs.exe")
Copy-Item -LiteralPath $appIcoPath -Destination (Join-Path $stageDir "assets\opvs.ico")
if (-not (Test-Path -LiteralPath $iconPackDllPath)) {
    throw "opvs_icons.dll not found at $iconPackDllPath. Run with -RebuildIcons."
}
Copy-Item -LiteralPath $iconPackDllPath -Destination (Join-Path $stageDir "assets\opvs_icons.dll")

$mpvCandidates = @(
    (Join-Path $repoRoot "assets\libmpv-2.dll"),
    (Join-Path $repoRoot "libmpv-2.dll")
)
$mpvPath = $mpvCandidates | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
if (-not $mpvPath) {
    throw "libmpv-2.dll not found in assets\ or repo root. Place universal x86_64 libmpv-2.dll into assets\."
}
Copy-Item -LiteralPath $mpvPath -Destination (Join-Path $stageDir "assets\libmpv-2.dll")

# Example custom skin (never copy user configs, caches, or legacy adblock_domains.txt)
$exampleSkinDir = Join-Path $repoRoot "data\themes\custom-example"
if (Test-Path -LiteralPath $exampleSkinDir) {
    $dstSkinDir = Join-Path $stageDir "data\themes\custom-example"
    New-Item -ItemType Directory -Force -Path $dstSkinDir | Out-Null
    Copy-Item -Path (Join-Path $exampleSkinDir "*") -Destination $dstSkinDir -Recurse -Force
}

Add-Type -AssemblyName System.IO.Compression.FileSystem

# Official Luau plugins only (strict allowlist: never copy storage.json, bin\ffmpeg.exe, or temp files)
$officialPlugins = @("yt-dlp", "shikimori")
$catalogArtifacts = [System.Collections.Generic.List[object]]::new()
foreach ($pluginId in $officialPlugins) {
    $srcPluginDir = Join-Path $repoRoot "plugins\$pluginId"
    if (-not (Test-Path -LiteralPath $srcPluginDir)) {
        continue
    }
    $dstPluginDir = Join-Path $stageDir "plugins\$pluginId"
    New-Item -ItemType Directory -Force -Path $dstPluginDir | Out-Null
    foreach ($fileName in @("plugin.toml", "init.lua", "README.md")) {
        $srcFile = Join-Path $srcPluginDir $fileName
        if (Test-Path -LiteralPath $srcFile) {
            Copy-Item -LiteralPath $srcFile -Destination (Join-Path $dstPluginDir $fileName)
        }
    }

    $pluginVer = Read-PluginVersion -PluginTomlPath (Join-Path $dstPluginDir "plugin.toml")
    $pluginZipName = "plugin-$pluginId-$pluginVer.zip"
    $pluginZipPath = Join-Path $catalogDistDir $pluginZipName
    [System.IO.Compression.ZipFile]::CreateFromDirectory(
        $dstPluginDir,
        $pluginZipPath,
        [System.IO.Compression.CompressionLevel]::Optimal,
        $true
    )
    $pHash = (Get-FileHash -LiteralPath $pluginZipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    $pSize = (Get-Item -LiteralPath $pluginZipPath).Length
    $catalogArtifacts.Add([PSCustomObject]@{
        Id = $pluginId
        Version = $pluginVer
        File = $pluginZipName
        SizeBytes = $pSize
        Sha256 = $pHash
    })
}

# Auto-sync plugin version/url/sha256/size_bytes into data\catalog\registry.json BEFORE bundling it
$catalogRegSrc = Join-Path $repoRoot "data\catalog\registry.json"
if (Test-Path -LiteralPath $catalogRegSrc) {
    Update-CatalogRegistry `
        -RegistryPath $catalogRegSrc `
        -AppVersion $version `
        -PluginArtifacts $catalogArtifacts

    $dstCatalogDir = Join-Path $stageDir "data\catalog"
    New-Item -ItemType Directory -Force -Path $dstCatalogDir | Out-Null
    Copy-Item -LiteralPath $catalogRegSrc -Destination (Join-Path $dstCatalogDir "registry.json")
}

# Portable build = stage + portable.flag (installer stage deliberately omits portable.flag)
Copy-Item -LiteralPath $stageDir -Destination $portableStageDir -Recurse -Force
Set-Content -Path (Join-Path $portableStageDir "portable.flag") -Value "portable" -Encoding Ascii -NoNewline

[System.IO.Compression.ZipFile]::CreateFromDirectory(
    $portableStageDir,
    $portableZipPath,
    [System.IO.Compression.CompressionLevel]::Optimal,
    $false
)
Remove-Item -LiteralPath $portableStageDir -Recurse -Force

$zipSizeMb = [Math]::Round(((Get-Item -LiteralPath $portableZipPath).Length / 1MB), 2)
Write-Host "      Portable ZIP ready: $portableZipPath ($zipSizeMb MB)" -ForegroundColor Green

# 5. Build Inno Setup installer if available
$issPath = Join-Path $repoRoot "installer\OPVS_Setup.iss"
if ($SkipInstaller) {
    Write-Host "[5/5] Skipping Inno Setup installer (-SkipInstaller)." -ForegroundColor DarkGray
} elseif (-not (Test-Path -LiteralPath $issPath)) {
    Write-Host "[5/5] Skipping installer: $issPath not found yet." -ForegroundColor DarkGray
} else {
    $iscc = Find-InnoSetupCompiler -ExplicitPath $IsccPath
    if (-not $iscc) {
        Write-Host "[5/5] Inno Setup 7/6 (ISCC.exe) not found. Pass -IsccPath or install Inno Setup 7." -ForegroundColor Yellow
    } else {
        Write-Host "[5/5] Compiling Inno Setup installer via $iscc..." -ForegroundColor Yellow
        & $iscc `
            "/DAppVersion=$version" `
            "/DAppVersionNumeric=$numericVersion" `
            "/DStageDir=$stageDir" `
            "/DOutDir=$distDir" `
            "/DAppIcon=$appIcoPath" `
            $issPath
        if ($LASTEXITCODE -ne 0) {
            throw "ISCC.exe failed with exit code $LASTEXITCODE"
        }
        if (Test-Path -LiteralPath $setupExePath) {
            $setupSizeMb = [Math]::Round(((Get-Item -LiteralPath $setupExePath).Length / 1MB), 2)
            Write-Host "      Installer ready: $setupExePath ($setupSizeMb MB)" -ForegroundColor Green
        }
    }
}

# Generate SHA256SUMS.txt for GitHub Releases updater verification
$sumsPath = Join-Path $distDir "SHA256SUMS.txt"
$artifactPaths = [System.Collections.Generic.List[string]]::new()
if (Test-Path -LiteralPath $portableZipPath) {
    $artifactPaths.Add($portableZipPath)
}
if (Test-Path -LiteralPath $setupExePath) {
    $artifactPaths.Add($setupExePath)
}
if ($artifactPaths.Count -gt 0) {
    $sumLines = [System.Collections.Generic.List[string]]::new()
    foreach ($art in $artifactPaths) {
        $hash = (Get-FileHash -LiteralPath $art -Algorithm SHA256).Hash.ToLowerInvariant()
        $fileName = [System.IO.Path]::GetFileName($art)
        $sumLines.Add("$hash  $fileName")
    }
    Set-Content -LiteralPath $sumsPath -Value $sumLines -Encoding Ascii
    Write-Host "      Checksums ready: $sumsPath" -ForegroundColor Green
}

if ($catalogArtifacts.Count -gt 0) {
    Write-Host "      Catalog plugin packages (dist\catalog\):" -ForegroundColor Cyan
    foreach ($ca in $catalogArtifacts) {
        Write-Host ("      - {0} ({1} bytes) sha256={2}" -f $ca.File, $ca.SizeBytes, $ca.Sha256) -ForegroundColor DarkCyan
    }
}

Write-Host "=== Done ===" -ForegroundColor Cyan
