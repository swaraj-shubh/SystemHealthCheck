//! Storage Manager: see free space, analyze what uses it (folders, largest
//! files, file types) and reclaim it (trash, caches, APT cache, journal).
//! Scans are explicit; nothing is deleted without a confirmation.

use crate::ui::state::{AppState, Event};
use crate::ui::widgets::{self, hbox, label, set_usage, usage_bar, vbox, Page};
use adw::prelude::*;
use gtk::{gio, glib};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use systemhealthcheck::diagnostics::registry;
use systemhealthcheck::diagnostics::runner::{Params, RunControl};
use systemhealthcheck::storage_manager::{self as sm, Analysis, Entry};
use systemhealthcheck::util::{fmt_bytes, fmt_time};

type ScanFn = Rc<dyn Fn(PathBuf)>;
/// Finished scans, oldest first. Browsing inside one of them is instant.
type Cache = Rc<RefCell<Vec<sm::Tree>>>;

async fn ask(state: &Rc<AppState>, title: &str, body: &str, action: &str) -> bool {
    let d = adw::AlertDialog::new(Some(title), Some(body));
    d.add_response("cancel", "Cancel");
    d.add_response("go", action);
    d.set_response_appearance("go", adw::ResponseAppearance::Destructive);
    d.set_default_response(Some("cancel"));
    d.set_close_response("cancel");
    let win = state.window.borrow().clone();
    d.choose_future(win.as_ref()).await == "go"
}

fn name_of(p: &Path) -> String {
    p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned())
}

fn row(title: &str, subtitle: &str, icon: &str) -> adw::ActionRow {
    let r = adw::ActionRow::new();
    r.set_title(&glib::markup_escape_text(title));
    r.set_subtitle(&glib::markup_escape_text(subtitle));
    r.set_title_lines(1);
    r.set_subtitle_lines(1);
    r.add_prefix(&gtk::Image::from_icon_name(icon));
    r
}

fn list() -> gtk::ListBox {
    let l = gtk::ListBox::new();
    l.add_css_class("boxed-list");
    l.set_selection_mode(gtk::SelectionMode::None);
    l
}

/// Trash button: confirm, move to the desktop trash (recoverable), then redraw.
fn trash_button(state: &Rc<AppState>, e: &Entry, rescan: &ScanFn, cur: &Rc<RefCell<PathBuf>>, cache: &Cache) -> gtk::Button {
    let b = widgets::icon_button("user-trash-symbolic", "Move to Trash");
    b.set_valign(gtk::Align::Center);
    let (st, path, rescan, cur, size) = (state.clone(), e.path.clone(), rescan.clone(), cur.clone(), e.size);
    let cache = cache.clone();
    b.connect_clicked(move |_| {
        let (st, path, rescan, cur, cache) = (st.clone(), path.clone(), rescan.clone(), cur.clone(), cache.clone());
        glib::spawn_future_local(async move {
            let body = format!("{}\n\nIt frees about {} once the Trash is emptied. You can restore it from the Trash until then.", path.display(), fmt_bytes(size));
            if !ask(&st, "Move to Trash?", &body, "Move to Trash").await {
                return;
            }
            match gio::File::for_path(&path).trash(None::<&gio::Cancellable>) {
                Ok(()) => {
                    cache.borrow_mut().iter_mut().for_each(|t| t.remove(&path));
                    st.toast(&format!("Moved {} to Trash", name_of(&path)));
                }
                Err(e) => st.toast(&format!("Could not trash {}: {e}", name_of(&path))),
            }
            let c = cur.borrow().clone();
            rescan(c);
        });
    });
    b
}

pub fn build(state: &Rc<AppState>) -> gtk::Widget {
    let page = Page::new(state, "Storage Manager", "See what uses your disk space, then clean it up safely", &[]);
    let ov = &page.overview;

    // ---- Disk space ----
    ov.append(&widgets::section("Disk space"));
    let fs_box = vbox(8);
    ov.append(&fs_box);
    let fsb = fs_box.clone();
    state.subscribe(move |e| {
        let Event::Sample(s) = e else { return };
        if !fsb.is_mapped() {
            return;
        }
        widgets::clear(&fsb);
        for f in &s.filesystems {
            let c = vbox(4);
            c.add_css_class("card");
            c.add_css_class("sp-card");
            let top = hbox(8);
            let t = label(&format!("{}  ({})", f.mountpoint, f.source), &["heading"]);
            t.set_hexpand(true);
            top.append(&t);
            top.append(&label(&format!("{} used of {} · {} free", fmt_bytes(f.used), fmt_bytes(f.used + f.avail), fmt_bytes(f.avail)), &["dim-label"]));
            let bar = usage_bar();
            set_usage(&bar, f.used_pct());
            c.append(&top);
            c.append(&bar);
            fsb.append(&c);
        }
    });

    // ---- Analyze ----
    ov.append(&widgets::section("Analyze"));
    ov.append(&label("Pick a folder and scan it. Click a folder to drill down. Folders already scanned open instantly; press Rescan for fresh numbers. Scans stay on one filesystem and never follow symlinks.", &["dim-label"]));
    let cur = Rc::new(RefCell::new(PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into()))));
    let bar = hbox(6);
    let path_lbl = label(&cur.borrow().display().to_string(), &["mono"]);
    path_lbl.set_hexpand(true);
    path_lbl.set_selectable(true);
    let back = widgets::icon_button("go-previous-symbolic", "Back");
    let forward = widgets::icon_button("go-next-symbolic", "Forward");
    back.set_sensitive(false);
    forward.set_sensitive(false);
    let history = Rc::new(RefCell::new(sm::History::default()));
    let up = widgets::icon_button("go-up-symbolic", "Parent folder");
    let home = gtk::Button::with_label("Home");
    let root = gtk::Button::with_label("/");
    let choose = gtk::Button::with_label("Choose folder…");
    let scan_btn = widgets::pill_button("Scan", true);
    let stop = gtk::Button::with_label("Stop");
    stop.set_sensitive(false);
    let spin = adw::Spinner::new();
    spin.set_visible(false);
    for w in [back.upcast_ref::<gtk::Widget>(), forward.upcast_ref(), up.upcast_ref(), home.upcast_ref(), root.upcast_ref(), choose.upcast_ref(), scan_btn.upcast_ref(), stop.upcast_ref(), spin.upcast_ref()] {
        bar.append(w);
    }
    ov.append(&path_lbl);
    ov.append(&bar);
    let status = label("Not scanned yet.", &["dim-label"]);
    ov.append(&status);

    ov.append(&label("By file type", &["heading"]));
    let kinds_box = vbox(4);
    ov.append(&kinds_box);
    ov.append(&label("Folders and files here", &["heading"]));
    let children_list = list();
    ov.append(&children_list);
    ov.append(&label("Largest files below this folder", &["heading"]));
    let files_list = list();
    ov.append(&files_list);

    let scan_cell: Rc<RefCell<Option<ScanFn>>> = Rc::new(RefCell::new(None));
    let active: Rc<RefCell<Option<Arc<AtomicBool>>>> = Rc::new(RefCell::new(None));

    let rescan: ScanFn = {
        let sc = scan_cell.clone();
        Rc::new(move |p| {
            if let Some(f) = sc.borrow().clone() {
                f(p);
            }
        })
    };

    let cache: Cache = Rc::default();
    let fresh = Rc::new(Cell::new(false));

    let render = {
        let (st, cur, rescan, cache) = (state.clone(), cur.clone(), rescan.clone(), cache.clone());
        let (kinds_box, children_list, files_list, status) = (kinds_box.clone(), children_list.clone(), files_list.clone(), status.clone());
        move |a: &Analysis| {
            widgets::clear(&kinds_box);
            children_list.remove_all();
            files_list.remove_all();
            status.set_text(&format!(
                "{} in {} files · scanned {}{}{}",
                fmt_bytes(a.total),
                a.files,
                fmt_time(a.scanned_at),
                if a.unreadable > 0 { format!(" · {} items unreadable (permissions)", a.unreadable) } else { String::new() },
                if a.cancelled { " · stopped, partial result" } else { "" }
            ));
            let total = a.total.max(1) as f64;
            let mut kinds: Vec<_> = a.kinds.iter().collect();
            kinds.sort_by(|x, y| y.1.cmp(x.1));
            for (k, size) in kinds {
                let r = hbox(8);
                let l = label(k.label(), &[]);
                l.set_width_chars(20);
                let b = usage_bar();
                b.set_hexpand(true);
                b.set_valign(gtk::Align::Center);
                set_usage(&b, *size as f64 / total * 100.0);
                r.append(&l);
                r.append(&b);
                r.append(&label(&fmt_bytes(*size), &["dim-label"]));
                kinds_box.append(&r);
            }
            for e in a.children.iter().take(60) {
                let icon = if e.is_dir { "folder-symbolic" } else { "text-x-generic-symbolic" };
                let r = row(&name_of(&e.path), &format!("{} · {:.1}%", fmt_bytes(e.size), e.size as f64 / total * 100.0), icon);
                let b = usage_bar();
                b.set_valign(gtk::Align::Center);
                b.set_size_request(120, -1);
                set_usage(&b, e.size as f64 / total * 100.0);
                r.add_suffix(&b);
                r.add_suffix(&trash_button(&st, e, &rescan, &cur, &cache));
                if e.is_dir {
                    r.set_activatable(true);
                    let (p, rs) = (e.path.clone(), rescan.clone());
                    r.connect_activated(move |_| rs(p.clone()));
                }
                children_list.append(&r);
            }
            for e in &a.top_files {
                let parent = e.path.parent().map(|p| p.display().to_string()).unwrap_or_default();
                let r = row(&name_of(&e.path), &parent, "text-x-generic-symbolic");
                let sz = label(&fmt_bytes(e.size), &["dim-label"]);
                sz.set_wrap(false);
                r.add_suffix(&sz);
                let open = widgets::icon_button("folder-open-symbolic", "Show containing folder");
                open.set_valign(gtk::Align::Center);
                let pp = e.path.parent().map(Path::to_path_buf).unwrap_or_default();
                open.connect_clicked(move |_| widgets::open_path(&pp));
                r.add_suffix(&open);
                r.add_suffix(&trash_button(&st, e, &rescan, &cur, &cache));
                files_list.append(&r);
            }
        }
    };
    let render = Rc::new(render);

    let scan: ScanFn = {
        let (cur, active, path_lbl, status, stop, spin, render) = (cur.clone(), active.clone(), path_lbl.clone(), status.clone(), stop.clone(), spin.clone(), render.clone());
        let (history, back, forward) = (history.clone(), back.clone(), forward.clone());
        let (cache, fresh, scan_btn) = (cache.clone(), fresh.clone(), scan_btn.clone());
        Rc::new(move |p: PathBuf| {
            if let Some(old) = active.borrow().as_ref() {
                old.store(true, Ordering::Relaxed);
            }
            let flag = Arc::new(AtomicBool::new(false));
            *active.borrow_mut() = Some(flag.clone());
            path_lbl.set_text(&p.display().to_string());
            // Back/forward set `cur` before calling, so they are not recorded again.
            let old = cur.borrow().clone();
            if old != p {
                history.borrow_mut().visit(old);
            }
            back.set_sensitive(history.borrow().can_back());
            forward.set_sensitive(history.borrow().can_forward());
            *cur.borrow_mut() = p.clone();
            let (tx, rx) = async_channel::bounded::<(Option<sm::Tree>, Analysis)>(1);
            // Newest scan first, so a rescanned subfolder wins over its parent.
            let hit = if fresh.replace(false) { None } else { cache.borrow().iter().rev().find_map(|t| t.analysis(&p)) };
            if let Some(a) = hit {
                // Delivered through the channel so rows are not rebuilt inside their own click handler.
                let _ = tx.send_blocking((None, a));
            } else {
                status.set_text("Scanning…");
                stop.set_sensitive(true);
                spin.set_visible(true);
                let f2 = flag.clone();
                std::thread::spawn(move || {
                    let tree = sm::Tree::scan(&p, &f2);
                    let a = tree.analysis(&p).unwrap_or_default();
                    let _ = tx.send_blocking((Some(tree), a));
                });
            }
            let (active, stop, spin, render, cache, scan_btn) = (active.clone(), stop.clone(), spin.clone(), render.clone(), cache.clone(), scan_btn.clone());
            glib::spawn_future_local(async move {
                let Ok((tree, a)) = rx.recv().await else { return };
                // Ignore results of scans that were superseded.
                let current = active.borrow().as_ref().is_some_and(|c| Arc::ptr_eq(c, &flag));
                if current {
                    // Stopped scans are shown but never cached.
                    if let Some(t) = tree.filter(|_| !a.cancelled) {
                        let mut c = cache.borrow_mut();
                        c.retain(|old| !old.root().starts_with(t.root()));
                        c.push(t);
                    }
                    render(&a);
                    scan_btn.set_label("Rescan");
                    stop.set_sensitive(false);
                    spin.set_visible(false);
                }
            });
        })
    };
    *scan_cell.borrow_mut() = Some(scan.clone());

    let s = scan.clone();
    let c = cur.clone();
    scan_btn.connect_clicked(move |_| {
        fresh.set(true);
        let p = c.borrow().clone();
        s(p);
    });
    let s = scan.clone();
    home.connect_clicked(move |_| s(PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into()))));
    let s = scan.clone();
    root.connect_clicked(move |_| s(PathBuf::from("/")));
    for (button, is_back) in [(&back, true), (&forward, false)] {
        let (s, c, h) = (scan.clone(), cur.clone(), history.clone());
        button.connect_clicked(move |_| {
            let here = c.borrow().clone();
            let target = if is_back { h.borrow_mut().back(here) } else { h.borrow_mut().forward(here) };
            if let Some(p) = target {
                *c.borrow_mut() = p.clone();
                s(p);
            }
        });
    }
    let (s, c) = (scan.clone(), cur.clone());
    up.connect_clicked(move |_| {
        let parent = c.borrow().parent().map(Path::to_path_buf);
        if let Some(p) = parent {
            s(p);
        }
    });
    let a2 = active.clone();
    stop.connect_clicked(move |_| {
        if let Some(f) = a2.borrow().as_ref() {
            f.store(true, Ordering::Relaxed);
        }
    });
    let (s, st) = (scan.clone(), state.clone());
    choose.connect_clicked(move |_| {
        let (s, win) = (s.clone(), st.window.borrow().clone());
        gtk::FileDialog::new().select_folder(win.as_ref(), None::<&gio::Cancellable>, move |r| {
            if let Some(p) = r.ok().and_then(|f| f.path()) {
                s(p);
            }
        });
    });

    // ---- Cleanup ----
    ov.append(&widgets::section("Cleanup"));
    ov.append(&label("Tick what to clean. Your Trash and cache are deleted directly; APT cache and journal run as administrator after a confirmation. Folders from the Analyze section go to the Trash instead, so they stay recoverable.", &["dim-label"]));
    let targets = Rc::new(sm::targets());
    let clean_list = list();
    let checks: Vec<gtk::CheckButton> = targets.iter().map(|_| gtk::CheckButton::new()).collect();
    let sizes: Vec<gtk::Label> = targets
        .iter()
        .map(|_| {
            let l = label("—", &["dim-label"]);
            l.set_wrap(false);
            l
        })
        .collect();
    for (i, t) in targets.iter().enumerate() {
        let r = adw::ActionRow::new();
        r.set_title(t.name);
        r.set_subtitle(t.description);
        checks[i].set_valign(gtk::Align::Center);
        r.add_prefix(&checks[i]);
        r.add_suffix(&sizes[i]);
        r.set_activatable_widget(Some(&checks[i]));
        clean_list.append(&r);
    }
    ov.append(&clean_list);
    let cbar = hbox(8);
    let measure = gtk::Button::with_label("Measure sizes");
    let clean = gtk::Button::with_label("Clean selected…");
    clean.add_css_class("destructive-action");
    cbar.append(&measure);
    cbar.append(&clean);
    ov.append(&cbar);
    let clean_status = label("", &["dim-label"]);
    ov.append(&clean_status);

    let do_measure = {
        let (targets, sizes) = (targets.clone(), sizes.clone());
        Rc::new(move || {
            for l in &sizes {
                l.set_text("measuring…");
            }
            let (tx, rx) = async_channel::unbounded::<(usize, u64)>();
            let ts: Vec<sm::Target> = (*targets).clone();
            std::thread::spawn(move || {
                for (i, t) in ts.iter().enumerate() {
                    let _ = tx.send_blocking((i, sm::target_size(t)));
                }
            });
            let sizes = sizes.clone();
            glib::spawn_future_local(async move {
                while let Ok((i, s)) = rx.recv().await {
                    sizes[i].set_text(&fmt_bytes(s));
                }
            });
        })
    };
    let m = do_measure.clone();
    measure.connect_clicked(move |_| m());

    let st = state.clone();
    let (checks2, targets2, status2) = (checks.clone(), targets.clone(), clean_status.clone());
    clean.connect_clicked(move |_| {
        let picked: Vec<usize> = (0..targets2.len()).filter(|i| checks2[*i].is_active()).collect();
        if picked.is_empty() {
            status2.set_text("Nothing selected.");
            return;
        }
        let (st, targets, status, measure, cache) = (st.clone(), targets2.clone(), status2.clone(), do_measure.clone(), cache.clone());
        glib::spawn_future_local(async move {
            let names = picked.iter().map(|i| format!("• {}", targets[*i].name)).collect::<Vec<_>>().join("\n");
            let native: Vec<PathBuf> = picked.iter().flat_map(|i| targets[*i].dirs.clone()).collect();
            if !native.is_empty() {
                let body = format!("This permanently deletes the contents of:\n{names}\n\nIt cannot be undone. System items ask for their own confirmation.");
                if !ask(&st, "Clean selected items?", &body, "Clean").await {
                    return;
                }
                status.set_text("Cleaning…");
                let (tx, rx) = async_channel::bounded::<u64>(1);
                std::thread::spawn(move || {
                    let _ = tx.send_blocking(native.iter().map(|d| sm::clean_contents(d)).sum());
                });
                let freed = rx.recv().await.unwrap_or(0);
                st.toast(&format!("Freed {}", fmt_bytes(freed)));
                status.set_text(&format!("Freed {} from your Trash and cache.", fmt_bytes(freed)));
            }
            for i in &picked {
                let Some(spec) = targets[*i].registry_id.and_then(registry::get) else { continue };
                let (tx, rx) = async_channel::bounded::<()>(1);
                st.run_spec(spec, Params::new(), RunControl::default(), None, move |_| {
                    let _ = tx.send_blocking(());
                });
                let _ = rx.recv().await;
            }
            cache.borrow_mut().clear(); // cleaned folders changed on disk
            measure();
        });
    });

    page.root.upcast()
}
