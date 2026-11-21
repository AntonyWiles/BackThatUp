# One-time host setup (run elevated) that lets the test-vm VM work on this
# repository in place, over SMB, instead of cloning it. Run vmlink-setup.ps1
# first: this reuses its 'btu-vm' account and its firewall rule (SMB in from
# the VM's address only).
#
#     Start-Process powershell -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-File','tools\vmrepo-setup.ps1'
#
# It changes only things on H:, plus the share itself:
#   - a hidden SMB share 'btu-repo$' of this repository folder, Change access
#     for 'btu-vm' only
#   - NTFS: Modify for 'btu-vm' on this folder and below
#   - NTFS: Deny for 'btu-vm' on .tools\ (this machine's toolchain, SSH
#     known_hosts and the VM link password); the VM uses its own toolchain
#     (BTU_TOOLS, see env.ps1)
# Undo with -Remove.
[CmdletBinding()]
param(
    [string]$Account = 'btu-vm',
    [string]$Share = 'btu-repo$',
    [switch]$Remove
)

$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$tools = Join-Path $root '.tools'
$log = Join-Path $tools 'vmlink\vmrepo-setup.log'
New-Item -ItemType Directory -Force (Split-Path $log) | Out-Null
Start-Transcript -Path $log -Force | Out-Null
try {
    $isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)
    if (-not $isAdmin) { throw 'Run this elevated (Start-Process powershell -Verb RunAs ...).' }
    if (-not (Get-LocalUser -Name $Account -ErrorAction SilentlyContinue)) {
        throw "Account $Account is missing: run tools\vmlink-setup.ps1 first."
    }
    $who = "$env:COMPUTERNAME\$Account"

    if (Get-SmbShare -Name $Share -ErrorAction SilentlyContinue) {
        Remove-SmbShare -Name $Share -Force
    }
    foreach ($dir in @($root, $tools)) {
        $acl = Get-Acl $dir
        $acl.Access | Where-Object { $_.IdentityReference -like "*\$Account" -and -not $_.IsInherited } |
            ForEach-Object { [void]$acl.RemoveAccessRule($_) }
        Set-Acl $dir $acl
    }
    if ($Remove) {
        Write-Output "Removed share $Share and $Account's access to $root"
        return
    }

    $acl = Get-Acl $root
    $acl.AddAccessRule((New-Object Security.AccessControl.FileSystemAccessRule($Account, 'Modify',
        'ContainerInherit,ObjectInherit', 'None', 'Allow')))
    Set-Acl $root $acl

    $acl = Get-Acl $tools
    $acl.AddAccessRule((New-Object Security.AccessControl.FileSystemAccessRule($Account, 'FullControl',
        'ContainerInherit,ObjectInherit', 'None', 'Deny')))
    Set-Acl $tools $acl

    New-SmbShare -Name $Share -Path $root -ChangeAccess $who `
        -Description 'BackThatUp repository for the test-vm VM' | Out-Null
    Write-Output "OK: \\$env:COMPUTERNAME\$Share -> $root ($Account; .tools denied)"
} catch {
    Write-Output "FAILED: $_"
} finally {
    Stop-Transcript | Out-Null
}
