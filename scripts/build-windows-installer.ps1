# Build the tray host and test the per-user installer on a clean CI runner.
param([switch]$TestInstall)
$ErrorActionPreference = 'Stop'
Set-Location "$PSScriptRoot/.."
$version = (./target/release/nt-bridge.exe version) -replace '^nt-bridge ', ''
if ($version -notmatch '^\d+\.\d+\.\d+$') { throw 'Invalid version' }
& "$env:WINDIR\Microsoft.NET\Framework64\v4.0.30319\csc.exe" /nologo /target:winexe /platform:x64 /codepage:65001 `
    /r:System.Drawing.dll /r:System.Windows.Forms.dll /r:System.Web.Extensions.dll `
    /win32icon:desktop\windows\nt-bridge.ico '/out:target\release\NT Bridge.exe' desktop\windows\Tray.cs
if ($LASTEXITCODE) { throw 'Tray compilation failed' }
$compiler = "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe"
if (!(Test-Path $compiler)) { $compiler = (Get-Command ISCC.exe).Source }
& $compiler "/DVersion=$version" desktop\windows\setup.iss
if ($LASTEXITCODE) { throw 'Inno Setup failed' }
if (!$TestInstall) { return }

function Invoke-CheckedProgram($program, $arguments) {
    $process = Start-Process -FilePath $program -ArgumentList $arguments -WorkingDirectory $PWD.Path -PassThru
    if (!$process.WaitForExit(60000)) {
        $process.Kill()
        throw "Timed out running $program"
    }
    if ($process.ExitCode) { throw "$program exited with $($process.ExitCode)" }
}
$install = Join-Path $env:RUNNER_TEMP 'Installed NT Bridge'
$quiet = '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART'
Invoke-CheckedProgram "./dist/nt-bridge-v$version-windows-x86_64-setup.exe" "$quiet /DIR=`"$install`""
if ((& "$install/nt-bridge.exe" version) -ne "nt-bridge $version") { throw 'CLI version mismatch' }
New-Item -Path smoke.toml -ItemType File | Out-Null
Invoke-CheckedProgram "$install/NT Bridge.exe" '--smoke-test'
Invoke-CheckedProgram "$install/unins000.exe" $quiet
if ((Test-Path "$install/NT Bridge.exe") -or (Test-Path "$install/nt-bridge.exe")) {
    throw 'Uninstall left binaries behind'
}
