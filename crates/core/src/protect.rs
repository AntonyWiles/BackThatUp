//! What a partition or disk backup never leaves out, whatever its rules
//! say: the files Windows needs to boot, log in and run. A backup that
//! zeroes them restores a system that does not start.
//!
//! - A boot or recovery partition (EFI, Recovery, BIOS System Reserved)
//!   with no Windows install on it is kept whole.
//! - On a volume with a Windows install (any top-level folder holding
//!   `System32\ntoskrnl.exe` and the `System32\config` registry folder),
//!   the paths in [`OS_PATHS`] and the Windows folder are kept, except
//!   the throwaway folders in [`WINDOWS_EXCLUDABLE`].
//!
//! Everything else follows the job's rules.

use std::path::Path;

use crate::snapshot::PartitionInfo;

/// Kept on a volume with Windows on it, from its root. `*` is any one
/// name; a trailing `*` is any name starting with what is before it. A
/// path is kept with everything below it.
pub const OS_PATHS: &[&str] = &[
    // BIOS boot from the Windows volume itself, and WinRE kept on it.
    "bootmgr",
    "bootnxt",
    "boot",
    "recovery/windowsre",
    // Parts of Windows installed under Program Files.
    "program files/windows defender",
    "program files/windows defender advanced threat protection",
    "program files/common files/system",
    "program files/common files/microsoft shared/ink",
    "program files/windowspowershell/modules",
    "program files/windowsapps/microsoft.*",
    "program files/windowsapps/microsoftwindows.*",
    "program files/microsoft/edgewebview",
    "program files (x86)/windows defender",
    "program files (x86)/common files/system",
    "program files (x86)/common files/microsoft shared/ink",
    "program files (x86)/windowspowershell/modules",
    "program files (x86)/microsoft/edgewebview",
    // Machine state Windows needs.
    "programdata/microsoft/windows/apprepository",
    "programdata/microsoft/windows/clipsvc",
    "programdata/microsoft/crypto",
    "programdata/microsoft/windows defender/platform",
    // Each user's registry, keys and saved credentials; the profile
    // template.
    "users/default",
    "users/*/ntuser.dat*",
    "users/*/ntuser.ini",
    "users/*/appdata/local/microsoft/windows/usrclass.dat*",
    "users/*/appdata/roaming/microsoft/protect",
    "users/*/appdata/roaming/microsoft/crypto",
    "users/*/appdata/roaming/microsoft/systemcertificates",
    "users/*/appdata/local/microsoft/credentials",
    "users/*/appdata/roaming/microsoft/credentials",
    "users/*/appdata/local/microsoft/vault",
];

/// Inside the Windows folder: what the job's rules may still leave out.
pub const WINDOWS_EXCLUDABLE: &[&str] = &[
    "temp",
    "logs",
    "panther",
    "system32/logfiles",
    "system32/winevt/logs",
    "prefetch",
    "softwaredistribution/download",
    "minidump",
    "memory.dmp",
    "livekernelreports",
    "winsxs/temp",
    "cbstemp",
    "installer/$patchcache$",
];

const GPT_EFI: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";
const GPT_RECOVERY: &str = "de94bba4-06d1-4d40-a16a-bfd50179d6ac";

/// What is kept on one volume.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Protect {
    /// Every file.
    pub whole: bool,
    /// Windows folders on the volume, lower case (`windows`).
    pub windows: Vec<String>,
}

impl Protect {
    /// Nothing kept.
    pub fn none() -> Protect {
        Protect::default()
    }

    /// Look at the volume whose files are at `root` (a drive, volume or
    /// shadow copy folder); `part` gives its partition type.
    pub fn detect(root: &Path, part: &PartitionInfo) -> Protect {
        let windows = find_windows(root);
        let ty = part.partition_type.to_ascii_lowercase();
        let boot_type = ty.contains(GPT_EFI)
            || ty.contains(GPT_RECOVERY)
            || part.partition_id.eq_ignore_ascii_case("0x27");
        let boot_files = root.join("EFI").is_dir()
            || root.join("bootmgr").is_file()
            || root.join(r"Boot\BCD").is_file()
            || root.join(r"Recovery\WindowsRE").is_dir();
        Protect {
            whole: windows.is_empty() && (boot_type || boot_files),
            windows,
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.whole && self.windows.is_empty()
    }

    /// Is `rel` (a path from the volume root, `/` or `\` between names,
    /// any case) kept?
    pub fn protects(&self, rel: &str) -> bool {
        if self.whole {
            return true;
        }
        if self.windows.is_empty() {
            return false;
        }
        let lower = rel.to_lowercase().replace('\\', "/");
        let path: Vec<&str> = lower.split('/').filter(|s| !s.is_empty()).collect();
        let Some(first) = path.first() else {
            return false;
        };
        if self.windows.iter().any(|w| w == first) {
            return !WINDOWS_EXCLUDABLE.iter().any(|p| under(&path[1..], p));
        }
        OS_PATHS.iter().any(|p| under(&path, p))
    }

    /// Is the folder `rel` kept with everything in it, so nothing inside
    /// needs looking at?
    pub fn covers(&self, rel: &str) -> bool {
        if !self.protects(rel) {
            return false;
        }
        let lower = rel.to_lowercase().replace('\\', "/");
        let path: Vec<&str> = lower.split('/').filter(|s| !s.is_empty()).collect();
        // A Windows folder above an excludable one must be looked into.
        !(path.first().is_some_and(|f| self.windows.iter().any(|w| w == f))
            && WINDOWS_EXCLUDABLE.iter().any(|p| {
                let pat: Vec<&str> = p.split('/').collect();
                pat.len() > path.len() - 1 && pat.iter().zip(&path[1..]).all(|(a, b)| segment(a, b))
            }))
    }
}

/// Is `path` the pattern `pat` or below it?
fn under(path: &[&str], pat: &str) -> bool {
    let pat: Vec<&str> = pat.split('/').collect();
    path.len() >= pat.len() && pat.iter().zip(path).all(|(a, b)| segment(a, b))
}

fn segment(pat: &str, name: &str) -> bool {
    match pat.strip_suffix('*') {
        Some("") => true,
        Some(prefix) => name.starts_with(prefix),
        None => pat == name,
    }
}

/// Top-level folders of `root` holding a Windows install, lower case.
pub fn find_windows(root: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out: Vec<String> = rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| {
            let s = e.path().join("System32");
            // `config\SYSTEM` itself can't be seen without administrator
            // rights; its folder can.
            s.join("config").is_dir() && s.join("ntoskrnl.exe").is_file()
        })
        .map(|e| e.file_name().to_string_lossy().to_lowercase())
        .collect();
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os() -> Protect {
        Protect { whole: false, windows: vec!["windows".into()] }
    }

    #[test]
    fn windows_is_kept_but_its_throwaway_folders_are_not() {
        let p = os();
        for kept in [
            "Windows",
            "Windows/System32/ntoskrnl.exe",
            r"Windows\System32\config\SYSTEM",
            "Windows/WinSxS/amd64_x/a.dll",
            "Windows/Installer/123.msi",
            "Windows/System32/drivers/etc/hosts",
            "Windows/SoftwareDistribution/DataStore/DataStore.edb",
        ] {
            assert!(p.protects(kept), "{kept}");
        }
        for free in [
            "Windows/Temp/x.tmp",
            "Windows/Logs/CBS/CBS.log",
            "Windows/System32/LogFiles/x.log",
            "Windows/System32/winevt/Logs/System.evtx",
            "Windows/SoftwareDistribution/Download/abc/x.cab",
            "Windows/MEMORY.DMP",
            "Windows/Installer/$PatchCache$/x.msp",
            "Windows/Prefetch/A.pf",
        ] {
            assert!(!p.protects(free), "{free}");
        }
        assert!(p.covers("Windows/WinSxS/amd64_x"));
        assert!(!p.covers("Windows"), "holds Temp");
        assert!(!p.covers("Windows/System32"), "holds LogFiles");
        assert!(p.covers("Windows/System32/drivers"));
        assert!(!p.covers("Windows/Temp"));
    }

    #[test]
    fn only_the_os_parts_of_program_files_programdata_and_users() {
        let p = os();
        for kept in [
            "bootmgr",
            "Boot/BCD",
            "Recovery/WindowsRE/Winre.wim",
            "Program Files/Windows Defender/MsMpEng.exe",
            "Program Files/WindowsApps/Microsoft.VCLibs.140.00_x64/vcruntime140.dll",
            "Program Files/WindowsApps/MicrosoftWindows.Client.WebExperience_1/a.exe",
            "Program Files (x86)/Microsoft/EdgeWebView/Application/msedgewebview2.exe",
            "Program Files/Common Files/microsoft shared/ink/TabTip.exe",
            "ProgramData/Microsoft/Windows/AppRepository/StateRepository-Machine.srd",
            "ProgramData/Microsoft/Crypto/RSA/MachineKeys/k",
            "ProgramData/Microsoft/Windows Defender/Platform/4.18/MsMpEng.exe",
            "Users/Default/NTUSER.DAT",
            "Users/bob/NTUSER.DAT",
            "Users/bob/ntuser.dat.LOG1",
            "Users/bob/NTUSER.DAT{016888bd}.TM.blf",
            "Users/bob/AppData/Local/Microsoft/Windows/UsrClass.dat",
            "Users/bob/AppData/Roaming/Microsoft/Protect/S-1-5/key",
            "Users/bob/AppData/Local/Microsoft/Vault/x",
        ] {
            assert!(p.protects(kept), "{kept}");
        }
        for free in [
            "pagefile.sys",
            "hiberfil.sys",
            "System Volume Information/tracking.log",
            "$Recycle.Bin/S-1/x",
            "Program Files/Steam/steam.exe",
            "Program Files/WindowsApps/SomeGame_1.0/game.exe",
            "Program Files (x86)/Microsoft/Edge/Application/msedge.exe",
            "ProgramData/Package Cache/x/setup.exe",
            "ProgramData/Microsoft/Windows/WER/ReportQueue/x",
            "Users/bob/Downloads/setup.exe",
            "Users/bob/AppData/Local/Programs/app/app.exe",
            "Users/bob/AppData/Local/Temp/x.tmp",
            "Users/Public/Videos/x.mp4",
            "Windows.old/Windows/System32/ntoskrnl.exe",
        ] {
            assert!(!p.protects(free), "{free}");
        }
    }

    #[test]
    fn nothing_without_windows_and_everything_on_boot_partitions() {
        let none = Protect::none();
        assert!(none.is_empty());
        assert!(!none.protects("Windows/System32/ntoskrnl.exe"));
        assert!(!none.protects("Program Files/Windows Defender/MsMpEng.exe"));
        let whole = Protect { whole: true, windows: Vec::new() };
        assert!(whole.protects("EFI/Microsoft/Boot/BCD.LOG"));
        assert!(whole.covers(""));
    }

    #[test]
    fn finds_this_pcs_windows() {
        let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        let p = Protect::detect(Path::new(&format!("{drive}\\")), &PartitionInfo::default());
        assert!(!p.whole);
        assert!(p.windows.contains(&"windows".to_string()), "{p:?}");
        assert!(p.protects("Windows/System32/ntoskrnl.exe"));
    }

    #[test]
    fn detects_installs_and_boot_partitions() {
        let base = std::env::temp_dir().join(format!("btu-protect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let os = base.join("os");
        std::fs::create_dir_all(os.join(r"WinNT\System32\config")).unwrap();
        std::fs::write(os.join(r"WinNT\System32\config\SYSTEM"), b"x").unwrap();
        std::fs::write(os.join(r"WinNT\System32\ntoskrnl.exe"), b"x").unwrap();
        std::fs::create_dir_all(os.join(r"Recovery\WindowsRE")).unwrap();
        let p = Protect::detect(&os, &PartitionInfo::default());
        assert_eq!(p, Protect { whole: false, windows: vec!["winnt".into()] });
        assert!(p.protects("WinNT/System32/ntoskrnl.exe"));

        let esp = base.join("esp");
        std::fs::create_dir_all(esp.join(r"EFI\Microsoft\Boot")).unwrap();
        assert!(Protect::detect(&esp, &PartitionInfo::default()).whole);

        let data = base.join("data");
        std::fs::create_dir_all(&data).unwrap();
        assert!(Protect::detect(&data, &PartitionInfo::default()).is_empty());
        let rec = PartitionInfo { partition_id: "0x27".into(), ..Default::default() };
        assert!(Protect::detect(&data, &rec).whole);
        let gpt = PartitionInfo {
            partition_type: "{DE94BBA4-06D1-4D40-A16A-BFD50179D6AC}".into(),
            ..Default::default()
        };
        assert!(Protect::detect(&data, &gpt).whole);
        let _ = std::fs::remove_dir_all(&base);
    }
}
