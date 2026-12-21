$ErrorActionPreference = 'Stop'

$Repo = 'rotkonetworks/rotko-cli'
$Target = 'x86_64-pc-windows-msvc'
$Archive = "rotko-$Target.zip"
$Version = if ($env:ROTKO_VERSION) { $env:ROTKO_VERSION } else { 'latest' }
$InstallDir = if ($env:ROTKO_INSTALL_DIR) { $env:ROTKO_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'rotko\bin' }

if ($Version -eq 'latest') {
    $BaseUrl = "https://github.com/$Repo/releases/latest/download"
} else {
    $BaseUrl = "https://github.com/$Repo/releases/download/$Version"
}

$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("rotko-install-" + [System.Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $TmpDir | Out-Null

try {
    $ArchivePath = Join-Path $TmpDir $Archive
    $SumsPath = Join-Path $TmpDir 'sha256sums.txt'

    Write-Host "Downloading $Archive ($Version)..."
    Invoke-WebRequest -Uri "$BaseUrl/$Archive" -OutFile $ArchivePath -UseBasicParsing
    Invoke-WebRequest -Uri "$BaseUrl/sha256sums.txt" -OutFile $SumsPath -UseBasicParsing

    $Expected = $null
    foreach ($Line in Get-Content $SumsPath) {
        if ($Line -match '^([0-9a-fA-F]{64})\s+\*?(.+)$') {
            if ($Matches[2].Trim() -eq $Archive) {
                $Expected = $Matches[1].ToLowerInvariant()
                break
            }
        }
    }
    if (-not $Expected) {
        throw "Checksum entry not found for $Archive in sha256sums.txt"
    }

    $Actual = (Get-FileHash -Algorithm SHA256 -Path $ArchivePath).Hash.ToLowerInvariant()
    if ($Actual -ne $Expected) {
        throw "Checksum mismatch for $Archive (expected $Expected, got $Actual)"
    }

    Expand-Archive -Path $ArchivePath -DestinationPath $TmpDir -Force
    $ExeSrc = Join-Path $TmpDir 'rotko.exe'
    if (-not (Test-Path $ExeSrc)) {
        throw 'Archive did not contain rotko.exe'
    }

    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    $ExeDest = Join-Path $InstallDir 'rotko.exe'
    Copy-Item -Path $ExeSrc -Destination $ExeDest -Force

    $UserPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $Entries = @()
    if ($UserPath) {
        $Entries = $UserPath -split ';' | Where-Object { $_ -ne '' }
    }
    $AlreadyInUserPath = $Entries | Where-Object { $_.TrimEnd('\') -ieq $InstallDir.TrimEnd('\') }
    if (-not $AlreadyInUserPath) {
        $NewUserPath = if ($UserPath) { "$UserPath;$InstallDir" } else { $InstallDir }
        [Environment]::SetEnvironmentVariable('Path', $NewUserPath, 'User')
        Write-Host "Added $InstallDir to your User PATH (restart your terminal to pick it up everywhere)."
    }

    $SessionEntries = $env:Path -split ';' | Where-Object { $_ -ne '' }
    $AlreadyInSession = $SessionEntries | Where-Object { $_.TrimEnd('\') -ieq $InstallDir.TrimEnd('\') }
    if (-not $AlreadyInSession) {
        $env:Path = "$InstallDir;$env:Path"
    }

    & $ExeDest --version
    Write-Host "Installed to $ExeDest"
}
finally {
    if (Test-Path $TmpDir) {
        Remove-Item -Recurse -Force $TmpDir
    }
}
