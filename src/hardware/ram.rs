//! How much RAM this process may use. In a container, or a systemd unit with
//! `MemoryMax`, that is less than the machine has: the kernel kills what goes
//! over the limit, while `/proc/meminfo` goes on telling the machine's numbers.
//!
//! Reads cgroup v2, the only version the supported distributions still use.

use std::path::{Path, PathBuf};

/// RAM in bytes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ram {
    pub total: u64,
    pub used: u64,
    pub available: u64,
}

/// As it is now, within the limits of the cgroups this process is in.
pub fn now() -> Ram {
    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    let machine = Ram {
        total: sys.total_memory(),
        used: sys.used_memory(),
        available: sys.available_memory(),
    };
    if !cfg!(target_os = "linux") {
        return machine;
    }
    let root = Path::new("/sys/fs/cgroup");
    let own = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    within_limits(machine, root, &own_cgroup(root, &own))
}

pub fn gb(bytes: u64) -> f32 {
    bytes as f32 / (1024.0 * 1024.0 * 1024.0)
}

/// Folder of the cgroup named in `/proc/self/cgroup` (`0::/<path>`). A container
/// may see a path that only its host has; its own limit is then at `root`.
fn own_cgroup(root: &Path, proc_self_cgroup: &str) -> PathBuf {
    let path = proc_self_cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::/"))
        .unwrap_or_default();
    root.join(path)
}

/// Every cgroup up to `root` counts, the tightest decides.
fn within_limits(machine: Ram, root: &Path, own: &Path) -> Ram {
    let mut ram = machine;
    for dir in own.ancestors().take_while(|dir| dir.starts_with(root)) {
        // "max", or no such file: no limit here.
        let Some(limit) = number(&dir.join("memory.max")) else {
            continue;
        };
        ram.total = ram.total.min(limit);
        if let Some(used) = used_in(dir) {
            ram.available = ram.available.min(limit.saturating_sub(used));
        }
    }
    if ram.total < machine.total {
        ram.available = ram.available.min(ram.total);
        ram.used = ram.total - ram.available;
    }
    ram
}

/// Without the page cache, which the kernel gives back when memory is needed
/// (`MemAvailable` counts it as free, too). Model files end up there.
fn used_in(dir: &Path) -> Option<u64> {
    let current = number(&dir.join("memory.current"))?;
    let stat = std::fs::read_to_string(dir.join("memory.stat")).unwrap_or_default();
    let cache: u64 = stat
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(name, _)| matches!(*name, "active_file" | "inactive_file"))
        .filter_map(|(_, bytes)| bytes.trim().parse::<u64>().ok())
        .sum();
    Some(current.saturating_sub(cache))
}

fn number(file: &Path) -> Option<u64> {
    std::fs::read_to_string(file).ok()?.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1024 * 1024 * 1024;
    const MACHINE: Ram = Ram {
        total: 64 * GB,
        used: 14 * GB,
        available: 50 * GB,
    };

    fn cgroup(dir: &Path, max: &str, current: u64, cache: u64) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("memory.max"), format!("{max}\n")).unwrap();
        std::fs::write(dir.join("memory.current"), format!("{current}\n")).unwrap();
        let stat = format!("anon 1\nfile {cache}\ninactive_file {cache}\nactive_file 0\n");
        std::fs::write(dir.join("memory.stat"), stat).unwrap();
    }

    #[test]
    fn a_container_has_the_ram_of_its_limit_and_its_page_cache_counts_as_available() {
        let root = tempfile::tempdir().unwrap();
        cgroup(root.path(), &(8 * GB).to_string(), 6 * GB, 5 * GB);
        let own = own_cgroup(root.path(), "0::/\n");
        assert_eq!(
            within_limits(MACHINE, root.path(), &own),
            Ram {
                total: 8 * GB,
                used: GB,
                available: 7 * GB
            }
        );
    }

    #[test]
    fn a_limit_further_up_counts_as_well() {
        let root = tempfile::tempdir().unwrap();
        cgroup(
            &root.path().join("user.slice"),
            &(8 * GB).to_string(),
            7 * GB,
            0,
        );
        cgroup(
            &root.path().join("user.slice/lmforge.service"),
            &(6 * GB).to_string(),
            2 * GB,
            0,
        );
        let own = own_cgroup(root.path(), "0::/user.slice/lmforge.service\n");
        let ram = within_limits(MACHINE, root.path(), &own);
        assert_eq!((ram.total, ram.available), (6 * GB, GB));
    }

    #[test]
    fn no_limit_leaves_the_numbers_of_the_machine() {
        let root = tempfile::tempdir().unwrap();
        cgroup(root.path(), "max", 6 * GB, 0);
        for own in ["0::/", "0::/docker/of-the-host", "3:memory:/v1", ""] {
            let own = own_cgroup(root.path(), own);
            assert_eq!(within_limits(MACHINE, root.path(), &own), MACHINE);
        }
    }

    #[test]
    fn a_limit_above_the_ram_of_the_machine_does_not_add_any() {
        let root = tempfile::tempdir().unwrap();
        cgroup(root.path(), &(128 * GB).to_string(), GB, 0);
        assert_eq!(within_limits(MACHINE, root.path(), root.path()), MACHINE);
    }

    #[test]
    fn a_machine_short_of_memory_has_less_than_the_limit_leaves() {
        let root = tempfile::tempdir().unwrap();
        cgroup(root.path(), &(32 * GB).to_string(), GB, 0);
        let machine = Ram {
            available: 3 * GB,
            ..MACHINE
        };
        assert_eq!(
            within_limits(machine, root.path(), root.path()).available,
            3 * GB
        );
    }
}
