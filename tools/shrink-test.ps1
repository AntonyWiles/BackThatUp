# Shrink-restore test: does a full-disk restore that shrinks NTFS (and
# leaves excluded files out) write a sound volume?
#
#     .\tools\shrink-test.ps1 [-Cases shrink,same,toosmall,stale,random] [-Keep]
#
# Needs administrator rights. Everything goes in .work\shrink (made fresh,
# removed afterwards unless -Keep). Steps:
#   1. a 2 GB dynamic VHDX (GPT: EFI 100 MB FAT32, MSR 16 MB, NTFS), filled
#      with ~1 GB built to stress a shrink: fragmented files, an attribute
#      list, data near the end, a big folder index, sparse, compressed,
#      streams, hard links, and excluded files between kept data;
#   2. chkdsk /scan on it, a hash list of every kept file;
#   3. dist\btu.exe partition-backup disk:N (default excludes + --exclude);
#   4. restore-disk onto each target, then chkdsk /scan, ntfsinfo, hashes,
#      excluded files, GPT tables and NTFS boot sectors checked:
#        shrink    1.25 GB target, zeroed, --fit (the NTFS volume shrinks)
#        same      2 GB target with old data, no --fit
#        toosmall  600 MB target with old data: must refuse, change nothing
#        stale     1.25 GB target with old data, --fit
#        random    1.25 GB target of random bytes, --fit
# Exit code: the number of failed checks.
#
# For the recovery ISO (tools\recovery-vm.ps1 -Backups .work\shrink\backups.vhd):
#   -BackupsVhd          also put the backup in .work\shrink\backups.vhd (kept)
#   -CheckVhdx disk.vhdx only check a disk restored elsewhere (converted from
#                        the VM's qcow2), against the last run's hash list
param(
    [string[]]$Cases = @('shrink', 'same', 'toosmall', 'stale', 'random'),
    [switch]$Keep,
    [switch]$BackupsVhd,
    [string]$CheckVhdx
)
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
while ($root -and -not (Test-Path (Join-Path $root 'Cargo.toml'))) { $root = Split-Path $root -Parent }
if (-not $root) { throw 'run this from the repository (tools\shrink-test.ps1)' }
$btu = Join-Path $root 'dist\btu.exe'
$work = Join-Path $root '.work\shrink'
$log = Join-Path $work 'shrink-test.log'
$t00 = Get-Date
$results = New-Object System.Collections.ArrayList
$failures = 0

Add-Type -TypeDefinition @'
using System;
using System.IO;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using Microsoft.Win32.SafeHandles;

public static class BtuT {
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern SafeFileHandle CreateFileW(string name, uint access, uint share, IntPtr sa, uint disp, uint flags, IntPtr tmpl);

    static byte[] pool;
    static void Init() {
        if (pool != null) return;
        pool = new byte[4 << 20];
        new Random(12345).NextBytes(pool);
    }

    // Open a file, stream (name:stream) or device; Windows' own CreateFile,
    // as .NET Framework refuses some of these names.
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool DeviceIoControl(SafeFileHandle h, uint code, byte[] inb, int inLen, byte[] outb, int outLen, out int ret, IntPtr ov);

    public static FileStream Open(string path, bool write, bool create) {
        uint access = write ? 0xC0000000u : 0x80000000u;
        uint disp = create ? 4u : 3u; // OPEN_ALWAYS : OPEN_EXISTING
        SafeFileHandle h = CreateFileW(path, access, 7, IntPtr.Zero, disp, 0, IntPtr.Zero);
        if (h.IsInvalid) throw new IOException(path + ": error " + Marshal.GetLastWin32Error());
        // Devices are read unbuffered: a read-ahead past the end fails.
        return new FileStream(h, write ? FileAccess.ReadWrite : FileAccess.Read, path.StartsWith(@"\\.\") ? 1 : 1 << 20);
    }

    // Move file `path` on volume `vol` (E:) into pieces of `piece` clusters,
    // each at the first free clusters from `fromLcn` on, a free cluster
    // between pieces so none join up (the defragmentation API).
    public static int Scatter(string vol, string path, long fromLcn, int piece) {
        long clusters = (new FileInfo(path).Length + 4095) / 4096;
        using (SafeFileHandle v = CreateFileW(@"\\.\" + vol, 0xC0000000u, 7, IntPtr.Zero, 3, 0, IntPtr.Zero))
        using (SafeFileHandle f = CreateFileW(path, 0x80u, 7, IntPtr.Zero, 3, 0, IntPtr.Zero)) {
            if (v.IsInvalid || f.IsInvalid) throw new IOException("opening " + vol + " or " + path + ": error " + Marshal.GetLastWin32Error());
            byte[] inb = new byte[8];
            byte[] outb = new byte[16 + (4 << 20)];
            int ret;
            if (!DeviceIoControl(v, 0x9006F, inb, 8, outb, outb.Length, out ret, IntPtr.Zero) && Marshal.GetLastWin32Error() != 234)
                throw new IOException("volume bitmap: error " + Marshal.GetLastWin32Error());
            long total = BitConverter.ToInt64(outb, 8);
            Func<long, bool> used = c => c >= total || (outb[16 + c / 8] & (1 << (int)(c % 8))) != 0;
            long lcn = fromLcn, vcn = 0;
            int moves = 0;
            byte[] mv = new byte[32];
            while (vcn < clusters) {
                int k = (int)Math.Min(piece, clusters - vcn);
                for (;;) {
                    if (lcn + k > total) throw new IOException("no room to scatter " + path);
                    int j = 0;
                    while (j < k && !used(lcn + j)) j++;
                    if (j == k) break;
                    lcn += j + 1;
                }
                Array.Clear(mv, 0, 32);
                BitConverter.GetBytes(f.DangerousGetHandle().ToInt64()).CopyTo(mv, 0);
                BitConverter.GetBytes(vcn).CopyTo(mv, 8);
                BitConverter.GetBytes(lcn).CopyTo(mv, 16);
                BitConverter.GetBytes(k).CopyTo(mv, 24);
                if (!DeviceIoControl(v, 0x90074, mv, 32, null, 0, out ret, IntPtr.Zero))
                    throw new IOException("moving " + path + " VCN " + vcn + " to LCN " + lcn + ": error " + Marshal.GetLastWin32Error());
                for (long c = lcn; c < lcn + k; c++) outb[16 + c / 8] |= (byte)(1 << (int)(c % 8));
                lcn += k + 1;
                vcn += k;
                moves++;
            }
            return moves;
        }
    }

    // Data for file `id` at offset `off` (a whole number of 4 KiB): random,
    // every 4 KiB stamped with the file and its place, so no two clusters
    // of the test are alike and a misplaced one shows.
    public static void Fill(byte[] buf, int n, int id, long off) {
        Init();
        int p = (int)(((off >> 12) * 4099 + (long)id * 104729) % (pool.Length - 8192)) & ~7;
        int done = 0;
        while (done < n) {
            int k = Math.Min(n - done, pool.Length - p);
            Buffer.BlockCopy(pool, p, buf, done, k);
            done += k; p = 0;
        }
        for (int i = 0; i < n; i += 4096) {
            BitConverter.GetBytes(id).CopyTo(buf, i);
            BitConverter.GetBytes((off + i) >> 12).CopyTo(buf, i + 4);
        }
    }

    public static void Write(string path, long bytes, int id) {
        byte[] buf = new byte[1 << 20];
        using (FileStream f = new FileStream(path, FileMode.Append, FileAccess.Write, FileShare.Read, 1 << 20)) {
            long at = f.Length;
            long end = at + bytes;
            while (at < end) {
                int n = (int)Math.Min(buf.Length, end - at);
                Fill(buf, n, id, at);
                f.Write(buf, 0, n);
                at += n;
            }
            f.Flush(true);
        }
    }

    // Append `chunk` bytes to each file in turn, `rounds` times, each
    // append written through: the files' clusters end up interleaved.
    public static void Interleave(string[] paths, int[] ids, int chunk, int rounds) {
        FileStream[] fs = new FileStream[paths.Length];
        byte[] buf = new byte[chunk];
        try {
            for (int i = 0; i < paths.Length; i++)
                fs[i] = new FileStream(paths[i], FileMode.Append, FileAccess.Write, FileShare.Read, 4096, FileOptions.WriteThrough);
            for (int r = 0; r < rounds; r++) {
                for (int i = 0; i < fs.Length; i++) {
                    Fill(buf, chunk, ids[i], fs[i].Length);
                    fs[i].Write(buf, 0, chunk);
                    fs[i].Flush(true);
                }
            }
        } finally {
            foreach (FileStream f in fs) if (f != null) f.Dispose();
        }
    }

    // Write islands of data into a sparse file (already flagged sparse).
    public static void WriteAt(string path, long at, int len, int id) {
        byte[] buf = new byte[len];
        Fill(buf, len, id, at);
        using (FileStream f = new FileStream(path, FileMode.Open, FileAccess.Write, FileShare.ReadWrite)) {
            f.Seek(at, SeekOrigin.Begin);
            f.Write(buf, 0, len);
            f.Flush(true);
        }
    }

    public static string Hash(string path) {
        using (FileStream f = Open(path, false, false))
        using (SHA256 h = SHA256.Create())
            return BitConverter.ToString(h.ComputeHash(f)).Replace("-", "");
    }

    public static bool AllZero(string path) {
        byte[] buf = new byte[1 << 20];
        using (FileStream f = Open(path, false, false)) {
            int n;
            while ((n = f.Read(buf, 0, buf.Length)) > 0)
                for (int i = 0; i < n; i++) if (buf[i] != 0) return false;
        }
        return true;
    }

    // Fill a whole disk: mode 0 old-data pattern, 1 random bytes.
    public static void FillDisk(int disk, long size, int mode) {
        Init();
        byte[] text = System.Text.Encoding.ASCII.GetBytes("STALE-DATA-FROM-BEFORE-THE-RESTORE ");
        byte[] buf = new byte[4 << 20];
        if (mode == 0) for (int i = 0; i < buf.Length; i++) buf[i] = text[i % text.Length];
        using (FileStream f = Open(@"\\.\PhysicalDrive" + disk, true, false)) {
            for (long at = 0; at < size; at += buf.Length) {
                int n = (int)Math.Min(buf.Length, size - at);
                if (mode == 1) {
                    Buffer.BlockCopy(pool, 0, buf, 0, buf.Length);
                    for (int i = 0; i < n; i += 512) BitConverter.GetBytes(at + i ^ 0x5A5A5A5A5A5AL).CopyTo(buf, i);
                }
                f.Write(buf, 0, n);
            }
            f.Flush(true);
        }
    }

    public static string HashDisk(int disk, long size) {
        using (FileStream f = Open(@"\\.\PhysicalDrive" + disk, false, false))
        using (SHA256 h = SHA256.Create()) {
            byte[] buf = new byte[4 << 20];
            long at = 0;
            while (at < size) {
                int n = f.Read(buf, 0, (int)Math.Min(buf.Length, size - at));
                if (n <= 0) break;
                h.TransformBlock(buf, 0, n, null, 0);
                at += n;
            }
            h.TransformFinalBlock(buf, 0, 0);
            return BitConverter.ToString(h.Hash).Replace("-", "");
        }
    }

    static uint[] crcT;
    static uint Crc(byte[] b, int off, int n) {
        if (crcT == null) {
            crcT = new uint[256];
            for (uint i = 0; i < 256; i++) { uint c = i; for (int k = 0; k < 8; k++) c = (c & 1) != 0 ? 0xEDB88320u ^ (c >> 1) : c >> 1; crcT[i] = c; }
        }
        uint x = 0xFFFFFFFFu;
        for (int i = off; i < off + n; i++) x = crcT[(x ^ b[i]) & 0xFF] ^ (x >> 8);
        return ~x;
    }
    static byte[] ReadAt(FileStream f, long at, int n) {
        byte[] b = new byte[n];
        f.Seek(at, SeekOrigin.Begin);
        int d = 0;
        while (d < n) { int k = f.Read(b, d, n - d); if (k <= 0) break; d += k; }
        return b;
    }
    static ulong U64(byte[] b, int o) { return BitConverter.ToUInt64(b, o); }
    static uint U32(byte[] b, int o) { return BitConverter.ToUInt32(b, o); }

    // The disk's protective MBR, both GPT headers and tables, and each NTFS
    // volume's boot sector and its copy. Problems found, and a summary.
    public static string[] CheckLayout(int disk, long size, int ss) {
        List<string> bad = new List<string>();
        List<string> info = new List<string>();
        using (FileStream f = Open(@"\\.\PhysicalDrive" + disk, false, false)) {
            long last = size / ss - 1;
            byte[] mbr = ReadAt(f, 0, 512);
            if (mbr[510] != 0x55 || mbr[511] != 0xAA || mbr[450] != 0xEE) bad.Add("no protective MBR");
            ulong pmbrLen = U32(mbr, 458);
            if (pmbrLen != (ulong)Math.Min(last, 0xFFFFFFFFL)) bad.Add("protective MBR size " + pmbrLen + ", disk has " + last + " sectors after LBA 0");
            byte[][] tables = new byte[2][];
            long[] at = { 1, last };
            for (int k = 0; k < 2; k++) {
                string which = k == 0 ? "primary" : "backup";
                byte[] h = ReadAt(f, at[k] * ss, ss);
                if (System.Text.Encoding.ASCII.GetString(h, 0, 8) != "EFI PART") { bad.Add(which + " GPT header missing at LBA " + at[k]); continue; }
                int hs = (int)U32(h, 12);
                uint want = U32(h, 16);
                byte[] hc = (byte[])h.Clone();
                Array.Clear(hc, 16, 4);
                if (Crc(hc, 0, hs) != want) bad.Add(which + " GPT header CRC wrong");
                if ((long)U64(h, 24) != at[k]) bad.Add(which + " GPT header says it is at " + U64(h, 24));
                if ((long)U64(h, 32) != at[1 - k]) bad.Add(which + " GPT header names its copy at " + U64(h, 32) + ", not " + at[1 - k]);
                long lastUsable = (long)U64(h, 48);
                if (lastUsable > last - 33) bad.Add(which + " GPT last usable LBA " + lastUsable + " runs into the backup table");
                long el = (long)U64(h, 72);
                int cnt = (int)U32(h, 80), es = (int)U32(h, 84);
                byte[] e = ReadAt(f, el * ss, cnt * es);
                if (Crc(e, 0, e.Length) != U32(h, 88)) bad.Add(which + " GPT table CRC wrong");
                tables[k] = e;
                if (k == 0) info.Add("GPT: last LBA " + last + ", last usable " + lastUsable);
            }
            if (tables[0] != null && tables[1] != null && !StructuralEq(tables[0], tables[1])) bad.Add("GPT primary and backup tables differ");
            if (tables[0] != null) {
                for (int i = 0; i * 128 < tables[0].Length; i++) {
                    byte[] e = tables[0];
                    int o = i * 128;
                    bool empty = true;
                    for (int j = 0; j < 16; j++) if (e[o + j] != 0) empty = false;
                    if (empty) continue;
                    long first = (long)U64(e, o + 32), lastL = (long)U64(e, o + 40);
                    long len = lastL - first + 1;
                    byte[] b = ReadAt(f, first * ss, 512);
                    string fs = System.Text.Encoding.ASCII.GetString(b, 3, 8);
                    string line = "part " + (i + 1) + ": LBA " + first + ".." + lastL + " (" + (len * ss >> 20) + " MiB) " + fs.Trim();
                    if (fs == "NTFS    ") {
                        int bps = BitConverter.ToUInt16(b, 11);
                        long ts = (long)U64(b, 0x28);
                        long tsDisk = ts * bps / ss;
                        line += ", NTFS sectors " + ts + " of " + (len * ss / bps);
                        if (tsDisk > len - 1) bad.Add("part " + (i + 1) + ": NTFS says " + ts + " sectors, partition holds " + len);
                        if (U32(b, 0x1C) != (uint)first) bad.Add("part " + (i + 1) + ": NTFS hidden sectors " + U32(b, 0x1C) + ", partition starts at " + first);
                        byte[] copy = ReadAt(f, first * ss + ts * bps, 512);
                        if (!StructuralEq(b, copy)) bad.Add("part " + (i + 1) + ": NTFS boot sector copy at sector " + ts + " differs from the boot sector");
                        if (len * ss / bps - ts != 1) info.Add("  note: NTFS ends " + (len * ss / bps - ts - 1) + " sectors before its partition");
                    }
                    info.Add(line);
                }
            }
        }
        List<string> all = new List<string>();
        foreach (string s in bad) all.Add("BAD " + s);
        all.AddRange(info);
        return all.ToArray();
    }
    static bool StructuralEq(byte[] a, byte[] b) {
        if (a.Length != b.Length) return false;
        for (int i = 0; i < a.Length; i++) if (a[i] != b[i]) return false;
        return true;
    }
}
'@

function Say([string]$m) {
    $line = "[{0:mm\:ss}] {1}" -f ((Get-Date) - $t00), $m
    Write-Host $line
    Add-Content -Path $log -Value $line -Encoding utf8
}
function Run-Exe([string]$exe, [string[]]$exeArgs) {
    # Native stderr must not stop the script.
    $ErrorActionPreference = 'Continue'
    $out = & $exe @exeArgs 2>&1 | ForEach-Object { "$_" } | Out-String
    $code = $LASTEXITCODE
    foreach ($l in ($out -split "`r?`n" | Where-Object { $_.Trim() })) { Say "    $($l.Trim())" }
    [pscustomobject]@{ Code = $code; Out = $out }
}
function Result([string]$test, [bool]$ok, [datetime]$from, [string]$note = '') {
    $s = [int]((Get-Date) - $from).TotalSeconds
    [void]$results.Add([pscustomobject]@{ Test = $test; Result = $(if ($ok) { 'passed' } else { 'FAILED' }); Seconds = $s; Note = $note })
    if (-not $ok) { $script:failures++ }
    Say ("{0}: {1} ({2} s) {3}" -f $test, $(if ($ok) { 'passed' } else { 'FAILED' }), $s, $note)
}
function Diskpart([string[]]$lines) {
    $f = Join-Path $work 'dp.txt'
    Set-Content -Path $f -Value $lines -Encoding ascii
    $out = & diskpart.exe /s $f 2>&1 | Out-String
    Remove-Item $f
    if ($LASTEXITCODE -ne 0) { throw "diskpart failed: $out" }
    $out
}
function New-Vhdx([string]$path, [int]$mb) {
    Diskpart @("create vdisk file=`"$path`" maximum=$mb type=expandable") | Out-Null
}
function Mount-Vhdx([string]$path) {
    Mount-DiskImage -ImagePath $path -StorageType VHDX -NoDriveLetter | Out-Null
    # The disk can take a moment to show up.
    $d = $null
    for ($i = 0; $i -lt 30 -and -not $d; $i++) {
        $d = Get-DiskImage -ImagePath $path | Get-Disk -ErrorAction SilentlyContinue
        if (-not $d) { Start-Sleep -Milliseconds 500 }
    }
    if (-not $d) { throw "$path attached, but no disk showed up: $(Get-DiskImage -ImagePath $path | Out-String)" }
    if ($d.IsOffline) { Set-Disk -Number $d.Number -IsOffline $false }
    if ($d.IsReadOnly) { Set-Disk -Number $d.Number -IsReadOnly $false }
    Get-Disk -Number $d.Number
}
function Dismount-Vhdx([string]$path) {
    if (Test-Path $path) { Dismount-DiskImage -ImagePath $path -ErrorAction SilentlyContinue | Out-Null }
}
function Letter-Of([int]$disk, [int]$part) {
    $p = Get-Partition -DiskNumber $disk -PartitionNumber $part
    if (-not $p.DriveLetter -or $p.DriveLetter -eq [char]0) {
        Add-PartitionAccessPath -DiskNumber $disk -PartitionNumber $part -AssignDriveLetter | Out-Null
        $p = Get-Partition -DiskNumber $disk -PartitionNumber $part
    }
    "$($p.DriveLetter):"
}
function Ntfs-Part([int]$disk) {
    Get-Partition -DiskNumber $disk | Where-Object { $_.Type -eq 'Basic' } |
        Where-Object { ($_ | Get-Volume -ErrorAction SilentlyContinue).FileSystem -eq 'NTFS' } | Select-Object -First 1
}
function Chkdsk([string]$vol) {
    $r = Run-Exe 'chkdsk.exe' @($vol, '/scan')
    $clean = $r.Code -eq 0 -and $r.Out -match 'found no problems'
    [pscustomobject]@{ Clean = $clean; Out = $r.Out }
}
function Ntfs-Events([datetime]$since) {
    $ev = Get-WinEvent -FilterHashtable @{ LogName = 'System'; StartTime = $since } -ErrorAction SilentlyContinue |
        Where-Object { $_.ProviderName -match 'Ntfs' -and $_.Level -le 3 }
    foreach ($e in $ev) { Say "    event $($e.ProviderName) $($e.Id): $(($e.Message -split "`n")[0])" }
    @($ev).Count
}

# The files kept, and what each must read back as.
function Hash-List([string]$vol) {
    $skip = '^(pagefile\.sys|hiberfil\.sys|Junk\\|System Volume Information\\|\$RECYCLE\.BIN\\)'
    $list = @()
    foreach ($f in Get-ChildItem -LiteralPath "$vol\" -Recurse -Force -File -ErrorAction SilentlyContinue) {
        $rel = $f.FullName.Substring(3)
        if ($rel -match $skip) { continue }
        $attr = @()
        if ($f.Attributes -band [IO.FileAttributes]::Compressed) { $attr += 'C' }
        if ($f.Attributes -band [IO.FileAttributes]::SparseFile) { $attr += 'S' }
        $list += [pscustomobject]@{ Path = $rel; Length = $f.Length; Attr = ($attr -join ''); Hash = [BtuT]::Hash($f.FullName) }
        foreach ($s in Get-Item -LiteralPath $f.FullName -Stream * -ErrorAction SilentlyContinue) {
            if ($s.Stream -eq ':$DATA') { continue }
            $list += [pscustomobject]@{ Path = "$($rel):$($s.Stream)"; Length = $s.Length; Attr = 'A'; Hash = [BtuT]::Hash("$($f.FullName):$($s.Stream)") }
        }
    }
    $list
}

# ---------------------------------------------------------------- source
function Build-Source([string]$vol) {
    $g = 1
    $id = { $script:gid++; $script:gid }
    $script:gid = 100
    $mb = 1MB
    New-Item -ItemType Directory "$vol\early", "$vol\kept", "$vol\Junk", "$vol\frag", "$vol\attrlist", "$vol\many",
        "$vol\deep\a\b\c\d\wide", "$vol\sparse", "$vol\comp", "$vol\tail", "$vol\links" | Out-Null
    # 1. The front of the volume, deleted at the end so what follows lies far in.
    for ($i = 0; $i -lt 10; $i++) { [BtuT]::Write("$vol\early\e$i.bin", 60 * $mb, (& $id)) }
    # 2. Excluded files with kept data between them.
    [BtuT]::Write("$vol\kept\k1.bin", 60 * $mb, (& $id))
    [BtuT]::Write("$vol\pagefile.sys", 160 * $mb, (& $id))
    [BtuT]::Write("$vol\kept\k2.bin", 60 * $mb, (& $id))
    [BtuT]::Write("$vol\hiberfil.sys", 120 * $mb, (& $id))
    [BtuT]::Write("$vol\kept\k3.bin", 60 * $mb, (& $id))
    [BtuT]::Write("$vol\Junk\j1.bin", 100 * $mb, (& $id))
    [BtuT]::Write("$vol\Junk\j2.bin", 60 * $mb, (& $id))
    [BtuT]::Write("$vol\kept\k4.bin", 60 * $mb, (& $id))
    # 3. Fragmented: six files written in 64 KiB turns, every other one
    #    deleted, the rest grown in turns; then cut into hundreds of pieces
    #    far into the volume (past where a shrink ends).
    $f6 = 0..5 | ForEach-Object { "$vol\frag\f$_.bin" }
    $ids = 0..5 | ForEach-Object { & $id }
    [BtuT]::Interleave($f6, $ids, 64KB, 128)
    $f6[1], $f6[3], $f6[5] | Remove-Item
    [BtuT]::Interleave(@($f6[0], $f6[2], $f6[4]), @($ids[0], $ids[2], $ids[4]), 64KB, 256)
    # Two files of thousands of pieces each: too many for one file record,
    # so each gets an attribute list.
    [BtuT]::Write("$vol\attrlist\a0.bin", 12MB, (& $id))
    [BtuT]::Write("$vol\attrlist\a1.bin", 8MB, (& $id))
    & fsutil volume flush $vol 2>&1 | Out-Null
    $script:scattered = @(
        [BtuT]::Scatter($vol, $f6[0], 370000, 16), [BtuT]::Scatter($vol, $f6[2], 390000, 24),
        [BtuT]::Scatter($vol, $f6[4], 300000, 8), [BtuT]::Scatter($vol, "$vol\attrlist\a0.bin", 410000, 1),
        [BtuT]::Scatter($vol, "$vol\attrlist\a1.bin", 430000, 1))
    # 4. Small files (resident and just over), a folder with a big index.
    $rnd = New-Object Random 7
    for ($i = 0; $i -lt 3000; $i++) {
        $n = if ($i % 2) { $rnd.Next(1, 600) } else { $rnd.Next(700, 3000) }
        $b = New-Object byte[] $n; $rnd.NextBytes($b)
        [IO.File]::WriteAllBytes("$vol\many\s$i.dat", $b)
    }
    for ($i = 0; $i -lt 4000; $i++) {
        [IO.File]::WriteAllText("$vol\deep\a\b\c\d\wide\entry-with-a-longish-name-$i.txt", "entry $i")
    }
    # Sparse: 200 MiB with three islands.
    $sp = "$vol\sparse\s1.bin"
    [IO.File]::WriteAllBytes($sp, @())
    & fsutil sparse setflag $sp | Out-Null
    $fs = [IO.File]::Open($sp, 'Open', 'Write'); $fs.SetLength(200 * $mb); $fs.Dispose()
    & fsutil sparse setrange $sp 0 (200 * $mb) | Out-Null
    $sid = & $id
    foreach ($at in 10, 100, 199) { [BtuT]::WriteAt($sp, $at * $mb, 1 * $mb, $sid) }
    # Compressed (compact /c).
    $sb = New-Object Text.StringBuilder
    for ($i = 0; $i -lt 60000; $i++) { [void]$sb.AppendLine("line $i of a compressible file, more or less the same each time") }
    $text = $sb.ToString()
    for ($i = 0; $i -lt 8; $i++) { [IO.File]::WriteAllText("$vol\comp\c$i.txt", "$i`n$text") }
    & compact.exe /c /s:"$vol\comp" /q | Out-Null
    # Alternate data streams: small and big.
    Set-Content -LiteralPath "$vol\kept\k1.bin" -Stream note -Value 'a small stream'
    Set-Content -LiteralPath "$vol\many\s1.dat" -Stream note -Value 'another small stream'
    $big = New-Object byte[] (3 * $mb); [BtuT]::Fill($big, $big.Length, (& $id), 0)
    $s = [BtuT]::Open("$vol\kept\k4.bin:bigstream", $true, $true); $s.Write($big, 0, $big.Length); $s.Dispose()
    # Hard links.
    New-Item -ItemType HardLink -Path "$vol\links\k1-link.bin" -Target "$vol\kept\k1.bin" | Out-Null
    New-Item -ItemType HardLink -Path "$vol\links\s5-link.dat" -Target "$vol\many\s5.dat" | Out-Null
    # 5. Data at the end of the volume.
    for ($i = 0; $i -lt 5; $i++) { [BtuT]::Write("$vol\tail\t$i.bin", 50 * $mb, (& $id)) }
    # 6. Free the front.
    Remove-Item "$vol\early" -Recurse -Force
    & fsutil volume flush $vol 2>&1 | Out-Null
}

function Extents([string]$path) {
    @(& fsutil file queryextents $path 2>$null | Where-Object { $_ -match 'VCN' }).Count
}

# ---------------------------------------------------------------- restore cases
function Check-Target([string]$name, [int]$disk, [object[]]$want, [datetime]$t0) {
    $ok = $true
    $p = Ntfs-Part $disk
    if (-not $p) { Say '    no NTFS volume on the target'; return $false }
    $vol = Letter-Of $disk $p.PartitionNumber
    Say "  target volume $vol, partition $([math]::Round($p.Size / 1MB)) MiB"
    $c = Chkdsk $vol
    if (-not $c.Clean) { Say '  chkdsk /scan found problems'; $ok = $false }
    Run-Exe 'fsutil.exe' @('fsinfo', 'ntfsinfo', $vol) | Out-Null
    $dirty = Run-Exe 'fsutil.exe' @('dirty', 'query', $vol)
    if ($dirty.Out -match 'is Dirty') { Say '  volume is dirty'; $ok = $false }
    # Every kept file.
    $bad = 0
    foreach ($w in $want) {
        $path = "$vol\$($w.Path)"
        try {
            $len = if ($w.Attr -eq 'A') { $w.Length } else { (Get-Item -LiteralPath $path -Force).Length }
            $h = [BtuT]::Hash($path)
            if ($h -ne $w.Hash -or $len -ne $w.Length) { $bad++; if ($bad -le 10) { Say "    differs: $($w.Path)" } }
            if ($w.Attr -match '[CS]') {
                $a = (Get-Item -LiteralPath $path -Force).Attributes
                if (($w.Attr -match 'C') -and -not ($a -band [IO.FileAttributes]::Compressed)) { $bad++; Say "    no longer compressed: $($w.Path)" }
                if (($w.Attr -match 'S') -and -not ($a -band [IO.FileAttributes]::SparseFile)) { $bad++; Say "    no longer sparse: $($w.Path)" }
            }
        } catch { $bad++; if ($bad -le 10) { Say "    unreadable: $($w.Path): $_" } }
    }
    Say "  kept files: $($want.Count - $bad) of $($want.Count) match"
    if ($bad) { $ok = $false }
    # Excluded files: gone, or all zero.
    foreach ($x in 'pagefile.sys', 'hiberfil.sys', 'Junk\j1.bin', 'Junk\j2.bin') {
        $path = "$vol\$x"
        if (Test-Path -LiteralPath $path) {
            if ([BtuT]::AllZero($path)) { Say "    excluded $x is there, zeroed" }
            else { Say "    excluded $x holds data"; $ok = $false }
        } else { Say "    excluded $x removed" }
    }
    # Tables and boot sectors.
    $d = Get-Disk -Number $disk
    foreach ($l in [BtuT]::CheckLayout($disk, $d.Size, $d.LogicalSectorSize)) {
        Say "    $l"
        if ($l.StartsWith('BAD')) { $ok = $false }
    }
    $n = Ntfs-Events $t0
    if ($n) { Say "  $n NTFS warnings/errors in the System log"; $ok = $false }
    Remove-PartitionAccessPath -DiskNumber $disk -PartitionNumber $p.PartitionNumber -AccessPath "$vol\" -ErrorAction SilentlyContinue
    $script:lastChkdsk = $c.Out
    $ok
}

function Run-Case([string]$name, [object[]]$want) {
    $t0 = Get-Date
    $spec = @{
        shrink   = @{ MB = 1280; Fill = -1; Fit = $true;  Refuse = $false }
        same     = @{ MB = 2048; Fill = 0;  Fit = $false; Refuse = $false }
        toosmall = @{ MB = 600;  Fill = 0;  Fit = $true;  Refuse = $true }
        stale    = @{ MB = 1280; Fill = 0;  Fit = $true;  Refuse = $false }
        random   = @{ MB = 1280; Fill = 1;  Fit = $true;  Refuse = $false }
    }[$name]
    if (-not $spec) { throw "no case $name" }
    Say "== ${name}: $($spec.MB) MB target, $(@{'-1'='zeroed';'0'='old data';'1'='random'}["$($spec.Fill)"]), $(if ($spec.Fit) {'--fit'} else {'as it was'})"
    $vhd = Join-Path $work "target-$name.vhdx"
    Dismount-Vhdx $vhd; Remove-Item $vhd -ErrorAction SilentlyContinue
    New-Vhdx $vhd $spec.MB
    $d = Mount-Vhdx $vhd
    $n = $d.Number
    if ($spec.Fill -ge 0) { [BtuT]::FillDisk($n, $d.Size, $spec.Fill) }
    Update-HostStorageCache
    $before = if ($spec.Refuse) { [BtuT]::HashDisk($n, $d.Size) } else { '' }
    $args = @('restore-disk', $script:archive, "$n", '--verify', '--force')
    if ($spec.Fit) { $args += '--fit' }
    $tr = Get-Date
    $r = Run-Exe $btu $args
    Say ("  restore-disk exit {0} after {1:n0} s" -f $r.Code, ((Get-Date) - $tr).TotalSeconds)
    $ok = $true
    $note = ''
    if ($spec.Refuse) {
        if ($r.Code -eq 0) { $ok = $false; $note = 'restore went ahead' }
        $after = [BtuT]::HashDisk($n, $d.Size)
        if ($after -ne $before) { $ok = $false; $note += ' target was changed' } else { $note = 'refused, target untouched' }
    } elseif ($r.Code -ne 0) {
        $ok = $false; $note = 'restore failed'
    } else {
        Start-Sleep -Seconds 2
        $ok = Check-Target $name $n $want $t0
        if (-not $ok) { $note = 'see log' }
    }
    if ($Keep -and -not $ok) { Say "  kept $vhd attached as disk $n" }
    else { Dismount-Vhdx $vhd; Remove-Item $vhd -ErrorAction SilentlyContinue }
    Result "restore: $name" $ok $t0 $note
}

# ---------------------------------------------------------------- main
if ($CheckVhdx) {
    $CheckVhdx = (Resolve-Path $CheckVhdx).Path
    # qemu-img writes a sparse file, which Windows won't attach.
    & fsutil sparse setflag $CheckVhdx 0 | Out-Null
    $want = Import-Csv (Join-Path $work 'hashes.csv') | ForEach-Object { $_.Length = [long]$_.Length; $_ }
    Say "checking $CheckVhdx against $($want.Count) kept files and streams"
    $t = Get-Date
    try {
        $d = Mount-Vhdx $CheckVhdx
        Start-Sleep -Seconds 2
        $ok = Check-Target 'vm' $d.Number $want $t
    } catch { Say "  $_"; $ok = $false } finally { Dismount-Vhdx $CheckVhdx }
    Result "restored disk $(Split-Path $CheckVhdx -Leaf)" $ok $t
    exit $failures
}
foreach ($f in Get-ChildItem $work -Filter *.vhd* -ErrorAction SilentlyContinue) { Dismount-DiskImage -ImagePath $f.FullName -ErrorAction SilentlyContinue | Out-Null }
Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory $work | Out-Null
Say "shrink test: $btu ($((Get-Item $btu).LastWriteTime))"
$script:archive = Join-Path $work 'src.btu'
$srcVhd = Join-Path $work 'source.vhdx'

try {
    # 1. Source disk.
    $t = Get-Date
    New-Vhdx $srcVhd 2048
    $d = Mount-Vhdx $srcVhd
    $n = $d.Number
    # convert gpt may add an MSR of its own first: remove it, so the disk is EFI, MSR, NTFS.
    Diskpart @("select disk $n", 'convert gpt') | Out-Null
    foreach ($p in Get-Partition -DiskNumber $n -ErrorAction SilentlyContinue) { Diskpart @("select disk $n", "select partition $($p.PartitionNumber)", 'delete partition override') | Out-Null }
    Diskpart @("select disk $n", 'create partition efi size=100', 'format quick fs=fat32 label=EFI',
        'create partition msr size=16', 'create partition primary', 'format quick fs=ntfs label=SRC') | Out-Null
    # diskpart may leave an MSR made by convert gpt; list what there is.
    Get-Partition -DiskNumber $n | ForEach-Object { Say ("  source part {0}: {1} {2} MiB" -f $_.PartitionNumber, $_.Type, [math]::Round($_.Size / 1MB)) }
    $sp = Ntfs-Part $n
    $src = Letter-Of $n $sp.PartitionNumber
    Result 'source: make 2 GB GPT VHDX' $true $t "NTFS $src"

    $t = Get-Date
    Build-Source $src
    $used = (Get-Volume -DriveLetter $src[0])
    $note = "{0:n0} MiB used of {1:n0}; frag f0 {2} extents, attrlist a0 {3} extents" -f (($used.Size - $used.SizeRemaining) / 1MB), ($used.Size / 1MB), (Extents "$src\frag\f0.bin"), (Extents "$src\attrlist\a0.bin")
    $layout = & fsutil file layout "$src\attrlist\a0.bin" 2>$null | Out-String
    $hasList = $layout -match 'ATTRIBUTE_LIST'
    $ok = $hasList -and (Extents "$src\frag\f0.bin") -ge 200
    Result 'source: fill' $ok $t "$note; attribute list: $hasList; pieces moved: $($script:scattered -join ', ')"

    $t = Get-Date
    $c = Chkdsk $src
    Result 'source: chkdsk /scan' $c.Clean $t
    $want = Hash-List $src
    $want | Export-Csv (Join-Path $work 'hashes.csv') -NoTypeInformation
    Say "  $($want.Count) kept files and streams hashed"

    # 2. Back up the whole disk.
    $t = Get-Date
    $r = Run-Exe $btu @('partition-backup', $script:archive, "disk:$n", '--exclude', '/Junk')
    Result 'backup: partition-backup disk:N --exclude /Junk' ($r.Code -eq 0) $t
    if ($r.Code -ne 0) { throw 'backup failed' }
    Run-Exe $btu @('backups', $script:archive) | Out-Null
    Remove-PartitionAccessPath -DiskNumber $n -PartitionNumber $sp.PartitionNumber -AccessPath "$src\" -ErrorAction SilentlyContinue
    # The restored disks are copies of this one (same GUIDs): detach it.
    Dismount-Vhdx $srcVhd
    if ($BackupsVhd) {
        # A VHD (QEMU's vpc) holding the backup, for the recovery VM.
        $t = Get-Date
        $bv = Join-Path $work 'backups.vhd'
        Diskpart @("create vdisk file=`"$bv`" maximum=1024 type=expandable", "select vdisk file=`"$bv`"", 'attach vdisk',
            'convert mbr', 'create partition primary', 'format quick fs=ntfs label=BACKUPS', 'assign') | Out-Null
        $bp = Get-DiskImage -ImagePath $bv | Get-Disk | Get-Partition | Where-Object DriveLetter | Select-Object -First 1
        Copy-Item $script:archive "$($bp.DriveLetter):\"
        Dismount-DiskImage -ImagePath $bv | Out-Null
        Result 'backup: copy to backups.vhd' $true $t
    }

    # 3. Restores.
    foreach ($case in $Cases) {
        try { Run-Case $case $want } catch { Result "restore: $case" $false (Get-Date) "error: $_" }
    }
} catch {
    Say "stopped: $_"
    $script:failures++
} finally {
    Dismount-Vhdx $srcVhd
    if (-not $Keep) {
        foreach ($f in Get-ChildItem $work -Filter *.vhdx -ErrorAction SilentlyContinue) { Dismount-Vhdx $f.FullName; Remove-Item $f.FullName -ErrorAction SilentlyContinue }
        Remove-Item $script:archive -ErrorAction SilentlyContinue
    }
}

Say ''
Say ('{0,-48} {1,-7} {2,5}  {3}' -f 'Test', 'Result', 'Secs', 'Note')
foreach ($x in $results) { Say ('{0,-48} {1,-7} {2,5}  {3}' -f $x.Test, $x.Result, $x.Seconds, $x.Note) }
Say ("total {0:n0} s, {1} failed" -f ((Get-Date) - $t00).TotalSeconds, $failures)
exit $failures
