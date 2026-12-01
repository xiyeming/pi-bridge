# opencode-pi — Windows 一键启动 pi-bridge + opencode-rune 桌面
# 用法: .\opencode-pi.ps1 [项目目录]
param(
    [string]$Project = $HOME,
    [string]$PiBridgeBin = "pi-bridge.exe",
    [string]$DesktopBin = "opencode-desktop.exe"
)

$ErrorActionPreference = "Stop"
$StateDir = if ($env:XDG_STATE_HOME) { $env:XDG_STATE_HOME } else { "$HOME\.local\state" }
$Service = "$StateDir\opencode\service.json"
$BridgeLog = "$StateDir\opencode\pi-bridge.log"

function Log($msg) { Write-Host "opencode-pi: $msg" }

# 0. 清理竞争的官方 opencode serve
$competitor = Get-Process -Name "opencode" -ErrorAction SilentlyContinue |
    Where-Object { $_.CommandLine -match 'serve' }
if ($competitor) {
    Log "发现官方 opencode serve，终止以避免服务器竞争"
    $competitor | Stop-Process -Force
    Start-Sleep -Seconds 1
}

# 1. 启动 pi-bridge 并等待就绪
$existing = Get-Process -Name "pi-bridge" -ErrorAction SilentlyContinue
if (-not $existing) {
    Log "启动 pi-bridge（项目: $Project）…"
    New-Item -ItemType Directory -Force -Path "$StateDir\opencode" | Out-Null
    New-Item -ItemType Directory -Force -Path "$StateDir\pi-bridge\sessions" | Out-Null
    Start-Process -FilePath $PiBridgeBin `
        -ArgumentList "--project", "`"$Project`"", "--session-dir", "`"$StateDir\pi-bridge\sessions`"" `
        -RedirectStandardOutput $BridgeLog -RedirectStandardError "$StateDir\opencode\pi-bridge.err" `
        -WindowStyle Hidden
    for ($i = 0; $i -lt 50; $i++) {
        if ((Test-Path $BridgeLog) -and (Select-String -Path $BridgeLog -Pattern "PI-BRIDGE-READY" -Quiet)) { break }
        Start-Sleep -Milliseconds 200
    }
}

# 2. 启动桌面（REUSE_SERVER=1 收编桥）
Log "启动 opencode-rune 桌面…"
$env:OPENCODE_DESKTOP_REUSE_SERVER = "1"
& $DesktopBin $Project
