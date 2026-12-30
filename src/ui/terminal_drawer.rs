// src/ui/terminal_drawer.rs — F4 integrated terminal drawer backed by NativePty
use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use gtk4::prelude::*;
use gtk4::{
    gdk, glib, Box as GtkBox, Button, Entry, EventControllerKey, Label, Orientation, Revealer, RevealerTransitionType,
    ScrolledWindow, TextBuffer, TextView, WrapMode,
};

use crate::terminal::{NativePty, PtyEvent, CLEAR_SCREEN, ERASE_LINE};
use crate::ui::context::AppContext;

const MAX_BUFFER_CHARS: i32 = 80_000;
const MAX_HISTORY: usize = 500;

/// Applies what programs use to redraw the line they are on, such as progress bars.
#[derive(Default)]
struct LastLine {
    chars: Vec<char>,
    col: usize,
}

/// What `LastLine` has to say about new output.
#[derive(Debug, Default, PartialEq)]
struct Update {
    /// Everything before is gone.
    cleared: bool,
    /// Replaces the last line. May have several lines itself.
    text: String,
}

impl LastLine {
    fn feed(&mut self, output: &str) -> Update {
        let mut up = Update::default();
        for c in output.chars() {
            match c {
                '\n' => {
                    up.text.extend(self.chars.drain(..));
                    up.text.push('\n');
                    self.col = 0;
                }
                '\r' => self.col = 0,
                '\x08' => self.col = self.col.saturating_sub(1),
                ERASE_LINE => self.chars.truncate(self.col),
                CLEAR_SCREEN => {
                    self.chars.clear();
                    self.col = 0;
                    up = Update { cleared: true, text: String::new() };
                }
                c if self.col < self.chars.len() => {
                    self.chars[self.col] = c;
                    self.col += 1;
                }
                c => {
                    self.chars.push(c);
                    self.col += 1;
                }
            }
        }
        up.text.extend(&self.chars);
        up
    }
}

#[derive(Clone)]
pub struct TerminalDrawer(Rc<Inner>);

struct Inner {
    widget: Revealer,
    ctx: AppContext,
    pty: RefCell<Option<NativePty>>,
    /// Counts shells, so that the end of an old one does not touch a new one.
    session: Cell<u64>,
    last_line: RefCell<LastLine>,
    buffer: TextBuffer,
    view: TextView,
    input: Entry,
    /// Commands that were sent, and the one that is shown while going through them.
    history: RefCell<Vec<String>>,
    at: Cell<Option<usize>>,
    on_toggle: Box<dyn Fn(bool)>,
}

impl TerminalDrawer {
    /// `on_toggle` hears when the drawer opens or closes.
    pub fn new(ctx: &AppContext, on_toggle: impl Fn(bool) + 'static) -> Self {
        let head = GtkBox::new(Orientation::Horizontal, 6);
        head.set_margin_start(8);
        head.set_margin_end(8);
        let title = Label::builder().label("Terminal").xalign(0.0).hexpand(true).css_classes(["heading"]).build();
        let button = |label: &str, tip: &str| {
            let b = Button::builder().label(label).has_frame(false).tooltip_text(tip).focus_on_click(false).build();
            head.append(&b);
            b
        };
        head.append(&title);
        let stop = button("Ctrl+C", "Stop the running program");
        let clear = button("Clear", "Remove the output shown");
        let close = Button::builder().icon_name("window-close-symbolic").has_frame(false).tooltip_text("Hide").build();
        head.append(&close);

        let view = TextView::builder().editable(false).cursor_visible(false).monospace(true).wrap_mode(WrapMode::Char).build();
        view.add_css_class("thunder-terminal-view");
        let scroll = ScrolledWindow::builder().vexpand(true).child(&view).build();
        let input = Entry::builder().placeholder_text("Type a command and press Enter").build();
        input.set_margin_start(6);
        input.set_margin_end(6);
        input.set_margin_bottom(6);
        input.add_css_class("monospace");

        let content = GtkBox::new(Orientation::Vertical, 4);
        content.add_css_class("thunder-terminal-drawer");
        content.set_height_request(230);
        content.append(&head);
        content.append(&scroll);
        content.append(&input);
        let widget = Revealer::builder()
            .transition_type(RevealerTransitionType::SlideUp)
            .transition_duration(140)
            .reveal_child(false)
            .visible(false)
            .child(&content)
            .build();
        widget.connect_child_revealed_notify(|r| {
            if !r.reveals_child() && !r.is_child_revealed() {
                r.set_visible(false);
            }
        });

        let me = Self(Rc::new(Inner {
            widget,
            ctx: ctx.clone(),
            pty: RefCell::default(),
            session: Cell::new(0),
            last_line: RefCell::default(),
            buffer: view.buffer(),
            view,
            input,
            history: RefCell::default(),
            at: Cell::new(None),
            on_toggle: Box::new(on_toggle),
        }));
        let weak = Rc::downgrade(&me.0);
        let on = move |run: fn(&TerminalDrawer)| {
            let weak = weak.clone();
            move || {
                if let Some(me) = weak.upgrade() {
                    run(&Self(me));
                }
            }
        };
        let run = on(Self::send);
        me.0.input.connect_activate(move |_| run());
        let run = on(|t| {
            if let Some(p) = &*t.0.pty.borrow() {
                let _ = p.send_ctrl_c();
            }
        });
        stop.connect_clicked(move |_| run());
        let run = on(Self::clear);
        clear.connect_clicked(move |_| run());
        let run = on(Self::hide);
        close.connect_clicked(move |_| run());

        let keys = EventControllerKey::new();
        let weak = Rc::downgrade(&me.0);
        keys.connect_key_pressed(move |_, key, _, mods| {
            let Some(t) = weak.upgrade().map(Self) else { return glib::Propagation::Proceed };
            let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
            match key {
                gdk::Key::Up => t.recall(-1),
                gdk::Key::Down => t.recall(1),
                gdk::Key::Escape => t.hide(),
                // With a selection in the input this copies as everywhere else.
                gdk::Key::c if ctrl && t.0.input.selection_bounds().is_none() => t.write(&[3]),
                gdk::Key::d if ctrl => t.write(&[4]),
                gdk::Key::z if ctrl && t.0.input.text().is_empty() => t.write(&[26]),
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        // Before the entry, which uses these keys itself.
        keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
        me.0.input.add_controller(keys);

        let weak = Rc::downgrade(&me.0);
        me.0.view.connect_map(move |_| {
            let weak = weak.clone();
            let size = Cell::new((0, 0));
            glib::timeout_add_local(Duration::from_millis(400), move || match weak.upgrade() {
                Some(t) if t.view.is_mapped() => {
                    t.tick(&size);
                    glib::ControlFlow::Continue
                }
                _ => glib::ControlFlow::Break,
            });
        });
        me
    }

    pub fn widget(&self) -> &Revealer {
        &self.0.widget
    }

    pub fn is_open(&self) -> bool {
        self.0.widget.reveals_child()
    }

    /// Whether a program is running in it.
    pub fn is_busy(&self) -> bool {
        self.0.pty.borrow().as_ref().is_some_and(|p| !p.is_idle())
    }

    pub fn has_focus(&self) -> bool {
        self.0.widget.focus_child().is_some()
    }

    pub fn show(&self, cwd: &Path) {
        self.0.widget.set_visible(true);
        self.0.widget.set_reveal_child(true);
        if self.0.pty.borrow().is_none() {
            self.start(cwd);
        } else {
            self.sync_dir(cwd);
        }
        self.0.input.grab_focus();
        (self.0.on_toggle)(true);
    }

    pub fn hide(&self) {
        self.0.widget.set_reveal_child(false);
        (self.0.on_toggle)(false);
    }

    /// Changes to another folder, unless a program is running or the drawer is closed.
    pub fn sync_dir(&self, cwd: &Path) {
        if let Some(p) = self.0.pty.borrow().as_ref().filter(|_| self.is_open()) {
            let _ = p.cd_to(cwd);
        }
    }

    /// Opens the drawer and runs a program in `dir`. Fails while another one is running there.
    pub fn run(&self, dir: &Path, program: &Path) -> Result<(), String> {
        use std::os::unix::ffi::OsStrExt;
        let quoted = shlex::bytes::try_quote(program.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        if self.is_busy() {
            return Err("Another program is still running in the terminal".into());
        }
        self.show(dir);
        self.write(&[&quoted[..], b"\n"].concat());
        Ok(())
    }

    fn write(&self, bytes: &[u8]) {
        if let Some(p) = &*self.0.pty.borrow() {
            let _ = p.write_bytes(bytes);
        }
    }

    fn send(&self) {
        let text = self.0.input.text().to_string();
        self.0.input.set_text("");
        self.0.at.set(None);
        if text.trim() == "clear" {
            self.clear();
            return;
        }
        if self.0.pty.borrow().is_none() {
            let home = dirs::home_dir().unwrap_or_else(|| "/".into());
            self.start(&home);
        }
        if let Some(p) = &*self.0.pty.borrow() {
            let secret = p.wants_password();
            let _ = p.send_command(&text);
            let mut history = self.0.history.borrow_mut();
            if !secret && !text.trim().is_empty() && history.last() != Some(&text) {
                history.push(text);
                if history.len() > MAX_HISTORY {
                    history.remove(0);
                }
            }
        }
    }

    /// Leaves only the line of the prompt.
    fn clear(&self) {
        self.0.buffer.set_text(&self.0.last_line.borrow().chars.iter().collect::<String>());
    }

    fn recall(&self, step: i32) {
        let history = self.0.history.borrow();
        let next = match (self.0.at.get(), step) {
            (None, -1) => history.len().checked_sub(1),
            (None, _) => None,
            (Some(i), -1) => Some(i.saturating_sub(1)),
            (Some(i), _) => Some(i + 1).filter(|i| *i < history.len()),
        };
        self.0.at.set(next);
        self.0.input.set_text(next.map_or("", |i| &history[i]));
        self.0.input.set_position(-1);
    }

    fn start(&self, cwd: &Path) {
        let session = self.0.session.get() + 1;
        self.0.session.set(session);
        let (tx, rx) = async_channel::unbounded();
        match NativePty::spawn(&self.0.ctx.cfg.shell(), cwd, &self.0.ctx.runtime.handle(), tx) {
            Ok(p) => {
                self.0.pty.replace(Some(p));
            }
            Err(e) => {
                self.0.output(&format!("Could not start the shell: {e}\n"));
                return;
            }
        }
        let weak = Rc::downgrade(&self.0);
        glib::spawn_future_local(async move {
            while let Ok(evt) = rx.recv().await {
                let Some(me) = weak.upgrade().filter(|t| t.session.get() == session) else { return };
                match evt {
                    PtyEvent::Output(text) => me.output(&text),
                    PtyEvent::Exited(code) => {
                        me.pty.replace(None);
                        me.output(&format!("\n[The shell ended with code {code}. The next command starts a new one.]\n"));
                        return;
                    }
                }
            }
        });
    }
}

impl Inner {
    fn output(&self, text: &str) {
        let up = self.last_line.borrow_mut().feed(text);
        let buf = &self.buffer;
        let mut start = if up.cleared { buf.start_iter() } else { buf.end_iter() };
        start.set_line_offset(0);
        buf.delete(&mut start, &mut buf.end_iter());
        buf.insert(&mut buf.end_iter(), &up.text);
        let extra = buf.char_count() - MAX_BUFFER_CHARS;
        if extra > 0 {
            // Some more than needed, so that this does not happen all the time.
            let mut cut = buf.iter_at_offset(extra + MAX_BUFFER_CHARS / 8);
            cut.forward_line();
            buf.delete(&mut buf.start_iter(), &mut cut);
        }
        self.view.scroll_to_iter(&mut buf.end_iter(), 0.0, false, 0.0, 1.0);
    }

    /// Keeps the size of the terminal and the look of the input up to date.
    fn tick(&self, known: &Cell<(u16, u16)>) {
        let pty = self.pty.borrow();
        let secret = pty.as_ref().is_some_and(NativePty::wants_password);
        if self.input.property::<bool>("visibility") == secret {
            self.input.set_visibility(!secret);
            self.input.set_placeholder_text(Some(if secret { "Password" } else { "Type a command and press Enter" }));
        }
        let Some(p) = &*pty else {
            known.set((0, 0));
            return;
        };
        let (w, h) = self.view.create_pango_layout(Some("0000000000")).pixel_size();
        let area = self.view.visible_rect();
        let margins = self.view.left_margin() + self.view.right_margin();
        let cols = (area.width() - margins).max(0) * 10 / w.max(1);
        let size = ((area.height() / h.max(1)).clamp(2, 500) as u16, cols.clamp(20, 1000) as u16);
        if known.replace(size) != size {
            let _ = p.resize(size.0, size.1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redrawn_lines_end_up_as_on_a_terminal() {
        let mut l = LastLine::default();
        assert_eq!(l.feed("one\ntw").text, "one\ntw");
        assert_eq!(l.feed("o\n 10%").text, "two\n 10%");
        assert_eq!(l.feed("\r 20%").text, " 20%");
        assert_eq!(l.feed("\r\x0bdone").text, "done");
        assert_eq!(l.feed("\x08\x08\x08\x08\x08gone\n").text, "gone\n");
        assert_eq!(l.feed("ab\x0cc"), Update { cleared: true, text: "c".into() });
    }
}
