//! The Docker container truelite runs in, if any: the web app uses its id to find which app is
//! truelite itself, so Update all updates it last (updating it restarts this server).
//!
//! Docker bind-mounts `/var/lib/docker/containers/<id>/{hostname,hosts,resolv.conf}` onto the
//! same files in `/etc` of every container, so the full id is in `/proc/self/mountinfo`. Without it (another runtime, a
//! custom data root), Docker's default hostname is the short id.

use std::sync::Arc;

/// The id of the container truelite runs in: the full 64-hex id, or the 12-hex short id from
/// the hostname. `None` outside a container. Shared by every handler, read once at start.
#[derive(Debug, Clone, Default)]
pub struct OwnContainer(pub Option<Arc<str>>);

impl OwnContainer {
    /// Reads it from `/proc/self/mountinfo`, else from `HOSTNAME`. Blocking file read: call it
    /// once at start, before serving.
    pub fn detect() -> Self {
        let id = std::fs::read_to_string("/proc/self/mountinfo")
            .ok()
            .and_then(|m| id_in_mountinfo(&m))
            .or_else(|| std::env::var("HOSTNAME").ok().and_then(|h| short_id(&h)));
        Self(id.map(Arc::from))
    }

    pub fn as_deref(&self) -> Option<&str> {
        self.0.as_deref()
    }
}

fn is_hex_id(s: &str) -> bool {
    s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The files Docker bind-mounts from `<data root>/containers/<id>/` into every container.
const BIND_MOUNTED: [&str; 3] = ["hostname", "hosts", "resolv.conf"];

/// The container id in Docker's bind mount of `/etc/hostname`, `/etc/hosts` or
/// `/etc/resolv.conf`: a mountinfo line whose mount point is that file and whose root is
/// `…/containers/<64 hex>/<the same file>`. Other mounts don't count: on a Docker host, other
/// containers' `…/containers/<id>/mounts/shm` show up in the host's own listing.
fn id_in_mountinfo(mountinfo: &str) -> Option<String> {
    mountinfo.lines().find_map(|line| {
        // `id parent major:minor root mount-point …`
        let mut fields = line.split(' ');
        let root = fields.nth(3)?;
        let file = fields.next()?.strip_prefix("/etc/")?;
        if !BIND_MOUNTED.contains(&file) {
            return None;
        }
        let dir = root.strip_suffix(file)?.strip_suffix('/')?;
        let (_, id) = dir.rsplit_once("/containers/")?;
        (id.len() == 64 && is_hex_id(id)).then(|| id.to_owned())
    })
}

/// A hostname that looks like a Docker container id (12 to 64 lowercase hex digits).
fn short_id(hostname: &str) -> Option<String> {
    let h = hostname.trim();
    ((12..=64).contains(&h.len()) && is_hex_id(h)).then(|| h.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "4f1c2b3a4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f8";

    #[test]
    fn the_id_comes_from_dockers_bind_mounts() {
        let mountinfo = format!(
            "612 590 0:52 / / rw,relatime - overlay overlay rw,lowerdir=/var/lib/docker/overlay2/l/X\n\
             620 612 259:2 /var/lib/docker/containers/{ID}/resolv.conf /etc/resolv.conf rw - ext4 /dev/nvme0n1p2 rw\n\
             621 612 259:2 /var/lib/docker/containers/{ID}/hostname /etc/hostname rw - ext4 /dev/nvme0n1p2 rw\n"
        );
        assert_eq!(id_in_mountinfo(&mountinfo).as_deref(), Some(ID));
    }

    #[test]
    fn other_mounts_give_no_id() {
        let host = "22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw\n\
                    30 22 0:26 / /sys/fs/cgroup rw - cgroup2 cgroup2 rw\n";
        assert_eq!(id_in_mountinfo(host), None);
        // Too short, or not hex.
        let line = |root: &str| format!("620 612 259:2 {root} /etc/hostname rw - ext4 /dev/x rw");
        assert_eq!(id_in_mountinfo(&line("/containers/abc/hostname")), None);
        let upper = format!("/containers/{}/hostname", ID.to_uppercase());
        assert_eq!(id_in_mountinfo(&line(&upper)), None);
        // Another file than the one mounted.
        let other = format!("/var/lib/docker/containers/{ID}/hosts");
        assert_eq!(id_in_mountinfo(&line(&other)), None);
    }

    #[test]
    fn a_docker_host_does_not_take_another_containers_id() {
        // truelite run on the host itself: other containers' shm mounts are in its listing.
        let host = format!(
            "22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw\n\
             812 22 0:61 / /var/lib/docker/containers/{ID}/mounts/shm rw - tmpfs shm rw\n"
        );
        assert_eq!(id_in_mountinfo(&host), None);
    }

    #[test]
    fn a_data_root_on_its_own_filesystem_still_gives_the_id() {
        let mountinfo = format!(
            "612 590 0:52 / / rw - overlay overlay rw\n\
             812 22 0:61 /containers/{ID}/mounts/shm /dev/shm rw - tmpfs shm rw\n\
             621 612 259:3 /containers/{ID}/hosts /etc/hosts rw - ext4 /dev/sdb1 rw\n"
        );
        assert_eq!(id_in_mountinfo(&mountinfo).as_deref(), Some(ID));
    }

    #[test]
    fn a_container_hostname_is_a_short_id() {
        assert_eq!(short_id("4f1c2b3a4d5e\n").as_deref(), Some("4f1c2b3a4d5e"));
        assert_eq!(short_id(ID).as_deref(), Some(ID));
        for not_id in ["truenas", "4f1c2b3a4d5", "4F1C2B3A4D5E", ""] {
            assert_eq!(short_id(not_id), None, "{not_id}");
        }
    }
}
