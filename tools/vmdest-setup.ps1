# One-time host setup (run elevated) that shares a test backup destination
# folder with the test-vm VM. Run vmlink-setup.ps1 first: this reuses its
# 'btu-vm' account and its firewall rule (SMB in from the VM's address only).
#
#     Start-Process powershell -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-File','tools\vmdest-setup.ps1'
#
# It changes only:
#   - a hidden SMB share 'btu-dest$' of the folder, Change access for 'btu-vm'
#   - NTFS: Modify for 'btu-vm' on the folder and below
# Undo with -Remove. The VM side is tools\vmdest-vm.ps1.
[CmdletBinding()]
param(
    [string]$Path = 'D:\btu-test-dest',
    [string]$Account = 'btu-vm',
    [string]$Share = 'btu-dest$',
    [switch]$Remove
)

$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$log = Join-Path $root '.tools\vmlink\vmdest-setup.log'
New-Item -ItemType Directory -Force (Split-Path $log) | Out-Null
Start-Transcript -Path $log -Force | Out-Null
try {
    $isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)
    if (-not $isAdmin) { throw 'Run this elevated (Start-Process powershell -Verb RunAs ...).' }
    if (-not (Test-Path -LiteralPath $Path -PathType Container)) { throw "Folder $Path does not exist." }
    if (-not (Get-LocalUser -Name $Account -ErrorAction SilentlyContinue)) {
        throw "Account $Account is missing: run tools\vmlink-setup.ps1 first."
    }
    $who = "$env:COMPUTERNAME\$Account"

    if (Get-SmbShare -Name $Share -ErrorAction SilentlyContinue) {
        Remove-SmbShare -Name $Share -Force
    }
    $acl = Get-Acl -LiteralPath $Path
    $acl.Access | Where-Object { $_.IdentityReference -like "*\$Account" -and -not $_.IsInherited } |
        ForEach-Object { [void]$acl.RemoveAccessRule($_) }
    Set-Acl -LiteralPath $Path $acl
    if ($Remove) {
        Write-Output "Removed share $Share and $Account's access to $Path"
        return
    }

    $acl = Get-Acl -LiteralPath $Path
    $acl.AddAccessRule((New-Object Security.AccessControl.FileSystemAccessRule($Account, 'Modify',
        'ContainerInherit,ObjectInherit', 'None', 'Allow')))
    Set-Acl -LiteralPath $Path $acl

    New-SmbShare -Name $Share -Path $Path -ChangeAccess $who `
        -Description 'BackThatUp test backup destination for the test-vm VM' | Out-Null
    Write-Output "OK: \\$env:COMPUTERNAME\$Share -> $Path ($Account)"
} catch {
    Write-Output "FAILED: $_"
} finally {
    Stop-Transcript | Out-Null
}
