//! Right-click menus, shared by every list that shows files, folders or jobs.
//!
//! A menu click doesn't act straight away: it leaves a [`Request`] in the
//! egui context, and the window carries it out at the end of the frame with
//! [`apply`]. That way lists drawn deep inside other code (the file tree in
//! the job editor, say) don't need the whole `App`, and the control API can
//! run the very same actions (`ctl menu ...`).

use std::path::Path;

use btu_jobs::selection;
use egui::{self, Id};

use super::{App, Tab, editor, map};

/// Something to do with a file or folder on disk.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PathAct {
    /// Open the folder in Explorer, or the file with its default app.
    Open,
    /// Open the containing folder in Explorer with this item selected.
    Reveal,
    Copy,
    /// Scan this folder in the PC map.
    Map,
    /// Scan (again) how big this folder and every folder in it are.
    Sizes,
    /// Add to the shared skip list, so no job backs it up.
    Skip,
    /// Take it off the shared skip list again.
    Unskip,
}

/// Something to do with a saved job.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum JobAct {
    Run,
    Edit,
    /// Enable a disabled job or disable an enabled one.
    Toggle,
    /// Open the job's destination in Explorer.
    OpenDest,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Request {
    Path(String, PathAct),
    Job(String, JobAct),
}

impl PathAct {
    pub fn parse(s: &str) -> Option<PathAct> {
        Some(match s {
            "open" => PathAct::Open,
            "reveal" => PathAct::Reveal,
            "copy" => PathAct::Copy,
            "map" => PathAct::Map,
            "sizes" => PathAct::Sizes,
            "skip" => PathAct::Skip,
            "unskip" => PathAct::Unskip,
            _ => return None,
        })
    }

    pub fn label(self, dir: bool) -> &'static str {
        match self {
            PathAct::Open if dir => "Open in Explorer",
            PathAct::Open => "Open",
            PathAct::Reveal => "Show in Explorer",
            PathAct::Copy => "Copy path",
            PathAct::Map => "Map this folder",
            PathAct::Sizes => "Scan folder sizes here",
            PathAct::Skip => "Leave out of every backup",
            PathAct::Unskip => "Back up again (remove from shared exclusions)",
        }
    }
}

impl JobAct {
    pub fn parse(s: &str) -> Option<JobAct> {
        Some(match s {
            "run" => JobAct::Run,
            "edit" => JobAct::Edit,
            "toggle" => JobAct::Toggle,
            "open_dest" => JobAct::OpenDest,
            _ => return None,
        })
    }
}

/// The items a file or folder menu shows, in order.
pub fn path_items(dir: bool, skipped: bool) -> Vec<PathAct> {
    let mut v = vec![PathAct::Open, PathAct::Reveal, PathAct::Copy];
    if dir {
        v.push(PathAct::Map);
        v.push(PathAct::Sizes);
    }
    v.push(if skipped {
        PathAct::Unskip
    } else {
        PathAct::Skip
    });
    v
}

/// Windows paths compare without case.
pub fn same_path_key(p: &str) -> String {
    selection::norm(p).to_lowercase()
}

fn request_id() -> Id {
    Id::unique("btu_menu_request")
}

fn shared_id() -> Id {
    Id::unique("btu_menu_shared_paths")
}

fn request(ctx: &egui::Context, r: Request) {
    ctx.data_mut(|d| d.insert_temp(request_id(), Some(r)));
}

/// The request left by a menu click this frame, if any.
pub fn take(ctx: &egui::Context) -> Option<Request> {
    ctx.data_mut(|d| d.remove_temp::<Option<Request>>(request_id()))
        .flatten()
}

/// Tell the menus which paths the shared skip list holds (once a frame).
pub fn set_shared(ctx: &egui::Context, paths: &[String]) {
    let set: Vec<String> = paths.iter().map(|p| same_path_key(p)).collect();
    ctx.data_mut(|d| d.insert_temp(shared_id(), set));
}

fn is_shared(ctx: &egui::Context, path: &str) -> bool {
    let n = same_path_key(path);
    ctx.data(|d| d.get_temp::<Vec<String>>(shared_id()))
        .is_some_and(|v| v.contains(&n))
}

/// Give `resp` a right-click menu for the file or folder at `path`.
pub fn path_menu(resp: &egui::Response, path: &str, dir: bool) {
    resp.context_menu(|ui| {
        ui.set_min_width(200.0);
        ui.weak(short(path));
        ui.separator();
        let skipped = is_shared(ui.ctx(), path);
        for act in path_items(dir, skipped) {
            if matches!(act, PathAct::Skip | PathAct::Unskip) {
                ui.separator();
            }
            if ui.button(act.label(dir)).clicked() {
                request(ui.ctx(), Request::Path(path.to_string(), act));
                ui.close();
            }
        }
    });
}

/// A smaller menu for a file that is only being looked at (junk to clean,
/// a delete result): show it in Explorer, copy its path.
pub fn file_menu(resp: &egui::Response, path: &str) {
    resp.context_menu(|ui| {
        ui.set_min_width(200.0);
        ui.weak(short(path));
        ui.separator();
        for act in [PathAct::Reveal, PathAct::Copy] {
            if ui.button(act.label(false)).clicked() {
                request(ui.ctx(), Request::Path(path.to_string(), act));
                ui.close();
            }
        }
    });
}

/// Give `resp` a right-click menu for the job called `name`.
pub fn job_menu(resp: &egui::Response, name: &str, enabled: bool) {
    resp.context_menu(|ui| {
        ui.set_min_width(180.0);
        let items = [
            (JobAct::Run, "Run now"),
            (JobAct::Edit, "Edit"),
            (JobAct::Toggle, if enabled { "Disable" } else { "Enable" }),
            (JobAct::OpenDest, "Open destination"),
        ];
        for (act, label) in items {
            if ui.button(label).clicked() {
                request(ui.ctx(), Request::Job(name.to_string(), act));
                ui.close();
            }
        }
    });
}

fn short(p: &str) -> String {
    let n = p.chars().count();
    if n <= 60 {
        p.to_string()
    } else {
        let tail: String = p.chars().skip(n - 57).collect();
        format!("...{tail}")
    }
}

/// Opening Explorer from tests would pop windows up; with `BTU_NO_SHELL`
/// set the command is only described.
fn shell(args: &[&str], raw: Option<String>) -> Result<String, String> {
    let desc = format!("explorer {}", raw.clone().unwrap_or_else(|| args.join(" ")));
    if std::env::var_os("BTU_NO_SHELL").is_some() {
        return Ok(desc);
    }
    let mut c = std::process::Command::new("explorer.exe");
    c.args(args);
    if let Some(r) = raw {
        use std::os::windows::process::CommandExt;
        c.raw_arg(r);
    }
    c.spawn().map_err(|e| format!("explorer: {e}"))?;
    Ok(desc)
}

/// Carry out a menu request. Also used by the control API.
pub fn apply(app: &mut App, ctx: &egui::Context, r: Request) -> Result<String, String> {
    match r {
        Request::Path(path, act) => path_action(app, ctx, &path, act),
        Request::Job(name, act) => job_action(app, ctx, &name, act),
    }
}

fn path_action(
    app: &mut App,
    ctx: &egui::Context,
    path: &str,
    act: PathAct,
) -> Result<String, String> {
    let p = Path::new(path);
    match act {
        PathAct::Open | PathAct::Reveal | PathAct::Map if !p.exists() => {
            Err(format!("{path} is not there any more"))
        }
        PathAct::Open => shell(&[path], None),
        PathAct::Reveal => shell(&[], Some(format!("/select,\"{path}\""))),
        PathAct::Copy => {
            ctx.copy_text(path.to_string());
            Ok(format!("copied {path}"))
        }
        PathAct::Sizes => super::sizes::scan(path),
        PathAct::Map => {
            if !p.is_dir() {
                return Err(format!("{path} is not a folder"));
            }
            app.map.root_path = path.to_string();
            app.tab = Tab::Map;
            map::start_scan(app, ctx)
        }
        PathAct::Skip | PathAct::Unskip => {
            let mut s = app.cfg.skip.clone();
            let n = same_path_key(path);
            let had = s.paths.iter().any(|x| same_path_key(x) == n);
            if act == PathAct::Skip {
                if had {
                    return Ok(format!("{path} is already left out"));
                }
                s.paths.push(path.to_string());
            } else {
                if !had {
                    return Err(format!("{path} is not in the shared exclusions"));
                }
                s.paths.retain(|x| same_path_key(x) != n);
            }
            s.validate()?;
            let mut cfg = app.cfg.clone();
            cfg.skip = s;
            app.store.save(&cfg)?;
            app.cfg = cfg;
            Ok(if act == PathAct::Skip {
                format!("{path} is now left out of every backup")
            } else {
                format!("{path} is backed up again")
            })
        }
    }
}

fn job_action(
    app: &mut App,
    ctx: &egui::Context,
    name: &str,
    act: JobAct,
) -> Result<String, String> {
    let i = app
        .cfg
        .jobs
        .iter()
        .position(|j| j.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| format!("no job called '{name}'"))?;
    match act {
        JobAct::Run => {
            if app.busy() {
                return Err("something is already running".into());
            }
            let job = app.cfg.jobs[i].clone();
            app.run_jobs(ctx, vec![job]);
            Ok(format!("running '{name}'"))
        }
        JobAct::Edit => {
            let n = app.cfg.jobs[i].name.clone();
            app.tab = Tab::Jobs;
            editor::open(app, Some(&n));
            Ok(format!("editing '{n}'"))
        }
        JobAct::Toggle => {
            let mut cfg = app.cfg.clone();
            cfg.jobs[i].enabled = !cfg.jobs[i].enabled;
            let on = cfg.jobs[i].enabled;
            app.store.save(&cfg)?;
            app.cfg = cfg;
            Ok(format!("'{name}' {}", if on { "enabled" } else { "disabled" }))
        }
        JobAct::OpenDest => {
            let dest = app.cfg.jobs[i].dest_path().display().to_string();
            if !Path::new(&dest).exists() {
                return Err(format!("{dest} is not there yet; run the job first"));
            }
            shell(&[&dest], None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_menu_has_map_and_skip() {
        assert_eq!(
            path_items(true, false),
            vec![PathAct::Open, PathAct::Reveal, PathAct::Copy, PathAct::Map, PathAct::Sizes, PathAct::Skip]
        );
    }

    #[test]
    fn file_menu_has_no_map() {
        assert!(!path_items(false, false).contains(&PathAct::Map));
    }

    #[test]
    fn skipped_item_offers_unskip_not_skip() {
        let v = path_items(true, true);
        assert!(v.contains(&PathAct::Unskip));
        assert!(!v.contains(&PathAct::Skip));
    }

    #[test]
    fn actions_parse_from_api_words() {
        for (w, a) in [
            ("open", PathAct::Open),
            ("reveal", PathAct::Reveal),
            ("copy", PathAct::Copy),
            ("map", PathAct::Map),
            ("sizes", PathAct::Sizes),
            ("skip", PathAct::Skip),
            ("unskip", PathAct::Unskip),
        ] {
            assert_eq!(PathAct::parse(w), Some(a));
        }
        assert_eq!(PathAct::parse("delete"), None);
        assert_eq!(JobAct::parse("run"), Some(JobAct::Run));
        assert_eq!(JobAct::parse("open_dest"), Some(JobAct::OpenDest));
        assert_eq!(JobAct::parse("remove"), None);
    }

    #[test]
    fn long_paths_are_shortened_from_the_left() {
        let p = format!("C:\\{}\\file.txt", "x".repeat(100));
        let s = short(&p);
        assert!(s.starts_with("...") && s.ends_with("file.txt"));
        assert_eq!(s.chars().count(), 60);
    }
}
