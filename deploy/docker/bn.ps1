param(
    [Parameter(Position = 0)]
    [ValidateSet('start', 'stop', 'restart', 'status', 'logs', 'up', 'down')]
    [string]$Action = 'start'
)

$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$compose = Join-Path $here 'docker-compose.yml'
$pidFile = Join-Path $here 'port-forward.pid'
$forwardScript = Join-Path $here 'port-forward.py'
$bridgePidFile = Join-Path $here 'proxy-bridge.pid'
$bridgeScript = Join-Path $here '..\..\tools\tcp-bridge.py'

function Get-Python {
    $cmd = Get-Command python -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    return 'D:\Python\Python313\python.exe'
}

function Start-Forwarder {
    if (Test-Path $pidFile) {
        $old = Get-Content $pidFile -ErrorAction SilentlyContinue
        if ($old -and (Get-Process -Id $old -ErrorAction SilentlyContinue)) {
            Write-Host "port-forward already running (pid $old)"
            return
        }
    }
    $python = Get-Python
    $p = Start-Process -FilePath $python -ArgumentList $forwardScript -WindowStyle Hidden -PassThru
    Set-Content -Path $pidFile -Value $p.Id
    Write-Host "port-forward started (pid $($p.Id))"
}

function Stop-Forwarder {
    if (Test-Path $pidFile) {
        $old = Get-Content $pidFile -ErrorAction SilentlyContinue
        if ($old) {
            Stop-Process -Id $old -Force -ErrorAction SilentlyContinue
        }
        Remove-Item $pidFile -Force -ErrorAction SilentlyContinue
        Write-Host 'port-forward stopped'
    }
}

function Start-ProxyBridge {
    if (Test-NetConnection -ComputerName 127.0.0.1 -Port 7890 -InformationLevel Quiet -WarningAction SilentlyContinue) {
        Write-Host 'proxy bridge: 7890 already listening'
        return
    }
    $python = Get-Python
    $p = Start-Process -FilePath $python -ArgumentList $bridgeScript, '7890', '7891' -WindowStyle Hidden -PassThru
    Set-Content -Path $bridgePidFile -Value $p.Id
    Write-Host "proxy bridge started (pid $($p.Id), 7890 -> 7891)"
}

function Stop-ProxyBridge {
    if (Test-Path $bridgePidFile) {
        $old = Get-Content $bridgePidFile -ErrorAction SilentlyContinue
        if ($old) {
            Stop-Process -Id $old -Force -ErrorAction SilentlyContinue
        }
        Remove-Item $bridgePidFile -Force -ErrorAction SilentlyContinue
        Write-Host 'proxy bridge stopped'
    }
}

switch ($Action) {
    'start' {
        docker compose -f $compose up -d
        Start-ProxyBridge
        Start-Forwarder
    }
    'stop' {
        Stop-Forwarder
        Stop-ProxyBridge
        docker compose -f $compose down
    }
    'restart' {
        Stop-Forwarder
        Stop-ProxyBridge
        docker compose -f $compose restart
        Start-ProxyBridge
        Start-Forwarder
    }
    'status' {
        docker compose -f $compose ps
        try {
            (Invoke-WebRequest 'http://127.0.0.1:28080/api/health' -UseBasicParsing -TimeoutSec 5).Content
        } catch {
            Write-Host "health failed: $($_.Exception.Message)"
        }
    }
    'logs' {
        docker compose -f $compose logs -f --tail 100
    }
    'up' {
        docker compose -f $compose up -d
    }
    'down' {
        docker compose -f $compose down
    }
}
