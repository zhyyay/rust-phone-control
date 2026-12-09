[CmdletBinding()]
param(
    [string]$OutputDirectory = '',
    [string]$BuildDirectory = ''
)

$ErrorActionPreference = 'Stop'
$ScriptDirectory = Split-Path -Parent $MyInvocation.MyCommand.Path
if ([string]::IsNullOrWhiteSpace($ScriptDirectory)) {
    throw 'Unable to resolve the build script directory from its invocation path.'
}
if ([string]::IsNullOrWhiteSpace($OutputDirectory)) {
    $OutputDirectory = Join-Path $ScriptDirectory '..\target\debug'
}
if ([string]::IsNullOrWhiteSpace($BuildDirectory)) {
    $BuildDirectory = Join-Path $ScriptDirectory '..\target\iphonemirror-cmake'
}
$ExpectedRevision = '6ad13174f6929eee828040ce3d5825bde5976780'
$RepoRoot = (Resolve-Path (Join-Path $ScriptDirectory '..')).Path
$SourceRoot = Join-Path $RepoRoot 'vendor\iPhoneMirror'
$OutputDirectory = [IO.Path]::GetFullPath($OutputDirectory)
$BuildDirectory = [IO.Path]::GetFullPath($BuildDirectory)

if (-not (Test-Path (Join-Path $SourceRoot 'CMakeLists.txt'))) {
    throw "iPhoneMirror submodule is missing. Run: git submodule update --init vendor/iPhoneMirror"
}
$actualRevision = (& git -C $SourceRoot rev-parse HEAD).Trim()
if ($LASTEXITCODE -ne 0 -or $actualRevision -ne $ExpectedRevision) {
    throw "Unexpected iPhoneMirror revision. Expected $ExpectedRevision, found $actualRevision"
}
$DiagnosticPatch = Join-Path $RepoRoot 'patches\iphonemirror-dnssd-diagnostics.patch'
if (Test-Path -LiteralPath $DiagnosticPatch -PathType Leaf) {
    # Run git through cmd.exe so expected native stderr from a failed
    # --reverse check cannot become a terminating PowerShell error.
    $gitExe = (Get-Command git.exe -ErrorAction Stop).Source
    $gitPrefix = '""' + $gitExe + '"" -C ""' + $SourceRoot + '"" apply '
    $patchArg = '""' + $DiagnosticPatch + '""'

    & $env:ComSpec /d /c ($gitPrefix + '--reverse --check ' + $patchArg + ' >nul 2>nul')
    $reverseCheckExit = $LASTEXITCODE
    if ($reverseCheckExit -eq 0) {
        Write-Host 'iPhoneMirror DNS-SD diagnostics patch is already applied.'
    }
    else {
        & $env:ComSpec /d /c ($gitPrefix + '--check ' + $patchArg + ' >nul 2>nul')
        $forwardCheckExit = $LASTEXITCODE
        if ($forwardCheckExit -ne 0) {
            throw 'iPhoneMirror DNS-SD diagnostics patch does not apply cleanly to the pinned submodule. Check the submodule revision and local changes.'
        }
        & $env:ComSpec /d /c ($gitPrefix + $patchArg + ' >nul 2>nul')
        if ($LASTEXITCODE -ne 0) {
            throw "Failed to apply iPhoneMirror DNS-SD diagnostics patch: $LASTEXITCODE"
        }
        Write-Host 'Applied iPhoneMirror DNS-SD diagnostics patch.'
    }
}

if (-not (Get-Command cmake -ErrorAction SilentlyContinue)) {
    throw 'CMake 3.25 or newer is required and must be available on PATH.'
}

New-Item -ItemType Directory -Force -Path $OutputDirectory, $BuildDirectory | Out-Null
Write-Host "Building pinned iPhoneMirror $ExpectedRevision (Windows x64, Release)..."
& cmake -S $SourceRoot -B $BuildDirectory -A x64 -DIPHONEMIRROR_BUILD_TESTS=OFF
if ($LASTEXITCODE -ne 0) { throw "iPhoneMirror CMake configure failed: $LASTEXITCODE" }
& cmake --build $BuildDirectory --config Release --target iPhoneMirror.Core iPhoneMirror.WirelessHost
if ($LASTEXITCODE -ne 0) { throw "iPhoneMirror native build failed: $LASTEXITCODE" }

$coreMatches = @(Get-ChildItem -LiteralPath $BuildDirectory -Filter 'iPhoneMirror.Core.dll' -File -Recurse | Where-Object { $_.Directory.Name -eq 'Release' })
$hostMatches = @(Get-ChildItem -LiteralPath $BuildDirectory -Filter 'iPhoneMirror.WirelessHost.exe' -File -Recurse | Where-Object { $_.Directory.Name -eq 'Release' })
if ($coreMatches.Count -ne 1) { throw "Expected one iPhoneMirror.Core.dll, found $($coreMatches.Count)." }
if ($hostMatches.Count -ne 1) { throw "Expected one iPhoneMirror.WirelessHost.exe, found $($hostMatches.Count)." }

$wirelessOutput = Join-Path $OutputDirectory 'Wireless'
New-Item -ItemType Directory -Force -Path $wirelessOutput | Out-Null
Copy-Item -LiteralPath $coreMatches[0].FullName -Destination $OutputDirectory -Force
foreach ($dll in (Get-ChildItem -LiteralPath $coreMatches[0].DirectoryName -Filter '*.dll' -File)) {
    if ($dll.Name -ne 'iPhoneMirror.Core.dll') {
        Copy-Item -LiteralPath $dll.FullName -Destination $OutputDirectory -Force
    }
}
Copy-Item -LiteralPath $hostMatches[0].FullName -Destination $wirelessOutput -Force
foreach ($dll in (Get-ChildItem -LiteralPath $hostMatches[0].DirectoryName -Filter '*.dll' -File)) {
    Copy-Item -LiteralPath $dll.FullName -Destination $wirelessOutput -Force
}

$coreWireless = Join-Path $coreMatches[0].DirectoryName 'Wireless'
if (Test-Path -LiteralPath $coreWireless -PathType Container) {
    Get-ChildItem -LiteralPath $coreWireless -File |
        Copy-Item -Destination $wirelessOutput -Force
}

foreach ($file in @('LICENSE', 'COPYING', 'THIRD_PARTY_NOTICES.md')) {
    $sourceFile = Join-Path $SourceRoot $file
    if (Test-Path -LiteralPath $sourceFile -PathType Leaf) {
        Copy-Item -LiteralPath $sourceFile -Destination $OutputDirectory -Force
    }
}
$licenseDirectory = Join-Path $SourceRoot 'licenses'
if (Test-Path -LiteralPath $licenseDirectory -PathType Container) {
    Copy-Item -LiteralPath $licenseDirectory -Destination $OutputDirectory -Recurse -Force
}

$coreDll = Join-Path $OutputDirectory 'iPhoneMirror.Core.dll'
$hostExe = Join-Path $wirelessOutput 'iPhoneMirror.WirelessHost.exe'
if (-not (Test-Path -LiteralPath $coreDll) -or -not (Test-Path -LiteralPath $hostExe)) {
    throw 'iPhoneMirror runtime staging is incomplete.'
}
Write-Host "iPhoneMirror runtime staged:"
Write-Host "  Core: $coreDll"
Write-Host "  WirelessHost: $hostExe"
Write-Host 'Run cargo check --all-targets after staging the runtime.'
