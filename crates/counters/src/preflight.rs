//! Preflight safety checks for `gpu-counters serve`:
//! root check, kernel lockdown check, conflicting profiler process/env scan,
//! and socket group resolution.

use std::ffi::CString;
use std::fs;
use std::path::Path;

pub const DEFAULT_LOCKDOWN_PATH: &str = "/sys/kernel/security/lockdown";
pub const DEFAULT_PROC_ROOT: &str = "/proc";

/// Process names that indicate another GPU profiler or register tool is active.
pub const CONFLICTING_PROCESS_NAMES: &[&str] =
    &["rgp", "rocprofv3", "rocprof", "umr", "amdgpu_top"];

pub const CONFLICTING_ENV_VAR: &str = "MESA_VK_TRACE";

/// Verifies the process is running as effective root (`euid == 0`).
pub fn check_euid_is_root(euid: u32) -> Result<(), String> {
    if euid == 0 {
        Ok(())
    } else {
        Err(format!(
            "refusing to start: gpu-counters serve must run as root (euid={euid})"
        ))
    }
}

pub fn current_euid() -> u32 {
    unsafe { libc::geteuid() }
}

/// Parses `/sys/kernel/security/lockdown` contents (e.g. `[none] integrity confidentiality`).
pub fn check_lockdown_text(contents: &str) -> Result<(), String> {
    let active = contents
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix('[').and_then(|s| s.strip_suffix(']')));

    match active {
        Some("none") => Ok(()),
        Some(mode) => Err(format!(
            "refusing to start: kernel lockdown is '{mode}' (must be 'none')"
        )),
        None => Err(format!(
            "refusing to start: could not parse kernel lockdown state from '{}'",
            contents.trim()
        )),
    }
}

pub fn check_lockdown_file(path: &Path) -> Result<(), String> {
    let text = fs::read_to_string(path).map_err(|e| {
        format!(
            "refusing to start: cannot read kernel lockdown state at {}: {e}",
            path.display()
        )
    })?;
    check_lockdown_text(&text)
}

fn matches_conflicting_name(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let basename = Path::new(trimmed)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(trimmed);
    CONFLICTING_PROCESS_NAMES
        .iter()
        .copied()
        .find(|&bad| basename.eq_ignore_ascii_case(bad))
}

fn environ_has_mesa_vk_trace(raw: &[u8]) -> bool {
    let prefix = b"MESA_VK_TRACE=";
    raw.split(|&b| b == 0).any(|entry| {
        if let Some(val) = entry.strip_prefix(prefix) {
            !val.is_empty()
        } else {
            false
        }
    })
}

/// Scans `proc_root` (`/proc`) for conflicting profiler processes or any process
/// carrying `MESA_VK_TRACE` in its environment. Skips `self_pid` if given.
pub fn scan_proc_for_conflicts(proc_root: &Path, self_pid: Option<u32>) -> Result<(), String> {
    let entries =
        fs::read_dir(proc_root).map_err(|e| format!("cannot scan {}: {e}", proc_root.display()))?;

    for entry in entries {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        if self_pid == Some(pid) {
            continue;
        }

        let dir = entry.path();

        if let Ok(comm) = fs::read_to_string(dir.join("comm"))
            && let Some(hit) = matches_conflicting_name(&comm)
        {
            return Err(format!(
                "conflicting profiler process running: {hit} (pid {pid})"
            ));
        }

        if let Ok(cmdline) = fs::read(dir.join("cmdline"))
            && let Some(arg0) = cmdline.split(|&b| b == 0).next()
            && let Ok(arg0_str) = std::str::from_utf8(arg0)
            && let Some(hit) = matches_conflicting_name(arg0_str)
        {
            return Err(format!(
                "conflicting profiler process running: {hit} (pid {pid})"
            ));
        }

        if let Ok(environ) = fs::read(dir.join("environ"))
            && environ_has_mesa_vk_trace(&environ)
        {
            return Err(format!(
                "conflicting process has {CONFLICTING_ENV_VAR} set in environment (pid {pid})"
            ));
        }
    }

    Ok(())
}

/// Resolves the Unix group GID for the socket directory and socket file:
/// explicit `--group <NAME>` wins, otherwise `SUDO_GID`.
pub fn resolve_group_gid(
    group_name: Option<&str>,
    sudo_gid_env: Option<&str>,
) -> Result<u32, String> {
    if let Some(name) = group_name {
        if name.is_empty() {
            return Err("--group cannot be empty".to_string());
        }
        let c_name = CString::new(name)
            .map_err(|_| format!("invalid --group name '{name}' (contains NUL byte)"))?;
        let grp = unsafe { libc::getgrnam(c_name.as_ptr()) };
        if !grp.is_null() {
            return Ok(unsafe { (*grp).gr_gid });
        }
        if let Ok(gid) = name.parse::<u32>() {
            let grp_by_id = unsafe { libc::getgrgid(gid) };
            if !grp_by_id.is_null() {
                return Ok(gid);
            }
        }
        return Err(format!("unknown Unix group '{name}'"));
    }

    let raw = sudo_gid_env
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            "refusing to start: --group was not specified and SUDO_GID is not set \
             (start via sudo or pass --group <name>)"
                .to_string()
        })?;
    raw.trim()
        .parse::<u32>()
        .map_err(|_| format!("invalid SUDO_GID '{raw}'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gpu-counters-preflight-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn root_check_accepts_zero_and_refuses_nonzero() {
        assert!(check_euid_is_root(0).is_ok());
        let err = check_euid_is_root(1000).unwrap_err();
        assert!(err.contains("root"), "unexpected error: {err}");
    }

    #[test]
    fn lockdown_check_requires_none() {
        assert!(check_lockdown_text("[none] integrity confidentiality\n").is_ok());
        assert!(check_lockdown_text("none [integrity] confidentiality\n").is_err());
        assert!(check_lockdown_text("none integrity [confidentiality]\n").is_err());
        assert!(check_lockdown_text("").is_err());

        let missing = std::env::temp_dir().join("gpu-counters-nonexistent-lockdown-file");
        let _ = fs::remove_file(&missing);
        assert!(check_lockdown_file(&missing).is_err());
    }

    #[test]
    fn proc_scan_catches_all_profiler_names_and_mesa_vk_trace() {
        let root = temp_dir("clean");
        let benign = root.join("100");
        fs::create_dir_all(&benign).unwrap();
        fs::write(benign.join("comm"), "gpu-observer\n").unwrap();
        fs::write(benign.join("cmdline"), b"/usr/bin/gpu-observer\0").unwrap();
        fs::write(benign.join("environ"), b"HOME=/home/user\0MESA_VK_TRACE=\0").unwrap();
        assert!(scan_proc_for_conflicts(&root, None).is_ok());

        for name in ["rgp", "rocprofv3", "rocprof", "umr", "amdgpu_top"] {
            let p = root.join("200");
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            fs::write(p.join("comm"), format!("{name}\n")).unwrap();
            let err = scan_proc_for_conflicts(&root, None).unwrap_err();
            assert!(err.contains(name), "expected {name} in '{err}'");
            // Skipping self_pid ignores that PID.
            assert!(scan_proc_for_conflicts(&root, Some(200)).is_ok());
        }

        // Detect via cmdline argv[0] even if comm differs.
        let p = root.join("200");
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join("comm"), "python3\n").unwrap();
        fs::write(p.join("cmdline"), b"/opt/rocm/bin/rocprofv3\0--stats\0").unwrap();
        let err = scan_proc_for_conflicts(&root, None).unwrap_err();
        assert!(err.contains("rocprofv3"), "unexpected error: {err}");

        // Detect via MESA_VK_TRACE in environ.
        fs::write(p.join("comm"), "vkcube\n").unwrap();
        fs::write(p.join("cmdline"), b"/usr/bin/vkcube\0").unwrap();
        fs::write(
            p.join("environ"),
            b"DISPLAY=:0\0MESA_VK_TRACE=rgp\0USER=test\0",
        )
        .unwrap();
        let err = scan_proc_for_conflicts(&root, None).unwrap_err();
        assert!(err.contains("MESA_VK_TRACE"), "unexpected error: {err}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn group_resolution_uses_explicit_group_or_sudo_gid() {
        // Group "root" always exists on Linux with gid 0.
        assert_eq!(resolve_group_gid(Some("root"), None).unwrap(), 0);
        assert_eq!(resolve_group_gid(None, Some("1000")).unwrap(), 1000);
        assert_eq!(resolve_group_gid(Some("root"), Some("1000")).unwrap(), 0);
        assert!(resolve_group_gid(None, None).is_err());
        assert!(resolve_group_gid(None, Some("")).is_err());
        assert!(resolve_group_gid(None, Some("not-a-gid")).is_err());
        assert!(resolve_group_gid(Some("no-such-group-xyz-99999"), None).is_err());
    }
}
