// src/ui/dialogs/jobs.rs — Progress of file operations, and the questions they ask
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;

use gtk4::prelude::*;
use gtk4::{glib, Align, Box as GtkBox, Button, CheckButton, Grid, Image, Label, Orientation, ProgressBar};

use super::{button_row, dialog_window, label_bold, label_dim, label_left, Style};
use crate::fs::mime::{guess_mime, icon_name_for};
use crate::fs::ops::{
    ConflictAction, ConflictDecision, ConflictRequest, ErrorAction, ErrorDecision, ErrorRequest, ItemInfo, JobProgress,
    JobStatus,
};
use crate::fs::util::display_name;
use crate::fs::{format_bytes, format_timestamp, FileKind};
use crate::ui::context::AppContext;
use crate::ui::thumbs::texture_from_rgba;

const PICTURE: i32 = 72;

/// Picture, size and date of one side of a conflict.
fn attach_side(ctx: &AppContext, grid: &Grid, row: i32, title: &str, path: &Path, info: ItemInfo, other: ItemInfo) {
    let image = Image::builder().pixel_size(PICTURE).valign(Align::Center).build();
    if info.is_dir {
        ctx.set_folder_icon(&image, path, PICTURE as u32);
    } else {
        let mime = guess_mime(&display_name(path), FileKind::Regular, false);
        image.set_icon_name(Some(&icon_name_for(&mime, FileKind::Regular, false, false)));
        let (thumbs, source) = (ctx.runtime.thumbs.clone(), path.to_path_buf());
        let task = ctx.runtime.spawn(async move { thumbs.request_sized(source, 128).await });
        glib::spawn_future_local(glib::clone!(
            #[weak]
            image,
            async move {
                if let Ok(Ok(t)) = task.await {
                    image.set_paintable(Some(&texture_from_rgba(t.width, t.height, t.rgba.to_vec())));
                }
            }
        ));
    }
    grid.attach(&image, 0, row, 1, 1);

    let text = GtkBox::new(Orientation::Vertical, 2);
    text.set_valign(Align::Center);
    text.append(&label_bold(title));
    let folder = label_dim(&path.parent().unwrap_or(path).to_string_lossy());
    folder.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
    folder.set_max_width_chars(48);
    text.append(&folder);
    let mut details = Vec::new();
    if !info.is_dir {
        let hint = match info.size_bytes.cmp(&other.size_bytes) {
            _ if other.is_dir => "",
            std::cmp::Ordering::Greater => " (larger)",
            std::cmp::Ordering::Equal => " (same size)",
            std::cmp::Ordering::Less => "",
        };
        details.push(format!("{}{hint}", format_bytes(info.size_bytes)));
    }
    let hint = if info.modified_ts > other.modified_ts { " (newer)" } else { "" };
    details.push(format!("changed {}{hint}", format_timestamp(info.modified_ts)));
    text.append(&label_left(&details.join(", ")));
    grid.attach(&text, 1, row, 1, 1);
}

/// Asks what to do with an item that already exists where another one is to be put.
pub fn open_conflict_dialog(ctx: &AppContext, req: ConflictRequest) {
    let Some(responder) = req.responder.claim() else { return };
    let (src, dst) = (req.src_info, req.dst_info);
    let merge = src.is_dir && dst.is_dir;
    let name = display_name(&req.dst);
    let (title, question) = match (merge, dst.is_dir) {
        (true, _) => ("Folder already exists", format!("Do you want to merge the two folders named “{name}”?")),
        (false, true) => ("Name already in use", format!("There is already a folder named “{name}”.")),
        (false, false) => ("File already exists", format!("Do you want to replace the file “{name}”?")),
    };
    let (win, root) = dialog_window(ctx.jobs.active_window().as_ref(), title, 520);
    win.set_resizable(false);
    root.append(&Label::builder().label(&question).xalign(0.0).wrap(true).max_width_chars(56).css_classes(["title-4"]).build());
    if merge {
        root.append(&label_dim("You will be asked again about files that exist in both."));
    }
    let grid = Grid::builder().row_spacing(10).column_spacing(14).build();
    attach_side(ctx, &grid, 0, "Already there", &req.dst, dst, src);
    attach_side(ctx, &grid, 1, "New", &req.src, src, dst);
    root.append(&grid);
    let all = CheckButton::with_label("Do the same for all other conflicts");
    root.append(&all);

    let row = button_row();
    let cancel = Button::with_label("Cancel");
    cancel.set_tooltip_text(Some("Stop the whole operation"));
    // Closing without an answer lets go of the responder, which cancels the job.
    cancel.connect_clicked(glib::clone!(
        #[weak]
        win,
        move |_| win.close()
    ));
    row.append(&cancel);
    let mut choices = vec![("Skip", ConflictAction::Skip, Style::Plain), ("Keep both", ConflictAction::Rename, Style::Plain)];
    if merge {
        choices.push(("Merge", ConflictAction::Merge, Style::Suggested));
    } else if !dst.is_dir {
        choices.push(("Replace", ConflictAction::Overwrite, Style::Destructive));
    }
    let mut last = cancel;
    for (label, action, style) in choices {
        let b = Button::with_label(label);
        style.apply(&b);
        b.connect_clicked(glib::clone!(
            #[strong]
            responder,
            #[weak]
            win,
            #[weak]
            all,
            move |_| {
                responder.send(ConflictDecision { action, apply_to_all: all.is_active() });
                win.close();
            }
        ));
        row.append(&b);
        if style != Style::Destructive {
            last = b;
        }
    }
    root.append(&row);
    win.present();
    last.grab_focus();
}

/// Asks whether to try a failed item again.
pub fn open_error_dialog(ctx: &AppContext, req: ErrorRequest) {
    let Some(responder) = req.responder.claim() else { return };
    let (win, root) = dialog_window(ctx.jobs.active_window().as_ref(), &req.label, 480);
    win.set_resizable(false);
    let title = format!("There was a problem with “{}”", display_name(&req.path));
    root.append(&Label::builder().label(&title).xalign(0.0).wrap(true).max_width_chars(52).css_classes(["title-4"]).build());
    root.append(&Label::builder().label(&req.message).xalign(0.0).wrap(true).max_width_chars(60).selectable(true).build());
    let all = CheckButton::with_label("Skip everything else that fails");
    root.append(&all);
    let row = button_row();
    let button = |label: &str, action: Option<ErrorAction>, style: Style| {
        let b = Button::with_label(label);
        style.apply(&b);
        let responder = responder.clone();
        b.connect_clicked(glib::clone!(
            #[weak]
            win,
            #[weak]
            all,
            move |_| {
                if let Some(action) = action {
                    let apply_to_all = all.is_active() && action == ErrorAction::Skip;
                    responder.send(ErrorDecision { action, apply_to_all });
                }
                win.close();
            }
        ));
        row.append(&b);
        b
    };
    button("Cancel", None, Style::Plain).set_tooltip_text(Some("Stop the whole operation"));
    button("Skip", Some(ErrorAction::Skip), Style::Plain);
    let retry = button("Try again", Some(ErrorAction::Retry), Style::Suggested);
    root.append(&row);
    win.present();
    retry.grab_focus();
}

struct Row {
    widget: GtkBox,
    title: Label,
    bar: ProgressBar,
    detail: Label,
    pause: Button,
    cancel: Button,
}

/// The list of running and recently finished operations.
pub struct JobsPanel {
    pub widget: GtkBox,
    ctx: AppContext,
    empty: Label,
    rows: RefCell<BTreeMap<u64, Row>>,
}

impl JobsPanel {
    pub fn new(ctx: &AppContext) -> Self {
        let widget = GtkBox::new(Orientation::Vertical, 12);
        widget.set_width_request(360);
        widget.add_css_class("thunder-jobs");
        let empty = label_dim("Nothing in progress");
        widget.append(&empty);
        Self { widget, ctx: ctx.clone(), empty, rows: RefCell::default() }
    }

    /// Shows the current state. Rows are kept, so that a button can be pressed while the numbers
    /// change.
    pub fn update(&self) {
        let jobs = self.ctx.jobs.list();
        self.empty.set_visible(jobs.is_empty());
        let mut rows = self.rows.borrow_mut();
        rows.retain(|id, row| {
            let keep = jobs.iter().any(|j| j.job_id == *id);
            if !keep {
                self.widget.remove(&row.widget);
            }
            keep
        });
        for job in &jobs {
            rows.entry(job.job_id).or_insert_with(|| self.new_row(job)).show(job);
        }
    }

    fn new_row(&self, job: &JobProgress) -> Row {
        let id = job.job_id;
        let widget = GtkBox::new(Orientation::Vertical, 4);
        let head = GtkBox::new(Orientation::Horizontal, 4);
        let title = label_left("");
        title.set_hexpand(true);
        title.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
        let pause = Button::builder().has_frame(false).build();
        let cancel = Button::builder().icon_name("process-stop-symbolic").has_frame(false).tooltip_text("Cancel").build();
        let ops = self.ctx.runtime.ops.clone();
        pause.connect_clicked(move |_| {
            ops.toggle_pause(id);
        });
        let ops = self.ctx.runtime.ops.clone();
        cancel.connect_clicked(move |_| ops.cancel_job(id));
        head.append(&title);
        head.append(&pause);
        head.append(&cancel);
        let bar = ProgressBar::new();
        let detail = label_dim("");
        detail.set_wrap(true);
        detail.set_max_width_chars(48);
        widget.append(&head);
        widget.append(&bar);
        widget.append(&detail);
        self.widget.append(&widget);
        Row { widget, title, bar, detail, pause, cancel }
    }
}

impl Row {
    fn show(&self, j: &JobProgress) {
        let current = j.current_item.as_str();
        let active = !j.status.is_finished();
        self.title.set_text(&if active && !current.is_empty() { format!("{} “{current}”", j.label) } else { j.label.clone() });
        self.title.set_tooltip_text((!current.is_empty()).then_some(current));
        self.bar.set_visible(active);
        match progress(j) {
            Some(f) => self.bar.set_fraction(f),
            None => self.bar.pulse(),
        }
        self.detail.set_text(&detail_text(j));
        let paused = j.status == JobStatus::Paused;
        self.pause.set_visible(matches!(j.status, JobStatus::Running | JobStatus::Paused));
        self.pause.set_icon_name(if paused { "media-playback-start-symbolic" } else { "media-playback-pause-symbolic" });
        self.pause.set_tooltip_text(Some(if paused { "Continue" } else { "Pause" }));
        self.cancel.set_visible(active);
    }
}

/// How much is done, from 0 to 1, if it is known.
pub fn progress(j: &JobProgress) -> Option<f64> {
    if j.bytes_total > 0 {
        Some((j.bytes_done as f64 / j.bytes_total as f64).clamp(0.0, 1.0))
    } else if j.files_total > 0 {
        Some((j.files_done as f64 / j.files_total as f64).clamp(0.0, 1.0))
    } else {
        None
    }
}

fn detail_text(j: &JobProgress) -> String {
    match j.status {
        JobStatus::Pending => return "Waiting to start".into(),
        JobStatus::WaitingConflict => return "Waiting for your answer".into(),
        JobStatus::Cancelled if j.summary.is_empty() => return "Cancelled".into(),
        s if s.is_finished() => {
            let text = if j.summary.is_empty() { j.error.clone() } else { Some(j.summary.clone()) };
            return text.unwrap_or_else(|| "Done".into());
        }
        _ => {}
    }
    let mut parts = Vec::new();
    if j.files_total > 0 {
        parts.push(format!("{} of {}", j.files_done, crate::fs::ops::count_items(j.files_total)));
    }
    if j.bytes_total > 0 {
        parts.push(format!("{} of {}", format_bytes(j.bytes_done), format_bytes(j.bytes_total)));
    }
    if j.status == JobStatus::Paused {
        parts.push("paused".into());
    } else {
        if j.bytes_per_sec > 1.0 {
            parts.push(format!("{}/s", format_bytes(j.bytes_per_sec as u64)));
        }
        if let Some(s) = j.eta_seconds.filter(|s| *s >= 1.0) {
            parts.push(format!("{} left", duration(s)));
        }
    }
    parts.join("  •  ")
}

fn duration(seconds: f64) -> String {
    let s = seconds.min(359_999.0).ceil() as u64;
    match s {
        0..=59 => format!("{s} s"),
        60..=3599 => format!("{} min {} s", s / 60, s % 60),
        _ => format!("{} h {} min", s / 3600, s % 3600 / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::duration;

    #[test]
    fn times_are_readable() {
        assert_eq!(duration(4.2), "5 s");
        assert_eq!(duration(61.0), "1 min 1 s");
        assert_eq!(duration(7300.0), "2 h 1 min");
    }
}
