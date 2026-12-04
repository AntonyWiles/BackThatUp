//! Cleanup tests, against throwaway folders under the temp directory.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use btu_clean::{Location, Preview, Rule, delete, preview};

fn base(name: &str) -> PathBuf {
    let b = std::env::temp_dir().join(format!("btu-clean-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&b);
    fs::create_dir_all(&b).unwrap();
    b
}

fn loc(p: &Path) -> Location {
    Location {
        pattern: p.to_path_buf(),
        names: Vec::new(),
        skip: Vec::new(),
        recurse: true,
    }
}

fn rule(id: &str, locations: Vec<Location>, hours: u64) -> Rule {
    Rule {
        id: id.into(),
        name: id.into(),
        about: String::new(),
        locations,
        min_age_hours: hours,
        age_applies: true,
        remove_empty_dirs: true,
    }
}

fn scan(rules: &[Rule]) -> Preview {
    preview(rules, &mut |_| {}, &AtomicBool::new(false))
}

fn wipe(p: &Preview, id: &str) -> btu_clean::Report {
    delete(p, &[id.to_string()], &mut |_| {}, &AtomicBool::new(false))
}

fn write(p: &Path, n: usize) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, vec![7u8; n]).unwrap();
}

#[test]
fn previews_then_deletes_only_what_it_showed() {
    let b = base("basic");
    let junk = b.join("junk");
    write(&junk.join("a.tmp"), 100);
    write(&junk.join("sub/deeper/b.log"), 50);
    write(&junk.join("sub/c.dat"), 25);
    let keep = b.join("keep.txt");
    write(&keep, 10);

    let rules = [rule("t", vec![loc(&junk)], 0)];
    let p = scan(&rules);
    let g = &p.groups[0];
    assert_eq!(g.files.len(), 3);
    assert_eq!(g.bytes, 175);
    assert!(g.refused.is_empty(), "{:?}", g.refused);

    // Appears after the preview: not in it, so not deleted.
    write(&junk.join("late.tmp"), 5);
    let r = wipe(&p, "t");
    assert_eq!((r.deleted, r.bytes), (3, 175), "{}", r.summary());
    assert!(junk.join("late.tmp").exists());
    assert!(junk.is_dir(), "the location itself is kept");
    assert!(!junk.join("sub").exists(), "emptied folders are removed");
    assert!(keep.exists());
    fs::remove_dir_all(&b).unwrap();
}

#[test]
fn leaves_in_use_and_changed_files_alone() {
    let b = base("busy");
    write(&b.join("open.tmp"), 10);
    write(&b.join("edited.tmp"), 10);
    write(&b.join("ro.tmp"), 10);
    let mut perm = fs::metadata(b.join("ro.tmp")).unwrap().permissions();
    perm.set_readonly(true);
    fs::set_permissions(b.join("ro.tmp"), perm).unwrap();

    let p = scan(&[rule("t", vec![loc(&b)], 0)]);
    assert_eq!(p.groups[0].files.len(), 3);
    let held = fs::File::open(b.join("open.tmp")).unwrap();
    fs::write(b.join("edited.tmp"), vec![1u8; 20]).unwrap();
    let r = wipe(&p, "t");
    drop(held);
    assert_eq!(r.deleted, 1, "{}", r.summary());
    assert_eq!(r.in_use, 1);
    assert_eq!(r.changed, 1);
    assert!(!b.join("ro.tmp").exists(), "read-only junk is still junk");
    assert!(b.join("open.tmp").exists() && b.join("edited.tmp").exists());
    fs::remove_dir_all(&b).unwrap();
}

#[test]
fn never_follows_junctions_or_leaves_the_location() {
    let b = base("junction");
    let junk = b.join("junk");
    let outside = b.join("outside");
    write(&junk.join("x.tmp"), 10);
    write(&outside.join("precious.doc"), 10);
    let st = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(junk.join("link"))
        .arg(&outside)
        .output()
        .unwrap();
    assert!(st.status.success(), "mklink: {st:?}");

    let mut p = scan(&[rule("t", vec![loc(&junk)], 0)]);
    let g = &mut p.groups[0];
    assert_eq!(g.files.len(), 1, "the junction is not followed");
    // Tamper with the preview: a path outside the location is refused.
    let mut evil = g.files[0].clone();
    evil.path = outside.join("precious.doc");
    g.files.push(evil);
    // And one that goes through the junction lexically.
    let mut sneaky = g.files[0].clone();
    sneaky.path = g.roots[0].join("link").join("precious.doc");
    sneaky.size = 10;
    sneaky.mtime = {
        use std::os::windows::fs::MetadataExt;
        fs::metadata(outside.join("precious.doc")).unwrap().last_write_time()
    };
    g.files.push(sneaky);
    let r = wipe(&p, "t");
    assert_eq!(r.deleted, 1, "{}", r.summary());
    assert_eq!(r.refused, 2, "{}", r.summary());
    assert!(outside.join("precious.doc").exists());
    assert!(junk.join("link").exists(), "the junction itself is left alone");
    // Removing the junction must not touch its target.
    fs::remove_dir(junk.join("link")).unwrap();
    fs::remove_dir_all(&b).unwrap();
}

#[test]
fn a_location_that_is_a_junction_is_refused() {
    let b = base("rootlink");
    let real = b.join("real");
    write(&real.join("f.tmp"), 10);
    let st = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(b.join("alias"))
        .arg(&real)
        .output()
        .unwrap();
    assert!(st.status.success());
    let p = scan(&[rule("t", vec![loc(&b.join("alias"))], 0)]);
    assert!(p.groups[0].files.is_empty());
    assert_eq!(p.groups[0].refused.len(), 1);
    fs::remove_dir(b.join("alias")).unwrap();
    fs::remove_dir_all(&b).unwrap();
}

#[test]
fn refuses_drive_roots() {
    // Only previewed, never deleted. Flat and every file: needs depth >= 2.
    let drive = std::env::temp_dir()
        .components()
        .next()
        .map(|c| PathBuf::from(format!("{}\\", c.as_os_str().to_string_lossy())))
        .unwrap();
    let mut l = loc(&drive);
    l.recurse = false;
    let p = scan(&[rule("t", vec![l], 0)]);
    assert!(p.groups[0].files.is_empty());
    assert_eq!(p.groups[0].refused.len(), 1, "{:?}", p.groups[0].refused);
}

#[test]
fn names_skip_flat_and_age() {
    let b = base("filters");
    write(&b.join("thumbcache_32.db"), 3);
    write(&b.join("other.db"), 3);
    write(&b.join("desktop.ini"), 3);
    write(&b.join("sub/thumbcache_64.db"), 3);
    let l = Location {
        pattern: b.clone(),
        names: vec!["thumbcache_*.db".into(), "*.ini".into()],
        skip: vec!["desktop.ini".into()],
        recurse: false,
    };
    let p = scan(&[rule("t", vec![l.clone()], 0)]);
    let names: Vec<String> = p.groups[0]
        .files
        .iter()
        .map(|i| i.path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["thumbcache_32.db"]);

    // Just written, so too new for a one-hour minimum age.
    let p = scan(&[rule("t", vec![l], 1)]);
    assert!(p.groups[0].files.is_empty());
    assert_eq!(p.groups[0].recent, 1);
    fs::remove_dir_all(&b).unwrap();
}

#[test]
fn overlapping_locations_count_files_once() {
    let b = base("overlap");
    write(&b.join("inner/x.tmp"), 10);
    let p = scan(&[
        rule("a", vec![loc(&b.join("inner")), loc(&b)], 0),
        rule("b", vec![loc(&b)], 0),
    ]);
    assert_eq!(p.groups[0].roots.len(), 1);
    assert_eq!(p.files(), 1);
    fs::remove_dir_all(&b).unwrap();
}

#[test]
fn known_rules_preview_runs() {
    // Preview only: shows what this machine has; deletes nothing.
    let p = scan(&btu_clean::known_rules());
    assert!(!p.groups.is_empty());
    for g in &p.groups {
        for r in &g.roots {
            assert!(r.components().count() >= 3, "{}", r.display());
        }
    }
}

fn scan_with(rules: &[Rule], o: &btu_clean::Options) -> Preview {
    btu_clean::preview_with(rules, o, &mut |_| {}, &AtomicBool::new(false))
}

#[test]
fn options_pick_drives_sizes_names_and_ages() {
    let b = base("options");
    write(&b.join("big.tmp"), 5000);
    write(&b.join("small.tmp"), 10);
    write(&b.join("keep.iso"), 5000);
    let rules = [rule("t", vec![loc(&b)], 0)];
    let here = btu_clean::drive_of(&b).expect("the temp folder has a drive letter");

    let o = btu_clean::Options {
        min_size: 100,
        skip: vec!["*.ISO".into()],
        ..Default::default()
    };
    let p = scan_with(&rules, &o);
    let g = &p.groups[0];
    assert_eq!(g.files.len(), 1, "{:?}", g.files);
    assert!(g.files[0].path.ends_with("big.tmp"));
    assert_eq!((g.filtered, g.filtered_bytes), (2, 5010));

    // Only on other drives: this one is not even looked at.
    let other = if here == 'Q' { 'R' } else { 'Q' };
    let p = scan_with(&rules, &btu_clean::Options { drives: vec![other], ..Default::default() });
    assert!(p.groups[0].roots.is_empty() && p.groups[0].files.is_empty());
    let p = scan_with(
        &rules,
        &btu_clean::Options { drives: vec![here.to_ascii_lowercase()], ..Default::default() },
    );
    assert_eq!(p.groups[0].files.len(), 3);

    // A minimum age in place of the rule's own.
    let mut o = btu_clean::Options::default();
    o.min_age.insert("t".into(), 2);
    let p = scan_with(&rules, &o);
    assert_eq!((p.groups[0].files.len(), p.groups[0].recent), (0, 3));
    assert_eq!(p.groups[0].min_age_hours, 2);
    fs::remove_dir_all(&b).unwrap();
}

#[test]
fn the_report_lists_every_file_and_what_became_of_it() {
    let b = base("entries");
    write(&b.join("a.tmp"), 10);
    write(&b.join("held.tmp"), 20);
    let p = scan(&[rule("t", vec![loc(&b)], 0)]);
    let held = fs::File::open(b.join("held.tmp")).unwrap();
    let r = wipe(&p, "t");
    drop(held);
    assert_eq!(r.entries.len(), 2);
    for e in &r.entries {
        assert_eq!(e.group, "t");
        let want = if e.path.ends_with("held.tmp") {
            btu_clean::Outcome::InUse
        } else {
            btu_clean::Outcome::Deleted
        };
        assert_eq!(e.outcome, want, "{}", e.path.display());
    }
    fs::remove_dir_all(&b).unwrap();
}
