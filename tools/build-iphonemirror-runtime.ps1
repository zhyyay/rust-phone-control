[CmdletBinding()]
param(
    [string]$OutputDirectory = '',
    [string]$BuildDirectory = '',
    [string]$Python = 'python'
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
function Replace-ExactOnce {
    param(
        [string]$Text,
        [string]$Anchor,
        [string]$Replacement,
        [string]$Description
    )

    $first = $Text.IndexOf($Anchor, [StringComparison]::Ordinal)
    if ($first -lt 0) { throw "Source patch anchor not found: $Description" }
    $second = $Text.IndexOf($Anchor, $first + $Anchor.Length, [StringComparison]::Ordinal)
    if ($second -ge 0) { throw "Source patch anchor is not unique: $Description" }
    return $Text.Substring(0, $first) + $Replacement + $Text.Substring($first + $Anchor.Length)
}

function Build-IPhoneMirrorUsbBridge {
    $sourceScript = Join-Path $SourceRoot 'scripts\UsbBridgeBuildSource.ps1'
    $recipeRoot = Join-Path $SourceRoot 'scripts\usb-bridge-recipe'
    if (-not (Test-Path -LiteralPath $sourceScript -PathType Leaf) -or
        -not (Test-Path -LiteralPath $recipeRoot -PathType Container)) {
        throw 'Pinned iPhoneMirror USB bridge build recipe is incomplete.'
    }

    . $sourceScript
    $workRoot = Join-Path $RepoRoot 'target\usb-bridge-build'
    $environmentPath = Join-Path $RepoRoot 'target\usb-touch-bridge-python'
    $stage = New-UsbBridgeBuildSource -RecipeRoot $recipeRoot -SourceRoot (Join-Path $SourceRoot 'tools') -WorkRoot $workRoot
    try {
        $bridgeDirectory = Join-Path $OutputDirectory 'tools'
        New-Item -ItemType Directory -Force -Path $bridgeDirectory | Out-Null
        $bridgeOutput = Join-Path $bridgeDirectory 'iUsbBridge.exe'
        & (Join-Path $stage 'build.ps1') -BridgeOnly -BridgeOutputPath $bridgeOutput -EnvironmentPath $environmentPath -Python $Python
        if ($LASTEXITCODE -ne 0) {
            throw "iUsbBridge PyInstaller build failed: $LASTEXITCODE"
        }
        foreach ($required in @(
            $bridgeOutput,
            (Join-Path $bridgeDirectory '_internal'),
            (Join-Path $bridgeDirectory 'iUsbBridge.runtime.json')
        )) {
            if (-not (Test-Path -LiteralPath $required)) {
                throw "Packaged iUsbBridge runtime is incomplete: $required"
            }
        }
        Write-Host "iUsbBridge runtime staged: $bridgeOutput"
    }
    finally {
        Remove-UsbBridgeBuildSource -Stage $stage -WorkRoot $workRoot
    }
}

function Install-IPhoneMirrorDnsSdDiagnostics {
    $sourcePath = Join-Path $SourceRoot 'src\WirelessHost\DnsSdShim.cpp'
    if (-not (Test-Path -LiteralPath $sourcePath -PathType Leaf)) {
        throw "DNS-SD source file is missing: $sourcePath"
    }

    $source = [IO.File]::ReadAllText($sourcePath)
    $marker = '// IPHONE_MIRROR_DNSSD_DIAGNOSTICS_V1'
    if ($source.Contains($marker)) {
        $callCount = [regex]::Matches($source, 'dns_sd_diagnostic\(').Count
        if ($callCount -ne 7) {
            throw "DNS-SD diagnostic marker exists but expected 6 call sites plus the helper; found $($callCount - 1) call sites."
        }

        # Repair the two format strings emitted by diagnostics V1. Keep this
        # migration here because the submodule source is patched in-place and
        # the marker survives subsequent build-script runs.
        $updated = $source
        $updated = $updated.Replace(
            'dns_sd_diagnostic("register_return service={} type={} interface={} status={} status_hex=0x{:08X} callback_started={}", logical->name, logical->regtype, interface_index, static_cast<std::uint32_t>(status), operation->completion.callback_started());',
            'dns_sd_diagnostic("register_return service={} type={} interface={} status={} status_hex=0x{:08X} callback_started={}", logical->name, logical->regtype, interface_index, static_cast<std::uint32_t>(status), static_cast<std::uint32_t>(status), operation->completion.callback_started());')
        $updated = $updated.Replace(
            'dns_sd_diagnostic("register_callback service={} type={} interface={} status={} status_hex=0x{:08X}", logical->name, logical->regtype, operation->logical_interface, static_cast<std::uint32_t>(status));',
            'dns_sd_diagnostic("register_callback service={} type={} interface={} status={} status_hex=0x{:08X}", logical->name, logical->regtype, operation->logical_interface, static_cast<std::uint32_t>(status), static_cast<std::uint32_t>(status));')

        if ($updated -ne $source) {
            $tempPath = $sourcePath + '.dnssd-diagnostics.tmp'
            $backupPath = $sourcePath + '.dnssd-diagnostics.replace-backup'
            if (Test-Path -LiteralPath $tempPath) { Remove-Item -LiteralPath $tempPath -Force }
            if (Test-Path -LiteralPath $backupPath) { Remove-Item -LiteralPath $backupPath -Force }
            try {
                [IO.File]::WriteAllText($tempPath, $updated, [Text.UTF8Encoding]::new($false))
                [IO.File]::Replace($tempPath, $sourcePath, $backupPath)
                Remove-Item -LiteralPath $backupPath -Force
            }
            finally {
                if (Test-Path -LiteralPath $tempPath) { Remove-Item -LiteralPath $tempPath -Force }
            }
            Write-Host 'Repaired iPhoneMirror DNS-SD diagnostic format arguments.'
        }
        else {
            Write-Host 'iPhoneMirror DNS-SD diagnostics are already installed and valid.'
        }
        return
    }

    $newline = [regex]::Match($source, "\r\n|\n").Value
    if ([string]::IsNullOrEmpty($newline)) { throw 'Unable to determine DnsSdShim.cpp newline format.' }

    $helper = @'
template <typename... Args>
void dns_sd_diagnostic(std::format_string<Args...> format, Args&&... args) noexcept {
    try {
        const auto message = std::format(format, std::forward<Args>(args)...);
        std::array<wchar_t, MAX_PATH> path{};
        const auto length = GetTempPathW(
            static_cast<DWORD>(path.size()), path.data());
        if (length == 0 || length >= path.size()) return;
        std::wstring file(path.data(), length);
        file += L"iPhoneMirror-DnsSd.log";
        const auto handle = CreateFileW(file.c_str(), FILE_APPEND_DATA,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            nullptr, OPEN_ALWAYS, FILE_ATTRIBUTE_NORMAL, nullptr);
        if (handle == INVALID_HANDLE_VALUE) return;
        SYSTEMTIME now{};
        GetLocalTime(&now);
        const auto line = std::format(
            "[{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}] {}\r\n",
            now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute,
            now.wSecond, now.wMilliseconds, message);
        DWORD written{};
        WriteFile(handle, line.data(), static_cast<DWORD>(line.size()),
            &written, nullptr);
        CloseHandle(handle);
        OutputDebugStringA(line.c_str());
    } catch (...) {
    }
}
'@
    $helper = $helper.Trim()
    $helper = [regex]::Replace($helper, "\r\n|\n|\r", [string]$newline)

    $updated = $source
    $updated = Replace-ExactOnce $updated 'namespace {' ('namespace {' + $newline + $marker + $newline + $helper + $newline) 'anonymous namespace opening'

    $registerPinAnchor = '    pin_dns_sd_module();' + $newline + '    const auto status = DnsServiceRegister(&operation->request,'
    $registerPinReplacement = '    pin_dns_sd_module();' + $newline +
        '    dns_sd_diagnostic("register_begin service={} type={} interface={} native_interface={}", logical->name, logical->regtype, interface_index, operation->request.InterfaceIndex);' + $newline +
        '    const auto status = DnsServiceRegister(&operation->request,'
    $updated = Replace-ExactOnce $updated $registerPinAnchor $registerPinReplacement 'DnsServiceRegister call site'

    $registerReturnAnchor = '        &operation->cancel);'
    $registerReturnReplacement = $registerReturnAnchor + $newline +
        '    dns_sd_diagnostic("register_return service={} type={} interface={} status={} status_hex=0x{:08X} callback_started={}", logical->name, logical->regtype, interface_index, static_cast<std::uint32_t>(status), static_cast<std::uint32_t>(status), operation->completion.callback_started());'
    $updated = Replace-ExactOnce $updated $registerReturnAnchor $registerReturnReplacement 'DnsServiceRegister return'

    $callbackAnchor = '    const auto& logical = operation->logical;' + $newline + '    try {'
    $callbackReplacement = $callbackAnchor + $newline +
        '        if (operation->kind == DnsOperationKind::Register) {' + $newline +
        '            dns_sd_diagnostic("register_callback service={} type={} interface={} status={} status_hex=0x{:08X}", logical->name, logical->regtype, operation->logical_interface, static_cast<std::uint32_t>(status), static_cast<std::uint32_t>(status));' + $newline +
        '        }'
    $updated = Replace-ExactOnce $updated $callbackAnchor $callbackReplacement 'DNS-SD completion callback'

    $raopAnchor = '        if (!media_mode && !audio_withdrawal_test) {'
    $raopReplacement = $raopAnchor + $newline +
        '            dns_sd_diagnostic("register_skipped service={} type=_raop._tcp mode=mirror port={}", name, network_port);'
    $updated = Replace-ExactOnce $updated $raopAnchor $raopReplacement 'mirror-mode RAOP skip'

    $interfaceAnchor = '    const auto selected_interface = preferred_dns_sd_interface(interface_index);'
    $interfaceReplacement = $interfaceAnchor + $newline +
        '    dns_sd_diagnostic("register_request name={} type={} port={} requested_interface={} selected_interface={}", name, regtype, network_port, interface_index, selected_interface.value_or(0));'
    $updated = Replace-ExactOnce $updated $interfaceAnchor $interfaceReplacement 'selected DNS-SD interface'

    $instanceAnchor = '    if (!logical->instance) {'
    $instanceReplacement = $instanceAnchor + $newline +
        '        dns_sd_diagnostic("construct_instance_failed name={} type={} requested_interface={} selected_interface={} port={}", name, regtype, interface_index, selected_interface.value_or(0), network_port);'
    $updated = Replace-ExactOnce $updated $instanceAnchor $instanceReplacement 'DNS-SD instance construction failure'

    $callCount = [regex]::Matches($updated, 'dns_sd_diagnostic\(').Count
    if ($callCount -ne 7) { throw "Expected 6 DNS-SD diagnostic call sites plus the helper; found $($callCount - 1). No source changes were written." }

    $tempPath = $sourcePath + '.dnssd-diagnostics.tmp'
    $backupPath = $sourcePath + '.dnssd-diagnostics.replace-backup'
    if (Test-Path -LiteralPath $tempPath) { Remove-Item -LiteralPath $tempPath -Force }
    if (Test-Path -LiteralPath $backupPath) { Remove-Item -LiteralPath $backupPath -Force }
    try {
        [IO.File]::WriteAllText($tempPath, $updated, [Text.UTF8Encoding]::new($false))
        [IO.File]::Replace($tempPath, $sourcePath, $backupPath)
        Remove-Item -LiteralPath $backupPath -Force
    }
    finally {
        if (Test-Path -LiteralPath $tempPath) { Remove-Item -LiteralPath $tempPath -Force }
    }
    Write-Host 'Installed iPhoneMirror DNS-SD diagnostics using verified unique source anchors.'
}


function Install-IPhoneMirrorPreviewEdgeCrop {
    $sourcePath = Join-Path $SourceRoot 'src\Core\src\Renderer\D3D11PreviewRenderer.cpp'
    if (-not (Test-Path -LiteralPath $sourcePath -PathType Leaf)) {
        throw "iPhoneMirror preview renderer source is missing: $sourcePath"
    }

    $source = [IO.File]::ReadAllText($sourcePath)
    $marker = '// IPHONE_MIRROR_PREVIEW_EDGE_CROP_V2'
    $helper = @'
float2 cropVideoEdges(float2 uv) {
    // Crop a tiny amount from the final, rotated portrait sampling axis.
    // Applying this after rotateUv is important: before rotation it can
    // accidentally crop the left/right edges instead of top/bottom.
    uv.y = lerp(0.004, 0.996, uv.y);
    return uv;
}
'@
    $helper = $helper.Trim()
    if ($source.Contains($marker)) {
        if (-not $source.Contains('cropVideoEdges(rotateUv(screenUv(uv)))')) {
            throw 'Preview edge-crop V2 marker exists but shader call sites are incomplete.'
        }
        Write-Host 'iPhoneMirror preview edge crop V2 is already installed.'
        return
    }

    # Upgrade the earlier V1 patch (which cropped before rotation) back to
    # the pristine rotateUv helper before installing the correctly ordered V2.
    $v1 = @'
 // IPHONE_MIRROR_PREVIEW_EDGE_CROP_V1
float2 rotateUv(float2 uv) {
    // Remove only the residual 0.4% black edge rows reported by the
    // receiver preview. Crop before rotation so the correction follows
    // the encoded portrait-frame vertical axis.
    uv.y = lerp(0.004, 0.996, uv.y);
    return rotateBy(uv, rotationQuarterTurns);
}
'@
    $v1 = $v1.TrimStart()
    $baseRotate = 'float2 rotateUv(float2 uv) { return rotateBy(uv, rotationQuarterTurns); }'
    if ($source.Contains('// IPHONE_MIRROR_PREVIEW_EDGE_CROP_V1')) {
        $source = Replace-ExactOnce $source $v1 $baseRotate 'previous preview edge-crop V1 helper'
    }

    $rotateAnchor = $baseRotate
    $source = Replace-ExactOnce $source $rotateAnchor ($rotateAnchor + "`r`n`r`n" + $marker + "`r`n" + $helper) 'D3D11 preview UV helper'
    $nv12Anchor = 'uv = rotateUv(screenUv(uv));'
    $nv12Replacement = 'uv = cropVideoEdges(rotateUv(screenUv(uv)));'
    $source = Replace-ExactOnce $source $nv12Anchor $nv12Replacement 'NV12 preview sampling'
    $copyAnchor = 'image.Sample(linearSampler, rotateUv(screenUv(uv))).rgb'
    $copyReplacement = 'image.Sample(linearSampler, cropVideoEdges(rotateUv(screenUv(uv)))).rgb'
    $source = Replace-ExactOnce $source $copyAnchor $copyReplacement 'copy preview sampling'

    $tempPath = $sourcePath + '.preview-edge-crop.tmp'
    $backupPath = $sourcePath + '.preview-edge-crop.replace-backup'
    if (Test-Path -LiteralPath $tempPath) { Remove-Item -LiteralPath $tempPath -Force }
    if (Test-Path -LiteralPath $backupPath) { Remove-Item -LiteralPath $backupPath -Force }
    try {
        [IO.File]::WriteAllText($tempPath, $source, [Text.UTF8Encoding]::new($false))
        [IO.File]::Replace($tempPath, $sourcePath, $backupPath)
        Remove-Item -LiteralPath $backupPath -Force
    }
    finally {
        if (Test-Path -LiteralPath $tempPath) { Remove-Item -LiteralPath $tempPath -Force }
    }
    Write-Host 'Installed the iPhoneMirror preview edge crop V2.'
}


function Install-IPhoneMirrorUsbOrientationRecovery {
    $pythonPath = Join-Path $SourceRoot 'tools\screen_orientation.py'
    $nativePath = Join-Path $SourceRoot 'src\Core\src\Capture\UsbOrientationMonitor.cpp'
    foreach ($path in @($pythonPath, $nativePath)) {
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
            throw "USB orientation recovery source is missing: $path"
        }
    }

    # Retry capture-usbmux discovery after the iPhone has completed its
    # QuickTime profile switch. The first enumeration can legitimately fail
    # while Apple USB is changing configurations.
    $python = [IO.File]::ReadAllText($pythonPath)
    $pythonMarker = '# IPHONE_MIRROR_USB_ORIENTATION_RETRY_V1'
    if (-not $python.Contains($pythonMarker)) {
        $newline = [regex]::Match($python, "\r\n|\n").Value
        if ([string]::IsNullOrEmpty($newline)) { throw 'Unable to determine screen_orientation.py newline format.' }

        $initialAnchor = '    async def observe():' + $newline +
            '        await session._start_capture_mux(attempts=1)' + $newline +
            "        address = capture_mux_address(os.environ.get('USBMUXD_SOCKET_ADDRESS'))" + $newline +
            '        if not address:' + $newline +
            "            raise ConnectionError('capture usbmux is unavailable')" + $newline +
            '        announced_mux = False' + $newline +
            '        unavailable = False'
        $initialReplacement = '    async def observe():' + $newline +
            '        ' + $pythonMarker + $newline +
            '        announced_mux = False' + $newline +
            '        unavailable = False'
        $python = Replace-ExactOnce $python $initialAnchor $initialReplacement 'orientation observer one-shot mux startup'

        $loopAnchor = '            try:' + $newline +
            '                lockdown = await asyncio.wait_for(bridge.create_using_usbmux('
        $loopReplacement = '            try:' + $newline +
            '                if getattr(session, ''_usb_mux_transport'', None) is None:' + $newline +
            '                    try:' + $newline +
            '                        await session._start_capture_mux(attempts=1)' + $newline +
            '                    except Exception:' + $newline +
            '                        session._close_capture_mux()' + $newline +
            '                        raise' + $newline +
            "                address = capture_mux_address(os.environ.get('USBMUXD_SOCKET_ADDRESS'))" + $newline +
            '                if not address:' + $newline +
            "                    raise ConnectionError('capture usbmux is unavailable')" + $newline +
            '                lockdown = await asyncio.wait_for(bridge.create_using_usbmux('
        $python = Replace-ExactOnce $python $loopAnchor $loopReplacement 'orientation observer mux retry loop'

        $missingAddressAnchor = "                if not address:" + $newline +
            "                    raise ConnectionError('capture usbmux is unavailable')"
        $missingAddressReplacement = "                if not address:" + $newline +
            "                    session._close_capture_mux()" + $newline +
            "                    raise ConnectionError('capture usbmux is unavailable')"
        $python = Replace-ExactOnce $python $missingAddressAnchor $missingAddressReplacement 'missing capture mux cleanup'

        $announcedAnchor = '                if not announced_mux:' + $newline +
            "                    print('IM_MUX ' + address.rsplit(':', 1)[1], flush=True)" + $newline +
            '                    announced_mux = True'
        $announcedReplacement = '                if address != announced_mux:' + $newline +
            "                    print('IM_MUX ' + address.rsplit(':', 1)[1], flush=True)" + $newline +
            '                    announced_mux = address'
        $python = Replace-ExactOnce $python $announcedAnchor $announcedReplacement 'capture mux endpoint change notification'

        $temp = $pythonPath + '.orientation-retry.tmp'
        $backup = $pythonPath + '.orientation-retry.backup'
        if (Test-Path $temp) { Remove-Item $temp -Force }
        if (Test-Path $backup) { Remove-Item $backup -Force }
        try {
            [IO.File]::WriteAllText($temp, $python, [Text.UTF8Encoding]::new($false))
            [IO.File]::Replace($temp, $pythonPath, $backup)
            Remove-Item $backup -Force
        }
        finally {
            if (Test-Path $temp) { Remove-Item $temp -Force }
        }
        Write-Host 'Installed USB orientation capture-usbmux retry.'
    }
    else {
        Write-Host 'USB orientation capture-usbmux retry is already installed.'
    }

    # Keep the helper alive when the first orientation sample is delayed.
    # The child retries mux discovery in the background; killing it at the
    # original 8-second deadline converted a transient startup race into a
    # terminal native AirPlay failure.
    $native = [IO.File]::ReadAllText($nativePath)
    $nativeMarker = '// IPHONE_MIRROR_USB_ORIENTATION_PENDING_V1'
    if (-not $native.Contains($nativeMarker) -and -not $native.Contains('// IPHONE_MIRROR_USB_ORIENTATION_RETRY_V2')) {
        $newline = [regex]::Match($native, "\r\n|\n").Value
        if ([string]::IsNullOrEmpty($newline)) { throw 'Unable to determine UsbOrientationMonitor.cpp newline format.' }
        $oldTail = '        impl_->stop();' + $newline +
            '    } catch (...) { impl_->stop(); }' + $newline +
            '    if (required && !stop_token.stop_requested())' + $newline +
            '        logging::write("usb_orientation unavailable native_airplay=required");' + $newline +
            '    return false;'
        $newTail = '        ' + $nativeMarker + $newline +
            '        if (stop_token.stop_requested() ||' + $newline +
            '            WaitForSingleObject(impl_->process.value, 0) == WAIT_OBJECT_0) {' + $newline +
            '            impl_->stop();' + $newline +
            '            return false;' + $newline +
            '        }' + $newline +
            '        logging::write("usb_orientation initial_reading_pending native_airplay=true");' + $newline +
            '        return true;' + $newline +
            '    } catch (...) { impl_->stop(); }' + $newline +
            '    if (required && !stop_token.stop_requested())' + $newline +
            '        logging::write("usb_orientation unavailable native_airplay=required");' + $newline +
            '    return false;'
        $native = Replace-ExactOnce $native $oldTail $newTail 'orientation monitor startup timeout'
        $temp = $nativePath + '.orientation-pending.tmp'
        $backup = $nativePath + '.orientation-pending.backup'
        if (Test-Path $temp) { Remove-Item $temp -Force }
        if (Test-Path $backup) { Remove-Item $backup -Force }
        try {
            [IO.File]::WriteAllText($temp, $native, [Text.UTF8Encoding]::new($false))
            [IO.File]::Replace($temp, $nativePath, $backup)
            Remove-Item $backup -Force
        }
        finally {
            if (Test-Path $temp) { Remove-Item $temp -Force }
        }
        Write-Host 'Installed USB orientation pending-start recovery.'
    }
    else {
        Write-Host 'USB orientation pending-start recovery is already installed.'
    }

    # The pinned CaptureSession still requires a real orientation sample
    # before native AirPlay can proceed. Extend its bounded startup window
    # while the Python child retries transient USBMux discovery; do not report
    # success with an empty orientation timeline.
    $native = [IO.File]::ReadAllText($nativePath)
    $retryMarker = '// IPHONE_MIRROR_USB_ORIENTATION_RETRY_V2'
    if (-not $native.Contains($retryMarker)) {
        $newline = [regex]::Match($native, "\r\n|\n").Value
        if ([string]::IsNullOrEmpty($newline)) { throw 'Unable to determine UsbOrientationMonitor.cpp newline format.' }
        $pendingAnchor = '        // IPHONE_MIRROR_USB_ORIENTATION_PENDING_V1' + $newline +
            '        if (stop_token.stop_requested() ||' + $newline +
            '            WaitForSingleObject(impl_->process.value, 0) == WAIT_OBJECT_0) {' + $newline +
            '            impl_->stop();' + $newline +
            '            return false;' + $newline +
            '        }' + $newline +
            '        logging::write("usb_orientation initial_reading_pending native_airplay=true");' + $newline +
            '        return true;'
        $retryReplacement = '        ' + $retryMarker + $newline + '        impl_->stop();'
        $native = Replace-ExactOnce $native $pendingAnchor $retryReplacement 'restore bounded orientation startup requirement'
        $deadlineAnchor = 'const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(8);'
        $deadlineReplacement = 'const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(30);'
        $native = Replace-ExactOnce $native $deadlineAnchor $deadlineReplacement 'extend USB orientation retry startup window'

        $temp = $nativePath + '.orientation-retry.tmp'
        $backup = $nativePath + '.orientation-retry.backup'
        if (Test-Path $temp) { Remove-Item $temp -Force }
        if (Test-Path $backup) { Remove-Item $backup -Force }
        try {
            [IO.File]::WriteAllText($temp, $native, [Text.UTF8Encoding]::new($false))
            [IO.File]::Replace($temp, $nativePath, $backup)
            Remove-Item $backup -Force
        }
        finally {
            if (Test-Path $temp) { Remove-Item $temp -Force }
        }
        Write-Host 'Extended USB orientation startup retry window to 30 seconds.'
    }
    else {
        Write-Host 'USB orientation startup retry window is already installed.'
    }
}

Install-IPhoneMirrorUsbOrientationRecovery
Install-IPhoneMirrorDnsSdDiagnostics
Install-IPhoneMirrorPreviewEdgeCrop
if (-not (Get-Command cmake -ErrorAction SilentlyContinue)) {
    throw 'CMake 3.25 or newer is required and must be available on PATH.'
}

New-Item -ItemType Directory -Force -Path $OutputDirectory, $BuildDirectory | Out-Null
Build-IPhoneMirrorUsbBridge
Write-Host "Building pinned iPhoneMirror $ExpectedRevision (Windows x64, Release)..."
& cmake -S $SourceRoot -B $BuildDirectory -A x64 -DIPHONEMIRROR_BUILD_TESTS=OFF
if ($LASTEXITCODE -ne 0) { throw "iPhoneMirror CMake configure failed: $LASTEXITCODE" }
& cmake --build $BuildDirectory --config Release --target iPhoneMirror.Core iPhoneMirror.WirelessHost iPhoneMirror.UsbConfigurationSwitch
if ($LASTEXITCODE -ne 0) { throw "iPhoneMirror native build failed: $LASTEXITCODE" }

$coreMatches = @(Get-ChildItem -LiteralPath $BuildDirectory -Filter 'iPhoneMirror.Core.dll' -File -Recurse | Where-Object { $_.Directory.Name -eq 'Release' })
$hostMatches = @(Get-ChildItem -LiteralPath $BuildDirectory -Filter 'iPhoneMirror.WirelessHost.exe' -File -Recurse | Where-Object { $_.Directory.Name -eq 'Release' })
$usbHelperMatches = @(Get-ChildItem -LiteralPath $BuildDirectory -Filter 'iPhoneMirror.UsbConfigurationSwitch.exe' -File -Recurse | Where-Object { $_.Directory.Name -eq 'Release' })
if ($coreMatches.Count -ne 1) { throw "Expected one iPhoneMirror.Core.dll, found $($coreMatches.Count)." }
if ($hostMatches.Count -ne 1) { throw "Expected one iPhoneMirror.WirelessHost.exe, found $($hostMatches.Count)." }
if ($usbHelperMatches.Count -ne 1) { throw "Expected one iPhoneMirror.UsbConfigurationSwitch.exe, found $($usbHelperMatches.Count)." }

$wirelessOutput = Join-Path $OutputDirectory 'Wireless'
New-Item -ItemType Directory -Force -Path $wirelessOutput | Out-Null
# Stage only the runtime files referenced by the pinned Core/Host build.
# Avoid wildcard copying: stale or unrelated DLLs in a reused CMake output
# directory must not silently become part of the application runtime.
Copy-Item -LiteralPath $coreMatches[0].FullName -Destination $OutputDirectory -Force
# Core launches this isolated helper by resolving its own executable directory.
# It must sit beside iPhoneMirror.Core.dll and the desktop executable.
Copy-Item -LiteralPath $usbHelperMatches[0].FullName -Destination $OutputDirectory -Force
$usbHelperOutput = Join-Path $OutputDirectory 'iPhoneMirror.UsbConfigurationSwitch.exe'
if (-not (Test-Path -LiteralPath $usbHelperOutput -PathType Leaf)) {
    throw "Required iPhoneMirror USB configuration helper was not staged: $usbHelperOutput"
}
$coreRuntimeDll = Join-Path $coreMatches[0].DirectoryName 'libusb-1.0.dll'
if (-not (Test-Path -LiteralPath $coreRuntimeDll -PathType Leaf)) {
    throw "Required iPhoneMirror Core runtime dependency is missing: $coreRuntimeDll"
}
Copy-Item -LiteralPath $coreRuntimeDll -Destination $OutputDirectory -Force

# USB QuickTime capture delay-loads the libusb-win32 runtime. CMake links
# libusb0-dynamic.lib but does not stage libusb0.dll beside the Core DLL.
# Keep this DLL next to iPhoneMirror.Core.dll so USB capture can load it.
$usbRuntimeDll = Join-Path $SourceRoot 'src\\DriverInstaller\\Assets\\libusb-win32-1.2.6.0\\amd64\\libusb0.dll'
if (-not (Test-Path -LiteralPath $usbRuntimeDll -PathType Leaf)) {
    throw "Required iPhoneMirror USB capture runtime dependency is missing: $usbRuntimeDll"
}
$usbRuntimeHash = (Get-FileHash -LiteralPath $usbRuntimeDll -Algorithm SHA256).Hash
if ($usbRuntimeHash -ne '4F18B5D2C28AA66B648C8683C6D09B52B92CBBEE85984BBEFAD5F38A64BC2A14') {
    throw "Unexpected libusb0.dll SHA-256: $usbRuntimeHash"
}
Copy-Item -LiteralPath $usbRuntimeDll -Destination $OutputDirectory -Force

Copy-Item -LiteralPath $hostMatches[0].FullName -Destination $wirelessOutput -Force
$wirelessRuntimeDlls = @(
    'dnssd.dll',
    'airplay2dll.dll',
    'avcodec-58.dll',
    'avutil-56.dll',
    'swresample-3.dll',
    'swscale-5.dll'
)
foreach ($name in $wirelessRuntimeDlls) {
    $sourceDll = Join-Path $hostMatches[0].DirectoryName $name
    if (-not (Test-Path -LiteralPath $sourceDll -PathType Leaf)) {
        throw "Required iPhoneMirror WirelessHost runtime dependency is missing: $sourceDll"
    }
    Copy-Item -LiteralPath $sourceDll -Destination $wirelessOutput -Force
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
