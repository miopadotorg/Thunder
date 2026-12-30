// src/ui/open.rs — Opening files with applications, and running programs
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{gdk, gio, Window};

use crate::config::actions::{spawn_action, CustomAction};
use crate::fs::mime::{is_text_type, sniff_mime_sync};
use crate::fs::ops::{FileOpKind, JobStatus};
use crate::fs::{desktop, FileEntry, FileKind};
use crate::ui::context::AppContext;
use crate::ui::dialogs::{self, Style};

/// Opening more files than this at once is confirmed first.
const MANY: usize = 12;

/// What the user wants to happen with a program.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RunChoice {
    Run,
    RunInTerminal,
    Show,
}

/// Whether a file is a program or a script that can be started, and not just data that happens to
/// be marked as executable, as everything is on a USB stick.
fn is_program(e: &FileEntry) -> bool {
    if e.is_dir || !matches!(e.kind, FileKind::Regular | FileKind::Symlink) {
        return false;
    }
    if desktop::is_launcher(&e.path) {
        return true;
    }
    if !e.is_executable {
        return false;
    }
    let binary = ["application/x-executable", "application/x-pie-executable", "application/vnd.appimage", "application/x-iso9660-appimage"];
    if binary.contains(&e.mime.as_str()) || gio::content_type_is_a(&e.mime, "application/x-executable") {
        return !is_text_type(&e.mime) || has_shebang(&e.path);
    }
    is_text_type(&e.mime) && has_shebang(&e.path)
}

fn has_shebang(path: &Path) -> bool {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let mut start = [0; 2];
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path);
    file.is_ok_and(|mut f| f.read_exact(&mut start).is_ok()) && &start == b"#!"
}

fn launch_context(ctx: &AppContext) -> Option<gio::AppLaunchContext> {
    let display = ctx.jobs.active_window().map(|w| WidgetExt::display(&w)).or_else(gdk::Display::default)?;
    Some(display.app_launch_context().upcast())
}

/// Starts an application with files and says so if that fails.
pub fn open_with(ctx: &AppContext, desktop_id: &str, files: &[PathBuf]) {
    let result = match desktop::find_app(desktop_id) {
        Some(app) => desktop::launch(&app, files, launch_context(ctx).as_ref()),
        None => return ctx.jobs.toast("This application is no longer installed"),
    };
    if let Err(e) = result {
        ctx.jobs.toast(&e.to_string());
    }
}

pub fn choose_application(ctx: &AppContext, parent: Option<&Window>, files: Vec<PathBuf>, mime: String) {
    let c = ctx.clone();
    dialogs::open_with_dialog(parent, files, mime, move |text| c.jobs.toast(&text));
}

/// Opens each file with the application for its type. Returns what to do if it is a program.
pub async fn open_files(ctx: &AppContext, parent: Option<&Window>, files: Vec<Rc<FileEntry>>) -> Option<(FileEntry, RunChoice)> {
    if files.len() > MANY {
        let title = format!("Open {} files?", files.len());
        if !dialogs::confirm(parent, &title, "Each of them may open in a window of its own.", "Open All", Style::Suggested).await {
            return None;
        }
    }
    let list: Vec<FileEntry> = files.iter().map(|e| (**e).clone()).collect();
    let checked = ctx.blocking(move || {
        let check = |mut e: FileEntry| {
            if matches!(e.kind, FileKind::Regular | FileKind::Symlink) {
                e.mime = sniff_mime_sync(&e.path, &e.name).unwrap_or(e.mime);
            }
            let program = is_program(&e);
            (e, program)
        };
        list.into_iter().map(check).collect::<Vec<_>>()
    });
    let checked = checked.await?;

    if let [(program, true)] = checked.as_slice() {
        let launcher = desktop::is_launcher(&program.path);
        let show = match desktop::default_app(&program.mime) {
            _ if launcher => None,
            Some(a) => Some(format!("Open With {}", a.display_name())),
            // Scripts can be read.
            None => is_text_type(&program.mime).then(|| "Open With…".to_string()),
        };
        let mut buttons: Vec<(&str, Style)> = Vec::new();
        let mut choices = Vec::new();
        if let Some(label) = &show {
            buttons.push((label, Style::Plain));
            choices.push(RunChoice::Show);
        }
        if !launcher {
            buttons.push(("Run in Terminal", Style::Plain));
            choices.push(RunChoice::RunInTerminal);
        }
        buttons.push(("Run", Style::Suggested));
        choices.push(RunChoice::Run);
        let title = format!("“{}” is a program", program.name);
        let text = "Only run it if you trust where it came from.";
        // Pressing Enter once too often must not run anything.
        let default = show.is_some().then_some(0);
        match dialogs::choose_from(parent, &title, text, &buttons, default).await.map(|i| choices[i])? {
            RunChoice::Show => {}
            choice => return Some((program.clone(), choice)),
        }
    }

    let mut groups: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for (e, _) in checked {
        if e.kind == FileKind::BrokenSymlink {
            ctx.jobs.toast(&format!("The target of the link “{}” no longer exists", e.name));
        } else {
            groups.entry(e.mime).or_default().push(e.path);
        }
    }
    for (mime, paths) in groups {
        match desktop::default_app(&mime) {
            Some(app) => {
                if let Err(e) = desktop::launch(&app, &paths, launch_context(ctx).as_ref()) {
                    ctx.jobs.toast(&e.to_string());
                }
            }
            None => choose_application(ctx, parent, paths, mime),
        }
    }
    None
}

/// Starts a program without a terminal. Reports if it ends with an error.
pub async fn run_program(ctx: &AppContext, e: &FileEntry) {
    let command = if desktop::is_launcher(&e.path) { "gio launch %f" } else { "%f" };
    let action = CustomAction { name: e.name.clone(), command: command.into(), ..Default::default() };
    run_action(ctx, action, e.path.parent().unwrap_or(Path::new("/")).to_path_buf(), vec![e.clone()]).await;
}

/// Runs a custom action. The folder shown is read again when it ends.
pub async fn run_action(ctx: &AppContext, action: CustomAction, dir: PathBuf, files: Vec<FileEntry>) {
    let name = action.name.clone();
    let result = ctx.runtime.spawn(async move { spawn_action(&action, &dir, &files).await }).await;
    if let Ok(Err(e)) = result {
        ctx.jobs.toast(&format!("“{name}” failed: {e}"));
    }
}

/// Unpacks members of an archive to a private folder that is removed later, and passes them on.
pub fn with_members(ctx: &AppContext, archive: PathBuf, members: Vec<String>, then: impl FnOnce(Vec<PathBuf>) + 'static) {
    let dest_dir = match ctx.new_temp_dir() {
        Ok(d) => d,
        Err(e) => return ctx.jobs.toast(&format!("Could not create a temporary folder: {e}")),
    };
    ctx.submit_then(FileOpKind::ExtractMembers { archive, members, dest_dir, temporary: true }, |job| {
        if job.status == JobStatus::Completed && job.error.is_none() && !job.results.is_empty() {
            then(job.results.clone());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn only_real_programs_are_offered_to_run() {
        let tmp = tempfile::tempdir().unwrap();
        let program = |name: &str, text: &str, mode: u32| {
            let p = tmp.path().join(name);
            std::fs::write(&p, text).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
            is_program(&crate::fs::scanner::read_entry(&p).unwrap())
        };
        assert!(program("run.sh", "#!/bin/sh\necho", 0o755));
        assert!(!program("off.sh", "#!/bin/sh\necho", 0o644));
        assert!(!program("notes.txt", "just text", 0o755));
        assert!(!program("photo.jpg", "\u{0}", 0o755));
        assert!(program("app.desktop", "[Desktop Entry]\n", 0o644));
    }
}
