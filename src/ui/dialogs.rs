// src/ui/dialogs.rs — Bulk Renamer, Conflict Resolution, Jobs Popover, Custom Actions & Properties
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Align, Box as GtkBox, Button, CheckButton, ColumnView, ColumnViewColumn, DropDown, Entry,
    Grid, Label, ListItem, Orientation, Popover, ProgressBar, ScrolledWindow,
    SignalListItemFactory, SingleSelection, StringList, Window,
};

use crate::config::actions::{import_thunar_uca_xml, save_actions, CustomAction};
use crate::config::XdgPaths;
use crate::error::ThunderError;
use crate::fs::mime::sniff_file_mime;
use crate::fs::ops::{ConflictAction, ConflictDecision, ConflictRequest, JobProgress, JobStatus};
use crate::fs::renamer::{
    execute_renames, preview_renames, read_media_metadata, CaseTransform, RenamePreview, RenameRule,
};
use crate::fs::{format_bytes, format_mode, format_timestamp, FileEntry};
use crate::runtime::RuntimeHub;

/// An empty modal dialog that closes with Escape, and the box to fill.
pub fn dialog_window(parent: &impl IsA<Window>, title: &str, width: i32) -> (Window, GtkBox) {
    let win = Window::builder()
        .title(title)
        .transient_for(parent)
        .modal(true)
        .destroy_with_parent(true)
        .default_width(width)
        .build();
    win.add_css_class("thunder-dialog");
    let root = GtkBox::new(Orientation::Vertical, 10);
    root.set_margin_start(16);
    root.set_margin_end(16);
    root.set_margin_top(16);
    root.set_margin_bottom(16);
    win.set_child(Some(&root));
    let keys = gtk4::EventControllerKey::new();
    let w = win.downgrade();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key != gtk4::gdk::Key::Escape {
            return glib::Propagation::Proceed;
        }
        if let Some(w) = w.upgrade() {
            w.close();
        }
        glib::Propagation::Stop
    });
    win.add_controller(keys);
    (win, root)
}

pub fn button_row() -> GtkBox {
    let row = GtkBox::new(Orientation::Horizontal, 8);
    row.set_halign(Align::End);
    row.set_margin_top(4);
    row
}

// ---------------------------------------------------------------------------
// Bulk Renamer Window (live virtualized diff preview)
// ---------------------------------------------------------------------------

pub fn open_bulk_renamer(
    parent: &impl IsA<Window>,
    entries: Vec<FileEntry>,
    runtime: RuntimeHub,
    on_done: impl Fn() + 'static,
) {
    let win = Window::builder()
        .title(format!("Bulk Renamer — {} items", entries.len()))
        .transient_for(parent)
        .modal(false)
        .default_width(820)
        .default_height(560)
        .build();

    let root = GtkBox::new(Orientation::Vertical, 8);
    root.set_margin_start(12);
    root.set_margin_end(12);
    root.set_margin_top(12);
    root.set_margin_bottom(12);

    let grid = Grid::new();
    grid.set_row_spacing(6);
    grid.set_column_spacing(8);

    let find_entry = Entry::new();
    find_entry.set_hexpand(true);
    find_entry.set_placeholder_text(Some("Regex or literal pattern (e.g. ^IMG_(\\d+))"));
    let replace_entry = Entry::new();
    replace_entry.set_hexpand(true);
    replace_entry.set_placeholder_text(Some("Replacement (e.g. photo_$1)"));

    let regex_chk = CheckButton::with_label("Regex");
    regex_chk.set_active(true);
    let ci_chk = CheckButton::with_label("Case-insensitive");

    let template_entry = Entry::new();
    template_entry.set_hexpand(true);
    template_entry.set_placeholder_text(Some(
        "Optional template: {name}_{num}.{ext} | {exif.date}_{img.width}x{img.height}.{ext}",
    ));

    let num_start = gtk4::SpinButton::with_range(0.0, 999_999.0, 1.0);
    num_start.set_value(1.0);
    let num_pad = gtk4::SpinButton::with_range(1.0, 8.0, 1.0);
    num_pad.set_value(3.0);

    let case_model = StringList::new(&["Keep", "lower", "UPPER", "Title", "snake_case", "kebab-case"]);
    let case_dd = DropDown::new(Some(case_model), gtk4::Expression::NONE);

    grid.attach(&label_left("Find:"), 0, 0, 1, 1);
    grid.attach(&find_entry, 1, 0, 2, 1);
    grid.attach(&regex_chk, 3, 0, 1, 1);
    grid.attach(&ci_chk, 4, 0, 1, 1);

    grid.attach(&label_left("Replace:"), 0, 1, 1, 1);
    grid.attach(&replace_entry, 1, 1, 2, 1);
    grid.attach(&label_left("Case:"), 3, 1, 1, 1);
    grid.attach(&case_dd, 4, 1, 1, 1);

    grid.attach(&label_left("Template:"), 0, 2, 1, 1);
    grid.attach(&template_entry, 1, 2, 4, 1);

    grid.attach(&label_left("Start #:"), 0, 3, 1, 1);
    grid.attach(&num_start, 1, 3, 1, 1);
    grid.attach(&label_left("Pad width:"), 2, 3, 1, 1);
    grid.attach(&num_pad, 3, 3, 1, 1);

    root.append(&grid);

    let status_lbl = Label::new(Some("Edit rules above for live diff preview"));
    status_lbl.set_xalign(0.0);
    status_lbl.add_css_class("dim-label");
    root.append(&status_lbl);

    // Virtualized preview store
    let store = gio::ListStore::new::<gtk4::StringObject>();
    let sel = SingleSelection::new(Some(store.clone()));
    let col_view = ColumnView::new(Some(sel));
    col_view.set_vexpand(true);

    for (title, idx) in [("Original Name", 0usize), ("New Name", 1), ("Status", 2)] {
        let factory = SignalListItemFactory::new();
        factory.connect_setup(|_, obj| {
            let item = obj.downcast_ref::<ListItem>().unwrap();
            let lbl = Label::new(None);
            lbl.set_xalign(0.0);
            lbl.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
            lbl.set_margin_start(6);
            lbl.set_margin_end(6);
            item.set_child(Some(&lbl));
        });
        factory.connect_bind(move |_, obj| {
            let item = obj.downcast_ref::<ListItem>().unwrap();
            let so = item.item().and_downcast::<gtk4::StringObject>().unwrap();
            let lbl = item.child().and_downcast::<Label>().unwrap();
            let text = so.string();
            let part = text.split('\t').nth(idx).unwrap_or("");
            lbl.set_text(part);
        });
        let col = ColumnViewColumn::new(Some(title), Some(factory));
        col.set_expand(idx < 2);
        col_view.append_column(&col);
    }

    let scroll = ScrolledWindow::new();
    scroll.set_vexpand(true);
    scroll.set_child(Some(&col_view));
    root.append(&scroll);

    let btn_row = GtkBox::new(Orientation::Horizontal, 8);
    btn_row.set_halign(Align::End);
    let cancel_btn = Button::with_label("Cancel");
    let apply_btn = Button::with_label("Apply Rename");
    apply_btn.add_css_class("suggested-action");
    apply_btn.set_sensitive(false);
    btn_row.append(&cancel_btn);
    btn_row.append(&apply_btn);
    root.append(&btn_row);

    win.set_child(Some(&root));

    let latest_previews: Rc<RefCell<Vec<RenamePreview>>> = Rc::new(RefCell::new(Vec::new()));
    let entries_rc = Rc::new(entries);

    let refresh_preview = {
        let find_e = find_entry.clone();
        let rep_e = replace_entry.clone();
        let reg_c = regex_chk.clone();
        let ci_c = ci_chk.clone();
        let tpl_e = template_entry.clone();
        let ns = num_start.clone();
        let np = num_pad.clone();
        let cd = case_dd.clone();
        let st = store.clone();
        let sl = status_lbl.clone();
        let ab = apply_btn.clone();
        let lp = latest_previews.clone();
        let ents = entries_rc.clone();
        let rt = runtime.clone();

        Rc::new(move || {
            let case_transform = match cd.selected() {
                1 => CaseTransform::Lower,
                2 => CaseTransform::Upper,
                3 => CaseTransform::Title,
                4 => CaseTransform::Snake,
                5 => CaseTransform::Kebab,
                _ => CaseTransform::Keep,
            };
            let rule = RenameRule {
                find_pattern: find_e.text().to_string(),
                replace_with: rep_e.text().to_string(),
                use_regex: reg_c.is_active(),
                case_insensitive: ci_c.is_active(),
                replace_all: true,
                template: tpl_e.text().to_string(),
                num_start: ns.value() as i64,
                num_step: 1,
                num_pad: np.value() as usize,
                case_transform,
            };

            let ents_bg = (*ents).clone();
            let (tx, rx) = async_channel::bounded(1);
            rt.spawn_blocking(move || {
                let _ = tx.send_blocking(preview_renames(&ents_bg, &rule));
            });

            let st_ui = st.clone();
            let sl_ui = sl.clone();
            let ab_ui = ab.clone();
            let lp_ui = lp.clone();
            glib::spawn_future_local(async move {
                if let Ok(res) = rx.recv().await {
                    st_ui.remove_all();
                    match res {
                        Ok(previews) => {
                            let ready = previews
                                .iter()
                                .filter(|p| p.status == crate::fs::renamer::RenameStatus::Ready)
                                .count();
                            let bad = previews
                                .iter()
                                .filter(|p| {
                                    matches!(
                                        p.status,
                                        crate::fs::renamer::RenameStatus::Collision
                                            | crate::fs::renamer::RenameStatus::Invalid
                                    )
                                })
                                .count();
                            for p in &previews {
                                let row = format!(
                                    "{}\t{}\t{}",
                                    p.original_name,
                                    p.new_name,
                                    p.status.label()
                                );
                                st_ui.append(&gtk4::StringObject::new(&row));
                            }
                            sl_ui.set_text(&format!("{ready} ready, {bad} conflicts/invalid"));
                            ab_ui.set_sensitive(ready > 0 && bad == 0);
                            *lp_ui.borrow_mut() = previews;
                        }
                        Err(e) => {
                            sl_ui.set_text(&format!("Error: {e}"));
                            ab_ui.set_sensitive(false);
                        }
                    }
                }
            });
        })
    };

    {
        let r = refresh_preview.clone();
        find_entry.connect_changed(move |_| r());
    }
    {
        let r = refresh_preview.clone();
        replace_entry.connect_changed(move |_| r());
    }
    {
        let r = refresh_preview.clone();
        template_entry.connect_changed(move |_| r());
    }
    {
        let r = refresh_preview.clone();
        regex_chk.connect_toggled(move |_| r());
    }
    {
        let r = refresh_preview.clone();
        ci_chk.connect_toggled(move |_| r());
    }
    {
        let r = refresh_preview.clone();
        num_start.connect_value_changed(move |_| r());
    }
    {
        let r = refresh_preview.clone();
        num_pad.connect_value_changed(move |_| r());
    }
    {
        let r = refresh_preview.clone();
        case_dd.connect_selected_notify(move |_| r());
    }

    {
        let w = win.clone();
        cancel_btn.connect_clicked(move |_| w.close());
    }

    {
        let lp = latest_previews.clone();
        let w = win.clone();
        let sl = status_lbl.clone();
        let on_done = Rc::new(on_done);
        apply_btn.connect_clicked(move |_| {
            let batch = lp.borrow().clone();
            let (tx, rx) = async_channel::bounded(1);
            runtime.spawn(async move {
                let _ = tx.send(execute_renames(batch).await).await;
            });
            let w_ui = w.clone();
            let sl_ui = sl.clone();
            let cb = on_done.clone();
            glib::spawn_future_local(async move {
                if let Ok(res) = rx.recv().await {
                    match res {
                        Ok(_) => {
                            cb();
                            w_ui.close();
                        }
                        Err(e) => sl_ui.set_text(&format!("Rename failed: {e}")),
                    }
                }
            });
        });
    }

    refresh_preview();
    win.present();
}

// ---------------------------------------------------------------------------
// Conflict Resolution Modal
// ---------------------------------------------------------------------------

pub fn open_conflict_dialog(parent: &impl IsA<Window>, req: ConflictRequest) {
    let win = Window::builder()
        .title("File Conflict")
        .transient_for(parent)
        .modal(true)
        .default_width(480)
        .build();

    let box_v = GtkBox::new(Orientation::Vertical, 10);
    box_v.set_margin_start(16);
    box_v.set_margin_end(16);
    box_v.set_margin_top(16);
    box_v.set_margin_bottom(16);

    let msg = Label::new(Some(&format!(
        "A destination {} already exists:\n\nSource: {}\nTarget: {}",
        if req.src_info.is_dir { "folder" } else { "file" },
        req.src.display(),
        req.dst.display()
    )));
    msg.set_xalign(0.0);
    msg.set_wrap(true);
    box_v.append(&msg);

    let apply_all = CheckButton::with_label("Apply decision to all remaining conflicts");
    box_v.append(&apply_all);

    let Some(responder) = req.responder.claim() else { return };
    let btns = GtkBox::new(Orientation::Horizontal, 8);
    btns.set_halign(Align::End);

    let actions = if req.src_info.is_dir {
        vec![
            ("Skip", ConflictAction::Skip),
            ("Rename", ConflictAction::Rename),
            ("Merge", ConflictAction::Merge),
        ]
    } else {
        vec![
            ("Skip", ConflictAction::Skip),
            ("Rename", ConflictAction::Rename),
            ("Overwrite", ConflictAction::Overwrite),
        ]
    };

    for (label, act) in actions {
        let b = Button::with_label(label);
        if act == ConflictAction::Overwrite || act == ConflictAction::Merge {
            b.add_css_class("suggested-action");
        }
        let resp_c = responder.clone();
        let all_c = apply_all.clone();
        let w = win.clone();
        b.connect_clicked(move |_| {
            resp_c.send(ConflictDecision {
                action: act,
                apply_to_all: all_c.is_active(),
            });
            w.close();
        });
        btns.append(&b);
    }

    box_v.append(&btns);
    win.set_child(Some(&box_v));
    win.present();
}

// ---------------------------------------------------------------------------
// Active Jobs Progress Popover
// ---------------------------------------------------------------------------

pub fn rebuild_jobs_popover(popover: &Popover, jobs: &[JobProgress], runtime: &RuntimeHub) {
    let container = GtkBox::new(Orientation::Vertical, 8);
    container.set_margin_start(10);
    container.set_margin_end(10);
    container.set_margin_top(10);
    container.set_margin_bottom(10);
    container.set_width_request(340);

    if jobs.is_empty() {
        let empty = Label::new(Some("No active background jobs"));
        empty.add_css_class("dim-label");
        container.append(&empty);
        popover.set_child(Some(&container));
        return;
    }

    for j in jobs.iter().rev().take(6) {
        let row = GtkBox::new(Orientation::Vertical, 4);
        let head = GtkBox::new(Orientation::Horizontal, 6);
        let title = Label::new(Some(&format!("{} — {}", j.label, status_label(j.status))));
        title.set_xalign(0.0);
        title.set_hexpand(true);
        head.append(&title);

        if matches!(j.status, JobStatus::Running | JobStatus::Paused) {
            let pause_btn = Button::from_icon_name(if j.status == JobStatus::Paused {
                "media-playback-start-symbolic"
            } else {
                "media-playback-pause-symbolic"
            });
            pause_btn.set_has_frame(false);
            let rt = runtime.clone();
            let jid = j.job_id;
            pause_btn.connect_clicked(move |_| {
                let _ = rt.ops.toggle_pause(jid);
            });
            let cancel_btn = Button::from_icon_name("process-stop-symbolic");
            cancel_btn.set_has_frame(false);
            let rt2 = runtime.clone();
            cancel_btn.connect_clicked(move |_| {
                rt2.ops.cancel_job(jid);
            });
            head.append(&pause_btn);
            head.append(&cancel_btn);
        }

        let bar = ProgressBar::new();
        let frac = if j.bytes_total > 0 {
            (j.bytes_done as f64 / j.bytes_total as f64).clamp(0.0, 1.0)
        } else if j.files_total > 0 {
            (j.files_done as f64 / j.files_total as f64).clamp(0.0, 1.0)
        } else if j.status == JobStatus::Completed {
            1.0
        } else {
            0.0
        };
        bar.set_fraction(frac);

        let speed_txt = if j.bytes_per_sec > 1.0 {
            format!(" • {}/s", format_bytes(j.bytes_per_sec as u64))
        } else {
            String::new()
        };
        let eta_txt = j
            .eta_seconds
            .map(|s| format!(" • ETA {:.0}s", s))
            .unwrap_or_default();
        let detail = Label::new(Some(&format!(
            "{}/{} items{}{}",
            j.files_done, j.files_total, speed_txt, eta_txt
        )));
        detail.set_xalign(0.0);
        detail.add_css_class("dim-label");

        row.append(&head);
        row.append(&bar);
        row.append(&detail);
        container.append(&row);
    }

    popover.set_child(Some(&container));
}

fn status_label(s: JobStatus) -> &'static str {
    match s {
        JobStatus::Pending => "Queued",
        JobStatus::Running => "Running",
        JobStatus::Paused => "Paused",
        JobStatus::WaitingConflict => "Conflict",
        JobStatus::Completed => "Done",
        JobStatus::Cancelled => "Cancelled",
        JobStatus::Failed => "Failed",
    }
}

// ---------------------------------------------------------------------------
// Properties Dialog (async MIME sniff + EXIF metadata)
// ---------------------------------------------------------------------------

pub fn open_properties_dialog(parent: &impl IsA<Window>, entry: FileEntry, runtime: RuntimeHub) {
    let win = Window::builder()
        .title(format!("Properties — {}", entry.name))
        .transient_for(parent)
        .default_width(430)
        .build();

    let grid = Grid::new();
    grid.set_row_spacing(6);
    grid.set_column_spacing(12);
    grid.set_margin_start(16);
    grid.set_margin_end(16);
    grid.set_margin_top(16);
    grid.set_margin_bottom(16);

    let mime_lbl = label_left(&entry.mime);
    let media_lbl = label_left("—");

    let rows: Vec<(&str, String)> = vec![
        ("Name:", entry.name.clone()),
        ("Path:", entry.path.display().to_string()),
        ("Kind:", entry.kind.label().to_string()),
        ("Size:", format_bytes(entry.size_bytes)),
        ("Modified:", format_timestamp(entry.modified_ts)),
        ("Permissions:", format!("{} ({:04o})", format_mode(entry.mode), entry.mode & 0o7777)),
    ];

    for (i, (k, v)) in rows.iter().enumerate() {
        grid.attach(&label_bold(k), 0, i as i32, 1, 1);
        let vl = label_left(v);
        vl.set_selectable(true);
        vl.set_wrap(true);
        grid.attach(&vl, 1, i as i32, 1, 1);
    }
    let next_row = rows.len() as i32;
    grid.attach(&label_bold("MIME Type:"), 0, next_row, 1, 1);
    grid.attach(&mime_lbl, 1, next_row, 1, 1);
    grid.attach(&label_bold("Media / EXIF:"), 0, next_row + 1, 1, 1);
    grid.attach(&media_lbl, 1, next_row + 1, 1, 1);

        if let Some(target) = &entry.symlink_target {
            grid.attach(&label_bold("Link Target:"), 0, next_row + 2, 1, 1);
            let tl = label_left(target);
            tl.set_selectable(true);
            grid.attach(&tl, 1, next_row + 2, 1, 1);
        }

        // Interactive chmod permissions editor (Owner / Group / Others)
        let perm_row_base = if entry.symlink_target.is_some() {
            next_row + 3
        } else {
            next_row + 2
        };
        let root = GtkBox::new(Orientation::Vertical, 10);
        root.append(&grid);
        root.append(&gtk4::Separator::new(Orientation::Horizontal));

        let perm_title = label_bold("Edit Permissions (chmod)");
        perm_title.set_margin_start(16);
        root.append(&perm_title);

        let pgrid = Grid::new();
        pgrid.set_row_spacing(4);
        pgrid.set_column_spacing(12);
        pgrid.set_margin_start(16);
        pgrid.set_margin_end(16);
        let cur_mode = entry.mode & 0o777;
        let bits = [
            ("Owner", 0o400u32, 0o200u32, 0o100u32),
            ("Group", 0o040u32, 0o020u32, 0o010u32),
            ("Others", 0o004u32, 0o002u32, 0o001u32),
        ];
        let mut checks: Vec<(u32, CheckButton)> = Vec::with_capacity(9);
        for (ri, (who, rbit, wbit, xbit)) in bits.iter().enumerate() {
            pgrid.attach(&label_left(who), 0, ri as i32, 1, 1);
            for (ci, (lbl, bit)) in [("Read", *rbit), ("Write", *wbit), ("Exec", *xbit)]
                .iter()
                .enumerate()
            {
                let cb = CheckButton::with_label(lbl);
                cb.set_active(cur_mode & bit != 0);
                pgrid.attach(&cb, (ci + 1) as i32, ri as i32, 1, 1);
                checks.push((*bit, cb));
            }
        }
        root.append(&pgrid);

        let perm_bar = GtkBox::new(Orientation::Horizontal, 8);
        perm_bar.set_halign(Align::End);
        perm_bar.set_margin_end(16);
        perm_bar.set_margin_bottom(12);
        let perm_status = label_left("");
        perm_status.add_css_class("dim-label");
        perm_status.set_hexpand(true);
        perm_status.set_margin_start(16);
        let apply_perm = Button::with_label("Apply Permissions");
        apply_perm.add_css_class("suggested-action");
        perm_bar.append(&perm_status);
        perm_bar.append(&apply_perm);
        root.append(&perm_bar);

        {
            let target_path = entry.path.clone();
            let base_type_bits = entry.mode & !0o777;
            let rt_p = runtime.clone();
            let st_lbl = perm_status.clone();
            apply_perm.connect_clicked(move |_| {
                let mut new_bits = 0u32;
                for (bit, cb) in &checks {
                    if cb.is_active() {
                        new_bits |= *bit;
                    }
                }
                let full_mode = base_type_bits | new_bits;
                let p_bg = target_path.clone();
                let (tx, rx) = async_channel::bounded(1);
                rt_p.spawn_blocking(move || {
                    use std::os::unix::fs::PermissionsExt;
                    let res = std::fs::set_permissions(&p_bg, std::fs::Permissions::from_mode(full_mode))
                        .map_err(|e| e.to_string());
                    let _ = tx.send_blocking(res);
                });
                let st_ui = st_lbl.clone();
                glib::spawn_future_local(async move {
                    if let Ok(res) = rx.recv().await {
                        match res {
                            Ok(()) => st_ui.set_text(&format!("Saved ({:04o})", new_bits)),
                            Err(e) => st_ui.set_text(&format!("Error: {e}")),
                        }
                    }
                });
            });
        }
        let _ = perm_row_base;

        win.set_child(Some(&root));

    let (tx, rx) = async_channel::bounded(1);
    let p = entry.path.clone();
    let n = entry.name.clone();
    let k = entry.kind;
    runtime.spawn(async move {
        let sniffed = sniff_file_mime(&p, &n, k, entry.is_dir).await;
        let media = tokio::task::spawn_blocking(move || read_media_metadata(&p))
            .await
            .unwrap_or_default();
        let _ = tx.send((sniffed, media)).await;
    });

    glib::spawn_future_local(async move {
        if let Ok((sniffed, media)) = rx.recv().await {
            mime_lbl.set_text(&sniffed);
            let mut parts = Vec::new();
            if let (Some(w), Some(h)) = (media.width, media.height) {
                parts.push(format!("{w}×{h}"));
            }
            if let Some(d) = media.exif_date {
                parts.push(d);
            }
            if let Some(m) = media.exif_model {
                parts.push(m);
            }
            if !parts.is_empty() {
                media_lbl.set_text(&parts.join(" • "));
            }
        }
    });

    win.present();
}

// ---------------------------------------------------------------------------
// Custom Actions Manager & Thunar uca.xml Importer
// ---------------------------------------------------------------------------

pub fn open_custom_actions_dialog(
    parent: &impl IsA<Window>,
    actions: Rc<RefCell<Vec<CustomAction>>>,
    xdg: XdgPaths,
    runtime: RuntimeHub,
) {
    let win = Window::builder()
        .title("Custom Actions")
        .transient_for(parent)
        .default_width(580)
        .default_height(440)
        .build();

    let root = GtkBox::new(Orientation::Vertical, 8);
    root.set_margin_start(12);
    root.set_margin_end(12);
    root.set_margin_top(12);
    root.set_margin_bottom(12);

    let info = Label::new(Some(
        "Configured in $XDG_CONFIG_HOME/thunder-fm/actions.toml  •  Variables: %f %F %n %N %d %D",
    ));
    info.set_xalign(0.0);
    info.add_css_class("dim-label");
    root.append(&info);

    let list_box = GtkBox::new(Orientation::Vertical, 4);
    let scroll = ScrolledWindow::new();
    scroll.set_vexpand(true);
    scroll.set_child(Some(&list_box));
    root.append(&scroll);

    let rebuild_list = {
        let lb = list_box.clone();
        let acts = actions.clone();
        Rc::new(move || {
            while let Some(c) = lb.first_child() {
                lb.remove(&c);
            }
            for a in acts.borrow().iter() {
                let row = GtkBox::new(Orientation::Vertical, 2);
                row.set_margin_top(4);
                row.set_margin_bottom(4);
                let title = label_bold(&format!("{} ({})", a.name, a.id));
                let cmd = label_left(&format!("  {}", a.command));
                cmd.add_css_class("dim-label");
                cmd.set_ellipsize(gtk4::pango::EllipsizeMode::End);
                row.append(&title);
                row.append(&cmd);
                lb.append(&row);
            }
        })
    };
    rebuild_list();

    let status = Label::new(None);
    status.set_xalign(0.0);
    root.append(&status);

    let bar = GtkBox::new(Orientation::Horizontal, 8);
    let import_btn = Button::with_label("Import Thunar uca.xml");
    let close_btn = Button::with_label("Close");
    bar.set_halign(Align::End);
    bar.append(&import_btn);
    bar.append(&close_btn);
    root.append(&bar);

    {
        let acts = actions.clone();
        let xdg_c = xdg.clone();
        let st = status.clone();
        let rl = rebuild_list.clone();
        import_btn.connect_clicked(move |_| {
            let Some(uca) = XdgPaths::thunar_uca_xml() else {
                st.set_text("No XDG config dir found");
                return;
            };
            let (tx, rx) = async_channel::bounded(1);
            runtime.spawn_blocking(move || {
                let res = std::fs::read_to_string(&uca)
                    .map_err(|e| format!("{}: {e}", uca.display()))
                    .and_then(|xml| import_thunar_uca_xml(&xml).map_err(|e| e.to_string()));
                let _ = tx.send_blocking(res);
            });
            let acts_ui = acts.clone();
            let xdg_ui = xdg_c.clone();
            let st_ui = st.clone();
            let rl_ui = rl.clone();
            glib::spawn_future_local(async move {
                if let Ok(res) = rx.recv().await {
                    match res {
                        Ok(imported) => {
                            let count = imported.len();
                            let mut guard = acts_ui.borrow_mut();
                            for item in imported {
                                if !guard.iter().any(|existing| existing.id == item.id) {
                                    guard.push(item);
                                }
                            }
                            let _ = save_actions(&xdg_ui, &guard);
                            drop(guard);
                            rl_ui();
                            st_ui.set_text(&format!("Imported {count} action(s) from uca.xml"));
                        }
                        Err(e) => st_ui.set_text(&format!("Import failed: {e}")),
                    }
                }
            });
        });
    }

    {
        let w = win.clone();
        close_btn.connect_clicked(move |_| w.close());
    }

    win.set_child(Some(&root));
    win.present();
}

fn label_left(text: &str) -> Label {
    let l = Label::new(Some(text));
    l.set_xalign(0.0);
    l
}

fn label_bold(text: &str) -> Label {
    let l = Label::new(Some(text));
    l.set_xalign(0.0);
    l.add_css_class("heading");
    l
}

#[allow(dead_code)]
fn _unused_path_ref(_p: &Path) {}

// ---------------------------------------------------------------------------
// Compact Modal Text Prompt (New Folder, New File, Quick Rename)
// ---------------------------------------------------------------------------

pub fn open_text_prompt(
    parent: &impl IsA<Window>,
    title: &str,
    placeholder: &str,
    initial: &str,
    ok_label: &str,
    on_submit: impl Fn(String) + 'static,
) {
    let win = Window::builder()
        .title(title)
        .transient_for(parent)
        .modal(true)
        .default_width(380)
        .resizable(false)
        .build();

    let root = GtkBox::new(Orientation::Vertical, 10);
    root.set_margin_start(16);
    root.set_margin_end(16);
    root.set_margin_top(16);
    root.set_margin_bottom(16);

    let entry = Entry::new();
    entry.set_placeholder_text(Some(placeholder));
    entry.set_text(initial);
    root.append(&entry);

    let btns = GtkBox::new(Orientation::Horizontal, 8);
    btns.set_halign(Align::End);
    let cancel_btn = Button::with_label("Cancel");
    let ok_btn = Button::with_label(ok_label);
    ok_btn.add_css_class("suggested-action");
    btns.append(&cancel_btn);
    btns.append(&ok_btn);
    root.append(&btns);

    let cb = Rc::new(on_submit);
    let submit = {
        let e = entry.clone();
        let w = win.clone();
        let cb_c = cb.clone();
        move || {
            let val = e.text().trim().to_string();
            if !val.is_empty() && !val.contains('/') {
                cb_c(val);
                w.close();
            }
        }
    };

    {
        let s = submit.clone();
        entry.connect_activate(move |_| s());
    }
    {
        let s = submit;
        ok_btn.connect_clicked(move |_| s());
    }
    {
        let w = win.clone();
        cancel_btn.connect_clicked(move |_| w.close());
    }

    win.set_child(Some(&root));
    win.present();
    entry.grab_focus();
    entry.select_region(0, -1);
}

// ---------------------------------------------------------------------------
// Keyboard Shortcuts Reference Dialog (F1)
// ---------------------------------------------------------------------------

pub fn open_shortcuts_dialog(parent: &impl IsA<Window>) {
    let win = Window::builder()
        .title("Keyboard Shortcuts")
        .transient_for(parent)
        .default_width(480)
        .default_height(460)
        .build();

    let scroll = ScrolledWindow::new();
    let grid = Grid::new();
    grid.set_row_spacing(6);
    grid.set_column_spacing(18);
    grid.set_margin_start(16);
    grid.set_margin_end(16);
    grid.set_margin_top(16);
    grid.set_margin_bottom(16);

    let shortcuts = [
        ("F1", "Show Keyboard Shortcuts"),
        ("F2", "Quick Rename (1 item) / Bulk Rename (multi)"),
        ("F3 / :split", "Toggle Dual-Pane Split View"),
        ("F4 / :term", "Toggle Integrated Terminal Drawer"),
        ("F5", "Refresh Current Folder"),
        ("F9", "Toggle Sidebar"),
        ("Space", "Toggle Quick-Look Preview Inspector"),
        ("Ctrl+L / :", "Edit Path or Run Command"),
        ("Ctrl+F / /", "Fuzzy Filter / Recursive Search"),
        ("Ctrl+Shift+N", "Create New Folder"),
        ("Ctrl+T / Ctrl+W", "New Tab / Close Tab"),
        ("Ctrl+H", "Show / Hide Hidden Files"),
        ("Ctrl+D", "Bookmark Current Folder"),
        ("Ctrl+R", "Open Bulk Renamer"),
        ("Ctrl+C / X / V", "Copy / Cut / Paste"),
        ("Delete", "Move Selection to Trash"),
        ("Tab", "Switch Active Pane (in Dual-Pane)"),
        ("Alt+Left / Right / Up", "Back / Forward / Parent Folder"),
        ("j / k / h / l", "Vim Navigation (enable with :vim or menu)"),
        ("g / G", "Jump to First / Last Item (Vim mode)"),
    ];

    for (i, (key, desc)) in shortcuts.iter().enumerate() {
        let kl = Label::new(Some(key));
        kl.set_xalign(0.0);
        kl.add_css_class("thunder-badge");
        let dl = label_left(desc);
        grid.attach(&kl, 0, i as i32, 1, 1);
        grid.attach(&dl, 1, i as i32, 1, 1);
    }

    scroll.set_child(Some(&grid));
    win.set_child(Some(&scroll));
    win.present();
}

// ---------------------------------------------------------------------------
// Open With… Dialog (installed applications + default for the type)
// ---------------------------------------------------------------------------

pub fn open_with_dialog(
    parent: &impl IsA<Window>,
    files: Vec<PathBuf>,
    mime: String,
    on_toast: impl Fn(String) + 'static,
) {
    use crate::fs::desktop;

    let what = match files.as_slice() {
        [one] => crate::fs::util::display_name(one),
        many => format!("{} files", many.len()),
    };
    let (win, root) = dialog_window(parent, &format!("Open {what} With"), 460);
    win.set_default_height(520);

    let search = gtk4::SearchEntry::new();
    search.set_placeholder_text(Some("Search applications"));
    root.append(&search);

    let list = gtk4::ListBox::new();
    list.set_selection_mode(gtk4::SelectionMode::Browse);
    list.add_css_class("boxed-list");
    list.set_placeholder(Some(&Label::new(Some("No matching application"))));
    let scroll = ScrolledWindow::new();
    scroll.set_vexpand(true);
    scroll.set_child(Some(&list));
    root.append(&scroll);

    let make_default = CheckButton::with_label(&format!(
        "Always use it for “{}” files",
        crate::fs::mime::type_description(&mime)
    ));
    root.append(&make_default);

    let apps = Rc::new(desktop::list_desktop_apps_sync(Some(&mime)));
    for app in apps.iter() {
        let row = GtkBox::new(Orientation::Horizontal, 10);
        row.set_margin_top(6);
        row.set_margin_bottom(6);
        row.set_margin_start(8);
        let icon = app.icon.as_deref().and_then(|i| gtk4::gio::Icon::for_string(i).ok());
        let image = match &icon {
            Some(icon) => gtk4::Image::from_gicon(icon),
            None => gtk4::Image::from_icon_name("application-x-executable"),
        };
        image.set_pixel_size(28);
        row.append(&image);
        row.append(&label_left(&app.name));
        list.append(&row);
    }
    let count = |f: fn(&desktop::DesktopApp) -> bool| apps.iter().filter(|a| f(a)).count() as i32;
    let (defaults, recommended) = (count(|a| a.is_default), count(|a| a.recommended));
    list.set_header_func(move |row, _| {
        let title = match row.index() {
            0 if defaults > 0 => "Default",
            i if i == defaults && recommended > defaults => "Recommended",
            i if i == recommended => "Other applications",
            _ => return row.set_header(None::<&gtk4::Widget>),
        };
        let l = label_left(title);
        l.add_css_class("dim-label");
        l.set_margin_top(8);
        l.set_margin_bottom(2);
        l.set_margin_start(8);
        row.set_header(Some(&l));
    });
    {
        let (apps, entry) = (apps.clone(), search.clone());
        list.set_filter_func(move |row| {
            let q = entry.text().to_lowercase();
            apps.get(row.index() as usize).is_some_and(|a| a.name.to_lowercase().contains(&q))
        });
    }

    let launch = {
        let (win, make_default, apps) = (win.clone(), make_default.clone(), apps.clone());
        Rc::new(move |index: i32| {
            let Some(app) = apps.get(index.max(0) as usize) else { return };
            let ctx = WidgetExt::display(&win).app_launch_context();
            let started = desktop::find_app(&app.desktop_id)
                .ok_or_else(|| ThunderError::Op(format!("{} is no longer installed", app.name)))
                .and_then(|info| desktop::launch(&info, &files, Some(ctx.upcast_ref())));
            let result = match started {
                Ok(()) if make_default.is_active() => desktop::set_default_app_for_mime(&app.desktop_id, &mime),
                other => other,
            };
            if let Err(e) = result {
                on_toast(e.to_string());
            }
            win.close();
        })
    };

    let buttons = button_row();
    let cancel = Button::with_label("Cancel");
    let open = Button::with_label("Open");
    open.add_css_class("suggested-action");
    buttons.append(&cancel);
    buttons.append(&open);
    root.append(&buttons);

    let selected_index = {
        let list = list.clone();
        move || list.selected_row().filter(|r| r.is_child_visible()).map_or(-1, |r| r.index())
    };
    let sync_button = {
        let (open, selected_index) = (open.clone(), selected_index.clone());
        move || open.set_sensitive(selected_index() >= 0)
    };
    {
        let sync = sync_button.clone();
        list.connect_row_selected(move |_, _| sync());
    }
    {
        let list = list.clone();
        search.connect_search_changed(move |_| {
            list.invalidate_filter();
            let mut i = 0;
            // Keep a visible row selected, so that Enter opens what is on screen.
            while let Some(row) = list.row_at_index(i) {
                if row.is_child_visible() {
                    list.select_row(Some(&row));
                    break;
                }
                i += 1;
            }
            sync_button();
        });
    }
    {
        let l = launch.clone();
        list.connect_row_activated(move |_, row| l(row.index()));
    }
    {
        let (l, sel) = (launch.clone(), selected_index.clone());
        search.connect_activate(move |_| {
            if sel() >= 0 {
                l(sel());
            }
        });
    }
    open.connect_clicked(move |_| launch(selected_index()));
    {
        let w = win.clone();
        cancel.connect_clicked(move |_| w.close());
    }
    list.select_row(list.row_at_index(0).as_ref());
    win.present();
    search.grab_focus();
}

// ---------------------------------------------------------------------------
// Connect to Server Dialog (GVfs: sftp://, smb://, nfs://, ftp://, davs://)
// ---------------------------------------------------------------------------

/// Asks for a server address, connects to it (asking for a password when needed) and calls
/// `on_mounted` with the folder where the server shows up.
pub fn open_connect_server_dialog(
    parent: &impl IsA<Window>,
    initial: &str,
    on_mounted: impl Fn(PathBuf) + 'static,
) {
    let (win, root) = dialog_window(parent, "Connect to Server", 460);
    let hint = label_left("Examples: sftp://user@host/path  •  smb://server/share  •  davs://host/path");
    hint.add_css_class("dim-label");
    hint.set_wrap(true);
    root.append(&hint);

    let entry = Entry::new();
    entry.set_placeholder_text(Some("sftp://server/path"));
    entry.set_text(initial);
    root.append(&entry);

    let status = label_left("");
    status.set_wrap(true);
    status.set_visible(false);
    root.append(&status);

    let buttons = button_row();
    let cancel = Button::with_label("Cancel");
    let connect = Button::with_label("Connect");
    connect.add_css_class("suggested-action");
    buttons.append(&cancel);
    buttons.append(&connect);
    root.append(&buttons);

    let on_mounted = Rc::new(on_mounted);
    let start = {
        let (win, entry, connect, status) = (win.clone(), entry.clone(), connect.clone(), status.clone());
        Rc::new(move || {
            let uri = entry.text().trim().to_string();
            if uri.is_empty() || !connect.is_sensitive() {
                return;
            }
            status.set_visible(true);
            if !uri.contains("://") {
                return status.set_text("The address must start with a protocol, such as sftp:// or smb://");
            }
            status.set_text("Connecting…");
            connect.set_sensitive(false);
            let (win, connect, status, on_mounted) = (win.clone(), connect.clone(), status.clone(), on_mounted.clone());
            glib::spawn_future_local(async move {
                match mount_uri(&win, &uri).await {
                    // Cancelled while it was connecting.
                    Ok(_) if !win.is_visible() => {}
                    Ok(path) => {
                        win.close();
                        on_mounted(path);
                    }
                    Err(message) => {
                        status.set_text(&message);
                        connect.set_sensitive(true);
                    }
                }
            });
        })
    };
    {
        let s = start.clone();
        entry.connect_activate(move |_| s());
    }
    connect.connect_clicked(move |_| start());
    {
        let w = win.clone();
        cancel.connect_clicked(move |_| w.close());
    }
    win.present();
    entry.grab_focus();
}

/// Mounts `uri` through GVfs and returns the local folder that shows it.
pub async fn mount_uri(parent: &impl IsA<Window>, uri: &str) -> Result<PathBuf, String> {
    use gtk4::gio;
    let file = gio::File::for_uri(uri);
    let ask = gtk4::MountOperation::new(Some(parent));
    match file.mount_enclosing_volume_future(gio::MountMountFlags::NONE, Some(&ask)).await {
        Ok(()) => {}
        Err(e) if e.matches(gio::IOErrorEnum::AlreadyMounted) => {}
        Err(e) if e.matches(gio::IOErrorEnum::NotSupported) => {
            return Err("This kind of address needs GVfs. Install gvfs and gvfs-backends.".into());
        }
        Err(e) => return Err(e.message().to_string()),
    }
    // The file made before mounting may not know its local path yet.
    gio::File::for_uri(uri)
        .path()
        .ok_or_else(|| "Connected, but the server is not available as a folder. Install gvfs-fuse.".into())
}
