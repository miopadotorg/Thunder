// src/ui/devices.rs — The list of disks, phones and servers, kept up to date for all windows
use std::cell::{Cell, OnceCell, RefCell};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use gtk4::prelude::*;
use gtk4::{gio, glib};

use crate::fs::mounts::{list_unmounted_removable, udisks_mount_device, unmount_path, MountInfo, RemovableDevice};
use crate::fs::util::display_name;
use crate::ui::context::{AppContext, AppEvent};

#[derive(Default)]
pub struct Devices {
    pub mounts: RefCell<Vec<MountInfo>>,
    pub unmounted: RefCell<Vec<RemovableDevice>>,
    /// Phones, cameras and the like, which GVfs can mount.
    pub volumes: RefCell<Vec<gio::Volume>>,
    busy: Cell<bool>,
    again: Cell<bool>,
    watch: OnceCell<gio::VolumeMonitor>,
}

/// Reports whenever anything is mounted or unmounted, until nobody listens.
fn watch_mount_table(tx: &async_channel::Sender<()>) {
    let Ok(table) = std::fs::File::open("/proc/self/mountinfo") else { return };
    while !tx.is_closed() {
        let mut fd = libc::pollfd { fd: table.as_raw_fd(), events: libc::POLLPRI, revents: 0 };
        // SAFETY: `fd` is one valid entry for the length of the call.
        let ready = unsafe { libc::poll(&mut fd, 1, -1) };
        if ready > 0 && fd.revents & libc::POLLNVAL == 0 {
            // A report that is still waiting covers this change as well.
            let _ = tx.try_send(());
        } else if ready < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return;
        }
    }
}

impl AppContext {
    /// Notices disks and servers that come and go, for as long as the program runs.
    pub fn follow_devices(&self) {
        let monitor = gio::VolumeMonitor::get();
        let refresh = {
            let ctx = self.clone();
            move || ctx.refresh_devices()
        };
        let r = refresh.clone();
        monitor.connect_volume_added(move |_, _| r());
        let r = refresh.clone();
        monitor.connect_volume_removed(move |_, _| r());
        let r = refresh.clone();
        monitor.connect_mount_added(move |_, _| r());
        let r = refresh.clone();
        monitor.connect_mount_removed(move |_, _| r());
        let _ = self.devices.watch.set(monitor);
        let (tx, rx) = async_channel::bounded(1);
        let spawned = std::thread::Builder::new().name("mount-table".into()).spawn(move || watch_mount_table(&tx));
        if spawned.is_ok() {
            glib::spawn_future_local(async move {
                while rx.recv().await.is_ok() {
                    refresh();
                }
            });
        }
        self.refresh_devices();
    }

    pub fn refresh_devices(&self) {
        if self.devices.busy.replace(true) {
            self.devices.again.set(true);
            return;
        }
        let ctx = self.clone();
        glib::spawn_future_local(async move {
            let d = &ctx.devices;
            loop {
                d.again.set(false);
                let monitor = ctx.runtime.mounts.clone();
                let mounts = ctx.runtime.spawn(async move { monitor.refresh().await }).await;
                let unmounted = ctx.runtime.spawn(list_unmounted_removable()).await;
                d.mounts.replace(mounts.unwrap_or_default());
                d.unmounted.replace(unmounted.unwrap_or_default());
                let volumes = d.watch.get().map(|w| w.volumes()).unwrap_or_default();
                let disks: Vec<String> = d.unmounted.borrow().iter().map(|u| u.dev_path.clone()).collect();
                d.volumes.replace(volumes.into_iter().filter(|v| {
                    let known = v.identifier("unix-device").is_some_and(|dev| disks.iter().any(|x| *x == dev));
                    v.can_mount() && v.get_mount().is_none() && !known
                }).collect());
                ctx.events.emit(&AppEvent::Devices);
                if !d.again.get() {
                    break;
                }
            }
            d.busy.set(false);
        });
    }

    pub fn unmount(&self, path: &Path) {
        let (ctx, path) = (self.clone(), path.to_path_buf());
        glib::spawn_future_local(async move {
            let name = display_name(&path);
            let text = match ctx.runtime.spawn(unmount_path(path)).await {
                Ok(Ok(())) => format!("{name} can be removed now"),
                Ok(Err(e)) => format!("Could not unmount {name}: {e}"),
                Err(_) => return,
            };
            ctx.jobs.toast(&text);
            ctx.refresh_devices();
        });
    }

    /// Mounts a disk and passes on the folder where it shows up.
    pub fn mount_device(&self, dev: &RemovableDevice, then: impl FnOnce(PathBuf) + 'static) {
        let (ctx, dev) = (self.clone(), dev.clone());
        glib::spawn_future_local(async move {
            let path = dev.dev_path.clone();
            match ctx.runtime.spawn(async move { udisks_mount_device(&path).await }).await {
                Ok(Ok(Some(folder))) => then(folder),
                Ok(Err(e)) => ctx.jobs.toast(&format!("Could not mount {}: {e}", dev.label)),
                _ => {}
            }
            ctx.refresh_devices();
        });
    }

    pub fn mount_volume(&self, volume: &gio::Volume, then: impl FnOnce(PathBuf) + 'static) {
        let (ctx, volume) = (self.clone(), volume.clone());
        glib::spawn_future_local(async move {
            let ask = gtk4::MountOperation::new(ctx.jobs.active_window().as_ref());
            match volume.mount_future(gio::MountMountFlags::NONE, Some(&ask)).await {
                Ok(()) => match volume.get_mount().and_then(|m| m.root().path()) {
                    Some(folder) => then(folder),
                    None => ctx.jobs.toast(&format!("{} is not available as a folder. Install gvfs-fuse.", volume.name())),
                },
                // The person has already been told.
                Err(e) if e.matches(gio::IOErrorEnum::FailedHandled) => {}
                Err(e) => ctx.jobs.toast(&format!("Could not open {}: {}", volume.name(), e.message())),
            }
            ctx.refresh_devices();
        });
    }
}
