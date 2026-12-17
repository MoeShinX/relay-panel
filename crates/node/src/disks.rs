//! Which disks this machine has, for the panel's node status.
//!
//! The primary disk (`/`) has always been reported on its own. A node with a
//! data disk or two used to show nothing of them; this lists every real, local
//! disk filesystem so the panel can show them on hover and in the detail
//! drawer.
//!
//! The choosing is done by plain functions over the text of
//! `/proc/self/mountinfo`, compiled and tested on every platform. Only reading
//! that file and asking the kernel for a filesystem's size (`statvfs`) are
//! Linux-only, in [`collect_disks`] at the bottom.

use relay_shared::protocol::DiskUsage;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// Most disks reported. Machines with more than this are nearly always
/// container or snapshot mounts rather than disks anyone wants listed.
pub const MAX_DISKS: usize = 16;

/// Smallest disk listed besides `/`: 10 GiB. A real system or data disk is
/// bigger than this; what is smaller is a recovery or boot partition, or one of
/// the many small volumes a container host mounts, and none of that is a disk
/// anyone wants in the list. `/` is always listed, whatever its size. The panel
/// applies the same floor to what older nodes report (frontend `MIN_EXTRA_DISK_BYTES`).
pub const MIN_EXTRA_DISK_BYTES: u64 = 10 * 1024 * 1024 * 1024;

/// Filesystems that live on a disk of this machine and are worth listing.
/// `vfat` is mostly the EFI partition, so [`is_listed`] only lets it through
/// outside /boot. `fuseblk` is how ntfs-3g / exfat-fuse show a block device.
const DISK_FS_TYPES: &[&str] = &[
    "ext2", "ext3", "ext4", "xfs", "btrfs", "zfs", "f2fs", "jfs", "reiserfs", "bcachefs", "ntfs",
    "ntfs3", "exfat", "fuseblk", "vfat",
];

/// One line of `/proc/self/mountinfo`, the parts that matter here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    /// "major:minor" of the filesystem's device.
    pub dev: String,
    /// Where it is mounted, with `\040`-style escapes already decoded.
    pub mount: String,
    pub fs_type: String,
    /// The device (or dataset) it came from; may be "none".
    pub source: String,
    /// Mounted read-only (the per-mount `ro` option).
    pub read_only: bool,
}

/// Decode the `\NNN` octal escapes mountinfo uses for space, tab, newline and
/// backslash inside a path.
fn unescape(field: &str) -> String {
    let bytes = field.as_bytes();
    let is_oct = |b: u8| (b'0'..=b'7').contains(&b);
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && is_oct(bytes[i + 1])
            && is_oct(bytes[i + 2])
            && is_oct(bytes[i + 3])
        {
            let v = (u32::from(bytes[i + 1] - b'0') << 6)
                | (u32::from(bytes[i + 2] - b'0') << 3)
                | u32::from(bytes[i + 3] - b'0');
            // A value above 255 is not a byte; keep the text as it was.
            if let Ok(b) = u8::try_from(v) {
                out.push(b);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse the text of `/proc/self/mountinfo`. Lines that do not have the
/// expected shape are skipped.
///
/// ```text
/// 36 35 98:0 /mnt1 /mnt2 rw,noatime master:1 - ext3 /dev/root rw,errors=continue
/// (1)(2)(3)   (4)   (5)      (6)      (7)   (8) (9)   (10)         (11)
/// ```
/// (7) is zero or more optional fields; (8), a lone "-", ends them.
pub fn parse_mountinfo(text: &str) -> Vec<MountEntry> {
    text.lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split(' ').collect();
            if f.len() < 10 {
                return None;
            }
            let sep = f.iter().skip(6).position(|t| *t == "-")? + 6;
            let fs_type = f.get(sep + 1)?;
            let source = f.get(sep + 2)?;
            Some(MountEntry {
                dev: f[2].to_string(),
                mount: unescape(f[4]),
                fs_type: (*fs_type).to_string(),
                source: unescape(source),
                read_only: f[5].split(',').any(|o| o == "ro"),
            })
        })
        .collect()
}

/// `/boot`, `/boot/efi` and anything under them: small system partitions
/// nobody wants in a disk list, whatever filesystem they use.
fn is_boot_mount(mount: &str) -> bool {
    mount == "/boot" || mount.starts_with("/boot/")
}

/// Is this mount a real, local disk filesystem worth listing?
fn is_listed(e: &MountEntry) -> bool {
    if !DISK_FS_TYPES.contains(&e.fs_type.as_str()) || is_boot_mount(&e.mount) {
        return false;
    }
    // A read-only loop device is a snap/appimage style image, not a disk.
    if e.read_only && e.source.starts_with("/dev/loop") {
        return false;
    }
    // ntfs-3g shows up as fuseblk; only trust it when it is a block device,
    // not some other FUSE daemon that could hang `statvfs`.
    if e.fs_type == "fuseblk" && !e.source.starts_with("/dev/") {
        return false;
    }
    true
}

/// What makes two mounts "the same disk". Bind mounts and btrfs subvolumes
/// share a device; btrfs gives each subvolume its own anonymous major:minor,
/// so a block-device source is compared instead; ZFS datasets share one pool's
/// space, so they are compared by pool.
fn disk_key(e: &MountEntry) -> String {
    if e.fs_type == "zfs" {
        return format!("zfs:{}", zfs_pool_of(&e.source));
    }
    if e.source.starts_with('/') {
        return format!("src:{}", e.source);
    }
    format!("dev:{}", e.dev)
}

/// The mounts to report, in report order: real disk filesystems (those for
/// which `usable` is true), one per disk — the one with the shortest mount path
/// — with `/` first and the rest by mount path.
///
/// Only what is visible counts: when something is mounted over a path that
/// already had a mount, the older one is hidden and ignored.
#[cfg(test)]
fn select_disk_mounts(
    entries: &[MountEntry],
    usable: impl FnMut(&MountEntry) -> bool,
) -> Vec<MountEntry> {
    disk_groups(entries, usable)
        .into_iter()
        .map(|g| g.shown)
        .collect()
}

/// One disk: the mount it is shown as, and every visible, usable mount of it
/// (the shown one included).
struct DiskGroup {
    shown: MountEntry,
    members: Vec<MountEntry>,
}

/// [`select_disk_mounts`], keeping each disk's other mounts as well: a ZFS
/// pool's size is the sum of its datasets (see [`zfs_pool_usage`]).
fn disk_groups(
    entries: &[MountEntry],
    mut usable: impl FnMut(&MountEntry) -> bool,
) -> Vec<DiskGroup> {
    let mut last_at: HashMap<&str, usize> = HashMap::new();
    for (i, e) in entries.iter().enumerate() {
        last_at.insert(e.mount.as_str(), i);
    }

    let mut picked: Vec<(String, DiskGroup)> = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        if last_at.get(e.mount.as_str()) != Some(&i) || !is_listed(e) || !usable(e) {
            continue;
        }
        let key = disk_key(e);
        match picked.iter_mut().find(|(k, _)| *k == key) {
            None => picked.push((
                key,
                DiskGroup {
                    shown: e.clone(),
                    members: vec![e.clone()],
                },
            )),
            Some((_, g)) => {
                // Shortest path wins; a tie goes to the lexically first.
                if (e.mount.len(), &e.mount) < (g.shown.mount.len(), &g.shown.mount) {
                    g.shown = e.clone();
                }
                g.members.push(e.clone());
            }
        }
    }
    let mut picked: Vec<DiskGroup> = picked.into_iter().map(|(_, g)| g).collect();
    picked.sort_by(|a, b| {
        (a.shown.mount != "/", &a.shown.mount).cmp(&(b.shown.mount != "/", &b.shown.mount))
    });
    picked
}

/// (total, used) bytes of a whole ZFS pool, the way `zfs list` shows its top
/// dataset: used is everything in the pool (child datasets, snapshots,
/// volumes), total is that plus what is still free.
///
/// `statvfs` on one dataset only answers for that dataset (its own data, plus
/// the pool's free space as the size), so the pool's top dataset holding
/// nothing but its children reads as an empty pool. `zfs_get` (the `zfs`
/// command) answers for the whole pool and is asked first. Without it (no `zfs`
/// command, as in a container), the mounted datasets are added up: each one's
/// own data, plus the free space they share. That leaves out snapshots and
/// datasets that are not mounted, so it can be a little low, never near zero.
fn zfs_pool_usage(
    pool: &str,
    datasets: &[MountEntry],
    stat: &mut impl FnMut(&str) -> Option<(u64, u64)>,
    zfs_get: &mut impl FnMut(&str) -> Option<(u64, u64)>,
) -> Option<(u64, u64)> {
    if let Some(usage) = zfs_get(pool) {
        return Some(usage);
    }
    let mut seen: Vec<&str> = Vec::new();
    let mut used = 0u64;
    let mut free: Option<u64> = None;
    for d in datasets {
        // A dataset mounted twice (a bind mount) is counted once.
        if seen.contains(&d.source.as_str()) {
            continue;
        }
        seen.push(&d.source);
        if let Some((total, own)) = stat(&d.mount) {
            let own = own.min(total);
            used = used.saturating_add(own);
            // The free space is the pool's, shared by all of them; a dataset
            // with a quota sees less of it, so the largest figure is the pool's.
            let left = total - own;
            free = Some(free.map_or(left, |f| f.max(left)));
        }
    }
    free.map(|f| (used.saturating_add(f), used))
}

/// The pool a ZFS dataset belongs to: "tank" for "tank/wap".
fn zfs_pool_of(dataset: &str) -> &str {
    dataset.split('/').next().unwrap_or(dataset)
}

/// (total, used) bytes from the output of
/// `zfs get -Hp -o value used,available <pool>`: two lines, used first.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_zfs_get(out: &str) -> Option<(u64, u64)> {
    let mut lines = out.lines().map(str::trim).filter(|l| !l.is_empty());
    let used: u64 = lines.next()?.parse().ok()?;
    let available: u64 = lines.next()?.parse().ok()?;
    if lines.next().is_some() {
        return None;
    }
    Some((used.saturating_add(available), used))
}

/// Turn mountinfo text into the disk list: choose the mounts, ask `stat` for
/// each one's (total, used) bytes, and drop those it cannot answer for, that
/// report no size, or (other than `/`) that are smaller than
/// [`MIN_EXTRA_DISK_BYTES`]. At most `max` are returned, and `stat` is not asked about
/// more than it takes to fill them.
///
/// A ZFS pool is one disk, sized as a whole by [`zfs_pool_usage`]: `zfs_get`
/// gives a pool's (total, used) when the `zfs` command can, else its mounted
/// datasets are added up.
pub fn pick_disks(
    mountinfo: &str,
    usable: impl FnMut(&MountEntry) -> bool,
    mut stat: impl FnMut(&str) -> Option<(u64, u64)>,
    mut zfs_get: impl FnMut(&str) -> Option<(u64, u64)>,
    max: usize,
) -> Vec<DiskUsage> {
    let mut out = Vec::new();
    for g in disk_groups(&parse_mountinfo(mountinfo), usable) {
        if out.len() >= max {
            break;
        }
        let e = g.shown;
        let usage = if e.fs_type == "zfs" {
            zfs_pool_usage(zfs_pool_of(&e.source), &g.members, &mut stat, &mut zfs_get)
        } else {
            stat(&e.mount)
        };
        if let Some((total, used)) = usage {
            // `/` is the primary disk and always shows; any other one has to be
            // a disk worth the name (see MIN_EXTRA_DISK_BYTES).
            let big_enough = e.mount == "/" || total >= MIN_EXTRA_DISK_BYTES;
            if total > 0 && big_enough {
                out.push(DiskUsage {
                    mount: e.mount,
                    fs_type: e.fs_type,
                    total,
                    used: used.min(total),
                });
            }
        }
    }
    out
}

/// (total, used) bytes from a filesystem's block counts, the way `df` shows
/// them: the size is every block, and the used space is every block that is not
/// free (`blocks - bfree`).
///
/// It is NOT `total - bavail` (what an ordinary user can still write). The two
/// differ by the blocks a filesystem keeps back for root — 5% on a default
/// ext4 — and counting those as used made an empty 4 TB data disk show about
/// 200 GB in use, and left that much on the page after everything on it had been
/// deleted.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn usage_from_counts(unit: u64, blocks: u64, bfree: u64) -> (u64, u64) {
    let total = unit.saturating_mul(blocks);
    let free = unit.saturating_mul(bfree).min(total);
    (total, total - free)
}

/// Every real local disk of this machine, `/` first. Empty when it cannot be
/// found out (not Linux, /proc unreadable); never an error, so a failure here
/// cannot hold up the rest of a status report.
///
/// Blocking: it makes a `statvfs` call per disk. Call it off the async
/// runtime's threads.
pub fn collect_disks() -> Vec<DiskUsage> {
    let Ok(text) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return Vec::new();
    };
    pick_disks(
        &text,
        // A mount point that is a file (a container's bind-mounted /etc/hosts)
        // is not a disk, whatever device it lives on.
        |e| std::path::Path::new(&e.mount).is_dir(),
        platform::statvfs_usage,
        platform::zfs_pool_usage,
        MAX_DISKS,
    )
}

/// How long a finished disk list is reused before running `statvfs` / `zfs get`
/// again. Disk capacity changes slowly, while status reports run every 10s, so
/// caching for a minute avoids forking `zfs` on every heartbeat.
pub const DISK_CACHE_TTL: Duration = Duration::from_secs(60);

#[derive(Default)]
struct CachedDisks {
    list: Vec<DiskUsage>,
    collected_at: Option<std::time::Instant>,
}

/// Runs the (blocking) disk collection for the status reports without ever
/// letting more than one run at once.
///
/// A `statvfs` on a failing disk can hang for good in uninterruptible sleep,
/// and a timeout cannot cancel a blocking thread. So a collection that is
/// still running is never joined by another: while it is, reports carry the
/// last list it (or an earlier run) finished, and no new thread is started.
/// Held for the node's lifetime; cheap to clone.
#[derive(Clone, Default)]
pub struct DiskCollector {
    running: Arc<AtomicBool>,
    last: Arc<Mutex<CachedDisks>>,
    ttl: Duration,
}

/// Clears the running flag when the collection ends, by returning or by
/// panicking.
struct ClearOnDrop(Arc<AtomicBool>);

impl Drop for ClearOnDrop {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl DiskCollector {
    /// Create a collector that reuses non-empty finished results for up to `ttl`
    /// before scheduling another blocking probe.
    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            running: Arc::new(AtomicBool::new(false)),
            last: Arc::new(Mutex::new(CachedDisks::default())),
            ttl,
        }
    }

    /// The disks for a report: run `collector` on a blocking thread and wait up
    /// to `deadline` for it, unless a fresh cached result is still within `ttl`
    /// or a previous run is still going, in which case nothing is started.
    /// Either way, when the answer is not in time the last finished list is
    /// returned (empty before the first one).
    pub async fn collect(
        &self,
        collector: impl FnOnce() -> Vec<DiskUsage> + Send + 'static,
        deadline: Duration,
    ) -> Vec<DiskUsage> {
        if !self.ttl.is_zero() {
            let guard = self.last.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(at) = guard.collected_at {
                if !guard.list.is_empty() && at.elapsed() < self.ttl {
                    return guard.list.clone();
                }
            }
        }
        if self
            .running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let guard = ClearOnDrop(self.running.clone());
            let last = self.last.clone();
            let job = tokio::task::spawn_blocking(move || {
                let _guard = guard;
                let list = collector();
                let mut state = last.lock().unwrap_or_else(PoisonError::into_inner);
                state.list = list;
                state.collected_at = Some(std::time::Instant::now());
            });
            match tokio::time::timeout(deadline, job).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::debug!("disk list: collector failed: {e}"),
                Err(_) => tracing::debug!("disk list: still collecting after {deadline:?}"),
            }
        }
        self.last
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .list
            .clone()
    }

    #[cfg(test)]
    fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }
}

/// No `statvfs` to ask off Linux (and no /proc/self/mountinfo to need it).
#[cfg(not(target_os = "linux"))]
mod platform {
    pub fn statvfs_usage(_path: &str) -> Option<(u64, u64)> {
        None
    }

    pub fn zfs_pool_usage(_pool: &str) -> Option<(u64, u64)> {
        None
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::ffi::CString;
    use std::io::Read;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    /// Widen whatever integer type this target's libc uses for a statvfs
    /// count (u32 or u64 depending on the architecture) to u64. Going through
    /// a generic keeps clippy quiet on the targets where it is already u64.
    fn wide<T: Into<u64>>(v: T) -> u64 {
        v.into()
    }

    /// (total, used) bytes of the filesystem mounted at `path`, as `df` shows
    /// them (see [`super::usage_from_counts`]). None when the kernel will not say.
    pub fn statvfs_usage(path: &str) -> Option<(u64, u64)> {
        let cpath = CString::new(path).ok()?;
        // SAFETY: `st` is plain data the kernel fills in, and `cpath` is a
        // valid NUL-terminated string that outlives the call.
        let st = unsafe {
            let mut st: libc::statvfs = std::mem::zeroed();
            if libc::statvfs(cpath.as_ptr(), &mut st) != 0 {
                return None;
            }
            st
        };
        // The block counts are in units of the fragment size; the block size is
        // only the fallback for a filesystem that does not report one.
        let unit = match wide(st.f_frsize) {
            0 => wide(st.f_bsize),
            n => n,
        };
        Some(super::usage_from_counts(
            unit,
            wide(st.f_blocks),
            wide(st.f_bfree),
        ))
    }

    /// Longest the `zfs` command may take. A pool that is suspended can make
    /// it hang; the disk list then just goes on without that answer.
    const ZFS_TIMEOUT: Duration = Duration::from_secs(5);

    /// (total, used) bytes of a whole ZFS pool from the `zfs` command (see
    /// [`super::zfs_pool_usage`]). None when there is no `zfs` command, it
    /// fails, or it does not answer within [`ZFS_TIMEOUT`].
    pub fn zfs_pool_usage(pool: &str) -> Option<(u64, u64)> {
        // A pool name comes from mountinfo; never let one pass as an option.
        if pool.is_empty() || pool.starts_with('-') {
            return None;
        }
        // A service's PATH may leave out the sbin directories.
        for bin in ["zfs", "/usr/sbin/zfs", "/sbin/zfs"] {
            let child = Command::new(bin)
                .args(["get", "-Hp", "-o", "value", "used,available", pool])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();
            match child {
                Ok(child) => return wait_for(child).and_then(|out| super::parse_zfs_get(&out)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return None,
            }
        }
        None
    }

    /// The child's output once it exits successfully within [`ZFS_TIMEOUT`];
    /// killed and None otherwise. The output is two short lines, far below
    /// what a pipe holds, so waiting before reading cannot block the child.
    fn wait_for(mut child: Child) -> Option<String> {
        let start = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => break,
                Ok(Some(_)) | Err(_) => return None,
                Ok(None) if start.elapsed() >= ZFS_TIMEOUT => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        let mut out = String::new();
        child.stdout.take()?.read_to_string(&mut out).ok()?;
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A realistic mountinfo: ext4 root, an xfs data disk, the boot partitions,
    // docker's overlay, tmpfs and the usual pseudo filesystems, snap images, a
    // btrfs disk mounted at two subvolumes (one device number each, as btrfs
    // does), network shares and a path with a space in it.
    const SAMPLE: &str = "\
22 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw,errors=remount-ro
23 22 0:5 / /dev rw,nosuid,relatime shared:2 - devtmpfs udev rw,size=4000k
24 22 0:21 / /proc rw,nosuid,nodev,noexec,relatime shared:12 - proc proc rw
25 22 0:22 / /sys rw,nosuid,nodev,noexec,relatime shared:6 - sysfs sysfs rw
26 22 0:23 / /run rw,nosuid,nodev,noexec,relatime shared:5 - tmpfs tmpfs rw,size=800k,mode=755
27 22 0:24 / /sys/fs/cgroup rw,nosuid,nodev,noexec,relatime shared:7 - cgroup2 cgroup2 rw
28 22 8:1 / /boot/efi rw,relatime shared:30 - vfat /dev/sda1 rw,fmask=0077
29 22 8:3 / /boot rw,relatime shared:31 - ext4 /dev/sda3 rw
30 22 8:16 / /data rw,relatime shared:40 - xfs /dev/sdb rw,attr2,inode64
31 22 7:0 / /snap/core20/1974 ro,nodev,relatime shared:50 - squashfs /dev/loop0 ro
32 22 7:1 / /snap/lxd/24061 ro,nodev,relatime shared:51 - ext4 /dev/loop1 ro
33 22 0:40 / /var/lib/docker/overlay2/abc/merged rw,relatime shared:60 - overlay overlay rw,lowerdir=/x
34 22 0:41 /@ /srv rw,relatime shared:70 - btrfs /dev/sdc rw,subvolid=256,subvol=/@
35 22 0:42 /@home /srv/home rw,relatime shared:71 - btrfs /dev/sdc rw,subvolid=257,subvol=/@home
36 22 0:43 / /mnt/nas rw,relatime shared:80 - nfs4 192.0.2.9:/export rw,vers=4.2
37 22 0:44 / /mnt/My\\040Disk rw,relatime shared:90 - ext4 /dev/sdd1 rw
38 22 8:16 /backup /mnt/backup-bind rw,relatime shared:41 - xfs /dev/sdb rw,attr2,inode64
39 22 0:45 / /mnt/share rw,relatime shared:91 - cifs //192.0.2.9/share rw
40 22 0:46 / /mnt/fuse rw,relatime shared:92 - fuse.sshfs user@host:/ rw
41 22 8:48 / /mnt/usb rw,relatime shared:93 - vfat /dev/sdd rw
";

    fn mounts(entries: Vec<MountEntry>) -> Vec<String> {
        entries.into_iter().map(|e| e.mount).collect()
    }

    fn select(text: &str) -> Vec<String> {
        mounts(select_disk_mounts(&parse_mountinfo(text), |_| true))
    }

    #[test]
    fn parses_every_line_and_decodes_escaped_paths() {
        let all = parse_mountinfo(SAMPLE);
        assert_eq!(all.len(), 20);
        let root = &all[0];
        assert_eq!(
            (
                root.dev.as_str(),
                root.mount.as_str(),
                root.fs_type.as_str()
            ),
            ("8:2", "/", "ext4")
        );
        assert_eq!(root.source, "/dev/sda2");
        assert!(!root.read_only);
        assert!(
            all.iter().any(|e| e.mount == "/mnt/My Disk"),
            "\\040 is a space"
        );
        assert!(all
            .iter()
            .any(|e| e.mount == "/snap/core20/1974" && e.read_only));
    }

    #[test]
    fn unescape_handles_space_tab_backslash_and_leaves_junk_alone() {
        assert_eq!(unescape("/a\\040b"), "/a b");
        assert_eq!(unescape("/a\\011b\\134c"), "/a\tb\\c");
        assert_eq!(unescape("/plain"), "/plain");
        // Not three octal digits, or not a byte: kept as written.
        assert_eq!(unescape("/a\\04"), "/a\\04");
        assert_eq!(unescape("/a\\777"), "/a\\777");
        assert_eq!(unescape("trailing\\"), "trailing\\");
        // Multi-byte UTF-8 passes through.
        assert_eq!(unescape("/数据"), "/数据");
    }

    #[test]
    fn malformed_lines_are_skipped() {
        let text = "garbage\n\n1 2 3\n22 1 8:2 / / rw - ext4\n";
        assert!(parse_mountinfo(text).is_empty());
    }

    #[test]
    fn keeps_real_local_disks_and_orders_root_first_then_by_path() {
        // /srv/home is the same btrfs disk as /srv; /mnt/backup-bind is the
        // same xfs disk as /data.
        assert_eq!(
            select(SAMPLE),
            vec!["/", "/data", "/mnt/My Disk", "/mnt/usb", "/srv"]
        );
    }

    #[test]
    fn excludes_pseudo_network_boot_and_read_only_loop_mounts() {
        let picked = select(SAMPLE);
        for gone in [
            "/dev",
            "/proc",
            "/sys",
            "/run",
            "/sys/fs/cgroup",
            "/boot",
            "/boot/efi",
            "/snap/core20/1974",
            "/snap/lxd/24061",
            "/var/lib/docker/overlay2/abc/merged",
            "/mnt/nas",
            "/mnt/share",
            "/mnt/fuse",
        ] {
            assert!(
                !picked.iter().any(|m| m == gone),
                "{gone} must not be listed"
            );
        }
    }

    #[test]
    fn vfat_counts_outside_boot_and_a_writable_loop_does_too() {
        let text = "\
1 0 8:1 / /mnt/usb rw - vfat /dev/sdb1 rw
2 0 7:5 / /mnt/img rw - ext4 /dev/loop5 rw
3 0 8:2 / /bootstrap rw - ext4 /dev/sdc1 rw
4 0 8:3 / /boot/grub rw - ext4 /dev/sdd1 rw
";
        // "/bootstrap" only starts with "/boot"; it is not under it.
        assert_eq!(select(text), vec!["/bootstrap", "/mnt/img", "/mnt/usb"]);
    }

    #[test]
    fn ntfs_family_is_listed_and_fuseblk_only_on_a_block_device() {
        let text = "\
1 0 8:1 / /mnt/a rw - ntfs3 /dev/sdb1 rw
2 0 8:2 / /mnt/b rw - exfat /dev/sdc1 rw
3 0 0:50 / /mnt/c rw - fuseblk /dev/sdd1 rw
4 0 0:51 / /mnt/d rw - fuseblk somedaemon rw
5 0 8:5 / /mnt/e rw - zfs tank/data rw
6 0 8:6 / /mnt/f rw - bcachefs /dev/sdf rw
";
        assert_eq!(
            select(text),
            vec!["/mnt/a", "/mnt/b", "/mnt/c", "/mnt/e", "/mnt/f"]
        );
    }

    #[test]
    fn one_disk_mounted_twice_keeps_the_shortest_path() {
        // Same device (a bind mount): the shorter path wins even when it comes
        // later in the file.
        let text = "\
1 0 8:2 / / rw - ext4 /dev/sda2 rw
2 0 8:16 /deep/dir /mnt/long-bind-path rw - xfs /dev/sdb rw
3 0 8:16 / /data rw - xfs /dev/sdb rw
";
        assert_eq!(select(text), vec!["/", "/data"]);
    }

    #[test]
    fn the_same_device_number_without_a_block_source_is_one_disk() {
        let text = "\
1 0 8:2 / / rw - ext4 none rw
2 0 8:2 /sub /mnt/sub rw - ext4 none rw
";
        assert_eq!(select(text), vec!["/"]);
    }

    #[test]
    fn btrfs_subvolumes_with_different_device_numbers_are_one_disk() {
        let text = "\
1 0 0:30 /@ / rw - btrfs /dev/sda2 rw,subvol=/@
2 0 0:31 /@home /home rw - btrfs /dev/sda2 rw,subvol=/@home
3 0 0:32 /@var /var rw - btrfs /dev/sda2 rw,subvol=/@var
";
        assert_eq!(select(text), vec!["/"]);
    }

    #[test]
    fn zfs_datasets_of_one_pool_are_one_disk_and_pools_stay_apart() {
        let text = "\
1 0 0:30 / / rw - zfs rpool/ROOT/ubuntu rw
2 0 0:31 / /home rw - zfs rpool/home rw
3 0 0:32 / /tank rw - zfs tank rw
4 0 0:33 / /tank/media rw - zfs tank/media rw
";
        assert_eq!(select(text), vec!["/", "/tank"]);
    }

    /// No `zfs` command: what a node in a container sees.
    fn no_zfs(_pool: &str) -> Option<(u64, u64)> {
        None
    }

    const TIB: u64 = 1024 * GIB;
    const MIB: u64 = 1024 * 1024;

    /// The case that was reported: the pool's top dataset holds nothing itself
    /// (1 MiB), all the data is in a child dataset, and the disk read as empty.
    /// `statvfs` on a ZFS dataset gives (its own data + the pool's free space,
    /// its own data).
    #[test]
    fn a_zfs_pool_counts_the_data_in_its_child_datasets() {
        let text = "\
1 0 0:30 / / rw - ext4 /dev/sda1 rw
2 0 0:40 / /tank rw - zfs tank rw
3 0 0:41 / /tank/wap rw - zfs tank/wap rw
";
        let free = 39 * TIB;
        let stat = |m: &str| match m {
            "/" => Some((100 * GIB, 3 * GIB)),
            "/tank" => Some((MIB + free, MIB)),
            "/tank/wap" => Some((6 * TIB + free, 6 * TIB)),
            _ => None,
        };
        let disks = pick_disks(text, |_| true, stat, no_zfs, MAX_DISKS);
        assert_eq!(disks.len(), 2);
        let tank = &disks[1];
        assert_eq!(
            (tank.mount.as_str(), tank.fs_type.as_str()),
            ("/tank", "zfs")
        );
        assert_eq!(tank.used, 6 * TIB + MIB, "the child dataset's data counts");
        assert_eq!(
            tank.total,
            6 * TIB + MIB + free,
            "the shared free space once"
        );
    }

    /// With the `zfs` command the pool answers for itself, snapshots and
    /// datasets that are not mounted included, and its datasets are not
    /// `statvfs`ed at all.
    #[test]
    fn the_zfs_command_answers_for_the_whole_pool_when_it_can() {
        let text = "\
1 0 0:40 / /tank rw - zfs tank rw
2 0 0:41 / /tank/wap rw - zfs tank/wap rw
3 0 0:42 / /backup rw - zfs backup rw
";
        let mut statted: Vec<String> = Vec::new();
        let disks = pick_disks(
            text,
            |_| true,
            |m| {
                statted.push(m.to_string());
                Some((20 * TIB, TIB))
            },
            |pool| match pool {
                "tank" => Some((45 * TIB, 7 * TIB)),
                _ => None, // this pool falls back to its datasets
            },
            MAX_DISKS,
        );
        let got: Vec<(&str, u64, u64)> = disks
            .iter()
            .map(|d| (d.mount.as_str(), d.total, d.used))
            .collect();
        assert_eq!(
            got,
            vec![("/backup", 20 * TIB, TIB), ("/tank", 45 * TIB, 7 * TIB)]
        );
        assert_eq!(statted, vec!["/backup"]);
    }

    /// A dataset mounted twice is counted once, a dataset with a quota does
    /// not shrink the pool's free space, and another pool's datasets stay out.
    #[test]
    fn zfs_datasets_are_summed_once_each_and_only_within_their_pool() {
        let text = "\
1 0 0:40 / /tank rw - zfs tank rw
2 0 0:41 / /tank/a rw - zfs tank/a rw
3 0 0:41 / /srv/a-again rw - zfs tank/a rw
4 0 0:42 / /tank/quota rw - zfs tank/quota rw
5 0 0:50 / /other rw - zfs other rw
";
        let free = 10 * TIB;
        let stat = |m: &str| match m {
            "/tank" => Some((free, 0)),
            "/tank/a" | "/srv/a-again" => Some((2 * TIB + free, 2 * TIB)),
            // a 1 TiB quota: only 512 GiB of the pool's free space is its own
            "/tank/quota" => Some((TIB, 512 * GIB)),
            "/other" => Some((50 * TIB, 30 * TIB)),
            _ => None,
        };
        let disks = pick_disks(text, |_| true, stat, no_zfs, MAX_DISKS);
        let got: Vec<(&str, u64, u64)> = disks
            .iter()
            .map(|d| (d.mount.as_str(), d.total, d.used))
            .collect();
        let used = 2 * TIB + 512 * GIB;
        assert_eq!(
            got,
            vec![("/other", 50 * TIB, 30 * TIB), ("/tank", used + free, used)]
        );
    }

    #[test]
    fn reads_the_zfs_get_output() {
        assert_eq!(
            parse_zfs_get("6800000000000\n43200000000000\n"),
            Some((50_000_000_000_000, 6_800_000_000_000))
        );
        assert_eq!(parse_zfs_get(""), None);
        assert_eq!(parse_zfs_get("123\n"), None, "available is missing");
        assert_eq!(parse_zfs_get("123\n-\n"), None, "not a number");
        assert_eq!(parse_zfs_get("1\n2\n3\n"), None, "more than asked for");
    }

    #[test]
    fn a_mount_that_is_not_usable_does_not_hide_its_disk() {
        // A container bind-mounts a single file from the host's disk. The
        // file's mount is the shortest path but is not a directory, so the
        // disk must be listed under the path that is.
        let text = "\
1 0 8:2 /var/x/hosts /etc/hosts rw - ext4 /dev/sda2 rw
2 0 8:2 /var/data /opt/app-data rw - ext4 /dev/sda2 rw
";
        let picked = select_disk_mounts(&parse_mountinfo(text), |e| e.mount != "/etc/hosts");
        assert_eq!(mounts(picked), vec!["/opt/app-data"]);
    }

    #[test]
    fn a_container_without_a_disk_root_still_lists_its_volumes() {
        let text = "\
1 0 0:100 / / rw - overlay overlay rw
2 1 8:16 / /data rw - ext4 /dev/sdb rw
";
        assert_eq!(select(text), vec!["/data"]);
    }

    #[test]
    fn only_the_topmost_mount_on_a_path_counts() {
        let text = "\
1 0 8:2 / / rw - ext4 /dev/sda2 rw
2 0 8:16 / /data rw - xfs /dev/sdb rw
3 0 8:32 / /data rw - xfs /dev/sdc rw
4 0 0:60 / /srv rw - ext4 /dev/sdd rw
5 0 0:61 / /srv rw - tmpfs tmpfs rw
";
        let picked = select_disk_mounts(&parse_mountinfo(text), |_| true);
        // /data is the sdc disk (sdb is hidden under it); /srv is a tmpfs now.
        assert_eq!(
            picked
                .iter()
                .map(|e| (e.mount.as_str(), e.source.as_str()))
                .collect::<Vec<_>>(),
            vec![("/", "/dev/sda2"), ("/data", "/dev/sdc")]
        );
    }

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn pick_disks_reports_sizes_and_drops_empty_or_unanswered_ones() {
        let text = "\
1 0 8:2 / / rw - ext4 /dev/sda2 rw
2 0 8:16 / /data rw - xfs /dev/sdb rw
3 0 8:32 / /empty rw - ext4 /dev/sdc rw
4 0 8:48 / /gone rw - ext4 /dev/sdd rw
5 0 8:64 / /odd rw - ext4 /dev/sde rw
";
        let disks = pick_disks(
            text,
            |_| true,
            |m| match m {
                "/" => Some((100, 40)),
                "/data" => Some((1000 * GIB, 250 * GIB)),
                "/empty" => Some((0, 0)),
                "/odd" => Some((20 * GIB, 99 * GIB)),
                _ => None,
            },
            no_zfs,
            MAX_DISKS,
        );
        let disk = |mount: &str, fs_type: &str, total, used| DiskUsage {
            mount: mount.into(),
            fs_type: fs_type.into(),
            total,
            used,
        };
        assert_eq!(
            disks,
            vec![
                disk("/", "ext4", 100, 40),
                disk("/data", "xfs", 1000 * GIB, 250 * GIB),
                // used is never reported as more than the total
                disk("/odd", "ext4", 20 * GIB, 20 * GIB),
            ]
        );
    }

    /// A 20 GB system disk and a 100 GB data disk are what the list is for; the
    /// small partitions and the little volumes of a container host are not.
    #[test]
    fn small_partitions_are_not_listed_but_root_always_is() {
        let text = "\
1 0 8:2 / / rw - ext4 /dev/vda1 rw
2 0 8:16 / /data rw - ext4 /dev/vdb1 rw
3 0 8:32 / /mnt/hdd rw - xfs /dev/sdb1 rw
4 0 8:48 / /recovery rw - ext4 /dev/vda2 rw
5 0 8:64 / /srv/volumes/tenant-4 rw - ext4 /dev/loop4 rw
6 0 8:80 / /srv/volumes/tenant-5 rw - ext4 /dev/loop5 rw
";
        let sizes = |m: &str| match m {
            "/" => Some((20 * GIB, 6 * GIB)),
            "/data" => Some((100 * GIB, 40 * GIB)),
            "/mnt/hdd" => Some((10 * GIB, GIB)), // exactly the floor: listed
            "/recovery" => Some((512 * 1024 * 1024, 100)),
            "/srv/volumes/tenant-4" => Some((10 * GIB - 1, 0)), // just under: not
            "/srv/volumes/tenant-5" => Some((9 * GIB + 800 * 1024 * 1024, 1)), // "9.75 GB"
            _ => None,
        };
        let mounts: Vec<String> = pick_disks(text, |_| true, sizes, no_zfs, MAX_DISKS)
            .into_iter()
            .map(|d| d.mount)
            .collect();
        assert_eq!(mounts, vec!["/", "/data", "/mnt/hdd"]);

        // A tiny `/` is still the primary disk.
        let only_root = pick_disks(
            "1 0 8:2 / / rw - ext4 /dev/vda1 rw\n",
            |_| true,
            |_| Some((2 * GIB, GIB)),
            no_zfs,
            MAX_DISKS,
        );
        assert_eq!(only_root.len(), 1);
        assert_eq!(only_root[0].mount, "/");
    }

    #[test]
    fn pick_disks_stops_at_the_limit_and_keeps_root() {
        let mut text = String::from("1 0 8:1 / / rw - ext4 /dev/sda1 rw\n");
        for i in 0..40 {
            text.push_str(&format!(
                "{} 0 9:{i} / /mnt/d{i:02} rw - ext4 /dev/sdx{i} rw\n",
                10 + i
            ));
        }
        let mut asked = 0;
        let disks = pick_disks(
            &text,
            |_| true,
            |_| {
                asked += 1;
                Some((50 * GIB, GIB))
            },
            no_zfs,
            MAX_DISKS,
        );
        assert_eq!(disks.len(), MAX_DISKS);
        assert_eq!(disks[0].mount, "/");
        assert_eq!(disks[1].mount, "/mnt/d00");
        assert_eq!(asked, MAX_DISKS, "no statvfs beyond what is reported");
    }

    #[test]
    fn used_space_is_what_df_shows_not_what_is_left_for_ordinary_users() {
        // The 12 GiB ext4 I measured: 3145728 blocks of 4 KiB, 157286 of them
        // reserved for root, and nothing written to it but the filesystem's own
        // bookkeeping.
        let blocks = 3_145_728;
        let reserved = 157_286;
        let bfree = blocks - 6; // all but a few blocks of metadata
        let (total, used) = usage_from_counts(4096, blocks, bfree);
        assert_eq!(total, 12 * GIB);
        assert_eq!(used, 6 * 4096, "an empty disk is empty");
        // The old figure (total - available-to-users) would have said this much:
        let old_used = total - 4096 * (bfree - reserved);
        assert!(
            old_used > GIB / 2,
            "the reserved blocks, wrongly counted as used"
        );
    }

    #[test]
    fn counts_that_make_no_sense_cannot_make_used_exceed_total_or_underflow() {
        assert_eq!(usage_from_counts(4096, 100, 100), (409_600, 0));
        assert_eq!(
            usage_from_counts(4096, 100, 250),
            (409_600, 0),
            "free is capped at the size"
        );
        assert_eq!(usage_from_counts(4096, 0, 0), (0, 0));
        assert_eq!(
            usage_from_counts(u64::MAX, 4, 1),
            (u64::MAX, 0),
            "saturates, never panics"
        );
    }

    #[test]
    fn nothing_to_report_is_an_empty_list() {
        assert!(pick_disks("", |_| true, |_| Some((50 * GIB, GIB)), no_zfs, MAX_DISKS).is_empty());
    }

    fn one_disk(mount: &str) -> Vec<DiskUsage> {
        vec![DiskUsage {
            mount: mount.into(),
            fs_type: "ext4".into(),
            total: 10,
            used: 1,
        }]
    }

    /// A collector stuck on a hung disk is never joined by another: however
    /// many reports come, it was started once, and each report returns by its
    /// deadline with the last list (empty here) instead of waiting or piling
    /// up threads.
    #[tokio::test]
    async fn a_hung_collection_is_not_started_again() {
        use std::sync::atomic::AtomicUsize;
        let collector = DiskCollector::default();
        let started = Arc::new(AtomicUsize::new(0));
        let (release, hold) = std::sync::mpsc::channel::<()>();
        let s = started.clone();
        // The first report gives up waiting at its deadline, with nothing yet.
        let first = collector
            .collect(
                move || {
                    s.fetch_add(1, Ordering::SeqCst);
                    let _ = hold.recv();
                    one_disk("/first")
                },
                Duration::from_millis(100),
            )
            .await;
        assert!(first.is_empty());
        assert!(collector.is_running());

        let began = std::time::Instant::now();
        for _ in 0..20 {
            let s = started.clone();
            let got = collector
                .collect(
                    move || {
                        s.fetch_add(1, Ordering::SeqCst);
                        one_disk("/again")
                    },
                    Duration::from_secs(5),
                )
                .await;
            assert!(got.is_empty());
        }
        assert!(
            began.elapsed() < Duration::from_secs(2),
            "later reports must not wait on the hung collection"
        );
        assert_eq!(started.load(Ordering::SeqCst), 1, "started exactly once");

        // Released, it finishes and frees the way for the next run, which
        // returns fresh data.
        release.send(()).unwrap();
        for _ in 0..200 {
            if !collector.is_running() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!collector.is_running());
        let got = collector
            .collect(|| one_disk("/fresh"), Duration::from_secs(5))
            .await;
        assert_eq!(got, one_disk("/fresh"));
        assert_eq!(started.load(Ordering::SeqCst), 1);
    }

    /// While a run is still going, a report carries the list the last finished
    /// run left, not nothing.
    #[tokio::test]
    async fn a_report_during_a_slow_run_carries_the_last_finished_list() {
        let collector = DiskCollector::default();
        let got = collector
            .collect(|| one_disk("/done"), Duration::from_secs(5))
            .await;
        assert_eq!(got, one_disk("/done"));

        let (release, hold) = std::sync::mpsc::channel::<()>();
        let slow = collector
            .collect(
                move || {
                    let _ = hold.recv();
                    one_disk("/slow")
                },
                Duration::from_millis(50),
            )
            .await;
        assert_eq!(slow, one_disk("/done"), "timed out: the previous list");
        let during = collector
            .collect(|| one_disk("/never"), Duration::from_millis(50))
            .await;
        assert_eq!(during, one_disk("/done"));
        release.send(()).unwrap();
    }

    /// A collector that panics still frees the way for the next run.
    #[tokio::test]
    async fn a_panicking_collection_clears_the_flag() {
        let collector = DiskCollector::default();
        let got = collector
            .collect(|| panic!("statvfs went wrong"), Duration::from_secs(5))
            .await;
        assert!(got.is_empty());
        assert!(!collector.is_running(), "the flag must be cleared");
        let got = collector
            .collect(|| one_disk("/ok"), Duration::from_secs(5))
            .await;
        assert_eq!(got, one_disk("/ok"));
    }

    #[tokio::test]
    async fn cached_list_is_reused_until_ttl_expires() {
        use std::sync::atomic::AtomicUsize;
        let collector = DiskCollector::with_ttl(Duration::from_millis(80));
        let runs = Arc::new(AtomicUsize::new(0));

        let r1 = runs.clone();
        let first = collector
            .collect(
                move || {
                    r1.fetch_add(1, Ordering::SeqCst);
                    one_disk("/v1")
                },
                Duration::from_secs(5),
            )
            .await;
        assert_eq!(first, one_disk("/v1"));
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        // Within TTL: returns cached list without invoking the collector again.
        let r2 = runs.clone();
        let second = collector
            .collect(
                move || {
                    r2.fetch_add(1, Ordering::SeqCst);
                    one_disk("/v2")
                },
                Duration::from_secs(5),
            )
            .await;
        assert_eq!(second, one_disk("/v1"));
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        // Once TTL expires, the next report refreshes.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let r3 = runs.clone();
        let third = collector
            .collect(
                move || {
                    r3.fetch_add(1, Ordering::SeqCst);
                    one_disk("/v3")
                },
                Duration::from_secs(5),
            )
            .await;
        assert_eq!(third, one_disk("/v3"));
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    /// On Linux the real thing runs. (A container's root is an overlay, which
    /// is deliberately not listed, so only the shape is checked.)
    #[cfg(target_os = "linux")]
    #[test]
    fn collects_this_machines_disks_without_failing() {
        let disks = collect_disks();
        assert!(disks.len() <= MAX_DISKS);
        for d in &disks {
            assert!(d.total > 0 && d.used <= d.total, "{d:?}");
            assert!(!d.mount.is_empty() && !d.fs_type.is_empty());
        }
        if let Some(i) = disks.iter().position(|d| d.mount == "/") {
            assert_eq!(i, 0, "/ is listed first");
        }
    }
}
