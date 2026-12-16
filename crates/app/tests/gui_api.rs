//! The window, driven end to end through its control API (`btu gui --api`).
//!
//! Each test opens its own window on a throwaway job file in a temp folder,
//! so the real jobs next to btu.exe are never touched. `BTU_NO_SHELL` stops
//! the right-click "Open"/"Show in Explorer" items from popping up Explorer.
//!
//! Nothing here deletes anything outside the temp folders: `clean_delete`
//! is only ever sent without `confirm=true`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("btu-gui-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write(p: &Path, data: &[u8]) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

/// Every file under `root` (relative path with `/`) and its bytes.
fn tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for e in fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
                out.insert(rel, fs::read(&p).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    if root.exists() {
        walk(root, root, &mut out);
    }
    out
}

/// A source folder with the awkward cases: nesting, an empty file, a few
/// MB of non-repeating bytes, non-ASCII names and spaces.
fn make_source(root: &Path) {
    write(&root.join("a.txt"), b"hello");
    write(&root.join("empty.bin"), b"");
    write(&root.join("sub/deeper/b.txt"), b"nested file");
    write(&root.join("sub/with space.txt"), b"spaces in the name");
    write(&root.join("caf\u{e9} \u{65e5}\u{672c}/n\u{e4}me.txt"), "unicode".as_bytes());
    let mut big = Vec::with_capacity(3 << 20);
    let mut x: u32 = 12345;
    while big.len() < 3 << 20 {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        big.extend_from_slice(&x.to_le_bytes());
    }
    write(&root.join("sub/big.dat"), &big);
}

struct Win {
    child: Child,
    port: u16,
    token: String,
    dir: TempDir,
}

impl Win {
    // The child moves into `Win`, whose Drop quits, kills and waits on it.
    fn open(tag: &str) -> Win {
        Win::open_with(tag, None)
    }

    /// A window that starts with `settings` as its settings.json.
    #[allow(clippy::zombie_processes)]
    fn open_with(tag: &str, settings: Option<&str>) -> Win {
        let dir = TempDir::new(tag);
        let cfg = dir.0.join("cfg").join("config.json");
        fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        if let Some(s) = settings {
            fs::write(cfg.parent().unwrap().join("settings.json"), s).unwrap();
        }
        let mut child = Command::new(env!("CARGO_BIN_EXE_btu"))
            .arg("--config")
            .arg(&cfg)
            .args(["gui", "--api"])
            .env("BTU_NO_SHELL", "1")
            .spawn()
            .expect("start btu gui");
        let info = cfg.parent().unwrap().join("api.json");
        let deadline = Instant::now() + Duration::from_secs(30);
        let pid = child.id() as u64;
        loop {
            if let Ok(text) = fs::read_to_string(&info)
                && let Ok(v) = serde_json::from_str::<Value>(&text)
                && v["pid"].as_u64() == Some(pid)
            {
                let w = Win {
                    child,
                    port: v["port"].as_u64().unwrap() as u16,
                    token: v["token"].as_str().unwrap().to_string(),
                    dir,
                };
                // The first frame answers once the window is up.
                w.ok("state", json!({}));
                return w;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("window did not start its API");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.0.join(rel)
    }

    fn send(&self, body: Value) -> Value {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).expect("connect to API");
        s.set_read_timeout(Some(Duration::from_secs(600))).unwrap();
        writeln!(s, "{body}").unwrap();
        let mut line = String::new();
        if let Err(e) = BufReader::new(s).read_line(&mut line) {
            panic!("no answer to {body}: {e}");
        }
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("bad reply {line:?}: {e}"))
    }

    fn call(&self, cmd: &str, args: Value) -> Result<Value, String> {
        let mut body = args;
        body["cmd"] = json!(cmd);
        body["token"] = json!(self.token);
        let r = self.send(body);
        if r["ok"] == json!(true) {
            Ok(r["result"].clone())
        } else {
            Err(r["error"].as_str().unwrap_or("?").to_string())
        }
    }

    #[track_caller]
    fn ok(&self, cmd: &str, args: Value) -> Value {
        self.call(cmd, args.clone())
            .unwrap_or_else(|e| panic!("{cmd} {args} failed: {e}"))
    }

    #[track_caller]
    fn err(&self, cmd: &str, args: Value) -> String {
        match self.call(cmd, args.clone()) {
            Ok(v) => panic!("{cmd} {args} should have failed but gave {v}"),
            Err(e) => e,
        }
    }

    /// Wait for the background task; returns its toast.
    #[track_caller]
    fn wait(&self) -> Value {
        let r = self.ok("wait", json!({ "timeout_ms": 300_000 }));
        assert_eq!(r["idle"], json!(true));
        r["toast"].clone()
    }

    /// Wait and insist the task's toast is green.
    #[track_caller]
    fn wait_ok(&self) -> String {
        let t = self.wait();
        assert_eq!(t["ok"], json!(true), "task failed: {t}");
        t["text"].as_str().unwrap_or_default().to_string()
    }

    fn state(&self) -> Value {
        self.ok("state", json!({}))
    }

    fn job(&self, name: &str) -> Value {
        self.state()["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["name"] == json!(name))
            .cloned()
            .unwrap_or_else(|| panic!("no job {name}"))
    }

    /// Save a job through the editor, the way the Jobs tab does.
    fn add_job(&self, name: &str, kind: &str, src: &Path, dest: &Path, extra: Value) {
        self.ok("editor_open", json!({}));
        let mut fields = json!({
            "name": name, "kind": kind,
            "sources": [src.to_string_lossy()],
            "destination": dest.to_string_lossy(),
            "schedule": "manual",
        });
        if kind == "versioned" {
            fields["vss"] = json!("off");
        }
        for (k, v) in extra.as_object().unwrap() {
            fields[k] = v.clone();
        }
        self.ok("editor_set", fields);
        self.ok("editor_save", json!({}));
        assert_eq!(self.job(name)["kind"], json!(kind));
    }

    /// The saved job file, as it is on disk.
    fn config_on_disk(&self) -> Value {
        match fs::read_to_string(self.path("cfg/config.json")) {
            Ok(text) => serde_json::from_str(&text).unwrap(),
            Err(_) => Value::Null,
        }
    }
}

impl Drop for Win {
    fn drop(&mut self) {
        if let Ok(Some(st)) = self.child.try_wait() {
            eprintln!("the window had already exited: {st}");
            return;
        }
        let _ = self.call("quit", json!({}));
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn every_command_in_help_is_handled_and_bad_requests_are_refused() {
    let w = Win::open("help");
    let help = w.ok("help", json!({}));
    let cmds: Vec<String> = help
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap().split_whitespace().next().unwrap().to_string())
        .collect();
    for must in [
        "state", "tab", "run_job", "editor_open", "restore_start", "verify", "map_scan",
        "map_tab", "menu", "menu_items", "clean_delete", "quit",
    ] {
        assert!(cmds.iter().any(|c| c == must), "help is missing {must}");
    }
    // Every listed command reaches a handler. With no arguments they may
    // refuse, but never as "unknown command". Ones with side effects
    // outside the temp folder, or that end the window, are left out.
    for c in &cmds {
        if matches!(c.as_str(), "quit" | "wait" | "screenshot" | "clean_scan" | "agent") {
            continue;
        }
        if let Err(e) = w.call(c, json!({})) {
            assert!(!e.contains("unknown command"), "{c}: {e}");
        }
        // Anything it started must finish before the next one.
        w.ok("wait", json!({ "timeout_ms": 60_000 }));
    }

    assert!(w.err("no_such_command", json!({})).contains("unknown command"));
    assert!(w.err("", json!({})).contains("required"));

    // Wrong token, missing token and bad JSON are all refused.
    let r = w.send(json!({ "cmd": "state", "token": "nope" }));
    assert_eq!(r["ok"], json!(false));
    assert!(r["error"].as_str().unwrap().contains("token"));
    let r = w.send(json!({ "cmd": "state" }));
    assert_eq!(r["ok"], json!(false));
    let mut s = TcpStream::connect(("127.0.0.1", w.port)).unwrap();
    writeln!(s, "{{not json").unwrap();
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).unwrap();
    assert!(line.contains("bad JSON"), "{line}");

    // Deleting junk always needs an explicit confirm.
    assert!(w.err("clean_delete", json!({})).contains("confirm"));
    assert!(w.err("clean_delete", json!({ "confirm": false })).contains("confirm"));
}

#[test]
fn versioned_job_backs_up_restores_byte_for_byte_and_checks_out() {
    let w = Win::open("versioned");
    let src = w.path("src");
    let repo = w.path("repo");
    make_source(&src);
    let v1 = tree(&src);
    // Default rules: the second run today must not replace the first.
    w.add_job("Docs", "versioned", &src, &repo, json!({}));
    assert_eq!(w.config_on_disk()["jobs"][0]["name"], json!("Docs"));

    w.ok("run_job", json!({ "name": "Docs" }));
    let text = w.wait_ok();
    assert!(text.contains("OK 'Docs'"), "{text}");
    assert_eq!(w.job("Docs")["last"]["ok"], json!(true));

    // Change things and back up again: modified, added, deleted.
    write(&src.join("a.txt"), b"hello, changed");
    write(&src.join("new/added.txt"), b"brand new");
    fs::remove_file(src.join("sub/with space.txt")).unwrap();
    let v2 = tree(&src);
    assert_ne!(v1, v2);
    w.ok("run_job", json!({ "name": "Docs" }));
    w.wait_ok();

    w.ok("restore_open", json!({ "repo": repo.to_string_lossy() }));
    w.wait();
    let st = w.state();
    let snaps = st["restore"]["snapshots"].as_array().unwrap().clone();
    assert_eq!(snaps.len(), 2, "{snaps:?}");

    // Each snapshot restores to exactly one of the two states.
    let mut seen = Vec::new();
    for i in 0..2 {
        w.ok("restore_select", json!({ "index": i }));
        w.ok("restore_pick", json!({ "path": "" }));
        let out = w.path(&format!("out{i}"));
        w.ok("restore_target", json!({ "path": out.to_string_lossy() }));
        w.ok("restore_start", json!({}));
        w.wait_ok();
        let got = tree(&out);
        if got == v1 {
            seen.push(1);
        } else if got == v2 {
            seen.push(2);
        } else {
            panic!("snapshot {i} restored to neither state: {:?}", got.keys());
        }
    }
    seen.sort();
    assert_eq!(seen, vec![1, 2]);

    // Browsing and restoring one item only.
    let newest = (0..2)
        .find(|&i| snaps[i]["files"].as_u64() == Some(v2.len() as u64))
        .expect("a snapshot with the v2 file count");
    w.ok("restore_select", json!({ "index": newest }));
    w.ok("restore_cd", json!({ "path": "sub" }));
    let listing = w.state()["restore"]["listing"].clone();
    let names: Vec<&str> = listing
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"sub/big.dat"), "{names:?}");
    assert!(!names.iter().any(|n| n.ends_with("with space.txt")), "deleted file still listed");
    w.ok("restore_pick", json!({ "path": "sub/big.dat" }));
    let one = w.path("one");
    w.ok("restore_target", json!({ "path": one.to_string_lossy() }));
    w.ok("restore_start", json!({}));
    w.wait_ok();
    let got = tree(&one);
    assert_eq!(got.len(), 1, "{:?}", got.keys());
    assert_eq!(got.values().next().unwrap(), &v2["sub/big.dat"]);

    // Restoring into a folder that isn't empty is refused, and leaves it alone.
    w.ok("restore_pick", json!({ "path": "" }));
    w.ok("restore_target", json!({ "path": one.to_string_lossy() }));
    let before = tree(&one);
    if w.call("restore_start", json!({})).is_ok() {
        let t = w.wait();
        assert_eq!(t["ok"], json!(false), "restore into a full folder should fail: {t}");
    }
    assert_eq!(tree(&one), before);

    // Health checks.
    w.ok("test_restore", json!({}));
    w.wait_ok();
    w.ok("verify", json!({ "full": false }));
    w.wait_ok();
    w.ok("verify", json!({ "full": true }));
    w.wait_ok();
    w.ok("log_show", json!({ "repo": repo.to_string_lossy() }));
    w.wait();
    assert!(w.state()["log_chars"].as_u64().unwrap() > 0);

    // A screenshot of the restore tab is a real PNG.
    let png = w.path("shot.png");
    w.ok("screenshot", json!({ "path": png.to_string_lossy() }));
    let bytes = fs::read(&png).unwrap();
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
}

/// Save a screenshot; with `BTU_SHOTS` set, a copy goes to that folder too.
fn shot(w: &Win, name: &str) {
    let png = w.path(name);
    w.ok("screenshot", json!({ "path": png.to_string_lossy() }));
    assert_eq!(&fs::read(&png).unwrap()[..8], b"\x89PNG\r\n\x1a\n");
    if let Some(d) = std::env::var_os("BTU_SHOTS") {
        fs::copy(&png, Path::new(&d).join(name)).unwrap();
    }
}

#[test]
fn job_toast_is_one_short_line_and_view_log_opens_the_run() {
    let w = Win::open("toastlog");
    let src = w.path("src");
    make_source(&src);
    w.add_job("Docs", "versioned", &src, &w.path("repo"), json!({}));
    w.ok("run_job", json!({ "name": "Docs" }));
    let t = w.wait();
    // The full result stays there for scripts; the window shows a headline.
    assert!(t["text"].as_str().unwrap().contains("OK 'Docs'"), "{t}");
    assert_eq!(t["headline"], json!("'Docs' finished"));
    shot(&w, "toast.png");

    w.ok("toast_view_log", json!({}));
    let st = w.state();
    assert_eq!(st["tab"], json!("log"));
    assert_eq!(st["log_repo_view"], json!(false));
    let started = w.job("Docs")["last"]["started"].clone();
    assert_eq!(st["log_focus"], json!([{ "job": "Docs", "started": started }]));
    assert!(st["toast"].is_null());
    shot(&w, "log.png");
    // Used up: a second click has nothing to open.
    assert!(w.err("toast_view_log", json!({})).contains("no View log"));
}

#[test]
fn verify_finds_a_damaged_repository() {
    let w = Win::open("damaged");
    let src = w.path("src");
    let repo = w.path("repo");
    make_source(&src);
    w.add_job("Docs", "versioned", &src, &repo, json!({}));
    w.ok("run_job", json!({ "name": "Docs" }));
    w.wait_ok();

    // Flip a byte in every stored chunk: a full check must go red.
    let mut damaged = 0;
    let mut stack = vec![repo.join("chunks"), repo.join("packs")];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            let name = p.file_name().unwrap().to_string_lossy().to_lowercase();
            if p.is_dir() {
                stack.push(p);
            } else if !name.ends_with(".tmp") && !name.ends_with(".idx") {
                let mut b = fs::read(&p).unwrap();
                if b.len() > 16 {
                    let mid = b.len() / 2;
                    b[mid] ^= 0xff;
                    fs::write(&p, b).unwrap();
                    damaged += 1;
                }
            }
        }
    }
    assert!(damaged > 0, "found no data files to damage under {}", repo.display());
    w.ok("restore_open", json!({ "repo": repo.to_string_lossy() }));
    w.wait();
    w.ok("verify", json!({ "full": true }));
    let t = w.wait();
    assert_eq!(t["ok"], json!(false), "a full check passed a damaged repository: {t}");
}

#[test]
fn mirror_job_copies_exactly_and_keeps_deleted_files_aside() {
    let w = Win::open("mirror");
    let src = w.path("src");
    let dest = w.path("dest");
    make_source(&src);
    w.add_job("Copy", "mirror", &src, &dest, json!({}));
    w.ok("run_job", json!({ "name": "Copy" }));
    w.wait_ok();
    let copied: BTreeMap<_, _> = tree(&dest)
        .into_iter()
        .filter(|(k, _)| !k.starts_with(".btu"))
        .collect();
    assert_eq!(copied, tree(&src));

    // A file deleted at the source goes to .btu-deleted, not away for good.
    fs::remove_file(src.join("a.txt")).unwrap();
    w.ok("run_job", json!({ "name": "Copy" }));
    w.wait_ok();
    assert!(!dest.join("a.txt").exists());
    let kept = tree(&dest.join(".btu-deleted"));
    assert!(
        kept.iter().any(|(k, v)| k.ends_with("a.txt") && v == b"hello"),
        "deleted file not kept: {:?}",
        kept.keys()
    );
}

/// The commander row for `name` in the open folder.
fn cmd_row(w: &Win, name: &str) -> Value {
    let rows = w.ok("commander_rows", json!({}));
    rows["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == json!(name))
        .cloned()
        .unwrap_or_else(|| panic!("no row {name} in {rows}"))
}

#[test]
fn backup_commander_shows_every_job_together_and_acts_on_the_selection() {
    let w = Win::open("commander");
    let docs = w.path("data").join("docs");
    let photos = w.path("data").join("photos");
    let other = w.path("data").join("other");
    make_source(&docs);
    write(&photos.join("p.jpg"), b"photo");
    write(&other.join("o.txt"), b"other");
    let s = |p: &Path| p.to_string_lossy().to_string();
    w.add_job("Docs", "folders", &docs, &w.path("dest").join("docs"), json!({}));
    w.add_job("Photos", "mirror", &photos, &w.path("dest").join("photos"), json!({}));

    // Every folder under data, with the jobs that cover it.
    w.ok("commander_open", json!({ "path": s(&w.path("data")) }));
    assert_eq!(w.state()["tab"], json!("commander"));
    let d = cmd_row(&w, "docs");
    assert_eq!(d["status"], json!("Backed"));
    assert_eq!(d["jobs"], json!(["Docs"]));
    assert!(d["word"].as_str().unwrap().contains("never ran"), "{d}");
    assert_eq!(cmd_row(&w, "other")["status"], json!("None"));
    // The parent holds two jobs' folders: partly backed up, by both.
    w.ok("commander_open", json!({ "path": s(&w.path("")) }));
    let data = cmd_row(&w, "data");
    assert_eq!(data["status"], json!("Partly"));
    assert_eq!(data["hits"].as_array().unwrap().len(), 2);

    // Nothing covers 'other' yet, so it can't be backed up now.
    let e = w.err("commander_act", json!({ "action": "backup", "paths": [s(&other)] }));
    assert!(e.contains("No job"), "{e}");

    // Back up two folders at once: both jobs run.
    let m = w.ok("commander_act", json!({ "action": "backup", "paths": [s(&docs), s(&photos)] }));
    assert!(m.as_str().unwrap().contains("Docs") && m.as_str().unwrap().contains("Photos"), "{m}");
    w.wait_ok();
    w.ok("commander_open", json!({ "path": s(&docs) }));
    let a = cmd_row(&w, "a.txt");
    assert_eq!((a["status"].clone(), a["word"].clone()), (json!("Backed"), json!("Backed up")), "{a}");
    assert!(a["last"].as_u64().is_some());
    // Mirrored files are found in the destination.
    w.ok("commander_open", json!({ "path": s(&photos) }));
    assert_eq!(cmd_row(&w, "p.jpg")["word"], json!("Backed up"));

    // Exclude a folder from Docs: saved at once, and shown as excluded.
    w.ok("commander_act", json!({ "action": "exclude", "job": "Docs", "paths": [s(&docs.join("sub"))] }));
    let saved = w.config_on_disk()["jobs"][0]["skip"].clone();
    assert!(saved.as_array().unwrap().iter().any(|p| p == &json!(s(&docs.join("sub")))), "{saved}");
    w.ok("commander_open", json!({ "path": s(&docs) }));
    let sub = cmd_row(&w, "sub");
    assert_eq!(sub["status"], json!("Excluded"));
    assert_eq!(sub["hits"][0]["cover"], json!("Unticked"));
    assert_eq!(cmd_row(&w, "a.txt")["status"], json!("Backed"));
    w.ok("commander_act", json!({ "action": "include", "job": "Docs", "paths": [s(&docs.join("sub"))] }));
    assert_eq!(cmd_row(&w, "sub")["status"], json!("Backed"));
    // Excluding everything a job has is refused.
    assert!(w.err("commander_act", json!({ "action": "exclude", "job": "Docs", "paths": [s(&docs)] })).contains("everything"));

    // Add 'other' to Docs: covered, but not in a run yet.
    w.ok("commander_act", json!({ "action": "add_to", "job": "Docs", "paths": [s(&other)] }));
    assert_eq!(w.job("Docs")["sources"].as_array().unwrap().len(), 2);
    w.ok("commander_open", json!({ "path": s(&w.path("data")) }));
    let o = cmd_row(&w, "other");
    assert_eq!(o["status"], json!("Backed"));
    assert!(o["word"].as_str().unwrap().contains("added after"), "{o}");
    // A mirror backs up one folder only.
    assert!(w.err("commander_act", json!({ "action": "add_to", "job": "Photos", "paths": [s(&other)] })).contains("one folder"));

    // A new job from a selection opens the editor with it ticked.
    let m = w.ok("commander_act", json!({ "action": "new_job", "paths": [s(&other)] }));
    assert!(m.as_str().unwrap().contains("new job"), "{m}");
    let st = w.state();
    assert_eq!(st["tab"], json!("jobs"));
    assert_eq!(st["editor"]["name"], json!("other"));
    assert_eq!(st["editor"]["sources"], json!([s(&other)]));
}

#[test]
fn a_job_whose_backups_are_gone_from_the_destination_is_not_green() {
    let w = Win::open("gone");
    let docs = w.path("data").join("docs");
    make_source(&docs);
    let dest = w.path("dest").join("docs");
    w.add_job("Docs", "folders", &docs, &dest, json!({}));
    w.ok("menu", json!({ "job": "Docs", "action": "run" }));
    w.wait_ok();
    // Looked at a second after the run (looks in the run's second don't count).
    std::thread::sleep(Duration::from_millis(1100));
    w.ok("dest_select", json!({ "job": "Docs" }));
    w.ok("dest_act", json!({ "act": "read" }));
    let deadline = Instant::now() + Duration::from_secs(20);
    let healthy = |w: &Win| w.job("Docs")["health"].as_str().unwrap().starts_with("Last good run");
    while !healthy(&w) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(healthy(&w), "{}", w.job("Docs"));

    // The backups are moved away: the destination answers but holds none.
    fs::remove_dir_all(&dest).unwrap();
    w.ok("dest_act", json!({ "act": "read" }));
    let gone = |w: &Win| w.job("Docs")["health"] == json!("No backups found at the destination");
    while !gone(&w) && Instant::now() < deadline + Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(gone(&w), "{}", w.job("Docs"));
}

#[test]
fn backup_commander_keyboard_and_folders_changed_since_backup() {
    let w = Win::open("cmdkeys");
    let photos = w.path("data").join("photos");
    write(&photos.join("deep").join("p.jpg"), b"photo");
    write(&w.path("data").join("z.txt"), b"z");
    let s = |p: &Path| p.to_string_lossy().to_string();
    w.add_job("Photos", "mirror", &photos, &w.path("dest").join("photos"), json!({}));
    w.ok("menu", json!({ "job": "Photos", "action": "run" }));
    w.wait_ok();

    // The keyboard: down moves the cursor, Enter opens, Backspace comes
    // back up with the folder we left selected.
    w.ok("commander_open", json!({ "path": s(&w.path("data")) }));
    let k = w.ok("commander_key", json!({ "key": "down" }));
    assert_eq!(k["cursor"], json!(s(&photos)), "{k}");
    let k = w.ok("commander_key", json!({ "key": "down", "shift": true }));
    assert_eq!(k["selected"].as_array().unwrap().len(), 2, "{k}");
    w.ok("commander_key", json!({ "key": "home" }));
    let k = w.ok("commander_key", json!({ "key": "enter" }));
    assert_eq!(k["folder"], json!(s(&photos)), "{k}");
    let k = w.ok("commander_key", json!({ "key": "backspace" }));
    assert_eq!(k["folder"], json!(s(&w.path("data"))), "{k}");
    assert_eq!(k["selected"], json!([s(&photos)]), "{k}");
    let k = w.ok("commander_key", json!({ "key": "back" }));
    assert_eq!(k["folder"], json!(s(&photos)), "{k}");
    assert!(w.err("commander_key", json!({ "key": "f13" })).contains("no commander key"));

    // A folder is fine until a file deep inside it is written after the run.
    w.ok("commander_open", json!({ "path": s(&w.path("data")) }));
    let p = cmd_row(&w, "photos");
    assert_eq!(p["word"], json!("Backed up"), "{p}");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    write(&photos.join("deep").join("new.jpg"), b"new");
    // Folders are looked through again every half minute, or on F5.
    w.ok("commander_key", json!({ "key": "f5" }));
    let mut row = Value::Null;
    for _ in 0..50 {
        row = cmd_row(&w, "photos");
        if row["changed"].is_string() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(row["word"], json!("Changed since last backup"), "{row}");
    assert!(row["changed"].as_str().unwrap().ends_with("new.jpg"), "{row}");
    assert_eq!(row["attention"], json!(true));
}

/// Wait until no folder-size scan is running or waiting.
fn sizes_settle(w: &Win) -> Value {
    for _ in 0..300 {
        let st = w.ok("sizes", json!({ "action": "status" }));
        if st["running"].is_null() && st["queued"].as_array().unwrap().is_empty() {
            return st;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("folder sizes never finished scanning");
}

#[test]
fn folder_sizes_scan_on_request_and_show_in_the_commander() {
    let w = Win::open("sizes");
    let data = w.path("data");
    let big = data.join("big");
    write(&big.join("deep").join("a.bin"), &vec![1u8; 5000]);
    write(&data.join("small").join("b.txt"), b"0123456789");
    let s = |p: &Path| p.to_string_lossy().to_string();
    let get = |p: &Path| w.ok("sizes", json!({ "action": "get", "path": s(p) }));

    // Nothing is scanned until asked.
    w.ok("commander_open", json!({ "path": s(&data) }));
    assert!(get(&data).is_null());
    assert!(cmd_row(&w, "big")["bytes"].is_null());
    assert!(w.err("sizes", json!({ "action": "rescan_all" })).contains("nothing"));
    assert!(w.err("sizes", json!({ "action": "scan", "path": s(&data.join("nope")) })).contains("not a folder"));

    // Scan the folder: every folder in it gets its total.
    w.ok("sizes", json!({ "action": "scan", "path": s(&data) }));
    let st = sizes_settle(&w);
    assert_eq!(st["roots"], json!([s(&data)]), "{st}");
    assert!(st["last"].as_str().unwrap().contains("Scanned"), "{st}");
    let d = get(&data);
    assert_eq!((d["bytes"].as_u64(), d["files"].as_u64(), d["dirs"].as_u64()), (Some(5010), Some(2), Some(3)), "{d}");
    assert_eq!(get(&big.join("deep"))["bytes"], json!(5000));
    assert_eq!(cmd_row(&w, "big")["bytes"], json!(5000));
    assert_eq!(cmd_row(&w, "small")["bytes"], json!(10));

    // Scanning one folder again corrects the folders above it, and only
    // that folder is read again.
    write(&big.join("c.bin"), &vec![2u8; 1000]);
    write(&data.join("small").join("late.txt"), b"not seen yet");
    w.ok("menu", json!({ "path": s(&big), "action": "sizes" }));
    sizes_settle(&w);
    assert_eq!(get(&big)["bytes"], json!(6000));
    assert_eq!(get(&data)["bytes"], json!(6010));
    assert_eq!(get(&data.join("small"))["bytes"], json!(10));

    // Scan everything again picks up the rest; it is kept beside the jobs.
    w.ok("sizes", json!({ "action": "rescan_all" }));
    sizes_settle(&w);
    assert_eq!(get(&data)["bytes"], json!(6022));
    let letter = s(&data).chars().next().unwrap().to_ascii_lowercase();
    let kept = w.path("cfg").join("sizes").join(format!("{letter}.tsv"));
    let text = fs::read_to_string(&kept).unwrap();
    assert!(text.lines().any(|l| l.starts_with("6022\t")), "{text}");

    // Bars can be switched off; forgetting clears it all.
    assert_eq!(w.ok("sizes", json!({ "action": "bars", "on": false })), json!(false));
    assert_eq!(w.ok("sizes", json!({ "action": "status" }))["bars"], json!(false));
    w.ok("sizes", json!({ "action": "forget" }));
    assert!(get(&data).is_null());
    assert!(!kept.exists());
}

#[test]
fn job_list_menu_runs_edits_and_toggles_jobs() {
    let w = Win::open("jobmenu");
    let src = w.path("src");
    let dest = w.path("dest");
    make_source(&src);
    w.add_job("Copy", "mirror", &src, &dest, json!({}));
    w.ok("editor_cancel", json!({}));

    // Toggle from the API and from the menu; both reach the job file.
    assert_eq!(w.ok("job_toggle", json!({ "name": "Copy" }))["enabled"], json!(false));
    assert_eq!(w.config_on_disk()["jobs"][0]["enabled"], json!(false));
    let m = w.ok("menu", json!({ "job": "Copy", "action": "toggle" }));
    assert!(m.as_str().unwrap().contains("enabled"), "{m}");
    assert_eq!(w.job("Copy")["enabled"], json!(true));
    assert_ne!(w.config_on_disk()["jobs"][0]["enabled"], json!(false));

    // Open destination before the first run: nothing there yet.
    assert!(w.err("menu", json!({ "job": "Copy", "action": "open_dest" })).contains("not there"));

    w.ok("menu", json!({ "job": "Copy", "action": "run" }));
    w.wait_ok();
    assert_eq!(tree(&dest).get("a.txt").map(Vec::as_slice), Some(&b"hello"[..]));
    let shown = w.ok("menu", json!({ "job": "Copy", "action": "open_dest" }));
    assert!(shown.as_str().unwrap().starts_with("explorer"), "{shown}");

    w.ok("menu", json!({ "job": "copy", "action": "edit" }));
    let st = w.state();
    assert_eq!(st["tab"], json!("jobs"));
    assert_eq!(st["editor"]["name"], json!("Copy"));

    assert!(w.err("menu", json!({ "job": "Nope", "action": "run" })).contains("no job"));
    assert!(w.err("menu", json!({ "job": "Copy", "action": "delete" })).contains("no job action"));
    assert!(w.err("job_toggle", json!({ "name": "Nope" })).contains("no job"));
    assert!(w.err("run_job", json!({ "name": "Nope" })).contains("no job"));

    // run_all runs every enabled job.
    fs::write(src.join("a.txt"), b"run all").unwrap();
    w.ok("run_all", json!({}));
    w.wait_ok();
    assert_eq!(fs::read(dest.join("a.txt")).unwrap(), b"run all");

    // Delete through the editor.
    w.ok("editor_open", json!({ "name": "Copy" }));
    w.ok("editor_delete", json!({}));
    assert!(w.state()["jobs"].as_array().unwrap().is_empty());
}

#[test]
fn file_menu_leaves_out_of_every_backup_and_back_again() {
    let w = Win::open("pathmenu");
    let src = w.path("src");
    let dest = w.path("dest");
    make_source(&src);
    let sub = src.join("sub");
    let sub_s = sub.to_string_lossy().to_string();
    let file_s = src.join("a.txt").to_string_lossy().to_string();

    // What the menus offer.
    let dir_items = w.ok("menu_items", json!({ "path": sub_s }));
    let file_items = w.ok("menu_items", json!({ "path": file_s }));
    let has = |v: &Value, s: &str| v.as_array().unwrap().iter().any(|x| x == s);
    assert!(has(&dir_items, "Open in Explorer") && has(&dir_items, "Map this folder"));
    assert!(has(&dir_items, "Leave out of every backup"));
    assert!(has(&file_items, "Open") && !has(&file_items, "Map this folder"));

    // Leave the folder out; it is saved to the job file straight away.
    let m = w.ok("menu", json!({ "path": sub_s, "action": "skip" }));
    assert!(m.as_str().unwrap().contains("left out"), "{m}");
    let saved = w.config_on_disk()["skip"]["paths"].clone();
    assert!(saved.as_array().unwrap().iter().any(|p| p == &json!(sub_s)), "{saved}");
    assert!(has(&w.ok("menu_items", json!({ "path": sub_s })), "Back up again (remove from shared exclusions)"));
    let again = w.ok("menu", json!({ "path": sub_s.to_uppercase(), "action": "skip" }));
    assert!(again.as_str().unwrap().contains("already"), "{again}");
    assert_eq!(w.config_on_disk()["skip"]["paths"].as_array().unwrap().len(), 1);

    // A job using the shared list really leaves it out...
    w.add_job("Copy", "mirror", &src, &dest, json!({ "shared_skip": true }));
    w.ok("run_job", json!({ "name": "Copy" }));
    w.wait_ok();
    assert!(dest.join("a.txt").exists());
    assert!(!dest.join("sub").exists(), "a skipped folder was copied");

    // ...and backs it up again once it is taken off.
    w.ok("menu", json!({ "path": sub_s, "action": "unskip" }));
    assert!(w.config_on_disk()["skip"]["paths"].as_array().is_none_or(|a| a.is_empty()));
    assert!(w.err("menu", json!({ "path": sub_s, "action": "unskip" })).contains("not in"));
    w.ok("run_job", json!({ "name": "Copy" }));
    w.wait_ok();
    assert_eq!(fs::read(dest.join("sub/deeper/b.txt")).unwrap(), b"nested file");

    // Open, show and copy.
    let open = w.ok("menu", json!({ "path": sub_s, "action": "open" }));
    assert!(open.as_str().unwrap().contains(&sub_s), "{open}");
    let reveal = w.ok("menu", json!({ "path": file_s, "action": "reveal" }));
    assert!(reveal.as_str().unwrap().contains("/select,"), "{reveal}");
    w.ok("menu", json!({ "path": file_s, "action": "copy" }));
    let gone = w.path("not-here").to_string_lossy().to_string();
    for act in ["open", "reveal", "map"] {
        assert!(w.err("menu", json!({ "path": gone, "action": act })).contains("not there"));
    }
    assert!(w.err("menu", json!({ "path": file_s, "action": "map" })).contains("not a folder"));
    assert!(w.err("menu", json!({ "path": file_s, "action": "format" })).contains("no action"));

    // Map this folder scans it in the PC map.
    w.ok("menu", json!({ "path": sub_s, "action": "map" }));
    w.wait();
    let st = w.state();
    assert_eq!(st["tab"], json!("map"));
    assert_eq!(st["map"]["root_path"], json!(sub_s));
    assert_eq!(st["map"]["scanned"], json!(true));
}

#[test]
fn pc_map_scans_counts_and_zooms() {
    let w = Win::open("map");
    let src = w.path("src");
    make_source(&src);
    let files = tree(&src);
    let bytes: u64 = files.values().map(|v| v.len() as u64).sum();

    assert!(w.err("map_zoom", json!({ "path": "sub" })).contains("scan something first"));
    assert!(w.err("map_scan", json!({ "path": w.path("missing").to_string_lossy() })).contains("not a folder"));
    w.ok("map_scan", json!({ "path": src.to_string_lossy() }));
    w.wait();
    let m = w.state()["map"].clone();
    assert_eq!(m["scanned"], json!(true));
    assert_eq!(m["bytes"].as_u64(), Some(bytes));
    assert_eq!(m["files"].as_u64(), Some(files.len() as u64));
    // Largest first.
    let sizes: Vec<u64> = m["children"].as_array().unwrap().iter().map(|c| c["bytes"].as_u64().unwrap()).collect();
    assert!(sizes.windows(2).all(|p| p[0] >= p[1]), "{sizes:?}");

    w.ok("map_zoom", json!({ "path": "sub/deeper" }));
    let m = w.state()["map"].clone();
    assert_eq!(m["path"].as_array().unwrap().last().unwrap(), "deeper");
    assert_eq!(m["bytes"].as_u64(), Some(b"nested file".len() as u64));
    assert!(w.err("map_zoom", json!({ "path": "sub/nope" })).contains("no folder"));

    w.ok("map_tab", json!({ "tab": "largest" }));
    w.ok("map_tab", json!({ "tab": "all" }));
    assert!(w.err("map_tab", json!({ "tab": "pie" })).contains("no map tab"));
}

#[test]
fn shared_exclusions_and_job_editor_tree() {
    let w = Win::open("shared");
    let src = w.path("src");
    make_source(&src);

    w.ok(
        "shared_set",
        json!({ "types": "iso, tmp", "exclude": "node_modules/", "max_size": "4GiB" }),
    );
    // Saved on the next frame.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let saved = w.config_on_disk()["skip"].clone();
        if saved["types"] == json!(["iso", "tmp"]) {
            assert_eq!(saved["exclude"], json!(["node_modules/"]));
            assert_eq!(saved["max_size"].as_u64(), Some(4 << 30));
            break;
        }
        assert!(Instant::now() < deadline, "shared list not saved: {saved}");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(w.err("shared_set", json!({ "max_size": "lots" })).contains("size"));
    w.ok("shared_set", json!({ "types": "", "exclude": "", "max_size": "none" }));

    // The editor's tree: tick a source, untick a folder inside it.
    w.ok("editor_open", json!({}));
    let r = w.ok("tree_tick", json!({ "path": src.to_string_lossy(), "on": true }));
    assert_eq!(r["sources"].as_array().unwrap().len(), 1);
    let r = w.ok("tree_tick", json!({ "path": src.join("sub").to_string_lossy(), "on": false }));
    assert_eq!(r["skip"].as_array().unwrap().len(), 1, "{r}");
    w.ok("tree_open", json!({ "path": src.to_string_lossy(), "files": true }));
    w.ok("drop_files", json!({ "paths": [src.join("a.txt").to_string_lossy()] }));
    w.ok("type_scan", json!({}));
    w.wait();
    assert!(w.state()["editor"]["found_types"].as_u64().unwrap_or(0) > 0);

    // A bad job is refused and nothing is saved.
    w.ok("editor_set", json!({ "name": "" }));
    assert!(w.call("editor_save", json!({})).is_err());
    assert!(w.state()["jobs"].as_array().unwrap().is_empty());
    assert!(w.err("editor_set", json!({ "kind": "teleport" })).contains("kind"));
    assert!(w.err("editor_set", json!({ "section": "nowhere" })).contains("section"));
    // The Jobs tab always shows an editor, so leave it first.
    w.ok("tab", json!({ "tab": "dashboard" }));
    w.ok("editor_cancel", json!({}));
    assert!(w.err("editor_set", json!({ "name": "x" })).contains("no job editor"));
    assert!(w.err("tree_tick", json!({ "path": "C:\\", "on": true })).contains("no job editor"));
}

#[test]
fn job_editor_verify_options() {
    let w = Win::open("verifyopts");
    let src = w.path("src");
    make_source(&src);
    let saved = |name: &str| {
        w.config_on_disk()["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["name"] == json!(name))
            .cloned()
            .unwrap()
    };

    // New jobs check after every run and re-read everything monthly.
    w.ok("editor_open", json!({}));
    let e = w.state()["editor"].clone();
    assert_eq!((e["verify"].clone(), e["full_verify_days"].clone()), (json!(true), json!(30)));
    w.ok("tab", json!({ "tab": "dashboard" }));
    w.ok("editor_cancel", json!({}));

    w.add_job("Default", "versioned", &src, &w.path("r1"), json!({}));
    let j = saved("Default");
    assert_eq!((j["verify"].clone(), j["full_verify_days"].clone()), (json!(true), json!(30)));

    w.add_job(
        "Weekly",
        "versioned",
        &src,
        &w.path("r2"),
        json!({ "verify": false, "full_verify_days": 7 }),
    );
    let j = saved("Weekly");
    assert!(j.get("verify").is_none(), "off is left out: {j}");
    assert_eq!(j["full_verify_days"], json!(7));

    // Verify is for repositories: a mirror never saves it.
    w.add_job(
        "Copy",
        "mirror",
        &src,
        &w.path("copy"),
        json!({ "verify": true, "full_verify_days": 7 }),
    );
    let j = saved("Copy");
    assert!(j.get("verify").is_none() && j.get("full_verify_days").is_none(), "{j}");

    w.ok("editor_open", json!({ "name": "Weekly" }));
    assert!(w.err("editor_set", json!({ "full_verify_days": "often" })).contains("not a number"));
}

#[test]
fn tabs_tools_and_the_agent() {
    let w = Win::open("tabs");
    for t in ["dashboard", "jobs", "skip", "schedule", "restore", "map", "clean", "log", "settings"] {
        w.ok("tab", json!({ "tab": t }));
        assert_eq!(w.state()["tab"], json!(t));
    }
    assert!(w.err("tab", json!({ "tab": "nowhere" })).contains("unknown tab"));

    w.ok("picker_open", json!({ "path": w.dir.0.to_string_lossy() }));
    assert_eq!(w.state()["picker_open"], json!(true));
    w.ok("picker_close", json!({}));
    assert_eq!(w.state()["picker_open"], json!(false));

    w.ok("bench_frames", json!({ "n": 5 }));
    w.ok("reload", json!({}));
    assert_eq!(w.ok("cancel", json!({})), json!("nothing running"));
    assert!(w.err("clean_select", json!({ "id": "temp", "on": true })).contains("clean_scan"));
    assert!(w.err("restore_select", json!({ "index": 0 })).contains("snapshots"));
    assert!(w.err("verify", json!({})).contains("destination"));

    // The agent runs a due job on its own.
    let src = w.path("src");
    let dest = w.path("dest");
    make_source(&src);
    w.add_job("Auto", "mirror", &src, &dest, json!({ "schedule": "every 30m" }));
    w.ok("editor_cancel", json!({}));
    w.ok("agent", json!({ "on": true }));
    assert_eq!(w.state()["agent"], json!(true));
    let deadline = Instant::now() + Duration::from_secs(120);
    while !dest.join("a.txt").exists() {
        assert!(Instant::now() < deadline, "the agent never ran the due job");
        std::thread::sleep(Duration::from_millis(250));
    }
    w.ok("agent", json!({ "on": false }));
    assert_eq!(w.state()["agent"], json!(false));
}

/// Wait until the editor's live size count has finished; returns it.
fn counted(w: &Win) -> Value {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let size = w.state()["editor"]["size"].clone();
        if size["done"] == json!(true) {
            return size;
        }
        assert!(Instant::now() < deadline, "size count never finished: {size}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn new_jobs_start_on_type_of_backup_with_plain_folders() {
    let w = Win::open("typetab");
    w.ok("editor_open", json!({}));
    let e = w.state()["editor"].clone();
    assert_eq!(e["section"], json!("type"));
    assert_eq!(e["kind"], json!("folders"));
    assert_eq!(e["kind_words"], json!("Versions in plain folders"));
    for (k, words) in [
        ("versioned", "Versions, compressed"),
        ("folders", "Versions in plain folders"),
        ("mirror", "Mirror"),
        ("update", "Copy new and changed"),
        ("sync", "Two-way sync"),
    ] {
        w.ok("editor_set", json!({ "kind": k }));
        assert_eq!(w.state()["editor"]["kind_words"], json!(words));
    }
    assert!(w.err("editor_set", json!({ "kind": "exact" })).contains("kind"));
    assert!(w.err("editor_set", json!({ "conflict": "maybe" })).contains("keepboth"));
    for s in ["type", "destination", "files", "exclusions", "schedule", "options"] {
        w.ok("editor_set", json!({ "section": s }));
    }
    w.ok("editor_cancel", json!({}));
}

#[test]
fn type_options_are_saved_only_where_they_mean_something() {
    let w = Win::open("typeopts");
    let src = w.path("src");
    make_source(&src);
    let saved = |name: &str| {
        w.config_on_disk()["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["name"] == json!(name))
            .cloned()
            .unwrap()
    };
    // Plain folders keep versions like the compressed kind.
    w.add_job(
        "Folders",
        "folders",
        &src,
        &w.path("f"),
        json!({ "keep_last": 3, "keep_daily": 7, "check_copies": true, "conflict": "newer" }),
    );
    let j = saved("Folders");
    assert_eq!(j["retention"]["last"], json!(3));
    assert_eq!(j["retention"]["daily"], json!(7));
    assert_eq!(j["check_copies"], json!(true));
    assert!(j.get("conflict").is_none(), "conflict is sync only: {j}");
    assert!(j.get("undo_days").is_none(), "{j}");

    // Sync: conflict and how long the undo folder keeps files.
    w.add_job(
        "Both",
        "sync",
        &src,
        &w.path("s"),
        json!({ "conflict": "newer", "undo_days": 14, "keep_last": 3 }),
    );
    let j = saved("Both");
    assert_eq!(j["conflict"], json!("newer"));
    assert_eq!(j["undo_days"], json!(14));
    assert!(j.get("retention").is_none(), "{j}");

    // No undo folder: no days for it.
    w.add_job(
        "Plain",
        "update",
        &src,
        &w.path("u"),
        json!({ "keep_deleted": false, "undo_days": 14 }),
    );
    assert!(saved("Plain").get("undo_days").is_none());

    // Reopened, the editor shows what was saved and nothing is "changed".
    w.ok("editor_open", json!({ "name": "Both" }));
    let e = w.state()["editor"].clone();
    assert_eq!((e["conflict"].clone(), e["undo_days"].clone()), (json!("newer"), json!(14)));
    assert_eq!(e["dirty"], json!(false));
}

#[test]
fn folders_job_writes_dated_folders_readable_without_the_app() {
    let w = Win::open("folders");
    let src = w.path("src");
    let dest = w.path("dest");
    make_source(&src);
    w.add_job("Plain", "folders", &src, &dest, json!({}));
    w.ok("run_job", json!({ "name": "Plain" }));
    w.wait_ok();
    let versions: Vec<PathBuf> = fs::read_dir(&dest)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    assert_eq!(versions.len(), 1, "{versions:?}");
    // The source is under its drive letter, byte for byte.
    let rel = src.to_string_lossy().replacen(":\\", "\\", 1);
    assert_eq!(tree(&versions[0].join(rel)), tree(&src));
    assert!(dest.join("README.txt").exists());

    std::thread::sleep(Duration::from_millis(1100));
    write(&src.join("a.txt"), b"changed");
    w.ok("run_job", json!({ "name": "Plain" }));
    let toast = w.wait_ok();
    assert!(toast.contains("hard-linked"), "{toast}");
    let n = fs::read_dir(&dest).unwrap().flatten().filter(|e| e.path().is_dir()).count();
    assert_eq!(n, 2);
    // The Restore tab lists them without trouble.
    w.ok("tab", json!({ "tab": "restore" }));
    w.ok("state", json!({}));
}

#[test]
fn update_job_never_deletes_in_the_destination() {
    let w = Win::open("update");
    let src = w.path("src");
    let dest = w.path("dest");
    make_source(&src);
    w.add_job("Add", "update", &src, &dest, json!({}));
    w.ok("run_job", json!({ "name": "Add" }));
    w.wait_ok();
    fs::remove_file(src.join("a.txt")).unwrap();
    write(&src.join("new.txt"), b"new");
    w.ok("run_job", json!({ "name": "Add" }));
    w.wait_ok();
    assert_eq!(fs::read(dest.join("a.txt")).unwrap(), b"hello");
    assert_eq!(fs::read(dest.join("new.txt")).unwrap(), b"new");
}

#[test]
fn files_pane_names_files_with_properties_and_the_size_updates() {
    let w = Win::open("pane");
    let src = w.path("src");
    make_source(&src);
    w.ok("editor_open", json!({}));
    w.ok(
        "editor_set",
        json!({ "sources": [src.to_string_lossy()], "section": "files", "folder": src.to_string_lossy() }),
    );
    let all = counted(&w);
    let total: u64 = tree(&src).values().map(|v| v.len() as u64).sum();
    assert_eq!(all["bytes"], json!(total));
    assert_eq!(all["files"], json!(tree(&src).len()));

    let rows = w.ok("files_pane", json!({}));
    let rows = rows.as_array().unwrap();
    let names: Vec<&str> = rows.iter().map(|r| r["name"].as_str().unwrap()).collect();
    // Folders first, then files, by name.
    assert_eq!(names, ["caf\u{e9} \u{65e5}\u{672c}", "sub", "a.txt", "empty.bin"], "{names:?}");
    let a = rows.iter().find(|r| r["name"] == json!("a.txt")).unwrap();
    assert_eq!((a["size"].clone(), a["type"].clone()), (json!(5), json!("TXT file")));
    assert_eq!(a["status"], json!("Backed up"));
    assert!(a["modified"].as_u64().unwrap() > 1_600_000_000);

    // A file type left out: the pane says so and the total drops at once.
    w.ok("editor_set", json!({ "skip_types": ["txt"] }));
    let rows = w.ok("files_pane", json!({}));
    let a = rows.as_array().unwrap().iter().find(|r| r["name"] == json!("a.txt")).unwrap().clone();
    assert_eq!(a["status"], json!("Left out by a rule"));
    let less = counted(&w);
    assert!(less["bytes"].as_u64().unwrap() < total);
    assert!(less["left_files"].as_u64().unwrap() >= 1);

    // Unticked: excluded, and "only backed up" hides it.
    w.ok("editor_set", json!({ "skip_types": [] }));
    w.ok("tree_tick", json!({ "path": src.join("empty.bin").to_string_lossy(), "on": false }));
    let rows = w.ok("files_pane", json!({}));
    let e = rows.as_array().unwrap().iter().find(|r| r["name"] == json!("empty.bin")).unwrap().clone();
    assert_eq!(e["status"], json!("Excluded"));
    w.ok("editor_set", json!({ "only_backed_up": true }));
    let rows = w.ok("files_pane", json!({}));
    assert!(!rows.as_array().unwrap().iter().any(|r| r["name"] == json!("empty.bin")));
    w.ok("editor_set", json!({ "only_backed_up": false, "filter": "EMP" }));
    let rows = w.ok("files_pane", json!({}));
    assert_eq!(rows.as_array().unwrap().len(), 1);
    // Clicking a file shows its properties.
    w.ok("editor_set", json!({ "filter": "", "picked": src.join("a.txt").to_string_lossy() }));
    assert!(w.state()["editor"]["picked"].as_str().unwrap().ends_with("a.txt"));
    w.ok("screenshot", json!({ "path": w.path("pane.png").to_string_lossy() }));
}

#[test]
fn settings_always_admin_and_the_service_state() {
    let w = Win::open("settings");
    w.ok("tab", json!({ "tab": "settings" }));
    let s = w.state();
    assert!(s["elevated"].is_boolean());
    assert_eq!(s["always_admin"], json!(false));
    assert!(!s["service"].is_null(), "{s}");
    w.ok("settings_set", json!({ "always_admin": true }));
    let on_disk: Value =
        serde_json::from_str(&fs::read_to_string(w.path("cfg/settings.json")).unwrap()).unwrap();
    assert_eq!(on_disk["always_admin"], json!(true));
    assert_eq!(w.state()["always_admin"], json!(true));
    w.ok("settings_set", json!({ "always_admin": false }));
    assert_eq!(w.state()["always_admin"], json!(false));
    assert!(w.err("settings_set", json!({ "always_admin": "yes" })).contains("true or false"));
    assert!(w.err("service", json!({ "action": "explode" })).contains("unknown"));
}

#[test]
fn partition_job_editor_options_exclusions_and_image_restore() {
    use btu_core::{Compression, Ignore, PartitionInfo, Repo, partition};
    use std::io::Cursor;

    let w = Win::open("partition");

    // Open a new job, switch to Partition kind: sets VSS require, adds Windows defaults, clears watch.
    w.ok("editor_open", json!({}));
    w.ok("editor_set", json!({ "kind": "partition" }));
    let ed = w.state()["editor"].clone();
    assert_eq!(ed["kind"], json!("partition"));
    assert_eq!(ed["kind_words"], json!("Partition"));
    assert_eq!(ed["vss"], json!("require"));
    // New jobs: one file per backup, a full one every 7 so old ones can go.
    assert_eq!(ed["full_every"], json!(7));
    assert_eq!(ed["image_all_sectors"], json!(false));
    assert_eq!(ed["split_files"], json!(true));
    assert_eq!(ed["piece_mb"], json!(0));
    let excludes: Vec<String> = ed["exclude"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_lowercase())
        .collect();
    assert!(excludes.contains(&"pagefile.sys".to_string()), "{excludes:?}");
    assert!(excludes.contains(&"hiberfil.sys".to_string()), "{excludes:?}");

    // Configure partition, destination on another drive, compression, verification, exclusions.
    w.ok(
        "editor_set",
        json!({
            "name": "SystemImage",
            "sources": ["C:\\"],
            "destination": "Z:\\Backups\\C-Image",
            "compression": "fast",
            "full_every": 5,
            "image_all_sectors": true,
            "piece_mb": 2048,
            "verify": true,
            "full_verify_days": 14,
            "test_restore": 15,
            "skip": ["C:\\Games"],
            "skip_types": ["iso", "tmp"],
            "schedule": "weekly sun 03:00",
        }),
    );
    // Validate bad enum values are refused.
    assert!(w.err("editor_set", json!({ "compression": "ultra" })).contains("compression"));
    assert!(!w.err("editor_set", json!({ "full_every": "often" })).is_empty());

    // Save and verify persisted JSON on disk.
    w.ok("editor_save", json!({}));
    let saved = w.config_on_disk()["jobs"][0].clone();
    assert_eq!(saved["name"], json!("SystemImage"));
    assert_eq!(saved["kind"], json!("partition"));
    assert_eq!(saved["sources"], json!(["C:\\"]));
    assert_eq!(saved["compression"], json!("fast"));
    assert_eq!(saved["image_all_sectors"], json!(true));
    assert_eq!(saved["vss"], json!("require"));
    assert_eq!(saved["verify"], json!(true));
    assert_eq!(saved["full_verify_days"], json!(14));
    assert_eq!(saved["full_every"], json!(5));
    assert_eq!(saved["split_files"], json!(true));
    assert_eq!(saved["piece_mb"], json!(2048));
    // Partition backups are checked whole; no sample test restore.
    assert_eq!(saved.get("test_restore"), None);
    assert_eq!(saved["skip"], json!(["C:\\Games"]));
    assert_eq!(saved["skip_types"], json!(["iso", "tmp"]));

    // Visit Type, Partition picker, Exclusions, and Options sections to ensure they render cleanly.
    for sec in ["type", "files", "exclusions", "destination", "schedule", "options"] {
        w.ok("editor_set", json!({ "section": sec }));
        let _ = w.state();
    }

    // Also test opening a raw partition image repo in the Restore tab, verifying, and restoring .img!
    let repo_dir = w.path("img_repo");
    let mut repo = Repo::init(&repo_dir, Compression::Fast).unwrap();
    let mut disk = vec![0u8; 128 * 1024];
    for (i, b) in disk[0..65536].iter_mut().enumerate() {
        *b = ((i * 5 + 1) % 251) as u8;
    }
    let opts = partition::ImageOptions {
        partition: PartitionInfo {
            mount: "X:\\".into(),
            label: "Archive".into(),
            filesystem: "NTFS".into(),
            style: "gpt".into(),
            disk_number: Some(2),
            partition_number: Some(1),
            size: disk.len() as u64,
            sector_size: 512,
            cluster_size: 4096,
            ..Default::default()
        },
        total_bytes: disk.len() as u64,
        block_size: 64 * 1024,
        used_clusters_only: false,
        vss: true,
        taken_ns: Some(1_700_000_000_000_000_000),
        ignore: Ignore::new(),
        excluded_files: 0,
        excluded_paths: Vec::new(),
        errors: Vec::new(),
    };
    let mut cursor = Cursor::new(&disk);
    partition::image_reader(&mut repo, &mut cursor, None, &[], &opts, &mut |_| {}).unwrap();
    drop(repo);

    w.ok("restore_open", json!({ "repo": repo_dir.to_string_lossy() }));
    w.wait();
    let snaps = w.state()["restore"]["snapshots"].clone();
    assert_eq!(snaps.as_array().unwrap().len(), 1);
    assert_eq!(snaps[0]["is_partition"], json!(true));
    assert_eq!(snaps[0]["is_image"], json!(true));
    assert_eq!(snaps[0]["blocks"], json!(1));

    w.ok("test_restore", json!({}));
    let msg = w.wait_ok();
    assert!(msg.contains("verified against BLAKE3"), "{msg}");

    w.ok("verify", json!({ "full": true }));
    w.wait_ok();

    let out_img = w.path("restored_part.img");
    w.ok("restore_target", json!({ "path": out_img.to_string_lossy() }));
    w.ok("restore_start", json!({}));
    let rmsg = w.wait_ok();
    assert!(rmsg.contains("Restored partition image"), "{rmsg}");
    assert_eq!(fs::read(&out_img).unwrap(), disk);
}

#[test]
fn partition_backup_file_browses_and_restores_files() {
    use btu_core::archive::Archive;
    use btu_core::{Compression, Ignore, PartitionInfo, partition};
    use std::io::Cursor;

    let w = Win::open("btu-file");
    let disk = fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../core/tests/data/ntfs-testfs1.img")).unwrap();
    let file = w.path("Backups").join("T drive.btu");
    let mut a = Archive::open_for_backup(&file).unwrap();
    let opts = partition::ImageOptions {
        partition: PartitionInfo {
            mount: "T:\\".into(),
            filesystem: "NTFS".into(),
            size: disk.len() as u64,
            ..Default::default()
        },
        total_bytes: disk.len() as u64,
        block_size: 64 * 1024,
        used_clusters_only: false,
        vss: true,
        taken_ns: None,
        ignore: Ignore::new(),
        excluded_files: 0,
        excluded_paths: Vec::new(),
        errors: Vec::new(),
    };
    for _ in 0..2 {
        a.backup(&mut Cursor::new(&disk), None, &[], &opts, Compression::Fast, false, &mut |_| {})
            .unwrap();
    }
    drop(a);

    w.ok("restore_open", json!({ "repo": file.to_string_lossy() }));
    let av = w.state()["restore"]["archive"].clone();
    let versions = av["versions"].as_array().unwrap();
    assert_eq!(versions.len(), 2);
    // Newest first; the second added nothing new.
    assert_eq!(versions[0]["id"], json!(2));
    assert_eq!(versions[0]["full"], json!(false));
    assert_eq!(versions[1]["full"], json!(true));
    assert_eq!(av["selected"], json!(2));
    let names: Vec<String> = av["listing"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names[0], "many_subdirs", "{names:?}");
    assert!(names.contains(&"1000-bytes-file".to_string()), "{names:?}");

    w.ok("restore_cd", json!({ "path": "many_subdirs" }));
    let av = w.state()["restore"]["archive"].clone();
    assert_eq!(av["cwd"], json!("many_subdirs"));
    assert_eq!(av["listing"].as_array().unwrap().len(), 512);

    // Restore one file from the older backup.
    w.ok("restore_select", json!({ "id": 1 }));
    w.ok("restore_pick", json!({ "path": "1000-bytes-file" }));
    let target = w.path("restored");
    w.ok("restore_target", json!({ "path": target.to_string_lossy() }));
    w.ok("restore_start", json!({}));
    let msg = w.wait_ok();
    assert!(msg.contains("Restored 1 files"), "{msg}");
    assert_eq!(fs::read(target.join("1000-bytes-file")).unwrap(), b"12345".repeat(200));

    // A folder.
    w.ok("restore_pick", json!({ "path": "many_subdirs/12" }));
    w.ok("restore_start", json!({}));
    w.wait_ok();
    assert!(target.join("12").is_dir());

    w.ok("verify", json!({ "full": true }));
    let msg = w.wait_ok();
    assert!(msg.contains("Check OK: 2 backups"), "{msg}");

    // The whole partition, as a raw image file: the same bytes.
    let img = w.path("whole.img");
    w.ok("restore_image", json!({ "file": img.to_string_lossy() }));
    let msg = w.wait_ok();
    assert!(msg.contains("Wrote backup #1"), "{msg}");
    assert!(fs::read(&img).unwrap() == disk, "restored image differs");
}

/// What the pane in front lists, once it has been read (tags' lists are
/// read on a worker thread).
fn items_settle(w: &Win, want: usize) -> Vec<String> {
    let mut last = Vec::new();
    for _ in 0..100 {
        let v = w.ok("tags", json!({ "action": "items" }));
        last = v.as_array().unwrap().iter().map(|p| p.as_str().unwrap().to_string()).collect();
        if last.len() == want {
            return last;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("expected {want} items, the list has {last:?}");
}

/// The search box: with Everything running it finds matches anywhere under
/// the folder, or on every drive; without, it filters the folder.
#[test]
fn search_box_uses_everything_under_the_folder() {
    let w = Win::open("search");
    let data = w.path("data");
    let tag = format!("btusearch{}", std::process::id());
    let top = data.join(format!("{tag}-top.txt"));
    let deep = data.join("a").join("b").join(format!("{tag}-deep.txt"));
    write(&top, b"1");
    write(&deep, b"2");
    let s = |p: &Path| p.to_string_lossy().to_string();
    // Wait (Everything picks new files up within a moment) for the list.
    let settle = |everything: bool, want: &[String]| {
        let mut last = Value::Null;
        for _ in 0..100 {
            last = w.ok("files_items", json!({}));
            let mut items: Vec<String> = last["items"].as_array().unwrap().iter().map(|p| p.as_str().unwrap().to_string()).collect();
            items.sort();
            if last["everything"] == json!(everything) && items == want {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("wanted {want:?} (Everything: {everything}), the list has {last}");
    };
    w.ok("files_open", json!({ "path": s(&data.join("a")) }));
    let on = w.ok("files_search", json!({ "text": tag }))["everything"].as_bool().unwrap();
    if on {
        // Under the folder, however deep; then every drive.
        settle(true, &[s(&deep)]);
        w.ok("files_search", json!({ "text": tag, "everywhere": true }));
        settle(true, &[s(&deep), s(&top)]);
    } else {
        settle(false, &[]);
    }
    // Cleared, the folder is listed again.
    w.ok("files_search", json!({ "text": "" }));
    settle(false, &[s(&data.join("a").join("b"))]);
}

/// A search with hundreds of thousands of results lists them all and the
/// window keeps answering. Needs Everything: `--ignored big_search`.
#[test]
#[ignore]
fn big_search_lists_everything_and_stays_responsive() {
    let w = Win::open("bigsearch");
    w.ok("files_open", json!({ "path": "C:\\Windows" }));
    let t = Instant::now();
    w.ok("files_search", json!({ "text": "*" }));
    let mut n = 0;
    while t.elapsed() < Duration::from_secs(60) {
        n = w.ok("files_items", json!({ "count": true }))["count"].as_u64().unwrap();
        if n > 100_000 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    println!("{n} listed after {:?}", t.elapsed());
    assert!(n > 100_000);
    // Each call waits for a frame: time a few over two refreshes.
    let mut worst = Duration::ZERO;
    let end = Instant::now() + Duration::from_secs(8);
    while Instant::now() < end {
        let c = Instant::now();
        w.ok("files_items", json!({ "count": true }));
        worst = worst.max(c.elapsed());
        std::thread::sleep(Duration::from_millis(50));
    }
    println!("slowest answer {worst:?}");
    assert!(worst < Duration::from_secs(1), "{worst:?}");
}

#[test]
fn files_and_folders_are_tagged_listed_by_tag_and_kept() {
    let w = Win::open("tags");
    let data = w.path("data");
    write(&data.join("one").join("report.txt"), b"1");
    write(&data.join("two").join("report.txt"), b"2");
    write(&data.join("photo.jpg"), b"3");
    let s = |p: &Path| p.to_string_lossy().to_string();
    let (r1, r2, folder, photo) = (s(&data.join("one").join("report.txt")), s(&data.join("two").join("report.txt")), s(&data.join("one")), s(&data.join("photo.jpg")));

    let work = w.ok("tags", json!({ "action": "create", "name": "Work" })).as_u64().unwrap();
    assert!(w.err("tags", json!({ "action": "create", "name": "work" })).contains("already"));
    // Tagging with a new name makes the tag.
    w.ok("tags", json!({ "action": "tag", "name": "Family", "paths": [photo.clone()] }));
    w.ok("tags", json!({ "action": "tag", "id": work, "paths": [r1.clone(), r2.clone(), folder.clone()] }));
    let list = w.ok("tags", json!({ "action": "list" }));
    assert_eq!(list.as_array().unwrap().len(), 2, "{list}");
    assert_eq!(list[0]["name"], json!("Work"));
    assert_eq!(list[0]["count"], json!(3));
    assert_ne!(list[0]["color"], list[1]["color"], "new tags get different colours");

    // The tag's list: files of the same name from two folders, and a folder.
    assert_eq!(w.ok("tags", json!({ "action": "open", "id": work })), json!(format!("tag:{work}")));
    let mut items = items_settle(&w, 3);
    items.sort();
    let mut want = vec![folder.clone(), r1.clone(), r2.clone()];
    want.sort();
    assert_eq!(items, want);
    let tabs = w.ok("files_tabs", json!({}));
    assert!(tabs.to_string().contains(&format!("tag:{work}")), "{tabs}");

    // Untagged: gone from the list; a file deleted outside is left out.
    w.ok("tags", json!({ "action": "untag", "id": work, "paths": [r2.clone()] }));
    items_settle(&w, 2);
    fs::remove_file(&r1).unwrap();
    w.ok("reload", json!({}));
    w.ok("tags", json!({ "action": "color", "id": work, "color": [1, 2, 3] }));
    assert_eq!(items_settle(&w, 1), [folder.clone()]);

    // Renamed and reordered; kept in tags.json beside the jobs.
    w.ok("tags", json!({ "action": "rename", "id": work, "to": "Office" }));
    w.ok("tags", json!({ "action": "move", "from": 1, "to": 0 }));
    let kept: Value = serde_json::from_str(&fs::read_to_string(w.path("cfg").join("tags.json")).unwrap()).unwrap();
    assert_eq!(kept["tags"][0]["name"], json!("Family"));
    assert_eq!(kept["tags"][1]["name"], json!("Office"));
    assert_eq!(kept["tags"][1]["color"], json!([1, 2, 3]));

    // Deleting the tag takes it off everything; the files stay.
    w.ok("tags", json!({ "action": "delete", "id": work }));
    let list = w.ok("tags", json!({ "action": "list" }));
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert!(Path::new(&folder).exists());

    // The sidebar's sections: reordered and hidden, saved in settings.
    let sb = w.ok("sidebar", json!({ "order": ["tags", "drives"], "hidden": ["tools"] }));
    assert_eq!(sb[0]["section"], json!("tags"));
    assert_eq!(sb[1]["section"], json!("drives"));
    assert!(sb.as_array().unwrap().iter().any(|i| i["section"] == json!("tools") && i["shown"] == json!(false)));
    let settings: Value = serde_json::from_str(&fs::read_to_string(w.path("cfg").join("settings.json")).unwrap()).unwrap();
    assert_eq!(settings["sidebar"][0]["section"], json!("tags"));
    assert!(w.err("sidebar", json!({ "order": ["nope"] })).contains("unknown section"));

    // The toolbar's buttons: reordered and hidden, saved, and reset.
    let tb = w.ok("toolbar", json!({ "order": ["cleanup", "home"], "hidden": ["jobs"] }));
    assert_eq!(tb[0]["button"], json!("cleanup"));
    assert_eq!(tb[1]["button"], json!("home"));
    assert!(tb.as_array().unwrap().iter().any(|i| i["button"] == json!("jobs") && i["shown"] == json!(false)));
    let settings: Value = serde_json::from_str(&fs::read_to_string(w.path("cfg").join("settings.json")).unwrap()).unwrap();
    assert_eq!(settings["toolbar"][0]["button"], json!("cleanup"));
    assert!(w.err("toolbar", json!({ "order": ["nope"] })).contains("unknown button"));
    let tb = w.ok("toolbar", json!({ "reset": true, "collapse_all": true }));
    assert_eq!(tb[0]["button"], json!("home"));
    assert_eq!(tb[6]["button"], json!("collapse_all"));
    assert!(tb.as_array().unwrap().iter().all(|i| i["shown"] == json!(true)));
}

#[test]
fn icon_views_show_thumbnails() {
    let w = Win::open_with("thumbs", Some(r#"{"explorer":{"mode":"large_icons"}}"#));
    // A made-up picture: 200 x 100, all one green.
    let pics = w.path("pics");
    fs::create_dir_all(&pics).unwrap();
    let mut enc = png::Encoder::new(fs::File::create(pics.join("green.png")).unwrap(), 200, 100);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    let px: Vec<u8> = (0..200 * 100).flat_map(|_| [0u8, 200, 0]).collect();
    enc.write_header().unwrap().write_image_data(&px).unwrap();
    w.ok("files_open", json!({ "path": pics.to_string_lossy() }));

    // Its thumbnail, not the PNG type icon, shows up: a patch of that green
    // as big as the thumbnail, half as tall as it is wide.
    let shot = w.path("shot.png");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        w.ok("screenshot", json!({ "path": shot.to_string_lossy() }));
        let dec = png::Decoder::new(std::io::BufReader::new(fs::File::open(&shot).unwrap()));
        let mut r = dec.read_info().unwrap();
        let mut buf = vec![0; r.output_buffer_size().unwrap()];
        let info = r.next_frame(&mut buf).unwrap();
        let ch = info.color_type.samples();
        let (width, height) = (info.width as usize, info.height as usize);
        let green = |x: usize, y: usize| {
            let p = &buf[(y * width + x) * ch..][..3];
            p == [0, 200, 0]
        };
        let (mut x0, mut y0, mut x1, mut y1, mut n) = (usize::MAX, usize::MAX, 0, 0, 0);
        for y in 0..height {
            for x in 0..width {
                if green(x, y) {
                    (x0, y0, x1, y1, n) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y), n + 1);
                }
            }
        }
        if n > 0 {
            let (gw, gh) = (x1 - x0 + 1, y1 - y0 + 1);
            if n == gw * gh && gw >= 64 && gw.abs_diff(gh * 2) <= 2 {
                break;
            }
        }
        assert!(Instant::now() < deadline, "no thumbnail drawn ({n} green pixels)");
        std::thread::sleep(Duration::from_millis(250));
    }
}
