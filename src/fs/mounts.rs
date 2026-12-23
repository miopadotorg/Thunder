// src/fs/mounts.rs — Non-blocking /proc/self/mountinfo parser & remote mount guard
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::RwLock;
use tokio::runtime::Handle;

use crate::error::{Result, ThunderError};
use crate::fs::scanner::query_disk_usage_sync;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountKind {
    Local,
    Removable,
    Network,
}

#[derive(Debug, Clone)]
pub struct MountInfo {
    pub label: String,
    pub mount_point: PathBuf,
    pub fs_type: String,
    pub source: String,
    pub kind: MountKind,
    pub is_ejectable: bool,
}

/// Thread-safe cached mount table refreshed asynchronously on the background pool.
pub struct MountMonitor {
    handle: Handle,
    cached: Arc<RwLock<Vec<MountInfo>>>,
}

impl MountMonitor {
    pub fn new(handle: Handle) -> Self {
        Self {
            handle,
            cached: Arc::new(RwLock::new(Vec::new())),
        }
    }

    pub fn snapshot(&self) -> Vec<MountInfo> {
        self.cached.read().clone()
    }

    pub fn is_remote_path(&self, path: &Path) -> bool {
        let guard = self.cached.read();
        is_remote_path(path, &guard)
    }

    pub async fn refresh(&self) -> Vec<MountInfo> {
        let list = read_mounts_async().await;
        *self.cached.write() = list.clone();
        list
    }

    pub fn refresh_detached(&self, tx: async_channel::Sender<Vec<MountInfo>>) {
        let cached = self.cached.clone();
        self.handle.spawn(async move {
            let list = read_mounts_async().await;
            *cached.write() = list.clone();
            let _ = tx.send(list).await;
        });
    }
}

pub async fn read_mounts_async() -> Vec<MountInfo> {
    let raw = tokio::fs::read_to_string("/proc/self/mountinfo")
        .await
        .unwrap_or_default();
    parse_mountinfo(&raw)
}

pub fn parse_mountinfo(content: &str) -> Vec<MountInfo> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();

    for line in content.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let left_fields: Vec<&str> = left.split_whitespace().collect();
        let right_fields: Vec<&str> = right.split_whitespace().collect();
        if left_fields.len() < 5 || right_fields.len() < 2 {
            continue;
        }

        let mp_raw = unescape_mount_field(left_fields[4]);
        let fs_type = right_fields[0].to_string();
        let source = unescape_mount_field(right_fields[1]);

        if should_skip_mount(&mp_raw, &fs_type) {
            continue;
        }
        if !seen.insert(mp_raw.clone()) {
            continue;
        }

        let mount_point = PathBuf::from(&mp_raw);
        let kind = classify_mount(&mp_raw, &fs_type);
        let is_ejectable = kind != MountKind::Local;

        let label = if mp_raw == "/" {
            "Root Filesystem".into()
        } else {
            mount_point
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| mp_raw.clone())
        };

        result.push(MountInfo {
            label,
            mount_point,
            fs_type,
            source,
            kind,
            is_ejectable,
        });
    }

    result.sort_by(|a, b| {
        let rank = |k: MountKind| match k {
            MountKind::Local => 0,
            MountKind::Removable => 1,
            MountKind::Network => 2,
        };
        rank(a.kind)
            .cmp(&rank(b.kind))
            .then_with(|| a.mount_point.cmp(&b.mount_point))
    });
    result
}

fn should_skip_mount(mp: &str, fs_type: &str) -> bool {
    const IGNORED_FS: &[&str] = &[
        "proc",
        "sysfs",
        "devtmpfs",
        "devpts",
        "cgroup",
        "cgroup2",
        "securityfs",
        "pstore",
        "bpf",
        "tracefs",
        "debugfs",
        "configfs",
        "fusectl",
        "hugetlbfs",
        "mqueue",
        "efivarfs",
        "autofs",
        "nsfs",
        "overlay",
        "squashfs",
        "ramfs",
        "rpc_pipefs",
    ];
    if IGNORED_FS.contains(&fs_type) {
        return true;
    }
    if fs_type == "tmpfs" && mp != "/tmp" && !mp.starts_with("/run/media/") {
        return true;
    }
    if mp.starts_with("/sys/")
        || mp.starts_with("/proc/")
        || mp.starts_with("/dev/")
        || mp.starts_with("/run/user/") && !mp.contains("/gvfs")
    {
        return true;
    }
    false
}

fn classify_mount(mp: &str, fs_type: &str) -> MountKind {
    const NETWORK_FS: &[&str] = &[
        "cifs",
        "smb3",
        "nfs",
        "nfs4",
        "fuse.sshfs",
        "fuse.gvfsd-fuse",
        "fuse.rclone",
        "fuse.mtpfs",
        "fuse.simple-mtpfs",
    ];
    if NETWORK_FS.contains(&fs_type) || mp.contains("/gvfs/") {
        return MountKind::Network;
    }
    if mp.starts_with("/run/media/") || mp.starts_with("/media/") || mp.starts_with("/mnt/") {
        return MountKind::Removable;
    }
    MountKind::Local
}

fn unescape_mount_field(s: &str) -> String {
    s.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

/// Uses longest mountpoint prefix match to determine if `path` resides on a remote/network share.
pub fn is_remote_path(path: &Path, mounts: &[MountInfo]) -> bool {
    let mut best_len = 0usize;
    let mut best_kind = MountKind::Local;
    for m in mounts {
        if path.starts_with(&m.mount_point) {
            let len = m.mount_point.as_os_str().len();
            if len >= best_len {
                best_len = len;
                best_kind = m.kind;
            }
        }
    }
    best_kind == MountKind::Network
}

/// Non-blocking probe guarding against hung SMB/NFS/VPN mounts.
pub async fn probe_mount_reachable(path: PathBuf, timeout: Duration) -> bool {
    let res = tokio::time::timeout(
        timeout,
        tokio::task::spawn_blocking(move || query_disk_usage_sync(&path).is_ok()),
    )
    .await;
    matches!(res, Ok(Ok(true)))
}

/// Unmounts a removable or network mount asynchronously via `gio mount -u` or `umount`.
pub async fn unmount_path(path: PathBuf) -> Result<()> {
    let gio_status = tokio::process::Command::new("gio")
        .args(["mount", "-u"])
        .arg(&path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await;
    if let Ok(st) = gio_status {
        if st.success() {
            return Ok(());
        }
    }
    let out = tokio::process::Command::new("umount")
        .arg(&path)
        .output()
        .await
        .map_err(|e| ThunderError::from_io(&path, e))?;
    if out.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(ThunderError::Config(if stderr.is_empty() {
            format!("Failed to unmount {}", path.display())
        } else {
            stderr
        }))
    }
}
