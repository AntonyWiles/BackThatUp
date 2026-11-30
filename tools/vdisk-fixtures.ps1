# Make the raw ext2/3/4 fixture images in .work\vdisk\fixtures (256 MB each)
# plus manifest.json, inside throwaway Alpine guests (tools\vdisk-alpine.py,
# guest side tools\vdisk-fixtures-guest.py). Takes about 10 minutes.
#
#     .\tools\vdisk-fixtures.ps1
#
# ext4-dirty.img is left needing journal recovery (QEMU is killed after the
# last fsync); its manifest entry describes the state after replay, taken
# from a scratch copy that e2fsck replays. Writes READY when done.
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$py = 'C:\Users\test-vm\AppData\Local\Programs\Python\Python314\python.exe'
$fx = Join-Path $root '.work\vdisk\fixtures'
$scratch = Join-Path $root '.work\vdisk\scratch'
New-Item -ItemType Directory -Force $fx, $scratch | Out-Null
Remove-Item "$fx\READY" -ErrorAction SilentlyContinue
$names = 'ext4-plain', 'ext4-nojournal-32bit', 'ext3', 'ext2', 'ext4-1k', 'ext4-inline', 'ext4-dirty'
$guest = Join-Path $PSScriptRoot 'vdisk-fixtures-guest.py'
$alpine = Join-Path $PSScriptRoot 'vdisk-alpine.py'
$pkgs = 'e2fsprogs e2fsprogs-extra python3'

$drives = @()
foreach ($n in $names) {
    $img = "$fx\$n.img"
    Remove-Item $img -ErrorAction SilentlyContinue
    & "$root\.tools\qemu\qemu-img.exe" create -q -f raw $img 256M
    $drives += '--drive', "${img}:raw"
}
& $py $alpine --file $guest --run 'python3 vdisk-fixtures-guest.py build' @drives --pkgs $pkgs `
    --crash-on '@@CRASH-NOW@@' --log "$scratch\fixtures-build.log" --timeout 3600
if ($LASTEXITCODE) { throw 'build failed' }

$copy = "$scratch\ext4-dirty-copy.img"
Copy-Item "$fx\ext4-dirty.img" $copy -Force
$drives = @()
foreach ($n in $names) { $drives += '--drive', "$fx\${n}.img:raw:ro" }
$drives += '--drive', "${copy}:raw"
& $py $alpine --file $guest --run 'python3 vdisk-fixtures-guest.py manifest' @drives --pkgs $pkgs `
    --out "$scratch\manifest" --log "$scratch\fixtures-manifest.log" --timeout 3600
if ($LASTEXITCODE) { throw 'manifest failed' }
Move-Item "$scratch\manifest\manifest.json" "$fx\manifest.json" -Force
Remove-Item -Recurse -Force "$scratch\manifest", $copy, "$scratch\fixtures-build.log", "$scratch\fixtures-manifest.log"
New-Item -ItemType File "$fx\READY" | Out-Null
'fixtures ready in ' + $fx
