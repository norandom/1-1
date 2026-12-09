<#
.SYNOPSIS
    Makes a Windows Remote Desktop host prefer H.264 for the whole screen, or puts it back.

.DESCRIPTION
    Run this ON THE REMOTE WINDOWS MACHINE (the one you connect to), in a PowerShell
    window started with "Run as administrator". It sets the same value as the group policy
    "Prioritize H.264/AVC 444 graphics mode for Remote Desktop Connections".

    -Action On     remembers the current state, then switches the preference on
    -Action Off    puts back exactly what was there before -Action On
    -Action Show   prints the current state and changes nothing

    The change applies to connections made after it: disconnect and connect again.
    If it has no effect, sign out of the remote machine or restart it once.

.EXAMPLE
    .\Set-HostH264Preference.ps1 -Action On
.EXAMPLE
    .\Set-HostH264Preference.ps1 -Action Off
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [ValidateSet('On', 'Off', 'Show')]
    [string]$Action,

    # Also ask the host to encode on its graphics card ("Configure H.264/AVC hardware
    # encoding for Remote Desktop Connections"). Only used with -Action On.
    [switch]$HardwareEncode
)

$ErrorActionPreference = 'Stop'

$key = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows NT\Terminal Services'
$names = @('AVC444ModePreferred', 'AVCHardwareEncodePreferred')
$backupDir = Join-Path $env:ProgramData '1-1'
$backup = Join-Path $backupDir 'h264-preference-before.json'

function Get-State {
    $state = [ordered]@{}
    foreach ($name in $names) {
        $value = $null
        if (Test-Path $key) {
            $value = (Get-ItemProperty -Path $key -Name $name -ErrorAction SilentlyContinue).$name
        }
        $state[$name] = $value   # $null means "not set"
    }
    $state
}

function Show-State {
    $state = Get-State
    foreach ($name in $names) {
        $shown = if ($null -eq $state[$name]) { 'not set' } else { $state[$name] }
        "{0,-28} {1}" -f $name, $shown
    }
}

function Assert-Administrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'Start PowerShell with "Run as administrator" and run this again.'
    }
}

switch ($Action) {
    'Show' {
        Show-State
    }

    'On' {
        Assert-Administrator
        if (Test-Path $backup) {
            'The state from before is already remembered; keeping it.'
        }
        else {
            New-Item -ItemType Directory -Force -Path $backupDir | Out-Null
            Get-State | ConvertTo-Json | Set-Content -Path $backup -Encoding utf8
            "Remembered the state from before in $backup"
        }
        if (-not (Test-Path $key)) {
            New-Item -Path $key -Force | Out-Null
        }
        New-ItemProperty -Path $key -Name 'AVC444ModePreferred' -Value 1 -PropertyType DWord -Force | Out-Null
        if ($HardwareEncode) {
            New-ItemProperty -Path $key -Name 'AVCHardwareEncodePreferred' -Value 1 -PropertyType DWord -Force | Out-Null
        }
        'Now:'
        Show-State
        'Disconnect and connect again for it to apply.'
    }

    'Off' {
        Assert-Administrator
        if (-not (Test-Path $backup)) {
            throw "Nothing to put back: $backup does not exist, so -Action On was not run here (or -Action Off already was)."
        }
        $before = Get-Content -Path $backup -Raw | ConvertFrom-Json
        foreach ($name in $names) {
            $value = $before.$name
            if ($null -eq $value) {
                if (Test-Path $key) {
                    Remove-ItemProperty -Path $key -Name $name -ErrorAction SilentlyContinue
                }
            }
            else {
                New-ItemProperty -Path $key -Name $name -Value ([int]$value) -PropertyType DWord -Force | Out-Null
            }
        }
        Remove-Item -Path $backup
        'Put back. Now:'
        Show-State
        'Disconnect and connect again for it to apply.'
    }
}
