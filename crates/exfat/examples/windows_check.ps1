# Windows check, part 2 (run elevated, after the windows_check example wrote
# check.vhd, expected.tsv and renamed.tsv): attach the VHD read-only, chkdsk
# it, walk the whole tree, hash every file, compare times and attributes,
# then detach. Prints "RESULT: PASS" or "RESULT: FAIL", then JOB-DONE.
param([string]$Dir = 'C:\backthatup\.work\exfat')
$ErrorActionPreference = 'Continue'
$vhd = "$Dir\check.vhd"
$fail = 0
function Dp($script) {
    $f = "$Dir\dp.txt"
    Set-Content -Path $f -Value $script -Encoding ascii
    diskpart /s $f | Select-Object -Last 2
    Remove-Item $f
}
function Bad($msg) {
    $script:fail++
    if ($script:fail -le 40) { "MISMATCH: $msg" }
}

Dp "select vdisk file=$vhd`ndetach vdisk noerr" | Out-Null
"== attach read-only"
Dp "select vdisk file=$vhd`nattach vdisk readonly"
Start-Sleep 4
$disk = (Get-DiskImage -ImagePath $vhd).Number
$part = Get-Partition -DiskNumber $disk | Where-Object Type -ne 'Reserved' | Select-Object -Last 1
if (-not $part.DriveLetter) {
    $part | Add-PartitionAccessPath -AssignDriveLetter -ErrorAction SilentlyContinue
    Start-Sleep 3
    $part = Get-Partition -DiskNumber $disk -PartitionNumber $part.PartitionNumber
}
$L = $part.DriveLetter
"disk $disk partition $($part.PartitionNumber) letter $L"
Get-Volume -DriveLetter $L | Format-List DriveLetter, FileSystemLabel, FileSystem, Size, SizeRemaining, HealthStatus | Out-String

"== chkdsk (read-only scan)"
$ck = & chkdsk "$($L):" 2>&1
$ck | Select-Object -Last 14
$ok = $ck | Select-String -SimpleMatch 'found no problems'
"chkdsk exit $LASTEXITCODE"
if ($LASTEXITCODE -ne 0 -or -not $ok) { Bad 'chkdsk reported problems' }

"== tree"
$root = "$($L):\"
$expected = Get-Content -LiteralPath "$Dir\expected.tsv" -Encoding UTF8
$seen = @{}
Get-ChildItem -LiteralPath $root -Recurse -Force | ForEach-Object { $seen[$_.FullName.Substring(3)] = $_ }
"on the volume: $($seen.Count) entries, expected $($expected.Count)"
$want = @{}
$hashed = 0
foreach ($line in $expected) {
    $f = $line.Split("`t")
    $p = $f[0]
    $want[$p] = 1
    $it = $seen[$p]
    if (-not $it) { Bad "missing: $p"; continue }
    $isDir = $it.PSIsContainer
    if ($isDir -ne ($f[1] -eq 'd')) { Bad "kind: $p"; continue }
    if (-not $isDir) {
        if ($it.Length -ne [int64]$f[2]) { Bad "size: $p $($it.Length) want $($f[2])" }
        $h = (Get-FileHash -LiteralPath $it.FullName -Algorithm SHA256).Hash
        $hashed++
        if ($h -ne $f[3]) { Bad "hash: $p" }
    }
    if ($it.LastWriteTimeUtc.Ticks -ne [int64]$f[4]) { Bad "mtime: $p $($it.LastWriteTimeUtc.ToString('o')) want $(([datetime][int64]$f[4]).ToString('o'))" }
    if ($it.CreationTimeUtc.Ticks -ne [int64]$f[5]) { Bad "ctime: $p $($it.CreationTimeUtc.ToString('o')) want $(([datetime][int64]$f[5]).ToString('o'))" }
    if ($it.LastAccessTimeUtc.Ticks -ne [int64]$f[6]) { Bad "atime: $p $($it.LastAccessTimeUtc.ToString('o')) want $(([datetime][int64]$f[6]).ToString('o'))" }
    $ro = [int](($it.Attributes -band [IO.FileAttributes]::ReadOnly) -ne 0)
    $hid = [int](($it.Attributes -band [IO.FileAttributes]::Hidden) -ne 0)
    if (-not $isDir -and $ro -ne [int]$f[7]) { Bad "read-only: $p" }
    if ($hid -ne [int]$f[8]) { Bad "hidden: $p" }
}
foreach ($k in $seen.Keys) { if (-not $want[$k]) { Bad "unexpected: $k" } }
"files hashed: $hashed"

"== renamed"
$rn = Get-Content -LiteralPath "$Dir\renamed.tsv" -Encoding UTF8
foreach ($line in $rn) {
    $p, $hex = $line.Split("`t")
    if (Test-Path -LiteralPath "$root$p") { "  ok  $p  <- $hex" } else { Bad "renamed entry not found: $p" }
}

"== detach"
Dp "select vdisk file=$vhd`ndetach vdisk"
if ($fail -eq 0) { 'RESULT: PASS' } else { "RESULT: FAIL ($fail problems)" }
'JOB-DONE'
