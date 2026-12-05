# Tested

What has been tested, and how. Only things that were actually run are listed;
new entries are added as they are tested.

## Restore pipeline (blocks read on the workers, many at once)

Tested 2026-12-06 on dev-00 (a Hyper-V VM; 12 cores, 8 GB RAM).

| What | Setting | Result |
|---|---|---|
| Backup file | single `.btu`, 4 GiB synthetic partition (DLL bytes, zeros, random), `balanced` compression, 1 MiB blocks | 1.7 GB stored |
| Read + decode, file in local cache | old design / new design | 3.7 GB/s / 5.4 GB/s |
| Read + decode, 1 ms added to every read (network share model) | old design / new design | 480 MB/s / 3.7 GB/s |
| Read + decode, 2 ms added to every read | old design / new design | 360 MB/s / 2.9 GB/s |
| Read + decode over SMB, loopback share on the same PC | old design / new design | no difference (served from cache, 11 GB/s reads) |
| `btu-core` unit tests | release build | all pass |

## Whole-disk restore with exclusions, shrunk to fit (`tools\shrink-test.ps1`)

Tested 2026-12-06 with `dist\btu.exe` from commit 6a79002, natively on dev-00 (elevated).

Source: 2 GB dynamic VHDX, GPT (EFI 100 MB FAT32, MSR 16 MB, NTFS), ~1 GB of
fragmented files, an attribute list, data near the end, a big folder index,
sparse, compressed, alternate streams, hard links, and excluded files
(`--exclude /Junk` plus the default excludes) between kept data. Backup:
`partition-backup disk:N`. Each restore checked with `chkdsk /scan`,
ntfsinfo, a hash of every kept file, excluded files removed, GPT tables and
NTFS boot sectors.

| Case | Target | Options | Result |
|---|---|---|---|
| shrink | 1280 MB, zeroed | `--fit` (NTFS shrinks) | passed |
| same | 2048 MB, old data on it | original layout | passed |
| toosmall | 600 MB, old data on it | `--fit` | refused, target untouched (as it should) |
| stale | 1280 MB, old data on it | `--fit` | passed |
| random | 1280 MB, random bytes | `--fit` | passed |

## Recovery ISO, whole-disk restore from the GUI (QEMU)

Tested 2026-12-06. ISO built by `btu recovery-iso --windows` from Windows 11
25H2 English x64 media, with `dist\btu.exe` from commit 6a79002. QEMU 4
vCPUs, 4 GB, software emulation, UEFI (no Secure Boot), q35, SATA disks.

| What | Setting | Result |
|---|---|---|
| Backup source | `src.btu` from the shrink test above, on its own 1 GB SATA disk (smaller than the 2 GB backed-up disk) | opened |
| Target | blank 1.25 GB SATA disk (qcow2) | |
| Restore | Disk or partition → whole disk → Fit to disk (NTFS 1.9 GiB → 1.13 GiB), Verify on | finished with no error (verify on) |
| Restored disk checked (`shrink-test.ps1 -CheckVhdx`) | chkdsk, ntfsinfo, hashes, excluded files, GPT, boot sectors | passed: 7029 of 7029 files match, excluded files removed, not dirty |
