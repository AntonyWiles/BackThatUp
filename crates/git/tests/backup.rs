//! A git server folder of bare repos, backed up three times: everything
//! new, nothing changed, and after a push to one repo.

use std::path::{Path, PathBuf};
use std::process::Command;

struct Temp(PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = btu_git::remove_tree(&self.0);
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "-c", "init.defaultBranch=main"])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git runs");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

/// A bare repo `<server>\<name>.git` with one commit of `files`, and a
/// working clone of it next to the server folder.
fn make_repo(root: &Path, name: &str, files: &[(&str, &str)]) -> PathBuf {
    let server = root.join("server");
    std::fs::create_dir_all(&server).unwrap();
    git(&server, &["init", "--bare", "-q", &format!("{name}.git")]);
    let work = root.join(format!("work-{name}"));
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q"]);
    for (f, text) in files {
        let p = work.join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-q", "-m", "first"]);
    git(&work, &["tag", "v1"]);
    let url = server.join(format!("{name}.git"));
    git(&work, &["remote", "add", "origin", &url.to_string_lossy()]);
    git(&work, &["push", "-q", "origin", "main", "--tags"]);
    work
}

#[test]
fn server_backup_copies_only_what_changed() {
    let root = std::env::temp_dir().join(format!("btu-git-test-{}", std::process::id()));
    let _ = btu_git::remove_tree(&root);
    std::fs::create_dir_all(&root).unwrap();
    let _t = Temp(root.clone());
    let app = make_repo(&root, "app", &[("README.md", "hello"), ("src/main.rs", "fn main() {}")]);
    make_repo(&root, "notes", &[("a.txt", "a")]);
    let server = root.join("server");
    std::fs::write(server.join("new-repo.ps1"), "param($Name)").unwrap();
    std::fs::create_dir_all(server.join("loose-backups/old")).unwrap();
    std::fs::write(server.join("loose-backups/old/dump.sql"), "select 1;").unwrap();
    // An empty repo is listed, and skipped.
    git(&server, &["init", "--bare", "-q", "empty.git"]);

    let repos = btu_git::server_repos(&server).unwrap();
    assert_eq!(repos.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["app", "empty", "notes"]);
    let h = repos[0].head.as_ref().unwrap();
    assert_eq!((h.branch.as_str(), h.refs, h.branches), ("main", 2, 1));
    assert!(repos[1].head.is_none());

    let dest = root.join("dest");
    let plan = btu_git::Plan { server: Some(server.clone()), github: false, loose: true, force: false, only: Vec::new() };
    let mut lines = Vec::new();

    // 1. Everything is new.
    let o = btu_git::backup(&dest, &plan, &mut |s| lines.push(s.to_string())).unwrap();
    assert!(o.failures().is_empty(), "{:?}", o.failures());
    let first = o.folder.clone().unwrap();
    let status = |o: &btu_git::Outcome, repo: &str| {
        o.rows.iter().find(|r| r.repo == repo).map(|r| r.status.clone()).unwrap_or_default()
    };
    assert_eq!(status(&o, "app"), "OK");
    assert_eq!(status(&o, "notes"), "OK");
    assert_eq!(status(&o, "empty"), "SKIPPED");
    assert_eq!(status(&o, "_server-scripts"), "OK");
    assert_eq!(status(&o, "_loose-backups"), "OK");
    let app_row = o.rows.iter().find(|r| r.repo == "app").unwrap();
    assert_eq!((app_row.files, app_row.refs), (2, 2));
    let short = &app_row.commit[..7];
    let app_dir = first.join("local-server").join("app");
    assert!(app_dir.join(format!("app_main_{short}.zip")).is_file());
    assert!(app_dir.join("app_full-history.bundle").is_file());
    assert!(first.join("local-server/_server-scripts.zip").is_file());
    assert_eq!(std::fs::read_to_string(first.join("loose-backups/old/dump.sql")).unwrap(), "select 1;");
    for f in ["manifest.csv", "size-report.txt", "README-RESTORE.txt", "SHA256SUMS.txt", "backup-log.txt"] {
        assert!(first.join(f).is_file(), "{f}");
    }
    btu_git::check_set(&first, true, &mut |_| {}).unwrap();

    // The bundle restores the repo with its history and tag.
    let restored = root.join("restored");
    git(&root, &["clone", "-q", &app_dir.join("app_full-history.bundle").to_string_lossy(), &restored.to_string_lossy()]);
    assert_eq!(std::fs::read_to_string(restored.join("src/main.rs")).unwrap(), "fn main() {}");
    git(&restored, &["rev-parse", "v1"]);

    // 2. Nothing changed: no new folder.
    let o = btu_git::backup(&dest, &plan, &mut |_| {}).unwrap();
    assert!(o.folder.is_none(), "{}", o.summary());
    assert!(o.rows.iter().filter(|r| r.repo != "empty").all(|r| r.status == "UNCHANGED"), "{:?}", o.rows);

    // 3. A push to one repo: only it is copied; the rest point back.
    std::fs::write(app.join("README.md"), "hello again").unwrap();
    git(&app, &["commit", "-q", "-am", "second"]);
    git(&app, &["push", "-q", "origin", "main"]);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let o = btu_git::backup(&dest, &plan, &mut |_| {}).unwrap();
    let second = o.folder.clone().unwrap();
    assert_ne!(first, second);
    assert_eq!(status(&o, "app"), "OK");
    assert_eq!(status(&o, "notes"), "UNCHANGED");
    let notes = o.rows.iter().find(|r| r.repo == "notes").unwrap();
    assert_eq!(notes.backup_folder, first.file_name().unwrap().to_string_lossy());
    assert!(!second.join("local-server/notes").exists());

    // The manifest on disk says the same, and both folders are listed.
    let rows = btu_git::manifest::read(&second.join("manifest.csv")).unwrap();
    assert_eq!(rows.iter().find(|r| r.repo == "notes").unwrap().status, "UNCHANGED");
    let sets = btu_git::sets(&dest);
    assert_eq!(sets.len(), 2);
    assert_eq!((sets[1].copied, sets[1].unchanged), (1, 3));

    // A damaged file fails the full check, and not the quick one.
    let zip = std::fs::read_dir(second.join("local-server/app"))
        .unwrap()
        .flatten()
        .find(|e| e.file_name().to_string_lossy().ends_with(".zip"))
        .unwrap()
        .path();
    let mut bytes = std::fs::read(&zip).unwrap();
    bytes[10] ^= 0xFF;
    std::fs::write(&zip, bytes).unwrap();
    btu_git::check_set(&second, false, &mut |_| {}).unwrap();
    let e = btu_git::check_set(&second, true, &mut |_| {}).unwrap_err();
    assert!(e.contains("hash mismatch"), "{e}");

    // Forced: everything is copied again.
    let o = btu_git::backup(&dest, &btu_git::Plan { force: true, ..plan }, &mut |_| {}).unwrap();
    assert_eq!(status(&o, "notes"), "OK");
}
