//! Build a bootable recovery ISO: this PC's Windows Recovery Environment
//! (a WinPE image, `Winre.wim`) with `btu.exe` added and set to start in
//! place of the recovery menu, plus the Microsoft-signed boot files from
//! `%windir%\Boot`, written by our own ISO writer ([`iso`]). It boots on
//! UEFI and BIOS machines; everything the firmware loads is signed by
//! Microsoft. With `--windows`, every boot file and the image come from a
//! Windows install ISO instead, laid out as on it, Secure Boot policy files
//! (`boot.stl`, `winsipolicy.p7b`, `cipolicies`) included: the boot manager
//! reads those only under Secure Boot and stops with 0xc000000f without them.
//!
//! Changing the image goes through DISM, so building needs administrator
//! rights. Nothing on the PC is changed: the image is copied first.

pub mod iso;
mod udf;

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// DISM and reagentc run without a console window when the window starts them.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// What to build.
pub struct Options {
    /// The `.iso` to write.
    pub out: PathBuf,
    /// The program to put on it (normally this `btu.exe`).
    pub exe: PathBuf,
    /// A WinPE or WinRE `.wim` to use instead of this PC's WinRE.
    pub wim: Option<PathBuf>,
    /// A Windows install ISO (or a folder holding its files) to build from
    /// instead of this PC: every boot file comes from it, and the image is
    /// its WinRE unless `wim` is given. Nothing from this PC goes on the
    /// disc but btu and its fonts.
    pub windows: Option<PathBuf>,
    /// Folder for the copy of the image while it is changed (needs about
    /// 4 GB, on a local NTFS drive). Default: `%TEMP%`.
    pub work: Option<PathBuf>,
}

/// Run a program, returning its output; an error carries the last lines.
fn run(exe: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(exe)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("could not run {exe}: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    if out.status.success() {
        Ok(text)
    } else {
        let all = format!("{text}\n{}", String::from_utf8_lossy(&out.stderr));
        let tail: Vec<&str> = all
            .lines()
            .map(str::trim)
            .filter(|l| {
                !l.is_empty()
                    && !l.starts_with('[')
                    && !l.starts_with("Deployment Image")
                    && !l.starts_with("Version:")
            })
            .collect();
        let msg = tail[tail.len().saturating_sub(3)..].join(" ");
        Err(format!("{exe} {}: {msg}", args.first().unwrap_or(&"")))
    }
}

fn windir() -> PathBuf {
    std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("windir"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
}

/// Where this PC keeps its WinRE image.
pub fn find_winre() -> Result<PathBuf, String> {
    // `reagentc /info` names the folder as \\?\GLOBALROOT\device\...; the
    // label before it is translated, the path is not.
    if let Ok(info) = run("reagentc.exe", &["/info"])
        && let Some(dir) = info
            .lines()
            .filter_map(|l| l.find(r"\\?\GLOBALROOT").map(|i| l[i..].trim()))
            .next()
    {
        let p = PathBuf::from(dir).join("Winre.wim");
        if std::fs::metadata(&p).is_ok() {
            return Ok(p);
        }
    }
    // Windows RE turned off: the image waits in System32\Recovery.
    let p = windir().join(r"System32\Recovery\Winre.wim");
    if p.is_file() {
        return Ok(p);
    }
    Err("this PC has no Windows Recovery Environment image (Winre.wim); give one with --wim".into())
}

const WINPESHL: &str = "[LaunchApps]\r\n%SYSTEMROOT%\\System32\\wpeinit.exe\r\n%SYSTEMROOT%\\System32\\btu.exe, recovery\r\n";

/// Fonts the window uses, copied in when the image lacks them.
const FONTS: &[&str] = &[
    "segoeui.ttf",
    "seguisb.ttf",
    "segoeuib.ttf",
    "SegoeIcons.ttf",
    "segmdl2.ttf",
    "consola.ttf",
];

/// The image mounted by DISM; discarded on drop unless committed.
struct Mount {
    dir: PathBuf,
    done: bool,
}

/// DISM in `mount`'s work folder: its log and scratch files go next to
/// the mount, not to C:\Windows\Logs and %TEMP%.
fn dism(mount: &Path, args: &[&str]) -> Result<String, String> {
    let base = mount.parent().unwrap_or(mount);
    let scratch = base.join("scratch");
    let _ = std::fs::create_dir_all(&scratch);
    let log = format!("/LogPath:{}", base.join("dism.log").display());
    let scratch = format!("/ScratchDir:{}", scratch.display());
    let mut all: Vec<&str> = vec!["/English", &log, &scratch];
    all.extend_from_slice(args);
    run("dism.exe", &all)
}

impl Mount {
    fn new(wim: &Path, dir: &Path) -> Result<Mount, String> {
        Mount::open(wim, dir, false)
    }

    /// Image 1 of `wim` at `dir`; `read_only` for an image that is only
    /// read from (it may be on read-only media).
    fn open(wim: &Path, dir: &Path, read_only: bool) -> Result<Mount, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let image = format!("/ImageFile:{}", wim.display());
        let at = format!("/MountDir:{}", dir.display());
        let mut args = vec!["/Mount-Image", image.as_str(), "/Index:1", at.as_str()];
        if read_only {
            args.push("/ReadOnly");
        }
        dism(dir, &args)?;
        Ok(Mount {
            dir: dir.to_path_buf(),
            done: false,
        })
    }

    fn commit(mut self) -> Result<(), String> {
        self.done = true;
        dism(
            &self.dir,
            &[
                "/Unmount-Image",
                &format!("/MountDir:{}", self.dir.display()),
                "/Commit",
            ],
        )
        .map(|_| ())
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        if !self.done {
            let _ = dism(
                &self.dir,
                &[
                    "/Unmount-Image",
                    &format!("/MountDir:{}", self.dir.display()),
                    "/Discard",
                ],
            );
        }
    }
}

/// Remove a work folder, read-only and hidden files included.
fn remove_tree(p: &Path) {
    if std::fs::remove_dir_all(p).is_err() {
        let _ = Command::new("cmd.exe")
            .args(["/c", "attrib", "-r", "-s", "-h", "/s", "/d"])
            .arg(p.join("*"))
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        let _ = std::fs::remove_dir_all(p);
    }
}

/// Put btu into a copy of the image: started by `winpeshl.ini` after
/// `wpeinit` (which brings up networking), with the fonts it draws with.
fn customize(wim: &Path, mnt: &Path, exe: &Path, say: &mut dyn FnMut(&str)) -> Result<(), String> {
    say("mounting the image");
    let m = Mount::new(wim, mnt)?;
    say("adding btu");
    let sys = mnt.join(r"Windows\System32");
    std::fs::copy(exe, sys.join("btu.exe"))
        .map_err(|e| format!("copying {}: {e}", exe.display()))?;
    std::fs::write(sys.join("winpeshl.ini"), WINPESHL)
        .map_err(|e| format!("writing winpeshl.ini: {e}"))?;
    let fonts = mnt.join(r"Windows\Fonts");
    let _ = std::fs::create_dir_all(&fonts);
    for f in FONTS {
        let from = windir().join("Fonts").join(f);
        if from.is_file() && !fonts.join(f).is_file() {
            std::fs::copy(&from, fonts.join(f)).map_err(|e| format!("copying {f}: {e}"))?;
        }
    }
    set_time_zone(mnt, say);
    say("saving the image");
    m.commit()
}

/// WinPE starts in Pacific Standard Time, whatever the PC's zone. Backup
/// times are UTC and shown in local time, and the clock chip holds local
/// time, so with the wrong zone both the shown times and "how long ago"
/// are off by the difference. Give the image this PC's zone.
fn set_time_zone(mnt: &Path, say: &mut dyn FnMut(&str)) {
    let zone = match run("tzutil.exe", &["/g"]) {
        Ok(z) => z.trim().trim_end_matches("_dstoff").to_string(),
        Err(e) => return say(&format!("time zone left as Pacific: {e}")),
    };
    if zone.is_empty() {
        return say("time zone left as Pacific: tzutil gave none");
    }
    say(&format!("time zone: {zone}"));
    if let Err(e) = dism(
        mnt,
        &[
            &format!("/Image:{}", mnt.display()),
            &format!("/Set-TimeZone:{zone}"),
        ],
    ) {
        say(&format!("time zone left as Pacific: {e}"));
    }
}

/// Every file under `dir`, as (path below it with `/`, full path).
fn files_under(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let mut stack = vec![(String::new(), dir.to_path_buf())];
    while let Some((prefix, d)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let p = e.path();
            if p.is_dir() {
                stack.push((format!("{prefix}{name}/"), p));
            } else {
                out.push((format!("{prefix}{name}"), p));
            }
        }
    }
    out.sort();
    out
}

/// The Windows boot files a WinPE disc needs, as Microsoft's media lay
/// them out: BIOS `bootmgr` and `\boot\bcd`; UEFI `\bootmgr.efi` (which the
/// El Torito image's loader starts), `\efi\boot\bootx64.efi` (for USB
/// copies) and `\efi\microsoft\boot\bcd`. Both BCDs start
/// `\sources\boot.wim`.
pub fn boot_files(wim: &Path) -> Result<(Vec<iso::Entry>, iso::Boot), String> {
    let boot = windir().join("Boot");
    let need = |p: PathBuf| -> Result<PathBuf, String> {
        if p.is_file() {
            Ok(p)
        } else {
            Err(format!("{} is missing", p.display()))
        }
    };
    let read = |p: PathBuf| -> Result<Vec<u8>, String> {
        std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))
    };
    let file = |path: &str, p: PathBuf| iso::Entry {
        path: path.into(),
        src: iso::Source::File(p),
    };
    let mut v = vec![
        file("bootmgr", need(boot.join(r"PCAT\bootmgr"))?),
        // What the UEFI El Torito loader (cdboot) starts.
        file("bootmgr.efi", need(boot.join(r"EFI\bootmgr.efi"))?),
        file("boot/bcd", need(boot.join(r"DVD\PCAT\BCD"))?),
        file("boot/boot.sdi", need(boot.join(r"DVD\PCAT\boot.sdi"))?),
        file(
            "efi/boot/bootx64.efi",
            need(boot.join(r"EFI\bootmgfw.efi"))?,
        ),
        file("efi/microsoft/boot/bcd", need(boot.join(r"DVD\EFI\BCD"))?),
        file("sources/boot.wim", wim.to_path_buf()),
    ];
    for (rel, p) in files_under(&boot.join(r"PCAT\en-US")) {
        v.push(file(&format!("boot/en-us/{rel}"), p));
    }
    for (rel, p) in files_under(&boot.join(r"EFI\en-US")) {
        v.push(file(&format!("efi/microsoft/boot/en-us/{rel}"), p));
    }
    for (rel, p) in files_under(&boot.join("Fonts")) {
        v.push(file(&format!("boot/fonts/{rel}"), p.clone()));
        v.push(file(&format!("efi/microsoft/boot/fonts/{rel}"), p));
    }
    let el = iso::Boot {
        bios: Some(read(boot.join(r"DVD\PCAT\etfsboot.com"))?),
        efi: Some(read(boot.join(r"DVD\EFI\en-US\efisys_noprompt.bin"))?),
    };
    Ok((v, el))
}

/// BIOS machines: start WinPE in the firmware's highest screen mode. The
/// basic display driver can't change modes once Windows runs on BIOS (it
/// refuses every one), so the boot loader has to pick it. UEFI needs
/// nothing: the window switches modes itself there. On failure the BCD is
/// left as it is (WinPE then starts at 1024x768).
fn bios_highest_mode(entries: &mut [iso::Entry], work: &Path, say: &mut dyn FnMut(&str)) {
    let Some(e) = entries.iter_mut().find(|e| e.path == "boot/bcd") else {
        return;
    };
    let iso::Source::File(src) = &e.src else {
        return;
    };
    let copy = work.join("bcd-bios");
    let r = std::fs::copy(src, &copy)
        .map_err(|err| err.to_string())
        .and_then(|_| {
            let _ = Command::new("attrib.exe")
                .args(["-r", "-s", "-h"])
                .arg(&copy)
                .creation_flags(CREATE_NO_WINDOW)
                .output();
            let store = copy.to_string_lossy().into_owned();
            run("bcdedit.exe", &["/store", &store, "/set", "{default}", "highestmode", "on"])
        });
    match r {
        Ok(_) => e.src = iso::Source::File(copy),
        Err(err) => say(&format!("BIOS screen mode left as is: {err}")),
    }
}

/// The files of a Windows install disc: a folder, or an ISO mounted
/// read-only for as long as this lives.
struct WindowsMedia {
    root: PathBuf,
    /// The ISO this mounted (dismounted on drop).
    mounted: Option<PathBuf>,
}

/// PowerShell, for the disk image cmdlets.
fn powershell(script: &str) -> Result<String, String> {
    run("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", script])
}

impl WindowsMedia {
    fn open(p: &Path) -> Result<WindowsMedia, String> {
        if p.is_dir() {
            return Ok(WindowsMedia { root: p.to_path_buf(), mounted: None });
        }
        if !p.is_file() {
            return Err(format!("{} is not there", p.display()));
        }
        let quoted = p.display().to_string().replace('\'', "''");
        // An ISO already mounted is used where it is, and left mounted.
        let letter = |s: &str| s.lines().map(str::trim).find(|l| l.len() == 1).map(str::to_string);
        let attached = powershell(&format!(
            "$i = Get-DiskImage -ImagePath '{quoted}'; if ($i.Attached) {{ ($i | Get-Volume).DriveLetter }}"
        ))?;
        let media = match letter(&attached) {
            Some(l) => WindowsMedia { root: PathBuf::from(format!("{l}:\\")), mounted: None },
            None => {
                powershell(&format!("Mount-DiskImage -ImagePath '{quoted}' -Access ReadOnly | Out-Null"))?;
                // Dismounted on drop, whatever goes wrong from here.
                let mut media = WindowsMedia { root: PathBuf::new(), mounted: Some(p.to_path_buf()) };
                // The volume gets its letter a moment after the mount returns.
                let l = (0..20)
                    .find_map(|i| {
                        if i > 0 {
                            std::thread::sleep(std::time::Duration::from_millis(500));
                        }
                        powershell(&format!("(Get-DiskImage -ImagePath '{quoted}' | Get-Volume).DriveLetter"))
                            .ok()
                            .and_then(|s| letter(&s))
                    })
                    .ok_or_else(|| format!("{} mounted without a drive letter", p.display()))?;
                media.root = PathBuf::from(format!("{l}:\\"));
                media
            }
        };
        if !media.root.join("efi").is_dir() || !media.root.join("sources").is_dir() {
            return Err(format!("{} is not a Windows install disc (no efi and sources folders)", p.display()));
        }
        Ok(media)
    }

    /// The disc's WinRE: `Windows\System32\Recovery\Winre.wim` in image 1
    /// of its install image, copied to `to`.
    fn winre(&self, work: &Path, to: &Path, say: &mut dyn FnMut(&str)) -> Result<(), String> {
        let install = self.root.join(r"sources\install.wim");
        if !install.is_file() {
            return Err(format!(
                "{} has no sources\\install.wim (an install.esd can't be opened): give the image with --wim",
                self.root.display()
            ));
        }
        say("opening the Windows image on the disc");
        let m = Mount::open(&install, &work.join("install"), true)?;
        say("copying its recovery image");
        let winre = m.dir.join(r"Windows\System32\Recovery\Winre.wim");
        let r = std::fs::copy(&winre, to).map(|_| ()).map_err(|e| format!("copying {}: {e}", winre.display()));
        drop(m);
        r
    }
}

impl Drop for WindowsMedia {
    fn drop(&mut self) {
        if let Some(p) = &self.mounted {
            let quoted = p.display().to_string().replace('\'', "''");
            let _ = powershell(&format!("Dismount-DiskImage -ImagePath '{quoted}' | Out-Null"));
        }
    }
}

/// Every boot file of a Windows install disc, laid out as on it: `bootmgr`,
/// `bootmgr.efi` and the whole `boot` and `efi` folders (BCDs, boot.sdi,
/// fonts, and the Secure Boot policy files the boot manager reads when
/// Secure Boot is on), with `wim` as `sources/boot.wim`. El Torito: the
/// disc's own BIOS and no-prompt UEFI images.
fn boot_files_from(root: &Path, wim: &Path) -> Result<(Vec<iso::Entry>, iso::Boot), String> {
    let file = |path: String, p: PathBuf| iso::Entry {
        path,
        src: iso::Source::File(p),
    };
    let mut v = Vec::new();
    for name in ["bootmgr", "bootmgr.efi"] {
        let p = root.join(name);
        if !p.is_file() {
            return Err(format!("{} is missing", p.display()));
        }
        v.push(file(name.into(), p));
    }
    // Newer discs (25H2) also carry the UEFI boot manager at the root.
    if root.join("bootmgfw.efi").is_file() {
        v.push(file("bootmgfw.efi".into(), root.join("bootmgfw.efi")));
    }
    for dir in ["boot", "efi"] {
        let files = files_under(&root.join(dir));
        if files.is_empty() {
            return Err(format!("{} is missing", root.join(dir).display()));
        }
        for (rel, p) in files {
            v.push(file(format!("{dir}/{}", rel.to_lowercase()), p));
        }
    }
    v.push(file("sources/boot.wim".into(), wim.to_path_buf()));
    let read = |p: PathBuf| std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()));
    let efi = root.join(r"efi\microsoft\boot\efisys_noprompt.bin");
    let efi = if efi.is_file() { efi } else { root.join(r"efi\microsoft\boot\efisys.bin") };
    let el = iso::Boot {
        bios: Some(read(root.join(r"boot\etfsboot.com"))?),
        efi: Some(read(efi)?),
    };
    Ok((v, el))
}

/// Build the ISO. `say` gets each step.
pub fn build(o: &Options, say: &mut dyn FnMut(&str)) -> Result<(), String> {
    // Relative paths would be read against other programs' folders
    // (Mount-DiskImage, DISM): make them whole first.
    let full = |p: &PathBuf| std::path::absolute(p).map_err(|e| format!("{}: {e}", p.display()));
    let o = &Options {
        out: full(&o.out)?,
        exe: full(&o.exe)?,
        wim: o.wim.as_ref().map(full).transpose()?,
        windows: o.windows.as_ref().map(full).transpose()?,
        work: o.work.as_ref().map(full).transpose()?,
    };
    let media = match &o.windows {
        Some(p) => {
            say(&format!("opening {}", p.display()));
            Some(WindowsMedia::open(p)?)
        }
        None => None,
    };
    let base = o.work.clone().unwrap_or_else(std::env::temp_dir);
    let work = base.join(format!("btu-recovery-{}", std::process::id()));
    remove_tree(&work);
    std::fs::create_dir_all(&work).map_err(|e| format!("{}: {e}", work.display()))?;
    let r = (|| {
        let source = match (&o.wim, &media) {
            (Some(w), _) => w.clone(),
            (None, Some(m)) => {
                let to = work.join("winre-source.wim");
                m.winre(&work, &to, say)?;
                to
            }
            (None, None) => find_winre()?,
        };
        say("copying the recovery image");
        let wim = work.join("boot.wim");
        std::fs::copy(&source, &wim).map_err(|e| format!("copying {}: {e}", source.display()))?;
        // The original is hidden and read-only; the copy must be writable.
        let mut perm = std::fs::metadata(&wim)
            .map_err(|e| e.to_string())?
            .permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        std::fs::set_permissions(&wim, perm).map_err(|e| e.to_string())?;
        let _ = Command::new("attrib.exe")
            .args(["-s", "-h"])
            .arg(&wim)
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        customize(&wim, &work.join("mount"), &o.exe, say)?;
        let (mut entries, boot) = match &media {
            Some(m) => boot_files_from(&m.root, &wim)?,
            None => boot_files(&wim)?,
        };
        bios_highest_mode(&mut entries, &work, say);
        say("writing the ISO");
        let mut last = 0u64;
        let part = o.out.with_extension("iso.partial");
        iso::write(
            &part,
            "BTU_RECOVERY",
            &entries,
            &boot,
            &mut |done, total| {
                let pct = done * 100 / total.max(1);
                if pct != last {
                    last = pct;
                    say(&format!("writing the ISO: {pct}%"));
                }
            },
        )
        .map_err(|e| format!("{}: {e}", o.out.display()))?;
        let _ = std::fs::remove_file(&o.out);
        std::fs::rename(&part, &o.out).map_err(|e| format!("{}: {e}", o.out.display()))
    })();
    remove_tree(&work);
    r
}
