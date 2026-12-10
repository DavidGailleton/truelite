//! The Docker container truelite runs in, if any: the web app uses its id to find which app is
//! truelite itself, so Update all updates it last (updating it restarts this server).
//!
//! Docker bind-mounts `/var/lib/docker/containers/<id>/{hostname,hosts,resolv.conf}` into every
//! container, so the full id is in `/proc/self/mountinfo`. Without it (another runtime, a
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

/// The first `/containers/<64 hex>/` path in a mountinfo listing.
fn id_in_mountinfo(mountinfo: &str) -> Option<String> {
    const MARK: &str = "/containers/";
    mountinfo.match_indices(MARK).find_map(|(i, _)| {
        let rest = &mountinfo[i + MARK.len()..];
        let id = rest.get(..64)?;
        (is_hex_id(id) && rest[64..].starts_with('/')).then(|| id.to_owned())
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
        assert_eq!(id_in_mountinfo("/containers/abc/hostname"), None);
        let upper = format!("/containers/{}/hostname", ID.to_uppercase());
        assert_eq!(id_in_mountinfo(&upper), None);
        // Seen past a first match that isn't an id.
        let both = format!("/containers/x/ /var/lib/docker/containers/{ID}/hosts");
        assert_eq!(id_in_mountinfo(&both).as_deref(), Some(ID));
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
