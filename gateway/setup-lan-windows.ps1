param(
    [string]$BindHost = "192.168.1.181",
    [int]$Port = 8787
)

$ErrorActionPreference = "Stop"
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

$BaseDir = "C:\ProgramData\esfera-gateway"
$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
New-Item -ItemType Directory -Force -Path $BaseDir | Out-Null

$SrcPy = Join-Path $ScriptDir "esfera_gateway.py"
$DestPy = Join-Path $BaseDir "esfera_gateway.py"
if ($SrcPy -ne $DestPy -and (Test-Path $SrcPy)) {
    Copy-Item -Force $SrcPy $DestPy
}

$SingboxBin = Join-Path $BaseDir "sing-box.exe"
if (-not (Test-Path $SingboxBin)) {
    Write-Host "[1/4] Baixando sing-box para Windows..."
    $release = Invoke-RestMethod -Uri "https://api.github.com/repos/SagerNet/sing-box/releases/latest" -Headers @{ "User-Agent" = "esfera-gateway" }
    $asset = $release.assets | Where-Object { $_.name -match "windows-amd64\.zip$" } | Select-Object -First 1
    if (-not $asset) { throw "Asset windows-amd64.zip do sing-box não encontrado." }
    $zipPath = Join-Path $env:TEMP "sing-box-win.zip"
    $extractDir = Join-Path $env:TEMP "sing-box-win-extract"
    if (Test-Path $extractDir) { Remove-Item -Recurse -Force $extractDir }
    Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $zipPath
    Expand-Archive -Path $zipPath -DestinationPath $extractDir -Force
    $exe = Get-ChildItem -Path $extractDir -Recurse -Filter "sing-box.exe" | Select-Object -First 1
    if (-not $exe) { throw "sing-box.exe ausente no pacote baixado." }
    Copy-Item -Force $exe.FullName $SingboxBin
    Remove-Item -Force $zipPath -ErrorAction SilentlyContinue
    Remove-Item -Recurse -Force $extractDir -ErrorAction SilentlyContinue
}

& $SingboxBin version

$PythonExe = (Get-Command python -ErrorAction Stop).Source
$EnvFile = Join-Path $BaseDir "gateway.env"
$Utf8NoBom = New-Object System.Text.UTF8Encoding($false)

if (-not (Test-Path $EnvFile)) {
    Write-Host "[2/4] Gerando token exclusivo em $EnvFile..."
    $Token = & $PythonExe -c "import secrets; print(secrets.token_hex(32))"
    $EnvLines = @(
        "ESFERA_GATEWAY_HOST=$BindHost",
        "ESFERA_GATEWAY_PORT=$Port",
        "ESFERA_GATEWAY_MODE=lan-windows",
        "ESFERA_GATEWAY_TOKEN=$($Token.Trim())",
        "ESFERA_GATEWAY_STATE=$BaseDir\routes.json",
        "ESFERA_SINGBOX_CONFIG=$BaseDir\sing-box.json",
        "ESFERA_SINGBOX_BIN=$SingboxBin",
        "ESFERA_GATEWAY_SOCKS_PORT=1081",
        "ESFERA_CLASH_PORT=9090",
        "ESFERA_SINGBOX_MANAGED=1"
    ) -join "`r`n"
    [System.IO.File]::WriteAllText($EnvFile, $EnvLines + "`r`n", $Utf8NoBom)
} else {
    $existingEnv = [System.IO.File]::ReadAllText($EnvFile)
    if ($existingEnv -notmatch "ESFERA_CLASH_PORT=") {
        [System.IO.File]::AppendAllText($EnvFile, "ESFERA_CLASH_PORT=9090`r`n", $Utf8NoBom)
    }
}

Write-Host "[3/4] Configurando firewall LAN ($BindHost`:$Port, apenas 192.168.1.0/24)..."
$RuleName = "Esfera Gateway LAN"
if (Get-NetFirewallRule -DisplayName $RuleName -ErrorAction SilentlyContinue) {
    Remove-NetFirewallRule -DisplayName $RuleName
}
New-NetFirewallRule -DisplayName $RuleName `
    -Direction Inbound `
    -Action Allow `
    -Protocol TCP `
    -LocalPort $Port `
    -RemoteAddress @("192.168.1.0/24", "127.0.0.1") `
    -Profile Any | Out-Null

$RunnerCmd = Join-Path $BaseDir "run-gateway.cmd"
$LogFile = Join-Path $BaseDir "gateway.log"
$CmdContent = "@echo off`r`nset `"ESFERA_GATEWAY_ENV_FILE=$EnvFile`"`r`n`"$PythonExe`" `"$DestPy`" >> `"$LogFile`" 2>&1`r`n"
[System.IO.File]::WriteAllText($RunnerCmd, $CmdContent, $Utf8NoBom)

Write-Host "[4/4] Registrando e iniciando tarefa agendada EsferaGateway..."
$TaskName = "EsferaGateway"
$existingTask = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
if ($existingTask) {
    Stop-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
}
Get-CimInstance Win32_Process -Filter "Name='python.exe' OR Name='sing-box.exe'" -ErrorAction SilentlyContinue | ForEach-Object {
    $cmd = [string]$_.CommandLine
    $exe = [string]$_.ExecutablePath
    if ($cmd -like "*$BaseDir*" -or $exe -eq $SingboxBin) {
        Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue
    }
}
Start-Sleep -Seconds 1
$action = New-ScheduledTaskAction -Execute "cmd.exe" -Argument "/c `"$RunnerCmd`"" -WorkingDirectory $BaseDir
$trigger = New-ScheduledTaskTrigger -AtStartup
$principal = New-ScheduledTaskPrincipal -UserId "SYSTEM" -LogonType ServiceAccount -RunLevel Highest
$settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero) -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1)
Register-ScheduledTask -TaskName $TaskName -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Force | Out-Null
Start-ScheduledTask -TaskName $TaskName
Start-Sleep -Seconds 3
Write-Host "esfera-gateway LAN configurado em http://$BindHost`:$Port (token em $EnvFile)"
