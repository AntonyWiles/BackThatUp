//! Control API, so scripts (and tests on the VM) can drive the window
//! without clicking screen positions.
//!
//! Off unless the window is started with `btu gui --api`. It then listens on
//! 127.0.0.1 only, on a random port, and writes `api.json` (port, token,
//! process id) next to the job config. Every request must carry the token.
//!
//! Protocol: one JSON object per line in, one per line out.
//!
//! ```text
//! -> {"token":"...","cmd":"tab","tab":"restore"}
//! <- {"ok":true,"result":"restore"}
//! ```
//!
//! Requests are handled on the UI thread between frames, through the same
//! functions the buttons call, so the API exercises the real code paths.
//! `btu ctl` is the command-line client.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{App, Tab, archive_view, backups, clean, commander, editor, job_health, map, menu, now_secs, restore};

pub struct Request {
    body: Value,
    reply: Sender<Value>,
}

pub struct Server {
    rx: Receiver<Request>,
    info_path: PathBuf,
    /// `wait` requests: answered once nothing is running (or on timeout).
    waiting: Vec<(Instant, Sender<Value>)>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.info_path);
    }
}

/// Where the running window's port and token are written.
pub fn info_path(config_dir: &Path) -> PathBuf {
    config_dir.join("api.json")
}

/// A random token from the OS-seeded hasher keys (no extra dependency).
fn token() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::new();
    for _ in 0..2 {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

pub fn start(config_dir: &Path, ctx: &egui::Context) -> Result<Server, String> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("API: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let token = token();
    std::fs::create_dir_all(config_dir).map_err(|e| format!("{}: {e}", config_dir.display()))?;
    let info_path = info_path(config_dir);
    let info = json!({ "port": port, "token": token, "pid": std::process::id() });
    std::fs::write(&info_path, info.to_string()).map_err(|e| format!("{}: {e}", info_path.display()))?;

    let (tx, rx) = channel::<Request>();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (tx, ctx, token) = (tx.clone(), ctx.clone(), token.clone());
            std::thread::spawn(move || serve(stream, &tx, &ctx, &token));
        }
    });
    Ok(Server {
        rx,
        info_path,
        waiting: Vec::new(),
    })
}

fn serve(stream: TcpStream, tx: &Sender<Request>, ctx: &egui::Context, token: &str) {
    let Ok(mut out) = stream.try_clone() else { return };
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { return };
        if line.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Value>(&line) {
            Err(e) => json!({ "ok": false, "error": format!("bad JSON: {e}") }),
            Ok(body) if body.get("token").and_then(Value::as_str) != Some(token) => {
                json!({ "ok": false, "error": "wrong or missing token" })
            }
            Ok(body) if body.get("cmd").and_then(Value::as_str) == Some("quit") => {
                // Answer first: the window may be gone before a reply from
                // it could be written, and the caller would see the
                // connection reset instead.
                let _ = writeln!(out, "{}", ok("closing"));
                let _ = out.flush();
                let _ = out.shutdown(std::net::Shutdown::Write);
                let (reply, _) = channel();
                let _ = tx.send(Request { body, reply });
                ctx.request_repaint();
                return;
            }
            Ok(body) => {
                let (reply, wait) = channel();
                if tx.send(Request { body, reply }).is_err() {
                    return;
                }
                ctx.request_repaint();
                // Long enough for `wait` with its own timeout.
                match wait.recv_timeout(Duration::from_secs(3600)) {
                    Ok(v) => v,
                    Err(_) => json!({ "ok": false, "error": "the window did not answer" }),
                }
            }
        };
        if writeln!(out, "{resp}").is_err() {
            return;
        }
    }
}

fn ok(v: impl Into<Value>) -> Value {
    json!({ "ok": true, "result": v.into() })
}

fn err(e: impl std::fmt::Display) -> Value {
    json!({ "ok": false, "error": e.to_string() })
}

/// Handle pending requests. Called once per frame from `App::ui`.
pub fn poll(app: &mut App, ctx: &egui::Context) {
    let Some(server) = app.api.as_mut() else { return };
    let mut requests = Vec::new();
    while let Ok(r) = server.rx.try_recv() {
        requests.push(r);
    }
    // Answer `wait`s that are done.
    let busy = app.task.is_some();
    let toast = toast_json(app);
    let server = app.api.as_mut().expect("checked above");
    server.waiting.retain(|(deadline, reply)| {
        if !busy {
            let _ = reply.send(ok(json!({ "idle": true, "toast": toast })));
            false
        } else if Instant::now() >= *deadline {
            let _ = reply.send(err("timed out waiting for the current task"));
            false
        } else {
            true
        }
    });
    if !server.waiting.is_empty() {
        ctx.request_repaint_after(Duration::from_millis(100));
    }

    for r in requests {
        let cmd = r.body.get("cmd").and_then(Value::as_str).unwrap_or("").to_string();
        if cmd == "wait" {
            let ms = r.body.get("timeout_ms").and_then(Value::as_u64).unwrap_or(600_000);
            app.api
                .as_mut()
                .expect("api is running")
                .waiting
                .push((Instant::now() + Duration::from_millis(ms), r.reply));
            ctx.request_repaint();
            continue;
        }
        if cmd == "screenshot" {
            screenshot(app, ctx, &r.body, r.reply);
            continue;
        }
        let resp = match handle(app, ctx, &cmd, &r.body) {
            Ok(v) => ok(v),
            Err(e) => err(e),
        };
        let _ = r.reply.send(resp);
    }
}

fn arg<'a>(body: &'a Value, key: &str) -> Result<&'a Value, String> {
    body.get(key).ok_or_else(|| format!("'{key}' is required"))
}

fn arg_str<'a>(body: &'a Value, key: &str) -> Result<&'a str, String> {
    arg(body, key)?.as_str().ok_or_else(|| format!("'{key}' must be text"))
}

fn toast_json(app: &App) -> Value {
    match &app.toast {
        Some((text, ok, _)) => json!({
            "text": text,
            "ok": ok,
            "headline": app.toast_link.as_ref().map(|l| l.headline.clone()),
        }),
        None => Value::Null,
    }
}

/// The `tags` command: everything the Tags menus and Settings do.
fn tags_cmd(app: &mut App, ctx: &egui::Context, body: &Value) -> Result<Value, String> {
    use super::explorer::{self, Act};
    use super::tags;
    let id = || -> Result<u32, String> {
        if let Some(n) = body.get("id").and_then(Value::as_u64) {
            return Ok(n as u32);
        }
        let name = arg_str(body, "name")?;
        tags::read(|t| t.tags.iter().find(|g| g.name.eq_ignore_ascii_case(name)).map(|g| g.id)).ok_or_else(|| format!("no tag called {name}"))
    };
    let paths = || -> Result<Vec<String>, String> {
        match arg(body, "paths")? {
            Value::Array(a) => Ok(a.iter().filter_map(Value::as_str).map(str::to_string).collect()),
            Value::String(t) => Ok(vec![t.clone()]),
            _ => Err("'paths' must be text or a list".into()),
        }
    };
    let mut run = |a: Act| explorer::apply(app, ctx, a).map(|m| json!(m));
    match arg_str(body, "action")? {
        "list" => Ok(json!(tags::read(|t| t
            .tags
            .iter()
            .map(|g| json!({ "id": g.id, "name": g.name, "color": g.color, "count": t.count(g.id), "paths": t.paths(g.id) }))
            .collect::<Vec<_>>()))),
        "create" => {
            let color = body.get("color").map(|c| serde_json::from_value::<[u8; 3]>(c.clone()).map_err(|_| "'color' must be [r,g,b]".to_string())).transpose()?;
            tags::create(arg_str(body, "name")?, color).map(|id| json!(id))
        }
        "tag" => match body.get("id") {
            Some(_) => run(Act::Tag(paths()?, id()?, true)),
            None => run(Act::NewTag(paths()?, arg_str(body, "name")?.to_string())),
        },
        "untag" => run(Act::Tag(paths()?, id()?, false)),
        "rename" => {
            let i = id()?;
            let to = arg_str(body, "to")?.to_string();
            tags::edit(|t| t.rename(i, &to)).and_then(|r| r).map(|()| json!(to))
        }
        "color" => {
            let c: [u8; 3] = serde_json::from_value(arg(body, "color")?.clone()).map_err(|_| "'color' must be [r,g,b]".to_string())?;
            run(Act::TagColor(id()?, c))
        }
        "move" => {
            let n = |k: &str| arg(body, k).ok().and_then(Value::as_u64).map(|v| v as usize).ok_or(format!("'{k}' must be a number"));
            run(Act::TagMove(n("from")?, n("to")?))
        }
        "delete" => run(Act::TagDelete(id()?)),
        "open" => {
            let new_tab = body.get("new_tab").is_some_and(|v| v.as_bool() == Some(true));
            let i = id()?;
            run(Act::OpenTag(i, new_tab))?;
            Ok(json!(tags::view_dir(i)))
        }
        // What the pane in front lists now, in order.
        "items" => Ok(json!(app.pane().ex.shown_paths())),
        a => Err(format!("unknown action {a}")),
    }
}

fn handle(app: &mut App, ctx: &egui::Context, cmd: &str, body: &Value) -> Result<Value, String> {
    match cmd {
        "help" => Ok(json!([
            "state", "tab tab=dashboard|jobs|skip|schedule|restore|destinations|map|clean|log|settings", "reload",
            "settings_set always_admin=|win_e=|win_e_tab=next|end", "service action=install|uninstall|start|stop",
            "run_job name=", "run_all", "job_toggle name=",
            "editor_open [name=] [section=]", "editor_set <field>=... (name kind sources skip skip_types destination exclude max_size schedule watch catch_up skip_on_battery shared_skip section keep_last keep_hourly keep_daily keep_weekly keep_monthly keep_yearly keep_deleted undo_days conflict check_copies test_restore verify full_verify_days compression full_every image_all_sectors split_files piece_mb vss enabled folder picked show_hidden only_backed_up filter)", "files_pane", "files_close index=", "files_switch index=",
            "type_scan", "shared_scan", "shared_set [types=] [exclude=] [paths=] [max_size=]",
            "drop_files paths=",
            "editor_save", "editor_cancel", "editor_delete",
            "tree_tick path= on=", "tree_open path= [open=] [files=]",
            "restore_open repo= (a folder, or a .btu backup file)", "restore_select index= (or id= in a .btu)", "restore_cd path=", "restore_pick path=",
            "restore_target path=", "restore_start", "restore_image file= (a .btu backup to a .img file)", "restore_disks", "restore_new_partition disk= size=", "restore_over root=", "restore_partition_panel on=", "restore_part index=", "restore_disk_panel on=", "restore_disk target= | file= [disk=]", "restore_mount", "restore_unmount", "test_restore", "verify full=", "restore_verify on=",
            "map_scan path=", "map_zoom path=[names...]", "map_tab tab=all|largest",
            "menu path= action=open|reveal|copy|map|sizes|skip|unskip", "menu job= action=run|edit|toggle|open_dest", "menu_items path=",
            "clean_scan [drives=C,D]", "clean_select id= on=", "clean_page page=overview|browse|results",
            "clean_delete confirm=true",
            "log_show repo=", "toast_view_log (the message's View log link)", "agent on=",
            "dest_select job=", "dest_pick ids=[...]", "dest_act act=read|check|full_check|delete|reclaim",
            "commander_open [path=]", "commander_rows", "commander_select paths=[...]",
            "commander_key key=up|down|pageup|pagedown|home|end|enter|backspace|back|all|escape|f5 [shift=]",
            "commander_act action=backup|new_job|add_to|exclude|include|run|edit|restore [job=] [paths=[...]]",
            "sizes action=scan|get|status|stop|rescan_all|forget|bars [path=] [on=]",
            "tags action=list|create|tag|untag|rename|color|move|delete|open|items [id=] [name=] [paths=] [color=[r,g,b]] [from=] [to=] [new_tab=]",
            "sidebar [order=[home,pinned,drives,tags,backup,tools]] [hidden=[...]]",
            "cancel", "stop_job name=", "wait [timeout_ms=]", "screenshot path=", "quit",
            "pointer_click x= y= [button=left|right] [double=]", "pointer_drag x= y= x2= y2= [steps=]",
            "picker_open [path=]", "picker_close", "bench_frames [n=60]",
        ])),
        "sizes" => {
            use super::sizes;
            let size_json = |s: Option<sizes::Size>| {
                s.map_or(Value::Null, |s| json!({ "bytes": s.bytes, "files": s.files, "dirs": s.dirs, "at": s.at }))
            };
            match arg_str(body, "action")? {
                "scan" => sizes::scan(arg_str(body, "path")?).map(Value::from),
                "get" => Ok(size_json(sizes::get(arg_str(body, "path")?))),
                "status" => {
                    let st = sizes::status();
                    Ok(json!({
                        "running": st.running.map(|(root, files, bytes, _)| json!({ "root": root, "files": files, "bytes": bytes })),
                        "queued": st.queued,
                        "roots": st.roots,
                        "last": st.last,
                        "loading": st.loading,
                        "bars": sizes::bars(),
                    }))
                }
                "stop" => {
                    sizes::stop();
                    Ok(json!("stopping"))
                }
                "rescan_all" => sizes::rescan_all().map(Value::from),
                "forget" => {
                    sizes::forget_all();
                    Ok(json!("forgotten"))
                }
                "bars" => {
                    let on = body.get("on").and_then(Value::as_bool).ok_or("on= true or false")?;
                    sizes::set_bars(on);
                    Ok(json!(on))
                }
                a => Err(format!("no sizes action '{a}'")),
            }
        }
        "picker_open" => {
            let start = body.get("path").and_then(Value::as_str).unwrap_or("");
            app.picker = Some(super::picker::Picker::new(super::PickTarget::MapRoot, start));
            Ok(json!("open"))
        }
        "picker_close" => {
            app.picker = None;
            Ok(json!("closed"))
        }
        "bench_frames" => {
            let n = body.get("n").and_then(Value::as_u64).unwrap_or(60).clamp(2, 1000) as u32;
            app.perf.bench_left = n + 1;
            app.perf.bench_last = None;
            app.perf.bench_ms.clear();
            ctx.request_repaint();
            Ok(json!(format!("drawing {n} frames; read state.perf.bench_ms")))
        }
        "state" => Ok(state(app)),
        "tags" => tags_cmd(app, ctx, body),
        "toolbar" => {
            use crate::settings::{Settings, ToolButton, ToolItem};
            let parse = |v: &Value| -> Result<ToolButton, String> {
                serde_json::from_value(v.clone()).map_err(|_| format!("unknown button {v}"))
            };
            let mut items = app.settings.toolbar_items();
            let reset = body.get("reset").and_then(Value::as_bool).unwrap_or(false);
            if reset {
                items = Settings::default().toolbar_items();
            }
            if let Some(order) = body.get("order").and_then(Value::as_array) {
                let mut sorted: Vec<ToolItem> = Vec::new();
                for v in order {
                    let b = parse(v)?;
                    if let Some(k) = items.iter().position(|i| i.button == b) {
                        sorted.push(items.remove(k));
                    }
                }
                sorted.append(&mut items);
                items = sorted;
            }
            if let Some(hidden) = body.get("hidden").and_then(Value::as_array) {
                let hidden: Vec<ToolButton> = hidden.iter().map(parse).collect::<Result<_, _>>()?;
                for i in &mut items {
                    i.shown = !hidden.contains(&i.button);
                }
            }
            if reset || body.get("order").is_some() || body.get("hidden").is_some() {
                app.settings.toolbar = items;
                app.save_settings();
            }
            if body.get("collapse_all").and_then(Value::as_bool).unwrap_or(false) {
                super::chrome::collapse_all(app);
                ctx.request_repaint();
            }
            Ok(json!(app.settings.toolbar_items()))
        }
        "sidebar" => {
            use crate::settings::{SideItem, SideSection};
            let parse = |v: &Value| -> Result<SideSection, String> {
                serde_json::from_value(v.clone()).map_err(|_| format!("unknown section {v}"))
            };
            let mut items = app.settings.sidebar_items();
            if let Some(order) = body.get("order").and_then(Value::as_array) {
                let mut sorted: Vec<SideItem> = Vec::new();
                for v in order {
                    let sec = parse(v)?;
                    if let Some(k) = items.iter().position(|i| i.section == sec) {
                        sorted.push(items.remove(k));
                    }
                }
                sorted.append(&mut items);
                items = sorted;
            }
            if let Some(hidden) = body.get("hidden").and_then(Value::as_array) {
                let hidden: Vec<SideSection> = hidden.iter().map(parse).collect::<Result<_, _>>()?;
                for i in &mut items {
                    i.shown = !hidden.contains(&i.section);
                }
            }
            if body.get("order").is_some() || body.get("hidden").is_some() {
                app.settings.sidebar = items;
                app.save_settings();
            }
            Ok(json!(app.settings.sidebar_items()))
        }
        "files_open" => {
            let path = arg_str(body, "path")?.to_string();
            let tab = body
                .get("new_tab")
                .is_some_and(|v| v.as_bool() == Some(true) || v.as_str() == Some("true"));
            super::chrome::open_folder(app, &path, tab);
            Ok(json!(path))
        }
        "files_switch" => {
            let i = arg(body, "index")?
                .as_u64()
                .or_else(|| body.get("index").and_then(Value::as_str).and_then(|t| t.parse().ok()))
                .ok_or("'index' must be a tab number")? as usize;
            if i >= app.tabs.len() {
                return Err(format!("there are {} tabs", app.tabs.len()));
            }
            super::chrome::switch(app, i);
            Ok(json!(i))
        }
        "files_close" => {
            let i = arg(body, "index")?
                .as_u64()
                .or_else(|| body.get("index").and_then(Value::as_str).and_then(|t| t.parse().ok()))
                .ok_or("'index' must be a tab number")? as usize;
            if i >= app.tabs.len() {
                return Err(format!("there are {} tabs", app.tabs.len()));
            }
            super::chrome::close(app, i);
            Ok(json!(app.tabs.len()))
        }
        "files_tabs" => Ok(json!({
            "current": app.cur,
            "tabs": app.tabs.iter().enumerate().map(|(i, t)| {
                json!({
                    "active_pane": t.active,
                    "panes": t.panes.iter().enumerate().map(|(k, p)| {
                        let page = if i == app.cur && k == t.active { app.tab } else { p.page };
                        json!({ "page": format!("{page:?}"), "dir": p.ex.dir })
                    }).collect::<Vec<_>>(),
                })
            }).collect::<Vec<_>>(),
        })),
        // Type in the Files tab's search box (and pick under the folder or
        // every drive); `files_items` then shows what it lists.
        "files_search" => {
            let text = arg_str(body, "text")?.to_string();
            let everywhere = body.get("everywhere").is_some_and(|v| v.as_bool() == Some(true));
            let v = &mut app.pane_mut().ex;
            v.filter = text;
            v.everywhere = everywhere;
            Ok(json!({ "everything": super::explorer::everything_on() }))
        }
        // `count=true`: just how many (a search can list hundreds of thousands).
        "files_items" => {
            let v = &app.pane().ex;
            if body.get("count").is_some_and(|c| c.as_bool() == Some(true)) {
                return Ok(json!({ "everything": v.found_by_everything(), "count": v.shown_count() }));
            }
            Ok(json!({ "everything": v.found_by_everything(), "items": v.shown_paths() }))
        }
        "reload" => {
            app.reload();
            Ok(json!("reloaded"))
        }
        "tab" => {
            app.tab = match arg_str(body, "tab")? {
                "home" => Tab::Home,
                "files" => Tab::Files,
                "dashboard" => Tab::Dashboard,
                "commander" => Tab::Commander,
                "jobs" => Tab::Jobs,
                "skip" => Tab::Skip,
                "schedule" => Tab::Schedule,
                "restore" => Tab::Restore,
                "destinations" => Tab::Destinations,
                "map" => Tab::Map,
                "clean" => Tab::Clean,
                "log" => Tab::Log,
                "settings" => Tab::Settings,
                "drives" => Tab::Drives,
                "disks" => Tab::Disks,
                other => return Err(format!("unknown tab '{other}'")),
            };
            Ok(json!(arg_str(body, "tab")?))
        }
        "run_job" | "run_all" => {
            if app.busy() {
                return Err("something is already running".into());
            }
            let jobs: Vec<_> = if cmd == "run_all" {
                app.cfg.jobs.iter().filter(|j| j.enabled).cloned().collect()
            } else {
                let name = arg_str(body, "name")?;
                vec![app
                    .cfg
                    .jobs
                    .iter()
                    .find(|j| j.name.eq_ignore_ascii_case(name))
                    .cloned()
                    .ok_or_else(|| format!("no job called '{name}'"))?]
            };
            let n = jobs.len();
            app.run_jobs(ctx, jobs);
            Ok(json!(format!("started {n} job(s)")))
        }
        "job_toggle" => {
            let name = arg_str(body, "name")?;
            let j = app
                .cfg
                .jobs
                .iter_mut()
                .find(|j| j.name.eq_ignore_ascii_case(name))
                .ok_or_else(|| format!("no job called '{name}'"))?;
            j.enabled = !j.enabled;
            let now = j.enabled;
            app.store.save(&app.cfg)?;
            Ok(json!({ "enabled": now }))
        }
        "editor_open" => {
            let job = match body.get("name").and_then(Value::as_str) {
                Some(n) => Some(
                    app.cfg
                        .jobs
                        .iter()
                        .find(|j| j.name.eq_ignore_ascii_case(n))
                        .cloned()
                        .ok_or_else(|| format!("no job called '{n}'"))?,
                ),
                None => None,
            };
            let mut ed = editor::Editor::new(job);
            if let Some(sec) = body.get("section").and_then(Value::as_str) {
                ed.section = editor::Section::parse(sec).ok_or("unknown section")?;
            }
            app.editor = Some(ed);
            app.tab = Tab::Jobs;
            Ok(json!("editor open"))
        }
        "editor_set" => {
            let ed = app.editor.as_mut().ok_or("no job editor is open")?;
            let mut fields = body.clone();
            if let Some(o) = fields.as_object_mut() {
                o.remove("cmd");
                o.remove("token");
            }
            ed.apply(&fields)?;
            Ok(json!("set"))
        }
        "editor_save" => editor::save_editor(app).map(Value::from).inspect_err(|e| {
            if let Some(ed) = app.editor.as_mut() {
                ed.set_error(e.clone());
            }
        }),
        "editor_cancel" => {
            app.editor = None;
            Ok(json!("closed"))
        }
        "editor_delete" => editor::delete_job(app).map(Value::from),
        "type_scan" => editor::start_scan(app, ctx).map(Value::from),
        "shared_scan" => {
            app.tab = Tab::Skip;
            let mut roots = Vec::new();
            for j in &app.cfg.jobs {
                roots.extend(editor::roots(&j.selection()));
            }
            if roots.is_empty() {
                return Err("no jobs with folders".into());
            }
            editor::spawn_scan(app, ctx, roots, super::TypesFor::Shared);
            Ok(json!("scanning"))
        }
        "shared_set" => {
            // Text is split at commas, except for paths.
            let list = |k: &str| -> Result<Option<Vec<String>>, String> {
                match body.get(k) {
                    Some(Value::String(t)) if k != "paths" && !t.is_empty() => Ok(Some(
                        t.split(',').map(str::trim).filter(|x| !x.is_empty()).map(str::to_owned).collect(),
                    )),
                    None => Ok(None),
                    Some(Value::Array(a)) => a
                        .iter()
                        .map(|v| v.as_str().map(str::to_owned).ok_or(format!("'{k}' must be text")))
                        .collect::<Result<Vec<_>, _>>()
                        .map(Some),
                    Some(Value::String(t)) if t.is_empty() => Ok(Some(Vec::new())),
                    Some(Value::String(t)) => Ok(Some(vec![t.clone()])),
                    Some(_) => Err(format!("'{k}' must be text")),
                }
            };
            let mut s = app.cfg.skip.clone();
            if let Some(v) = list("types")? {
                s.types = v;
            }
            if let Some(v) = list("exclude")? {
                s.exclude = v;
            }
            if let Some(v) = list("paths")? {
                s.paths = v;
            }
            if let Some(m) = body.get("max_size").and_then(Value::as_str) {
                s.max_size = match m.trim() {
                    "" | "none" => None,
                    x => Some(btu_core::ignore::parse_size(x).ok_or(format!("can't read size '{x}'"))?),
                };
            }
            s.validate()?;
            app.shared.set(&s);
            app.tab = Tab::Skip;
            Ok(json!("set; saved on the next frame"))
        }
        "drop_files" => {
            let paths = match arg(body, "paths")? {
                Value::Array(a) => a.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
                Value::String(t) => vec![t.clone()],
                _ => return Err("'paths' must be text or a list".into()),
            };
            app.drops.extend(paths);
            ctx.request_repaint();
            Ok(json!("dropped"))
        }
        "settings_set" => {
            if let Some(v) = body.get("win_e_tab") {
                let p = match v.as_str() {
                    Some("next") => crate::settings::NewTabPlace::NextToCurrent,
                    Some("end") => crate::settings::NewTabPlace::End,
                    _ => return Err("'win_e_tab' must be next or end".into()),
                };
                return super::prefs::set_win_e_tab(app, p).map(|()| json!(v));
            }
            if let Some(v) = body.get("win_e") {
                let on = v.as_bool().ok_or("'win_e' must be true or false")?;
                return super::prefs::set_win_e(app, on).map(|m| json!(m));
            }
            let on = arg(body, "always_admin")?
                .as_bool()
                .ok_or("'always_admin' must be true or false")?;
            super::prefs::set_always_admin(app, on).map(|m| json!(m))
        }
        "restore_verify" => {
            let on = arg(body, "on")?.as_bool().ok_or("'on' must be true or false")?;
            super::prefs::set_verify_restore(app, on).map(|()| json!(on))
        }
        "service" => super::prefs::service_action(app, arg_str(body, "action")?).map(|m| json!(m)),
        "files_pane" => {
            let ed = app.editor.as_mut().ok_or("no job editor is open")?;
            Ok(ed.files_pane())
        }
        "tree_tick" => {
            let ed = app.editor.as_mut().ok_or("no job editor is open")?;
            let on = arg(body, "on")?.as_bool().ok_or("'on' must be true or false")?;
            ed.tick(arg_str(body, "path")?, on);
            Ok(json!({ "sources": ed.sel.sources, "skip": ed.sel.skip }))
        }
        "tree_open" => {
            let ed = app.editor.as_mut().ok_or("no job editor is open")?;
            let open = body.get("open").and_then(Value::as_bool).unwrap_or(true);
            ed.tree_open(arg_str(body, "path")?, open);
            if let Some(f) = body.get("files").and_then(Value::as_bool) {
                ed.set_show_files(f);
            }
            Ok(json!(open))
        }
        "restore_open" => {
            app.restore.repo = arg_str(body, "repo")?.to_string();
            app.tab = Tab::Restore;
            if archive_view::is_backup_file(&app.restore.repo) {
                let p = std::path::PathBuf::from(app.restore.repo.trim());
                app.restore.show_archive(&p)?;
                return Ok(json!("opened"));
            }
            restore::load(app, ctx);
            Ok(json!("opening (use wait)"))
        }
        "restore_select" if app.restore.archive.is_some() => {
            let id = arg(body, "id")?.as_u64().ok_or("'id' must be a number")? as u32;
            let av = app.restore.archive.as_mut().expect("checked");
            if !av.versions.iter().any(|v| v.id == id) {
                return Err(format!("the file has no backup #{id}"));
            }
            av.select(id);
            Ok(json!(id))
        }
        "restore_cd" | "restore_pick" if app.restore.archive.is_some() => {
            let p = arg_str(body, "path")?.replace('/', "\\").trim_matches('\\').to_string();
            let av = app.restore.archive.as_mut().expect("checked");
            if cmd == "restore_cd" {
                av.go(&p);
            }
            av.pick = p.clone();
            Ok(json!(p))
        }
        "restore_start" if app.restore.archive.is_some() => {
            let pick = app.restore.archive.as_ref().expect("checked").pick.clone();
            archive_view::start_restore(app, ctx, &pick).map(Value::from)
        }
        "restore_image" if app.restore.archive.is_some() => {
            archive_view::start_image(app, ctx, std::path::PathBuf::from(arg_str(body, "file")?));
            Ok(json!("writing (use wait)"))
        }
        "restore_image" => Err("open a .btu backup file first".into()),
        "restore_disks" => btu_jobs::newpart::disks().map(|d| {
            json!(d.iter().map(|d| json!({
                "number": d.number, "name": d.name, "size": d.size, "free": d.free, "style": d.style,
                "bus": d.bus, "system": d.system, "readonly": d.readonly, "offline": d.offline,
            })).collect::<Vec<_>>())
        }),
        "restore_new_partition" if app.restore.archive.is_some() => {
            let disk = arg(body, "disk")?.as_u64().ok_or("'disk' must be a number")? as u32;
            let size = match body.get("size") {
                Some(Value::Number(n)) => n.as_u64().ok_or("'size' must be bytes")?,
                Some(Value::String(s)) => btu_core::ignore::parse_size(s).ok_or("bad size")?,
                _ => return Err("'size' is required (bytes or 20GiB)".into()),
            };
            archive_view::start_new_partition(app, ctx, disk, size);
            Ok(json!("restoring (use wait)"))
        }
        "restore_over" if app.restore.archive.is_some() => {
            archive_view::start_over(app, ctx, arg_str(body, "root")?.to_string());
            Ok(json!("restoring (use wait)"))
        }
        "restore_new_partition" | "restore_over" => Err("open a .btu backup file first".into()),
        "restore_mount" | "restore_unmount" => {
            let av = app.restore.archive.as_mut().ok_or("open a .btu backup file first")?;
            let id = av.selected.ok_or("select a backup first")?;
            let part = av.part;
            let action = match (cmd, av.mounted(id, Some(part))) {
                ("restore_mount", None) => archive_view::DriveAction::Mount(id, part),
                ("restore_mount", Some(r)) => return Ok(json!(r.letter)),
                (_, Some(r)) => archive_view::DriveAction::Unmount(r.clone()),
                (_, None) => return Err(format!("backup #{id} is not mounted")),
            };
            archive_view::drive_action(app, ctx, action);
            Ok(json!("started (use wait)"))
        }
        "restore_part" => {
            let av = app.restore.archive.as_mut().ok_or("open a .btu backup file first")?;
            let v = av.versions.iter().find(|v| Some(v.id) == av.selected).ok_or("select a backup first")?;
            let i = arg(body, "index")?.as_u64().ok_or("'index' must be a number")? as usize;
            if v.parts.get(i).is_none_or(|p| p.kind != btu_core::archive::PartKind::Volume) {
                return Err(format!("part {i} is not a partition with files"));
            }
            av.select_part(i);
            Ok(json!(i))
        }
        "restore_disk_panel" => {
            let av = app.restore.archive.as_mut().ok_or("open a .btu backup file first")?;
            let v = av.versions.iter().find(|v| Some(v.id) == av.selected).ok_or("select a backup first")?;
            let on = body.get("on").and_then(Value::as_bool).unwrap_or(true);
            av.whole = on.then(|| archive_view::Whole::for_disk(ctx, v));
            Ok(json!(on))
        }
        "restore_disk" if app.restore.archive.is_some() => {
            let av = app.restore.archive.as_ref().expect("checked");
            let v = av.versions.iter().find(|v| Some(v.id) == av.selected).ok_or("select a backup first")?;
            let disk = match body.get("disk").and_then(Value::as_str) {
                Some(d) => d.to_string(),
                None => v.whole_disks().next().ok_or("the backup holds no whole disk")?.id.clone(),
            };
            let job = match (body.get("target"), body.get("file").and_then(Value::as_str)) {
                (_, Some(f)) => archive_view::WholeJob::DiskImage { disk, file: std::path::PathBuf::from(f) },
                (Some(t), None) => archive_view::WholeJob::Disk {
                    disk,
                    target: t.as_u64().ok_or("'target' must be a disk number")? as u32,
                    layout: if body.get("fit").and_then(Value::as_bool).unwrap_or(false) {
                        btu_jobs::newpart::Layout::Fit
                    } else {
                        btu_jobs::newpart::Layout::Original
                    },
                },
                _ => return Err("'target' (a disk number) or 'file' (an .img) is required".into()),
            };
            archive_view::start_disk(app, ctx, job);
            Ok(json!("restoring (use wait)"))
        }
        "restore_disk" => Err("open a .btu backup file first".into()),
        "restore_partition_panel" => {
            let av = app.restore.archive.as_mut().ok_or("open a .btu backup file first")?;
            let on = body.get("on").and_then(Value::as_bool).unwrap_or(true);
            av.whole = on.then(|| archive_view::Whole::new(ctx));
            Ok(json!(on))
        }
        "verify" if app.restore.archive.is_some() => {
            let path = app.restore.archive.as_ref().expect("checked").path.clone();
            let full = body.get("full").and_then(Value::as_bool).unwrap_or(false);
            archive_view::check_file(app, ctx, path, full);
            Ok(json!("check started (use wait)"))
        }
        "restore_select" => {
            let i = arg(body, "index")?.as_u64().ok_or("'index' must be a number")? as usize;
            if i >= app.restore.snaps.len() {
                return Err(format!("there are {} snapshots", app.restore.snaps.len()));
            }
            app.restore.select(Some(i));
            Ok(json!(app.restore.snaps[i].0))
        }
        "restore_cd" | "restore_pick" => {
            let p = arg_str(body, "path")?.replace('\\', "/").trim_matches('/').to_string();
            if cmd == "restore_cd" {
                app.restore.cwd = p.clone();
            }
            app.restore.pick = p.clone();
            Ok(json!(p))
        }
        "restore_target" => {
            app.restore.target = arg_str(body, "path")?.to_string();
            Ok(json!(app.restore.target))
        }
        "restore_start" => restore::start_restore(app, ctx).map(Value::from),
        "test_restore" => restore::start_test(app, ctx).map(Value::from),
        "verify" => {
            let repo = app.restore.loaded_repo.clone().ok_or("open a backup destination first")?;
            let full = body.get("full").and_then(Value::as_bool).unwrap_or(false);
            restore::verify_repo(app, ctx, repo, full);
            Ok(json!("check started (use wait)"))
        }
        "dest_select" => {
            let name = arg_str(body, "job")?;
            let j = app.cfg.jobs.iter().find(|j| j.name.eq_ignore_ascii_case(name)).ok_or_else(|| format!("no job called '{name}'"))?;
            app.backups.selected = Some(j.name.clone());
            app.backups.picked.clear();
            app.backups.confirm = false;
            Ok(json!(j.name))
        }
        "dest_pick" => {
            let ids = body.get("ids").and_then(Value::as_array).ok_or("'ids' (a list) is required")?;
            app.backups.picked = ids.iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
            app.backups.confirm = false;
            Ok(json!(app.backups.picked.len()))
        }
        "dest_act" => {
            let name = app.backups.selected.clone().ok_or("no job selected")?;
            let j = app.cfg.jobs.iter().find(|j| j.name == name).cloned().ok_or("no job selected")?;
            let a = match arg_str(body, "act")? {
                "read" => backups::Act::Read,
                "check" => backups::Act::Check(false),
                "full_check" => backups::Act::Check(true),
                "delete" => backups::Act::Delete,
                "reclaim" => backups::Act::Reclaim,
                other => return Err(format!("unknown act '{other}' (read, check, full_check, delete, reclaim)")),
            };
            backups::act_on(app, ctx, &j, a).map(Value::from)
        }
        "map_scan" => {
            app.map.root_path = arg_str(body, "path")?.to_string();
            app.tab = Tab::Map;
            map::start_scan(app, ctx).map(Value::from)
        }
        "map_zoom" => {
            let names: Vec<String> = match arg(body, "path")? {
                Value::Array(a) => a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect(),
                Value::String(s) => s.split(['/', '\\']).filter(|p| !p.is_empty()).map(str::to_owned).collect(),
                _ => return Err("'path' must be a list of folder names or a / path".into()),
            };
            let root = app.map.root.as_ref().ok_or("scan something first")?;
            let mut node = root;
            let mut zoom = Vec::new();
            for n in &names {
                let i = node
                    .children
                    .iter()
                    .position(|c| c.dir && c.name.eq_ignore_ascii_case(n))
                    .ok_or_else(|| format!("no folder '{n}' here"))?;
                zoom.push(i);
                node = &node.children[i];
            }
            app.map.reveal(zoom);
            Ok(json!(names))
        }
        "menu" => {
            let action = arg_str(body, "action")?;
            let r = if let Some(name) = body.get("job").and_then(Value::as_str) {
                let act = menu::JobAct::parse(action)
                    .ok_or_else(|| format!("no job action '{action}'; use run, edit, toggle or open_dest"))?;
                menu::Request::Job(name.to_string(), act)
            } else {
                let path = arg_str(body, "path")?;
                let act = menu::PathAct::parse(action).ok_or_else(|| {
                    format!("no action '{action}'; use open, reveal, copy, map, sizes, skip or unskip")
                })?;
                menu::Request::Path(path.to_string(), act)
            };
            menu::apply(app, ctx, r).map(Value::from)
        }
        "commander_open" => {
            app.tab = Tab::Commander;
            let to = body.get("path").and_then(Value::as_str).filter(|p| !p.is_empty()).map(str::to_string);
            commander::apply(app, ctx, commander::Act::Navigate(to))?;
            Ok(json!(app.commander.folder))
        }
        "commander_rows" => Ok(commander::rows_json(app, ctx)),
        "commander_select" => {
            let paths = match arg(body, "paths")? {
                Value::Array(a) => a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect(),
                Value::String(p) => p.split('|').map(str::to_string).collect(),
                _ => return Err("'paths' must be a list".into()),
            };
            app.commander.select(paths);
            Ok(json!(app.commander.selected))
        }
        "commander_key" => {
            let k = arg_str(body, "key")?;
            let n = commander::Nav::parse(k).ok_or_else(|| format!("no commander key '{k}'"))?;
            let shift = body.get("shift").and_then(Value::as_bool).unwrap_or(false);
            commander::press(app, ctx, n, shift)
        }
        "commander_act" => {
            let act = commander::parse_act(body)?;
            commander::apply(app, ctx, act).map(Value::from)
        }
        "menu_items" => {
            let path = arg_str(body, "path")?;
            let dir = btu_shell::disk_path(path).is_dir();
            let n = menu::same_path_key(path);
            let skipped = app.cfg.skip.paths.iter().any(|p| menu::same_path_key(p) == n);
            Ok(json!(menu::path_items(dir, skipped).into_iter().map(|a| a.label(dir)).collect::<Vec<_>>()))
        }
        "map_tab" => {
            app.map.tab = match arg_str(body, "tab")? {
                "all" => map::MapTab::All,
                "largest" => map::MapTab::Largest,
                t => return Err(format!("no map tab '{t}'; use all or largest")),
            };
            Ok(Value::Null)
        }
        "clean_scan" => {
            app.tab = Tab::Clean;
            let drives = match body.get("drives").and_then(Value::as_str) {
                Some(d) => {
                    let mut v = Vec::new();
                    for x in d.split([',', ' ']).map(|x| x.trim().trim_end_matches(['\\', ':'])) {
                        match x.chars().next() {
                            None => {}
                            Some(c) if x.len() == 1 && c.is_ascii_alphabetic() => v.push(c),
                            _ => return Err(format!("drives takes letters such as C,D, not '{x}'")),
                        }
                    }
                    Some(v)
                }
                None => None,
            };
            clean::start_scan(app, ctx, drives).map(Value::from)
        }
        "clean_page" => {
            app.tab = Tab::Clean;
            app.clean.page = match arg_str(body, "page")? {
                "overview" => clean::Page::Overview,
                "browse" if app.clean.preview.is_some() => clean::Page::Browse,
                "results" if app.clean.report.is_some() => clean::Page::Results,
                "browse" => return Err("look for junk first (clean_scan)".into()),
                "results" => return Err("nothing has been deleted yet".into()),
                p => return Err(format!("no cleanup page '{p}'; use overview, browse or results")),
            };
            Ok(Value::Null)
        }
        "clean_select" => {
            let id = arg_str(body, "id")?.to_string();
            let on = arg(body, "on")?.as_bool().ok_or("'on' must be true or false")?;
            let p = app.clean.preview.as_ref().ok_or("look for junk first (clean_scan)")?;
            if !p.groups.iter().any(|g| g.id == id) {
                return Err(format!("no cleanup group '{id}'"));
            }
            if on {
                app.clean.selected.insert(id);
            } else {
                app.clean.selected.remove(&id);
            }
            let (n, bytes) = app.clean.chosen();
            Ok(json!({ "files": n, "bytes": bytes }))
        }
        "clean_delete" => {
            if body.get("confirm").and_then(Value::as_bool) != Some(true) {
                return Err("deleting needs confirm=true".into());
            }
            clean::start_delete(app, ctx).map(Value::from)
        }
        "toast_view_log" => {
            let link = app.toast_link.take().ok_or("the message has no View log link")?;
            app.toast = None;
            app.view_runs(link.runs);
            Ok(json!("log"))
        }
        "log_show" => {
            app.log_repo_view = true;
            app.log_repo = arg_str(body, "repo")?.to_string();
            app.tab = Tab::Log;
            let repo = PathBuf::from(&app.log_repo);
            app.spawn(ctx, "Reading log", None, move |_, _| super::Done::Log(super::read_log(&repo)));
            Ok(json!("reading (use wait)"))
        }
        "agent" => {
            let on = arg(body, "on")?.as_bool().ok_or("'on' must be true or false")?;
            app.set_agent(on);
            Ok(json!({ "agent": on }))
        }
        "cancel" => match &app.task {
            Some(t) => {
                t.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                if let Some(sp) = &t.scan {
                    sp.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                Ok(json!("cancel requested"))
            }
            None => Ok(json!("nothing running")),
        },
        "stop_job" => {
            let name = arg_str(body, "name")?;
            Ok(json!(btu_jobs::runner::stop_job(name)))
        }
        "key" => {
            // A key press through egui's input, as the keyboard sends it:
            // key=F2, key=n ctrl=true shift=true, key=c ctrl=true (copy).
            let name = arg_str(body, "key")?;
            let flag = |k: &str| body.get(k).and_then(|v| v.as_str().map(|s| s == "true").or(v.as_bool())).unwrap_or(false);
            let m = egui::Modifiers { ctrl: flag("ctrl"), command: flag("ctrl"), shift: flag("shift"), alt: flag("alt"), mac_cmd: false };
            let key = egui::Key::from_name(name).ok_or_else(|| format!("no key '{name}'"))?;
            let ev = if m.command && key == egui::Key::C {
                vec![egui::Event::Copy]
            } else if (m.command && key == egui::Key::X) || (m.shift && key == egui::Key::Delete) {
                // Shift+Del arrives as Cut too, as winit sends it on Windows.
                vec![egui::Event::Cut]
            } else if m.command && key == egui::Key::V {
                app.paste_key = true;
                vec![]
            } else {
                vec![
                    egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: m },
                    egui::Event::Key { key, physical_key: None, pressed: false, repeat: false, modifiers: m },
                ]
            };
            app.injected.push_back(ev);
            ctx.request_repaint();
            Ok(json!(name))
        }
        "type_text" => {
            app.injected.push_back(vec![egui::Event::Text(arg_str(body, "text")?.to_string())]);
            ctx.request_repaint();
            Ok(json!("typed"))
        }
        "pointer_click" => {
            // A real click, in points, through egui's input: for checking
            // menus and other things only the mouse reaches.
            let num = |k: &str| body.get(k).and_then(Value::as_f64).ok_or_else(|| format!("'{k}' must be a number"));
            let pos = egui::pos2(num("x")? as f32, num("y")? as f32);
            let button = match body.get("button").and_then(Value::as_str).unwrap_or("left") {
                "left" => egui::PointerButton::Primary,
                "right" => egui::PointerButton::Secondary,
                b => return Err(format!("no button '{b}'; use left or right")),
            };
            let press = |pressed| egui::Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            app.injected.push_back(vec![egui::Event::PointerMoved(pos)]);
            let times = if body.get("double").and_then(Value::as_bool) == Some(true) { 2 } else { 1 };
            for _ in 0..times {
                app.injected.push_back(vec![press(true)]);
                app.injected.push_back(vec![press(false)]);
            }
            ctx.request_repaint();
            Ok(json!("clicked"))
        }
        "pointer_drag" => {
            // Press at x,y, move to x2,y2 in `steps` frames, release.
            let num = |k: &str| body.get(k).and_then(Value::as_f64).ok_or_else(|| format!("'{k}' must be a number"));
            let from = egui::pos2(num("x")? as f32, num("y")? as f32);
            let to = egui::pos2(num("x2")? as f32, num("y2")? as f32);
            let steps = body.get("steps").and_then(Value::as_u64).unwrap_or(10).clamp(1, 200);
            let press = |pos, pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            app.injected.push_back(vec![egui::Event::PointerMoved(from)]);
            app.injected.push_back(vec![press(from, true)]);
            for i in 1..=steps {
                let p = from + (to - from) * (i as f32 / steps as f32);
                app.injected.push_back(vec![egui::Event::PointerMoved(p)]);
            }
            app.injected.push_back(vec![press(to, false)]);
            ctx.request_repaint();
            Ok(json!("dragged"))
        }
        "quit" => {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            Ok(json!("closing"))
        }
        "" => Err("'cmd' is required; try cmd=help".into()),
        other => Err(format!("unknown command '{other}'; try help")),
    }
}

fn state(app: &App) -> Value {
    let now = now_secs();
    let tab = match app.tab {
        Tab::Home => "home",
        Tab::Files => "files",
        Tab::Dashboard => "dashboard",
        Tab::Commander => "commander",
        Tab::Jobs => "jobs",
        Tab::Skip => "skip",
        Tab::Schedule => "schedule",
        Tab::Restore => "restore",
        Tab::Destinations => "destinations",
        Tab::Map => "map",
        Tab::Clean => "clean",
        Tab::Log => "log",
        Tab::Settings => "settings",
        Tab::Drives => "drives",
        Tab::Disks => "disks",
    };
    let c = &app.clean;
    let per_group = c.per_group();
    let clean = json!({
        "page": c.page.as_str(),
        "groups": c.preview.as_ref().map(|p| p.groups.iter().enumerate().map(|(i, g)| json!({
            "id": g.id, "name": g.name, "files": g.files.len(), "bytes": g.bytes,
            "recent": g.recent, "unreadable": g.unreadable, "refused": g.refused,
            "filtered": g.filtered, "min_age_hours": g.min_age_hours,
            "roots": g.roots.iter().map(|r| btu_clean::display(r)).collect::<Vec<_>>(),
            "selected": c.selected.contains(&g.id),
            "ticked_files": per_group.get(i).map_or(0, |x| x.0),
            "ticked_bytes": per_group.get(i).map_or(0, |x| x.1),
        })).collect::<Vec<_>>()),
        "chosen": { "files": c.chosen().0, "bytes": c.chosen().1 },
        "confirm_open": c.confirm,
        "report": c.report.as_ref().map(|r| json!({
            "summary": r.summary(), "deleted": r.deleted, "bytes": r.bytes, "dirs": r.dirs,
            "in_use": r.in_use, "changed": r.changed, "refused": r.refused, "failed": r.failed,
            "entries": r.entries.len(),
        })),
    });
    let jobs: Vec<Value> = app
        .cfg
        .jobs
        .iter()
        .map(|j| {
            let (_, health) = job_health(j, &app.state, now);
            json!({
                "name": j.name,
                "kind": j.kind.as_str(),
                "enabled": j.enabled,
                "schedule": j.schedule.to_string(),
                "schedule_words": j.schedule.describe(),
                "next_run": btu_jobs::next_run(j, &app.state, now).map(btu_core::time::format),
                "shared_skip": j.shared_skip,
                "exclude": j.exclude,
                "sources": j.sources,
                "skip": j.skip,
                "skip_types": j.skip_types,
                "destination": j.destination,
                "compression": j.compression.map(btu_core::Compression::as_str),
                "full_every": j.full_every,
                "backup_file": (j.kind == btu_jobs::Kind::Partition).then(|| j.backup_file().display().to_string()),
                "image_all_sectors": j.image_all_sectors,
                "split_files": j.split_files,
                "piece_mb": j.piece_mb,
                "vss": j.vss.as_str(),
                "health": health,
                "last": app.state.last.get(&j.name).map(|r| json!({"ok": r.ok, "summary": r.summary, "started": r.started, "finished": r.finished, "warnings": r.warnings, "unreadable": r.unreadable})),
            })
        })
        .collect();
    let task = app.task.as_ref().map(|t| {
        json!({ "title": t.title, "status": *t.status.lock().expect("status lock") })
    });
    let r = &app.restore;
    let restore = json!({
        "repo": r.repo,
        "loaded": r.loaded_repo,
        "snapshots": r.snaps.iter().map(|(id, s)| json!({
            "id": id, "time": btu_core::time::format(s.time), "source": s.source,
            "files": s.files, "bytes": s.bytes, "skipped": s.errors.len(),
            "is_partition": s.is_partition(), "is_image": s.is_image(),
            "blocks": s.image.as_ref().map(|i| i.block_count()),
            "image_file": s.container(),
        })).collect::<Vec<_>>(),
        "selected": r.selected,
        "cwd": r.cwd,
        "listing": r.selected.map(|sel| {
            r.children.get(&r.cwd).map(|ix| ix.iter().map(|&i| {
                let e = &r.snaps[sel].1.entries[i];
                json!({ "path": e.path, "dir": e.kind == btu_core::snapshot::Kind::Dir, "size": e.size })
            }).collect::<Vec<_>>()).unwrap_or_default()
        }),
        "pick": r.pick,
        "target": r.target,
        "archive": r.archive.as_ref().map(|a| json!({
            "path": a.path,
            "file_bytes": a.file_bytes,
            "versions": a.versions.iter().map(|v| json!({
                "id": v.id, "full": v.full, "time": btu_core::time::format(v.time),
                "data_bytes": v.data_bytes, "added_bytes": v.added_bytes, "source": v.partition.mount,
                "mounted": a.mounted(v.id, None).map(|m| m.letter.clone()),
                "contents": archive_view::contents(v),
                "parts": v.parts.iter().map(|p| json!({
                    "kind": p.kind, "name": p.name(), "offset": p.partition.offset, "size": p.total_bytes,
                    "data_bytes": p.data_bytes, "filesystem": p.partition.filesystem,
                })).collect::<Vec<_>>(),
                "disks": v.disks.iter().map(|d| json!({
                    "id": d.id, "number": d.number, "style": d.style, "size": d.size, "complete": d.complete,
                })).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
            "selected": a.selected,
            "part": a.part,
            "whole": a.whole.as_ref().map(|w| json!({
                "disk_mode": w.mode == archive_view::WholeMode::Disk, "target": w.sel.as_ref().map(|t| format!("{t:?}")), "armed": w.armed,
                "layout": w.layout,
            })),
            "cwd": a.cwd,
            "listing": a.entries.as_ref().ok().map(|es| es.iter().map(|e| json!({
                "name": e.name, "dir": e.dir, "size": e.size, "modified": e.modified,
            })).collect::<Vec<_>>()),
            "error": a.entries.as_ref().err(),
            "pick": a.pick,
        })),
    });
    let m = &app.map;
    let map = match &m.root {
        None => json!({ "root_path": m.root_path, "scanned": false }),
        Some(root) => {
            let mut node = root;
            let mut path = vec![root.name.clone()];
            for &i in m.selected.iter().flatten() {
                if let Some(c) = node.children.get(i) {
                    node = c;
                    path.push(c.name.clone());
                }
            }
            json!({
                "root_path": m.root_path,
                "scanned": true,
                "path": path,
                "bytes": node.bytes,
                "files": node.files,
                "by_category": {
                    "irreplaceable": node.by_category[0], "rebuildable": node.by_category[1],
                    "junk": node.by_category[2], "other": node.by_category[3],
                },
                "children": node.children.iter().take(30).map(|c| json!({
                    "name": c.name, "dir": c.dir, "bytes": c.bytes, "category": c.dominant().as_str(),
                })).collect::<Vec<_>>(),
            })
        }
    };
    json!({
        "tab": tab,
        "task": task,
        "toast": toast_json(app),
        "config": app.store.config_path,
        "config_error": app.cfg_error,
        "jobs": jobs,
        "editor": app.editor.as_ref().map(|e| e.state()),
        "shared_skip": {
            "saved": app.cfg.skip,
            "error": app.shared.error(),
            "found_types": app.shared.found.as_ref().map(|f| f.len()),
        },
        "picker_open": app.picker.is_some(),
        "agent": app.agent.is_some(),
        "elevated": app.prefs.elevated,
        "always_admin": crate::settings::Settings::load(&app.store).always_admin,
        "win_e": crate::settings::Settings::load(&app.store).win_e,
        "win_e_tab": crate::settings::Settings::load(&app.store).win_e_tab,
        "win_e_runs": crate::winkey::current(),
        "verify_restore": app.prefs.settings.as_ref().map_or_else(|| crate::settings::Settings::load(&app.store).verify_restore, |s| s.verify_restore),
        "service": crate::service::status().map(|s| s.describe()),
        "restore": restore,
        "destinations": backups::state_json(app),
        "map": map,
        "clean": clean,
        "log_chars": app.log_text.len(),
        "log_repo_view": app.log_repo_view,
        "log_focus": app.log_focus.iter().map(|(n, t)| json!({ "job": n, "started": t })).collect::<Vec<_>>(),
        "perf": {
            "renderer": app.perf.renderer,
            "ui_ms": app.perf.ui_ms,
            "frame_ms": app.perf.frame_ms,
            "frames": app.perf.frames,
            "bench_ms": app.perf.bench_summary().map(|[m, p90, max]| json!({"median": m, "p90": p90, "max": max})),
        },
    })
}

/// Save a PNG of the window. Replies once the frame has been captured.
fn screenshot(app: &App, ctx: &egui::Context, body: &Value, reply: Sender<Value>) {
    let path = match arg_str(body, "path") {
        Ok(p) => PathBuf::from(p),
        Err(e) => {
            let _ = reply.send(err(e));
            return;
        }
    };
    let _ = app;
    let ctx2 = ctx.clone();
    ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::ScreenshotCallback::new(
        move |img| {
            let r = save_png(&path, img.size[0] as u32, img.size[1] as u32, &img.pixels);
            let _ = reply.send(match r {
                Ok(()) => ok(json!(path)),
                Err(e) => err(e),
            });
            ctx2.request_repaint();
        },
    )));
    ctx.request_repaint();
}

fn save_png(path: &Path, w: u32, h: u32, pixels: &[egui::Color32]) -> Result<(), String> {
    let file = std::fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    let mut data = Vec::with_capacity(pixels.len() * 4);
    for p in pixels {
        data.extend_from_slice(&p.to_srgba_unmultiplied());
    }
    writer.write_image_data(&data).map_err(|e| e.to_string())
}
