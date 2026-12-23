// src/ui/pathbar.rs — Interactive breadcrumb pathbar with Ctrl+L edit mode, async Tab completion,
// and :command palette dispatch.
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{Align, Box as GtkBox, Button, Entry, EventControllerKey, Label, Orientation, ScrolledWindow, Stack};

use crate::fs::scanner::{complete_path_prefix, expand_tilde};
use crate::runtime::RuntimeHub;

#[derive(Debug, Clone)]
pub enum PathBarAction {
    Navigate(PathBuf),
    Command(String),
}

#[derive(Clone)]
pub struct PathBar {
    pub widget: GtkBox,
    stack: Stack,
    crumbs_box: GtkBox,
    entry: Entry,
    current_path: Rc<RefCell<PathBuf>>,
    completions: Rc<RefCell<(String, Vec<String>, usize)>>,
}

impl PathBar {
    pub fn new(
        initial_path: &Path,
        runtime: RuntimeHub,
        on_action: impl Fn(PathBarAction) + 'static,
    ) -> Self {
        let on_action: Rc<dyn Fn(PathBarAction)> = Rc::new(on_action);
        let root = GtkBox::new(Orientation::Horizontal, 4);
        root.set_hexpand(true);
        root.add_css_class("thunder-pathbar-pill");

        let stack = Stack::new();
        stack.set_hexpand(true);

        let crumbs_scroll = ScrolledWindow::new();
        crumbs_scroll.set_hexpand(true);
        crumbs_scroll.set_policy(gtk4::PolicyType::Automatic, gtk4::PolicyType::Never);
        let crumbs_box = GtkBox::new(Orientation::Horizontal, 2);
        crumbs_box.set_valign(Align::Center);
        crumbs_scroll.set_child(Some(&crumbs_box));

        let entry = Entry::new();
        entry.set_hexpand(true);
        entry.set_placeholder_text(Some("Path or :command  (Tab to complete, Esc to cancel)"));

        let edit_btn = Button::from_icon_name("document-edit-symbolic");
        edit_btn.set_tooltip_text(Some("Edit Path / Command (Ctrl+L)"));
        edit_btn.set_has_frame(false);

        stack.add_named(&crumbs_scroll, Some("crumbs"));
        stack.add_named(&entry, Some("edit"));
        stack.set_visible_child_name("crumbs");

        root.append(&stack);
        root.append(&edit_btn);

        let current_path = Rc::new(RefCell::new(initial_path.to_path_buf()));
        let completions = Rc::new(RefCell::new((String::new(), Vec::new(), 0usize)));

        let bar = Self {
            widget: root,
            stack,
            crumbs_box,
            entry,
            current_path,
            completions,
        };
        bar.rebuild_crumbs(initial_path, &on_action);

        // Toggle edit mode
        {
            let b = bar.clone();
            edit_btn.connect_clicked(move |_| b.focus_edit());
        }

        // Submit path or :command
        {
            let s = bar.stack.clone();
            let on_act = on_action.clone();
            bar.entry.connect_activate(move |e| {
                let text = e.text().trim().to_string();
                s.set_visible_child_name("crumbs");
                if text.is_empty() {
                    return;
                }
                if let Some(cmd) = text.strip_prefix(':') {
                    on_act(PathBarAction::Command(cmd.trim().to_string()));
                } else {
                    on_act(PathBarAction::Navigate(PathBuf::from(expand_tilde(&text))));
                }
            });
        }

        // Tab-completion and Escape handling
        let key_ctrl = EventControllerKey::new();
        {
            let entry_c = bar.entry.clone();
            let stack_c = bar.stack.clone();
            let comp_c = bar.completions.clone();
            let rt = runtime;
            key_ctrl.connect_key_pressed(move |_, key, _, _| {
                if key == gtk4::gdk::Key::Escape {
                    stack_c.set_visible_child_name("crumbs");
                    return glib::Propagation::Stop;
                }
                if key == gtk4::gdk::Key::Tab {
                    let typed = entry_c.text().to_string();
                    if typed.starts_with(':') {
                        return glib::Propagation::Stop;
                    }
                    // Cycle cached matches if prefix unchanged.
                    let mut guard = comp_c.borrow_mut();
                    if !guard.1.is_empty() && typed == guard.1[guard.2] {
                        guard.2 = (guard.2 + 1) % guard.1.len();
                        let next = guard.1[guard.2].clone();
                        drop(guard);
                        entry_c.set_text(&next);
                        entry_c.set_position(-1);
                        return glib::Propagation::Stop;
                    }
                    drop(guard);

                    let (tx, rx) = async_channel::bounded(1);
                    let typed_bg = typed.clone();
                    rt.spawn(async move {
                        let matches = complete_path_prefix(typed_bg, 32).await;
                        let _ = tx.send(matches).await;
                    });
                    let entry_ui = entry_c.clone();
                    let comp_ui = comp_c.clone();
                    glib::spawn_future_local(async move {
                        if let Ok(matches) = rx.recv().await {
                            if let Some(first) = matches.first().cloned() {
                                *comp_ui.borrow_mut() = (typed, matches, 0);
                                entry_ui.set_text(&first);
                                entry_ui.set_position(-1);
                            }
                        }
                    });
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
        }
        bar.entry.add_controller(key_ctrl);

        bar
    }

    pub fn focus_edit(&self) {
        let p = self.current_path.borrow().to_string_lossy().into_owned();
        self.entry.set_text(&p);
        self.stack.set_visible_child_name("edit");
        self.entry.grab_focus();
        self.entry.select_region(0, -1);
    }

    pub fn set_path(&self, path: &Path, archive_inner: Option<&str>, on_action: &Rc<dyn Fn(PathBarAction)>) {
        *self.current_path.borrow_mut() = path.to_path_buf();
        self.stack.set_visible_child_name("crumbs");
        self.rebuild_crumbs(path, on_action);
        if let Some(inner) = archive_inner {
            if !inner.is_empty() {
                let sep = Label::new(Some("▸"));
                sep.add_css_class("dim-label");
                self.crumbs_box.append(&sep);
                let lbl = Label::new(Some(inner));
                lbl.add_css_class("thunder-badge");
                self.crumbs_box.append(&lbl);
            }
        }
    }

    fn rebuild_crumbs(&self, path: &Path, on_action: &Rc<dyn Fn(PathBarAction)>) {
        while let Some(child) = self.crumbs_box.first_child() {
            self.crumbs_box.remove(&child);
        }

        let mut acc = PathBuf::from("/");
        let home_dir = dirs::home_dir();

        if let Some(ref h) = home_dir {
            if path.starts_with(h) {
                let home_btn = Button::new();
                home_btn.add_css_class("thunder-breadcrumb-btn");
                home_btn.set_has_frame(false);
                let hb = GtkBox::new(Orientation::Horizontal, 4);
                hb.append(&gtk4::Image::from_icon_name("user-home-symbolic"));
                hb.append(&Label::new(Some("~")));
                home_btn.set_child(Some(&hb));
                let target = h.clone();
                let on_act = on_action.clone();
                home_btn.connect_clicked(move |_| on_act(PathBarAction::Navigate(target.clone())));
                self.crumbs_box.append(&home_btn);

                if let Ok(rel) = path.strip_prefix(h) {
                    acc = h.clone();
                    for comp in rel.components() {
                        if let std::path::Component::Normal(seg) = comp {
                            acc.push(seg);
                            let sep = Label::new(Some("›"));
                            sep.set_opacity(0.45);
                            self.crumbs_box.append(&sep);

                            let btn = Button::with_label(&seg.to_string_lossy());
                            btn.add_css_class("thunder-breadcrumb-btn");
                            btn.set_has_frame(false);
                            let target = acc.clone();
                            let on_act = on_action.clone();
                            btn.connect_clicked(move |_| on_act(PathBarAction::Navigate(target.clone())));
                            self.crumbs_box.append(&btn);
                        }
                    }
                }
                return;
            }
        }

        let root_btn = Button::with_label("/");
        root_btn.add_css_class("thunder-breadcrumb-btn");
        root_btn.set_has_frame(false);
        {
            let on_act = on_action.clone();
            let target = PathBuf::from("/");
            root_btn.connect_clicked(move |_| on_act(PathBarAction::Navigate(target.clone())));
        }
        self.crumbs_box.append(&root_btn);

        for comp in path.components() {
            if let std::path::Component::Normal(seg) = comp {
                acc.push(seg);
                let sep = Label::new(Some("›"));
                sep.set_opacity(0.5);
                self.crumbs_box.append(&sep);

                let btn = Button::with_label(&seg.to_string_lossy());
                btn.add_css_class("thunder-breadcrumb-btn");
                btn.set_has_frame(false);
                let target = acc.clone();
                let on_act = on_action.clone();
                btn.connect_clicked(move |_| on_act(PathBarAction::Navigate(target.clone())));
                self.crumbs_box.append(&btn);
            }
        }
    }
}
