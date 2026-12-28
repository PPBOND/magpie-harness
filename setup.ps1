#requires -Version 7
[CmdletBinding()]
param(
    [ValidateSet('Install','Uninstall')][string]$Action = 'Install',
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA 'Programs/ArcoMagpie')
)
$ErrorActionPreference='Stop'
$dest=[IO.Path]::GetFullPath((Join-Path $InstallDir 'arco-magpie.exe'))
$bin=Join-Path $PSScriptRoot 'arco-magpie.exe'
$hash=(Get-Content -LiteralPath (Join-Path $PSScriptRoot 'SHA256SUMS') -TotalCount 1).Split(' ')[0]
if($hash -notmatch '^[0-9a-fA-F]{64}$' -or $dest -eq $bin){throw 'Invalid digest or destination.'}
if(Get-Process -Name arco-magpie -ErrorAction SilentlyContinue | Where-Object {$_.Path -eq $dest}){
    throw 'Finish active turns, remove the Arco Harness entry and close the plugin before changing files.'
}
if(Test-Path -LiteralPath $dest){
    if((Get-FileHash -LiteralPath $dest).Hash -ne $hash){throw 'Existing executable differs. Use its matching uninstaller or choose a fresh directory.'}
    if($Action -eq 'Uninstall'){
        Remove-Item -LiteralPath $dest
        Write-Host 'Removed the program. History, memory, external key file and Arco configuration were left unchanged.'
        return
    }
}elseif($Action -eq 'Uninstall'){
    Write-Host 'Program is already absent.'
    return
}else{
    if((Get-FileHash -LiteralPath $bin).Hash -ne $hash){throw 'Package checksum mismatch.'}
    [void][IO.Directory]::CreateDirectory($InstallDir)
    [IO.File]::Copy($bin,$dest,$false)
}
if((Get-FileHash -LiteralPath $dest).Hash -ne $hash){throw 'Installation verification failed.'}
Write-Host "Arco > Settings > Harness > Add Harness"
Write-Host "Name: Magpie     ID: magpie"
Write-Host "Command: $dest"
Write-Host "Arguments: acp"
Write-Host 'Environment: MAGPIE_BASE_URL=<HTTPS gateway origin> MAGPIE_KEY_FILE=<absolute path to your gateway API key file>'
Write-Host 'Use a separate API key for this plugin. Do not use the Web management key.'
