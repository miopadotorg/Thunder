// src/ui/terminal_drawer.rs — F4 integrated terminal drawer backed by NativePty
use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{Box as GtkBox, Button, Entry, Label, Orientation, Revealer, ScrolledWindow, TextView, WrapMode};

use crate::runtime::RuntimeHub;
use crate::terminal::{NativePty, PtyEvent};

const MAX_BUFFER_CHARS: i32 = 80_000;

#[derive(Clone)]
pub struct TerminalDrawer {
    pub widget: Revealer,
    pty: Rc<RefCell<Option<NativePty>>>,
    buffer: gtk4::TextBuffer,
    view: TextView,
    input: Entry,
    shell: String,
    runtime: RuntimeHub,
    started: Rc<RefCell<bool>>,
}

impl TerminalDrawer {
    pub fn new(shell: String, runtime: RuntimeHub) -> Self {
        let revealer = Revealer::new();
        revealer.set_transition_type(gtk4::RevealerTransitionType::SlideUp);
        revealer.set_transition_duration(140);
        revealer.set_reveal_child(false);
        revealer.set_visible(false);
        revealer.set_vexpand(false);

        let container = GtkBox::new(Orientation::Vertical, 0);
        container.add_css_class("thunder-terminal-drawer");
        container.set_height_request(210);
        container.set_vexpand(false);

        let header = GtkBox::new(Orientation::Horizontal, 6);
        header.set_margin_start(8);
        header.set_margin_end(8);
        header.set_margin_top(4);
        header.set_margin_bottom(4);

        let title = Label::new(Some("Terminal (F4)"));
        title.add_css_class("heading");
        title.set_hexpand(true);
        title.set_xalign(0.0);

        let ctrl_c_btn = Button::with_label("Ctrl+C");
        ctrl_c_btn.set_has_frame(false);
        let clear_btn = Button::with_label("Clear");
        clear_btn.set_has_frame(false);
        let close_btn = Button::from_icon_name("window-close-symbolic");
        close_btn.set_has_frame(false);

        header.append(&title);
        header.append(&ctrl_c_btn);
        header.append(&clear_btn);
        header.append(&close_btn);

        let scroll = ScrolledWindow::new();
        scroll.set_vexpand(true);
        let view = TextView::new();
        view.set_editable(false);
        view.set_cursor_visible(false);
        view.set_monospace(true);
        view.set_wrap_mode(WrapMode::Char);
        view.add_css_class("thunder-terminal-view");
        let buffer = view.buffer();
        scroll.set_child(Some(&view));

        let input = Entry::new();
        input.set_placeholder_text(Some("Type shell command and press Enter…"));
        input.set_margin_start(6);
        input.set_margin_end(6);
        input.set_margin_top(4);
        input.set_margin_bottom(6);

        container.append(&header);
        container.append(&scroll);
        container.append(&input);
        revealer.set_child(Some(&container));

        revealer.connect_child_revealed_notify(|r| {
            if !r.reveals_child() && !r.is_child_revealed() {
                r.set_visible(false);
            }
        });

        let pty: Rc<RefCell<Option<NativePty>>> = Rc::new(RefCell::new(None));
        let started = Rc::new(RefCell::new(false));

        let drawer = Self {
            widget: revealer,
            pty,
            buffer,
            view,
            input,
            shell,
            runtime,
            started,
        };

        {
            let pty_c = drawer.pty.clone();
            drawer.input.connect_activate(move |e| {
                let cmd = e.text().to_string();
                e.set_text("");
                if let Some(p) = pty_c.borrow().as_ref() {
                    let _ = p.send_command(&cmd);
                }
            });
        }

        {
            let pty_c = drawer.pty.clone();
            ctrl_c_btn.connect_clicked(move |_| {
                if let Some(p) = pty_c.borrow().as_ref() {
                    let _ = p.send_ctrl_c();
                }
            });
        }

        {
            let buf = drawer.buffer.clone();
            clear_btn.connect_clicked(move |_| buf.set_text(""));
        }

        {
            let rev = drawer.widget.clone();
            close_btn.connect_clicked(move |_| rev.set_reveal_child(false));
        }

        drawer
    }

    pub fn toggle(&self, cwd: &Path) {
        let next = !self.widget.reveals_child();
        if next {
            self.widget.set_visible(true);
            self.widget.set_reveal_child(true);
            self.ensure_started(cwd);
            self.input.grab_focus();
        } else {
            self.widget.set_reveal_child(false);
        }
    }

    pub fn sync_dir(&self, cwd: &Path) {
        if *self.started.borrow() {
            if let Some(p) = self.pty.borrow().as_ref() {
                let _ = p.cd_to(cwd);
            }
        }
    }

    fn ensure_started(&self, cwd: &Path) {
        if *self.started.borrow() {
            return;
        }
        *self.started.borrow_mut() = true;

        let (tx, rx) = async_channel::unbounded();
        match NativePty::spawn(&self.shell, cwd, &self.runtime.handle(), tx) {
            Ok(session) => {
                *self.pty.borrow_mut() = Some(session);
                let buf = self.buffer.clone();
                let view = self.view.clone();
                let started_flag = self.started.clone();
                glib::spawn_future_local(async move {
                    while let Ok(evt) = rx.recv().await {
                        match evt {
                            PtyEvent::Output(text) => {
                                let mut end = buf.end_iter();
                                buf.insert(&mut end, &text);
                                if buf.char_count() > MAX_BUFFER_CHARS {
                                    let start = buf.start_iter();
                                    let trim_to = buf.iter_at_offset(buf.char_count() - MAX_BUFFER_CHARS / 2);
                                    let mut s = start;
                                    let mut t = trim_to;
                                    buf.delete(&mut s, &mut t);
                                }
                                let mut scroll_end = buf.end_iter();
                                view.scroll_to_iter(&mut scroll_end, 0.0, false, 0.0, 1.0);
                            }
                            PtyEvent::Exited(code) => {
                                let mut end = buf.end_iter();
                                buf.insert(&mut end, &format!("\n[shell exited with code {code}]\n"));
                                *started_flag.borrow_mut() = false;
                                break;
                            }
                        }
                    }
                });
            }
            Err(err) => {
                self.buffer.set_text(&format!("Failed to start PTY: {err}\n"));
                *self.started.borrow_mut() = false;
            }
        }
    }
}
