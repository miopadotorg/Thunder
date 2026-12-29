// src/fs/mounts.rs — Non-blocking /proc/self/mountinfo parser & remote mount guard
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
    let mut result: Vec<MountInfo> = Vec::new();

    for line in content.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let left_fields: Vec<&str> = left.split_whitespace().collect();
        let right_fields: Vec<&str> = right.split_whitespace().collect();
        // Something mounted on top hides what was there before, even if it is not worth listing.
        if let Some(mp) = left_fields.get(4).map(|f| unescape_mount_field(f)) {
            result.retain(|m| m.mount_point != Path::new(&mp));
        }
        if left_fields.len() < 5 || right_fields.len() < 2 {
            continue;
        }

        let mp_raw = unescape_mount_field(left_fields[4]);
        let fs_type = right_fields[0].to_string();
        let source = unescape_mount_field(right_fields[1]);

        if should_skip_mount(&mp_raw, &fs_type) {
            continue;
        }
        let mount_point = PathBuf::from(&mp_raw);
        let kind = classify_mount(&mp_raw, &fs_type);
        let is_ejectable = kind != MountKind::Local || is_user_mount(&mp_raw);

        let label = if mp_raw == "/" {
            "File System".into()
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

/// Folders whose mounts belong to the user rather than to the system.
fn is_user_mount(mp: &str) -> bool {
    ["/run/media/", "/media/", "/mnt/"].iter().any(|p| mp.starts_with(p)) || mp == "/mnt"
}

fn should_skip_mount(mp: &str, fs_type: &str) -> bool {
    if mp == "/" || is_user_mount(mp) || mp.contains("/gvfs/") {
        return false;
    }
    const VIRTUAL_FS: &[&str] = &[
        "proc", "sysfs", "devtmpfs", "devpts", "cgroup", "cgroup2", "securityfs", "pstore", "bpf",
        "tracefs", "debugfs", "configfs", "fusectl", "hugetlbfs", "mqueue", "efivarfs", "autofs",
        "nsfs", "overlay", "squashfs", "ramfs", "rpc_pipefs", "tmpfs", "binfmt_misc", "selinuxfs",
        "fuse.portal", "fuse.lxcfs", "fuse.gvfsd-fuse", "nullfs",
    ];
    const SYSTEM_DIRS: &[&str] = &["/sys", "/proc", "/dev", "/run", "/boot", "/efi", "/snap", "/var", "/etc", "/tmp", "/usr"];
    VIRTUAL_FS.contains(&fs_type) || SYSTEM_DIRS.iter().any(|d| Path::new(mp).starts_with(d))
}

fn classify_mount(mp: &str, fs_type: &str) -> MountKind {
    const NETWORK_FS: &[&str] = &[
        "cifs", "smb3", "smbfs", "nfs", "nfs4", "ncpfs", "afs", "ceph", "9p", "davfs", "glusterfs",
        "fuse.sshfs", "fuse.gvfsd-fuse", "fuse.rclone", "fuse.mtpfs", "fuse.simple-mtpfs",
        "fuse.jmtpfs", "fuse.davfs", "fuse.davfs2", "fuse.curlftpfs", "fuse.glusterfs", "fuse.s3fs",
        "fuse.go-mtpfs", "fuse.kio-fuse",
    ];
    if NETWORK_FS.contains(&fs_type) || mp.contains("/gvfs") && mp.starts_with("/run/user/") {
        return MountKind::Network;
    }
    if mp.starts_with("/run/media/") || mp.starts_with("/media/") {
        return MountKind::Removable;
    }
    MountKind::Local
}

/// Decodes the `\040` style escapes the kernel uses for spaces, tabs, newlines and backslashes.
fn unescape_mount_field(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let mut rest = s.as_bytes();
    while let Some((&c, tail)) = rest.split_first() {
        let code = tail.get(..3).and_then(|d| std::str::from_utf8(d).ok()).and_then(|d| u8::from_str_radix(d, 8).ok());
        match code {
            Some(b) if c == b'\\' => {
                out.push(b);
                rest = &tail[3..];
            }
            _ => {
                out.push(c);
                rest = tail;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Uses longest mountpoint prefix match to determine if `path` resides on a remote/network share.
pub fn is_remote_path(path: &Path, mounts: &[MountInfo]) -> bool {
    // GVfs shows its shares below one mount that is not listed itself.
    if path.components().any(|c| c.as_os_str() == "gvfs") && path.starts_with("/run/user") {
        return true;
    }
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
        .stdin(std::process::Stdio::null())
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
        .arg("--")
        .arg(&path)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|e| ThunderError::from_io(&path, e))?;
    if out.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(ThunderError::Op(if stderr.is_empty() {
            format!("Failed to unmount {}", path.display())
        } else {
            stderr
        }))
    }
}

#[derive(Debug, Clone)]
pub struct RemovableDevice {
    pub dev_path: String,
    pub label: String,
    pub size: String,
}

/// Discovers unmounted removable USB/external partitions via `lsblk -J`.
pub async fn list_unmounted_removable() -> Vec<RemovableDevice> {
    let out = tokio::process::Command::new("lsblk")
        .args(["-J", "-p", "-o", "NAME,LABEL,SIZE,MOUNTPOINT,TRAN,RM,TYPE,FSTYPE"])
        .output()
        .await;
    let Ok(out) = out else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    parse_lsblk(&out.stdout)
}

fn collect_removable(node: &serde_json::Value, parent_rm: bool, out: &mut Vec<RemovableDevice>) {
    let text = |key: &str| node.get(key).and_then(|v| v.as_str()).unwrap_or_default();
    // Older versions of lsblk print booleans as "0" and "1".
    let rm = parent_rm
        || node.get("rm").is_some_and(|v| v.as_bool().unwrap_or(v.as_str() == Some("1")))
        || text("tran") == "usb";
    // A stick can be formatted as a whole, without partitions.
    let mountable = !matches!(text("fstype"), "" | "swap" | "LVM2_member" | "linux_raid_member" | "crypto_LUKS");
    if rm && mountable && text("mountpoint").is_empty() {
        let dev_path = text("name").to_string();
        let label = match text("label") {
            "" => dev_path.trim_start_matches("/dev/").to_string(),
            l => l.to_string(),
        };
        out.push(RemovableDevice { dev_path, label, size: text("size").to_string() });
    }
    for child in node.get("children").and_then(|v| v.as_array()).into_iter().flatten() {
        collect_removable(child, rm, out);
    }
}

pub fn parse_lsblk(json: &[u8]) -> Vec<RemovableDevice> {
    let mut found = Vec::new();
    let tree: serde_json::Value = serde_json::from_slice(json).unwrap_or_default();
    for dev in tree.get("blockdevices").and_then(|v| v.as_array()).into_iter().flatten() {
        collect_removable(dev, false, &mut found);
    }
    found
}

/// Mounts an unmounted removable block device via `udisksctl mount -b <dev_path>`.
pub async fn udisks_mount_device(dev_path: &str) -> Result<Option<PathBuf>> {
    let out = tokio::process::Command::new("udisksctl")
        .args(["mount", "--no-user-interaction", "-b", dev_path])
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|e| ThunderError::from_io("udisksctl", e))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(ThunderError::Op(if err.is_empty() {
            format!("Failed to mount {dev_path}")
        } else {
            err
        }));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    // Format: "Mounted /dev/sdb1 at /run/media/user/LABEL."
    let mp = stdout
        .split_once(" at ")
        .map(|(_, rest)| rest.trim().trim_end_matches('.'))
        .map(PathBuf::from);
    Ok(mp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mountinfo_is_reduced_to_what_people_look_for() {
        let raw = r"22 1 0:5 / /proc rw - proc proc rw
1 0 8:2 / / rw - overlay overlay rw
30 1 8:1 / /boot/efi rw - vfat /dev/sda1 rw
31 1 7:1 / /snap/core/1 ro - squashfs /dev/loop1 ro
32 1 8:3 / /home rw - ext4 /dev/sda3 rw
33 1 8:17 / /run/media/me/My\040Stick rw - vfat /dev/sdb1 rw
34 1 0:44 / /mnt/nas rw - nfs4 nas:/export rw
35 1 8:33 / /mnt/data rw - ext4 /dev/sdc1 rw
36 1 0:50 / /home/me/remote rw - fuse.sshfs me@host:/ rw
37 33 8:18 / /run/media/me/My\040Stick rw - ext4 /dev/sdb2 rw";
        let got = parse_mountinfo(raw);
        let list: Vec<(&str, MountKind)> = got.iter().map(|m| (m.mount_point.to_str().unwrap(), m.kind)).collect();
        assert_eq!(
            list,
            [
                ("/", MountKind::Local),
                ("/home", MountKind::Local),
                ("/mnt/data", MountKind::Local),
                ("/run/media/me/My Stick", MountKind::Removable),
                ("/home/me/remote", MountKind::Network),
                ("/mnt/nas", MountKind::Network),
            ]
        );
        assert_eq!(got[3].fs_type, "ext4", "the newest mount hides the one below");
        assert!(is_remote_path(Path::new("/mnt/nas/x"), &got) && !is_remote_path(Path::new("/mnt/nasty"), &got));
    }

    #[test]
    fn lsblk_output_of_old_and_new_versions() {
        let raw = br#"{"blockdevices":[
            {"name":"/dev/sda","rm":"0","type":"disk","children":[{"name":"/dev/sda1","rm":"0","fstype":"ext4","mountpoint":"/"}]},
            {"name":"/dev/sdb","rm":"1","type":"disk","fstype":"vfat","label":"CARD","size":"8G","mountpoint":null},
            {"name":"/dev/sdc","rm":false,"tran":"usb","type":"disk","fstype":null,"children":[
                {"name":"/dev/sdc1","rm":false,"fstype":"ext4","label":null,"size":"1T","mountpoint":null},
                {"name":"/dev/sdc2","rm":false,"fstype":"swap","mountpoint":null},
                {"name":"/dev/sdc3","rm":false,"fstype":"ext4","mountpoint":"/run/media/x"}]}]}"#;
        let got: Vec<(String, String)> = parse_lsblk(raw).into_iter().map(|d| (d.dev_path, d.label)).collect();
        assert_eq!(got, [("/dev/sdb".into(), "CARD".into()), ("/dev/sdc1".into(), "sdc1".into())]);
        assert!(parse_lsblk(b"garbage").is_empty());
    }
}
