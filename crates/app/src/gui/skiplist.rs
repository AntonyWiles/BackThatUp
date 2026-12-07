//! The Skip list tab: what every job leaves out, unless a job turns the
//! shared list off. Changes are saved as soon as they are made.

use btu_jobs::selection::norm;
use btu_jobs::{SkipList, TypeStat};
use egui::{self, Color32};

use super::style::{self, MUTED, icon};
use super::{App, PickTarget, TypesFor, editor, skip};

#[derive(Default)]
pub struct View {
    edit: Option<skip::Edit>,
    paths: Vec<String>,
    /// The list as last saved (or read), to tell changes.
    base: SkipList,
    error: Option<String>,
    pub found: Option<Vec<TypeStat>>,
}

impl View {
    fn current(&self) -> Option<SkipList> {
        let e = self.edit.as_ref()?;
        Some(SkipList {
            types: e.types.clone(),
            exclude: e.rules(),
            paths: self.paths.clone(),
            max_size: e.max_size(),
        })
    }

    fn load(&mut self, s: &SkipList) {
        self.edit = Some(skip::Edit::new(&s.types, &s.exclude, s.max_size));
        self.paths = s.paths.clone();
        self.base = s.clone();
        self.error = None;
    }

    /// Replace the whole list (the API's `shared_set`); saved next frame.
    pub fn set(&mut self, s: &SkipList) {
        self.edit = Some(skip::Edit::new(&s.types, &s.exclude, s.max_size));
        self.paths = s.paths.clone();
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
}

pub fn show(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    // Pick up changes made elsewhere (the command line) unless there are
    // changes here that aren't saved yet.
    let v = &mut app.shared;
    if v.edit.is_none() || (app.cfg.skip != v.base && v.current().as_ref() == Some(&v.base)) {
        let s = app.cfg.skip.clone();
        v.load(&s);
    }

    let users = app.cfg.jobs.iter().filter(|j| j.shared_skip).count();
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        style::heading(ui, icon::BLOCK, "Shared exclusions");
        ui.add_space(8.0);
        style::badge(
            ui,
            &style::label(
                icon::LIBRARY,
                &format!("Used by {users} of {} jobs", app.cfg.jobs.len()),
            ),
            MUTED(),
            style::SURFACE2(),
        );
        if let Some(e) = &app.shared.error {
            ui.colored_label(style::RED(), style::label(icon::WARNING, e));
        } else if app.shared.current().as_ref() == Some(&app.shared.base) {
            style::badge(
                ui,
                &style::label(icon::CHECK, "Saved"),
                Color32::WHITE,
                Color32::from_rgb(30, 80, 50),
            );
        }
    });
    ui.add_space(8.0);

    let scanning = app
        .task
        .as_ref()
        .is_some_and(|t| t.title == editor::SCAN_TITLE);
    let drops = std::mem::take(&mut app.drops);
    let View {
        edit, paths, found, ..
    } = &mut app.shared;
    let Some(edit) = edit.as_mut() else { return };
    let mut acts = skip::show(
        ui,
        edit,
        skip::Ctx {
            paths,
            tree: None,
            shared: None,
            found: found.as_deref(),
            scanning,
            picker: &mut app.picker,
            target: PickTarget::SharedSkip,
            start: "",
            scan_label: "Found in all jobs",
        },
    );
    acts.extend(drops.into_iter().map(skip::Act::AddPath));
    let mut scan = false;
    for a in acts {
        match a {
            skip::Act::AddPath(p) => {
                let p = norm(&p);
                if !paths.iter().any(|x| x.eq_ignore_ascii_case(&p)) {
                    paths.push(p);
                }
            }
            skip::Act::RemovePath(p) => paths.retain(|x| !x.eq_ignore_ascii_case(&p)),
            skip::Act::Scan => scan = true,
            skip::Act::OpenShared | skip::Act::Set(..) | skip::Act::Reveal(_) => {}
        }
    }

    // Save once something changed and nothing is being typed.
    if let Some(cur) = app.shared.current()
        && cur != app.shared.base
        && !ctx.egui_wants_keyboard_input()
    {
        match cur.validate().and_then(|()| {
            let mut cfg = app.cfg.clone();
            cfg.skip = cur.clone();
            app.store.save(&cfg).map(|()| cfg)
        }) {
            Ok(cfg) => {
                app.cfg = cfg;
                app.shared.base = cur;
                app.shared.error = None;
            }
            Err(e) => app.shared.error = Some(e),
        }
    }

    if scan {
        let mut roots = Vec::new();
        for j in &app.cfg.jobs {
            for r in editor::roots(&j.selection()) {
                if !roots
                    .iter()
                    .any(|(p, _): &(std::path::PathBuf, _)| p == &r.0)
                {
                    roots.push(r);
                }
            }
        }
        if roots.is_empty() {
            app.toast("No jobs with folders yet", false);
        } else {
            editor::spawn_scan(app, ctx, roots, TypesFor::Shared);
        }
    }
}
