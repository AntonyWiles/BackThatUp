# Dot-sourced by the VM scripts. Turns a .local name into its IPv4 address
# once: ssh resolving test-vm.local itself sometimes stalls for minutes (it
# also gets an IPv6 link-local address that never answers).
function Resolve-VmHost([string]$Name) {
    if ($Name -match '^\d+\.\d+\.\d+\.\d+$') { return $Name }
    $a = Resolve-DnsName $Name -Type A -QuickTimeout -ErrorAction SilentlyContinue |
        Where-Object { $_.IPAddress } | Select-Object -First 1
    if ($a) { return $a.IPAddress }
    return $Name
}
