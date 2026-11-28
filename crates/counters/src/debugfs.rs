//! Debugfs device discovery and register / GFXOFF access for `amdgpu`.
//!
//! No unit test in this module ever touches `/dev/dri` or `/sys/kernel/debug`;
//! discovery tests run against temporary directories under `std::env::temp_dir()`.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use crate::allowlist::{lookup_read, lookup_write};
use crate::cli::is_valid_pci_slot;
use crate::ioctl::{AMDGPU_DEBUGFS_REGS2_IOC_SET_STATE_V2, Regs2IocDataV2};

pub const DEFAULT_DEBUGFS_DRI_ROOT: &str = "/sys/kernel/debug/dri";

/// Checks whether a debugfs `dri/<dev>/name` line identifies an `amdgpu` device
/// bound to the exact PCI slot requested.
///
/// Linux `drm_debugfs.c` formats `name` as:
/// `amdgpu dev=0000:03:00.0 unique=0000:03:00.0`
pub fn name_matches_amdgpu_slot(name_contents: &str, expected_slot: &str) -> bool {
    let mut tokens = name_contents.split_whitespace();
    let Some(driver) = tokens.next() else {
        return false;
    };
    if driver != "amdgpu" {
        return false;
    }
    let want = format!("dev={expected_slot}");
    tokens.any(|tok| tok == want)
}

/// Finds the debugfs directory under `dri_root` whose `name` file matches
/// `amdgpu` and `dev=<slot>` and contains `required_file`.
pub fn find_dri_debugfs_dir(
    dri_root: &Path,
    slot: &str,
    required_file: &str,
) -> Result<PathBuf, String> {
    if !is_valid_pci_slot(slot) {
        return Err(format!("invalid PCI slot '{slot}'"));
    }

    let entries = fs::read_dir(dri_root)
        .map_err(|e| format!("cannot read {}: {e} (root required?)", dri_root.display()))?;

    let mut matches: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Ok(name_text) = fs::read_to_string(path.join("name")) else {
            continue;
        };
        if name_matches_amdgpu_slot(&name_text, slot) && path.join(required_file).exists() {
            matches.push(path);
        }
    }

    matches.sort();
    if let Some(exact) = matches
        .iter()
        .find(|p| p.file_name().and_then(|n| n.to_str()) == Some(slot))
    {
        return Ok(exact.clone());
    }
    matches.into_iter().next().ok_or_else(|| {
        format!(
            "no amdgpu debugfs device matching slot {slot} with {required_file} under {}",
            dri_root.display()
        )
    })
}

/// Handle to `/sys/kernel/debug/dri/<dev>/amdgpu_regs2`.
pub struct Regs2Device {
    file: File,
    path: PathBuf,
}

impl Regs2Device {
    pub fn open_for_slot(slot: &str, writable: bool) -> Result<Self, String> {
        let dir = find_dri_debugfs_dir(Path::new(DEFAULT_DEBUGFS_DRI_ROOT), slot, "amdgpu_regs2")?;
        let path = dir.join("amdgpu_regs2");
        let file = OpenOptions::new()
            .read(true)
            .write(writable)
            .open(&path)
            .map_err(|e| format!("failed to open {}: {e}", path.display()))?;
        Ok(Self { file, path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn set_state(&self, state: &Regs2IocDataV2) -> io::Result<()> {
        let rc = unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                AMDGPU_DEBUGFS_REGS2_IOC_SET_STATE_V2 as libc::Ioctl,
                state as *const Regs2IocDataV2,
            )
        };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Reads one allowlisted 32-bit register using `SET_STATE_V2` + `pread`.
    pub fn read_u32(&self, byte_offset: u32, state: &Regs2IocDataV2) -> Result<u32, String> {
        let spec = lookup_read(byte_offset)?;
        self.set_state(state).map_err(|e| {
            format!(
                "SET_STATE_V2 ioctl failed on {} for {} (0x{:x}): {e}",
                self.path.display(),
                spec.name,
                byte_offset
            )
        })?;
        let mut buf = [0u8; 4];
        self.file
            .read_exact_at(&mut buf, u64::from(byte_offset))
            .map_err(|e| {
                format!(
                    "read failed on {} for {} (0x{:x}): {e}",
                    self.path.display(),
                    spec.name,
                    byte_offset
                )
            })?;
        Ok(u32::from_ne_bytes(buf))
    }

    /// Writes one allowlisted `ReadWrite` 32-bit register, returning `(old, readback)`.
    pub fn write_u32(
        &self,
        byte_offset: u32,
        value: u32,
        state: &Regs2IocDataV2,
    ) -> Result<(u32, u32), String> {
        let spec = lookup_write(byte_offset)?;
        let old = self.read_u32(byte_offset, state)?;
        self.set_state(state).map_err(|e| {
            format!(
                "SET_STATE_V2 ioctl failed on {} before writing {} (0x{:x}): {e}",
                self.path.display(),
                spec.name,
                byte_offset
            )
        })?;
        let buf = value.to_ne_bytes();
        self.file
            .write_all_at(&buf, u64::from(byte_offset))
            .map_err(|e| {
                format!(
                    "write failed on {} for {} (0x{:x}) = 0x{value:08x}: {e}",
                    self.path.display(),
                    spec.name,
                    byte_offset
                )
            })?;
        let readback = self.read_u32(byte_offset, state)?;
        Ok((old, readback))
    }
}

/// Persistent handle to `/sys/kernel/debug/dri/<dev>/amdgpu_gfxoff`.
pub struct GfxOffDevice {
    file: File,
    path: PathBuf,
}

impl GfxOffDevice {
    pub fn open_for_slot(slot: &str) -> Result<Self, String> {
        let dir = find_dri_debugfs_dir(Path::new(DEFAULT_DEBUGFS_DRI_ROOT), slot, "amdgpu_gfxoff")?;
        let path = dir.join("amdgpu_gfxoff");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| format!("failed to open {}: {e}", path.display()))?;
        Ok(Self { file, path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn set_enabled(&self, enabled: bool) -> Result<(), String> {
        let val: u32 = u32::from(enabled);
        self.file
            .write_all_at(&val.to_ne_bytes(), 0)
            .map_err(|e| format!("failed to write {} = {val}: {e}", self.path.display()))
    }
}

/// Reads the 32-bit `amdgpu_gfxoff` state (`1` = GFXOFF enabled, `0` = disabled/held).
pub fn read_gfxoff_state(slot: &str) -> Result<(PathBuf, u32), String> {
    let dir = find_dri_debugfs_dir(Path::new(DEFAULT_DEBUGFS_DRI_ROOT), slot, "amdgpu_gfxoff")?;
    let path = dir.join("amdgpu_gfxoff");
    let file = OpenOptions::new()
        .read(true)
        .open(&path)
        .map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    let mut buf = [0u8; 4];
    file.read_exact_at(&mut buf, 0)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    Ok((path, u32::from_ne_bytes(buf)))
}

/// Writes `0` (disable/hold GFXOFF awake) or `1` (re-enable/release GFXOFF) to
/// `amdgpu_gfxoff` (`amdgpu_debugfs.c:1481-1519`), returning `(path, before, after)`.
pub fn set_gfxoff_enabled(slot: &str, enabled: bool) -> Result<(PathBuf, u32, u32), String> {
    let dir = find_dri_debugfs_dir(Path::new(DEFAULT_DEBUGFS_DRI_ROOT), slot, "amdgpu_gfxoff")?;
    let path = dir.join("amdgpu_gfxoff");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|e| format!("failed to open {}: {e}", path.display()))?;

    let mut before_buf = [0u8; 4];
    file.read_exact_at(&mut before_buf, 0)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let before = u32::from_ne_bytes(before_buf);

    let val: u32 = u32::from(enabled);
    file.write_all_at(&val.to_ne_bytes(), 0)
        .map_err(|e| format!("failed to write {} = {val}: {e}", path.display()))?;

    let mut after_buf = [0u8; 4];
    file.read_exact_at(&mut after_buf, 0)
        .map_err(|e| format!("failed to read back {}: {e}", path.display()))?;
    let after = u32::from_ne_bytes(after_buf);

    Ok((path, before, after))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_matching_requires_exact_amdgpu_and_slot() {
        assert!(name_matches_amdgpu_slot(
            "amdgpu dev=0000:03:00.0 unique=0000:03:00.0\n",
            "0000:03:00.0"
        ));
        assert!(!name_matches_amdgpu_slot(
            "amdgpu dev=0000:7c:00.0 unique=0000:7c:00.0\n",
            "0000:03:00.0"
        ));
        assert!(!name_matches_amdgpu_slot(
            "i915 dev=0000:03:00.0 unique=0000:03:00.0\n",
            "0000:03:00.0"
        ));
        assert!(!name_matches_amdgpu_slot(
            "amdgpu dev=0000:03:00.01\n",
            "0000:03:00.0"
        ));
    }

    #[test]
    fn finds_matching_slot_in_synthetic_debugfs_tree() {
        let base = std::env::temp_dir().join(format!("gpu-counters-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let igpu = base.join("0000:7c:00.0");
        let dgpu = base.join("0000:03:00.0");
        let minor = base.join("1");
        fs::create_dir_all(&igpu).unwrap();
        fs::create_dir_all(&dgpu).unwrap();
        fs::create_dir_all(&minor).unwrap();

        fs::write(
            igpu.join("name"),
            "amdgpu dev=0000:7c:00.0 unique=0000:7c:00.0\n",
        )
        .unwrap();
        fs::write(igpu.join("amdgpu_regs2"), "").unwrap();

        fs::write(
            dgpu.join("name"),
            "amdgpu dev=0000:03:00.0 unique=0000:03:00.0\n",
        )
        .unwrap();
        fs::write(dgpu.join("amdgpu_regs2"), "").unwrap();

        fs::write(
            minor.join("name"),
            "amdgpu dev=0000:03:00.0 unique=0000:03:00.0\n",
        )
        .unwrap();
        fs::write(minor.join("amdgpu_regs2"), "").unwrap();

        let found = find_dri_debugfs_dir(&base, "0000:03:00.0", "amdgpu_regs2").unwrap();
        assert_eq!(found, dgpu);

        assert!(find_dri_debugfs_dir(&base, "0000:04:00.0", "amdgpu_regs2").is_err());

        let _ = fs::remove_dir_all(&base);
    }
}
