# One-time host setup (run elevated) for the VM link: a folder on this machine
# that the test-vm VM can write its logs and results into, and nothing else.
#
#     Start-Process powershell -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-File','tools\vmlink-setup.ps1'
#
# It creates:
#   - vmlink\test-vm\ in this repository (git-ignored)
#   - a local account 'btu-vm' with a random password, in no groups (so it
#     can't log on at this machine's screen), whose only access is Modify on
#     vmlink\test-vm
#   - a hidden SMB share 'btu-vm$' of that folder, for that account only
#   - a firewall rule letting SMB in from the VM's address only
#   - a deny for 'btu-vm' on this machine's other non-admin shares
# The password goes to .tools\vmlink\btu-vm.pass (git-ignored) for vmlink-vm.ps1.
[CmdletBinding()]
param(
    [string]$VmAddress = '192.0.2.2',
    [string]$Account = 'btu-vm',
    [string]$Share = 'btu-vm$'
)

$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$log = Join-Path $root '.tools\vmlink\setup.log'
New-Item -ItemType Directory -Force (Split-Path $log) | Out-Null
Start-Transcript -Path $log -Force | Out-Null
try {
    $isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)
    if (-not $isAdmin) { throw 'Run this elevated (Start-Process powershell -Verb RunAs ...).' }

    $dir = Join-Path $root 'vmlink\test-vm'
    New-Item -ItemType Directory -Force (Join-Path $dir 'logs') | Out-Null

    # Account: random password, never expires, in no groups.
    $chars = [char[]]'abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789'
    $bytes = New-Object byte[] 28
    [Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($bytes)
    $plain = -join ($bytes | ForEach-Object { $chars[$_ % $chars.Length] })
    $secure = ConvertTo-SecureString $plain -AsPlainText -Force
    if (Get-LocalUser -Name $Account -ErrorAction SilentlyContinue) {
        Set-LocalUser -Name $Account -Password $secure -PasswordNeverExpires $true
        Enable-LocalUser -Name $Account
    } else {
        New-LocalUser -Name $Account -Password $secure -PasswordNeverExpires `
            -UserMayNotChangePassword -Description 'BackThatUp test-vm VM link (one folder only)' | Out-Null
    }
    foreach ($g in Get-LocalGroup) {
        if (Get-LocalGroupMember -Group $g -ErrorAction SilentlyContinue |
                Where-Object { $_.Name -like "*\$Account" }) {
            Remove-LocalGroupMember -Group $g -Member $Account
        }
    }

    # NTFS: Modify on the folder (and below) for the account.
    $acl = Get-Acl $dir
    $rule = New-Object Security.AccessControl.FileSystemAccessRule($Account, 'Modify',
        'ContainerInherit,ObjectInherit', 'None', 'Allow')
    $acl.SetAccessRule($rule)
    Set-Acl $dir $acl

    # Share: that folder, that account only.
    if (Get-SmbShare -Name $Share -ErrorAction SilentlyContinue) {
        Remove-SmbShare -Name $Share -Force
    }
    New-SmbShare -Name $Share -Path $dir -ChangeAccess "$env:COMPUTERNAME\$Account" `
        -Description 'BackThatUp VM link' | Out-Null

    # Other shares this machine has (not the admin ones): deny the account.
    Get-SmbShare | Where-Object { $_.Name -ne $Share -and -not $_.Special -and $_.Name -notlike '*$' } |
        ForEach-Object {
            Block-SmbShareAccess -Name $_.Name -AccountName "$env:COMPUTERNAME\$Account" -Force | Out-Null
            Write-Output "denied $Account on share $($_.Name)"
        }

    # Firewall: SMB in, from the VM only.
    $fw = 'BackThatUp VM link (SMB-In from test-vm)'
    Get-NetFirewallRule -DisplayName $fw -ErrorAction SilentlyContinue | Remove-NetFirewallRule
    New-NetFirewallRule -DisplayName $fw -Direction Inbound -Protocol TCP -LocalPort 445 `
        -RemoteAddress $VmAddress -Action Allow -Profile Private | Out-Null

    $passFile = Join-Path $root '.tools\vmlink\btu-vm.pass'
    Set-Content -Path $passFile -Value $plain -NoNewline -Encoding ascii
    # Only the person running this (and SYSTEM/Administrators) may read it.
    $pacl = New-Object Security.AccessControl.FileSecurity
    $pacl.SetAccessRuleProtection($true, $false)
    foreach ($sid in @([Security.Principal.WindowsIdentity]::GetCurrent().User, 'S-1-5-18', 'S-1-5-32-544')) {
        $id = New-Object Security.Principal.SecurityIdentifier($sid)
        $pacl.AddAccessRule((New-Object Security.AccessControl.FileSystemAccessRule($id, 'FullControl', 'Allow')))
    }
    Set-Acl $passFile $pacl
    Write-Output "OK: \\$env:COMPUTERNAME\$Share -> $dir"
} catch {
    Write-Output "FAILED: $_"
} finally {
    Stop-Transcript | Out-Null
}
