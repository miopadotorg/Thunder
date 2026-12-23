// src/main.rs — Entry point for Thunder File Manager
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use gtk4::gdk::Display;
use gtk4::prelude::*;
use gtk4::{Application, CssProvider};

use thunder_fm::config::folder_colors::FolderColorStore;
use thunder_fm::config::{AppConfig, SessionState, XdgPaths};
use thunder_fm::runtime::RuntimeHub;
use thunder_fm::ui::window::ThunderWindow;
use thunder_fm::ui::{build_theme_css, ThemeOptions};

fn main() {
    let xdg = XdgPaths::resolve();
    let cfg = AppConfig::load_or_default(&xdg);
    let mut session = SessionState::load_or_default(&xdg, &cfg);
    let folder_colors = FolderColorStore::load(xdg.folder_colors_file.clone());

    // Optional CLI startup path argument overrides left active tab.
    if let Some(arg) = std::env::args().nth(1) {
        let p = PathBuf::from(arg);
        if p.exists() {
            let abs = std::fs::canonicalize(&p).unwrap_or(p);
            if session.left_tabs.is_empty() {
                session.left_tabs.push(abs);
                session.left_active_tab = 0;
            } else {
                let idx = session.left_active_tab.min(session.left_tabs.len() - 1);
                session.left_tabs[idx] = abs;
            }
        }
    }

    let runtime = RuntimeHub::new(cfg.thumbnail_config(&xdg), cfg.remote_timeout_ms);

    let app = Application::builder()
        .application_id("org.thunder.FileManager")
        .build();

    let provider_slot: Rc<RefCell<Option<CssProvider>>> = Rc::new(RefCell::new(None));
    let initial_css = build_theme_css(&ThemeOptions {
        opacity: session.window_opacity,
        preset: session.glass_theme.clone(),
        accent: session.accent_color.clone(),
        corner_radius: session.corner_radius,
        font_size: session.font_size,
        compact_rows: session.compact_rows,
        alternating_rows: session.alternating_rows,
    });

    let slot_startup = provider_slot.clone();
    app.connect_startup(move |_| {
        let provider = CssProvider::new();
        provider.load_from_string(&initial_css);
        if let Some(display) = Display::default() {
            // Register above STYLE_PROVIDER_PRIORITY_USER (800) so Thunder's live glass
            // transparency, themes, accents, and swatches are never overridden by ~/.config/gtk-4.0/gtk.css.
            gtk4::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk4::STYLE_PROVIDER_PRIORITY_USER + 1,
            );
        }
        *slot_startup.borrow_mut() = Some(provider);
    });

    let cfg_c = cfg.clone();
    let session_c = session.clone();
    let xdg_c = xdg.clone();
    let runtime_c = runtime.clone();
    let fc_c = folder_colors.clone();
    let slot_activate = provider_slot.clone();
    app.connect_activate(move |app| {
        let provider = slot_activate
            .borrow()
            .clone()
            .unwrap_or_else(CssProvider::new);
        let tw = ThunderWindow::build(
            app,
            cfg_c.clone(),
            session_c.clone(),
            xdg_c.clone(),
            runtime_c.clone(),
            fc_c.clone(),
            provider,
        );
        tw.window.present();
    });

    // Pass empty argv so GTK does not reject custom CLI directory arguments.
    app.run_with_args::<&str>(&[]);
}
