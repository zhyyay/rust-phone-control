$ErrorActionPreference = "Stop"
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
Set-Location $root

Write-Host "== Rust Phone Control BLE click diagnostics ==" -ForegroundColor Cyan
Write-Host "[1/3] Updating branch..."
git pull --ff-only origin feature/phase1-foundation
if ($LASTEXITCODE -ne 0) { throw "git pull failed ($LASTEXITCODE)" }

Write-Host "[2/3] Building BLE bridge..."
dotnet build tools/RustPhoneControl.BleBridge/RustPhoneControl.BleBridge.csproj -c Release
if ($LASTEXITCODE -ne 0) { throw "dotnet build failed ($LASTEXITCODE)" }

Write-Host "[3/3] Starting bridge..."
$project = Join-Path $root "tools/RustPhoneControl.BleBridge/RustPhoneControl.BleBridge.csproj"
$psi = New-Object System.Diagnostics.ProcessStartInfo
$psi.FileName = "dotnet"
$psi.Arguments = 'run --no-build -c Release --project "' + $project + '"'
$psi.WorkingDirectory = $root
$psi.UseShellExecute = $false
$psi.RedirectStandardInput = $true
$psi.RedirectStandardOutput = $true
$psi.RedirectStandardError = $true
$psi.CreateNoWindow = $true

$p = New-Object System.Diagnostics.Process
$p.StartInfo = $psi
$null = $p.Start()
# PowerShell does not expose .NET Process events as assignable properties.
# Register-ObjectEvent is the supported event-subscription mechanism.
$outEvent = Register-ObjectEvent -InputObject $p -EventName OutputDataReceived -SourceIdentifier "BleBridgeStdout" -Action {
    if ($EventArgs.Data) { Write-Host ("[BRIDGE] " + $EventArgs.Data) }
}
$errEvent = Register-ObjectEvent -InputObject $p -EventName ErrorDataReceived -SourceIdentifier "BleBridgeStderr" -Action {
    if ($EventArgs.Data) { Write-Host ("[BLE] " + $EventArgs.Data) -ForegroundColor DarkYellow }
}
$p.BeginOutputReadLine()
$p.BeginErrorReadLine()

try {
    Start-Sleep -Seconds 2
    $startCommand = @{ command = "start"; device_name = "Rust Phone Control" } | ConvertTo-Json -Compress
    $p.StandardInput.WriteLine($startCommand)
    $p.StandardInput.Flush()

    Write-Host "等待 iPhone 蓝牙连接。请留意日志中的 connected=True 和 mouseReady=True。"
    Write-Host "最多等待 120 秒..."
    Read-Host "手机连接并看到 mouseReady=True 后，按 Enter 继续"

    Write-Host "请在 iPhone 小说 App 中把灰色指针移动到要测试的位置。"
    Read-Host "准备好后按 Enter，执行一次左键点击诊断"

    $clickCommand = @{ command = "mouse-click-ack"; hold_ms = 160 } | ConvertTo-Json -Compress
    $p.StandardInput.WriteLine($clickCommand)
    $p.StandardInput.Flush()
    Start-Sleep -Seconds 3

    $statusCommand = @{ command = "status" } | ConvertTo-Json -Compress
    $p.StandardInput.WriteLine($statusCommand)
    $p.StandardInput.Flush()
    Start-Sleep -Seconds 2

    Write-Host ""
    Write-Host "诊断结束。请完整复制上方 [BRIDGE] 与 [BLE] 日志发回。"
    Read-Host "按 Enter 退出 Bridge"
}
finally {
    if (-not $p.HasExited) {
        try {
            $quitCommand = @{ command = "quit" } | ConvertTo-Json -Compress
            $p.StandardInput.WriteLine($quitCommand)
            $p.StandardInput.Flush()
        } catch {}
        Start-Sleep -Milliseconds 500
        try { $p.Kill() } catch {}
    }
    Unregister-Event -SourceIdentifier "BleBridgeStdout" -ErrorAction SilentlyContinue
    Unregister-Event -SourceIdentifier "BleBridgeStderr" -ErrorAction SilentlyContinue
    if ($outEvent) { Remove-Job -Id $outEvent.Id -Force -ErrorAction SilentlyContinue }
    if ($errEvent) { Remove-Job -Id $errEvent.Id -Force -ErrorAction SilentlyContinue }
    $p.Dispose()
}
