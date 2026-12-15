use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::platform::{canonicalize_clean, homebrew_keg};
use crate::store::{cache_dir, index_filename_for_root, plan_disk_scan, ScanPlan};

#[cfg(target_os = "macos")]
const LAUNCHD_PREFIX: &str = "io.revofusion.dq.";
#[cfg(target_os = "macos")]
const LEGACY_LAUNCHD_LABEL: &str = "io.revofusion.dq";

#[cfg(target_os = "linux")]
const SYSTEMD_PREFIX: &str = "dq-watch-";
#[cfg(target_os = "linux")]
const LEGACY_SYSTEMD_UNIT: &str = "dq-watch.service";

fn service_key_for_root(canonical_root: &Path) -> String {
    let fname = index_filename_for_root(canonical_root);
    fname.strip_suffix(".dqi").unwrap_or(&fname).to_string()
}

#[cfg(target_os = "macos")]
fn launch_agents_dir() -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME").ok_or("HOME environment variable not set")?;
    Ok(PathBuf::from(home).join("Library/LaunchAgents"))
}

#[cfg(target_os = "macos")]
fn launchd_label_for(canonical_root: &Path) -> String {
    format!("{LAUNCHD_PREFIX}{}", service_key_for_root(canonical_root))
}

#[cfg(target_os = "macos")]
fn launchd_plist_for(canonical_root: &Path) -> Result<(String, PathBuf), String> {
    let label = launchd_label_for(canonical_root);
    let path = launch_agents_dir()?.join(format!("{label}.plist"));
    Ok((label, path))
}

#[cfg(target_os = "linux")]
fn systemd_dir() -> Result<(PathBuf, bool), String> {
    let is_root = unsafe { libc::geteuid() == 0 };
    if is_root {
        Ok((PathBuf::from("/etc/systemd/system"), false))
    } else {
        let home = std::env::var_os("HOME").ok_or("HOME environment variable not set")?;
        Ok((PathBuf::from(home).join(".config/systemd/user"), true))
    }
}

#[cfg(target_os = "linux")]
fn systemd_unit_for(canonical_root: &Path) -> Result<(String, PathBuf, bool), String> {
    let (dir, is_user) = systemd_dir()?;
    let unit = format!("{SYSTEMD_PREFIX}{}.service", service_key_for_root(canonical_root));
    Ok((unit.clone(), dir.join(unit), is_user))
}

#[cfg(target_os = "macos")]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Install and start a persistent background `dq watch` service for `root` (macOS `launchd`
/// LaunchAgent or Linux `systemd` unit). Each non-overlapping root gets its own keyed service so
/// multiple roots (e.g. `~` and `/Volumes/SSD`) can stay live simultaneously.
pub fn install_service(
    root: &Path,
    explicit_index: Option<&Path>,
    interval_secs: u64,
    zfs_dataset: Option<&str>,
) -> Result<String, String> {
    let canonical_root = canonicalize_clean(root);
    let exe = service_exe()?;

    let index_path = match explicit_index {
        Some(p) => p.to_path_buf(),
        None => match plan_disk_scan(&canonical_root) {
            ScanPlan::ReplaceSameRoot { index_path } => index_path,
            ScanPlan::SpliceSubtree { existing_index, .. } => existing_index,
            ScanPlan::SubsumeChildren { new_index_path, .. } => new_index_path,
            ScanPlan::NewRoot { index_path } => index_path,
        },
    };

    install_service_for_exact(&canonical_root, &index_path, &exe, interval_secs, zfs_dataset)
}

/// Ensure a background watcher is installed and running for an exact `(canonical_root, index_path)`.
/// Used automatically at the end of `dq scan` so users never have to run `dq service install` manually.
pub fn ensure_watcher_for_index(
    canonical_root: &Path,
    index_path: &Path,
    interval_secs: u64,
) -> Result<String, String> {
    let exe = service_exe()?;
    install_service_for_exact(canonical_root, index_path, &exe, interval_secs, None)
}

/// Binary the watcher service runs. A Homebrew-installed dq uses the formula's `opt` link, so the
/// service keeps working after `brew upgrade` removes the versioned keg it was started from.
fn service_exe() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot locate dq binary: {e}"))?;
    Ok(match homebrew_keg(&exe) {
        Some((_, opt)) if opt.exists() => opt,
        _ => exe,
    })
}

fn install_service_for_exact(
    canonical_root: &Path,
    index_path: &Path,
    exe: &Path,
    interval_secs: u64,
    zfs_dataset: Option<&str>,
) -> Result<String, String> {
    let log_dir = cache_dir();
    fs::create_dir_all(&log_dir).map_err(|e| format!("create {}: {e}", log_dir.display()))?;

    #[cfg(target_os = "macos")]
    {
        let _ = zfs_dataset;
        let (label, plist_path) = launchd_plist_for(canonical_root)?;
        let log_path = log_dir.join(format!("watch-{}.log", service_key_for_root(canonical_root)));
        if let Some(parent) = plist_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create LaunchAgents dir: {e}"))?;
        }
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>-i</string>
    <string>{idx}</string>
    <string>watch</string>
    <string>{root}</string>
    <string>--interval</string>
    <string>{interval}</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key>
    <string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin:{home}/.local/bin</string>
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>ProcessType</key>
  <string>Background</string>
  <key>LowPriorityIO</key>
  <true/>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#,
            label = xml_escape(&label),
            exe = xml_escape(&exe.display().to_string()),
            idx = xml_escape(&index_path.display().to_string()),
            root = xml_escape(&canonical_root.display().to_string()),
            interval = interval_secs.max(5),
            home = xml_escape(&std::env::var("HOME").unwrap_or_default()),
            log = xml_escape(&log_path.display().to_string()),
        );

        let uid = unsafe { libc::getuid() };
        let domain = format!("gui/{uid}");
        let service_target = format!("{domain}/{label}");

        // Skip restart if exact plist is already written and currently running
        if let Ok(existing) = fs::read_to_string(&plist_path) {
            if existing == plist {
                if let Ok(o) = Command::new("launchctl")
                    .args(["print", &service_target])
                    .output()
                {
                    if o.status.success() {
                        return Ok(format!(
                            "active ({label} watching {})",
                            canonical_root.display()
                        ));
                    }
                }
            }
        }

        // Clean up legacy single-service plist if present
        if let Ok(dir) = launch_agents_dir() {
            let legacy = dir.join(format!("{LEGACY_LAUNCHD_LABEL}.plist"));
            if legacy.exists() {
                let _ = Command::new("launchctl")
                    .args(["bootout", &format!("{domain}/{LEGACY_LAUNCHD_LABEL}")])
                    .output();
                let _ = fs::remove_file(&legacy);
            }
        }

        fs::write(&plist_path, plist).map_err(|e| format!("write {}: {e}", plist_path.display()))?;
        let _ = Command::new("launchctl")
            .args(["bootout", &service_target])
            .output();
        let mut last_err = String::new();
        let mut ok = false;
        for attempt in 0..4 {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            let out = Command::new("launchctl")
                .args(["bootstrap", &domain, &plist_path.display().to_string()])
                .output()
                .map_err(|e| format!("launchctl bootstrap failed: {e}"))?;
            if out.status.success() {
                ok = true;
                break;
            }
            last_err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        }
        if !ok {
            return Err(format!("launchctl bootstrap failed: {last_err}"));
        }
        Ok(format!(
            "installed & running ({label} watching {}, log: {})",
            canonical_root.display(),
            log_path.display()
        ))
    }

    #[cfg(target_os = "linux")]
    {
        let (unit_name, unit_path, is_user) = systemd_unit_for(canonical_root)?;
        if let Some(parent) = unit_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let mut exec = format!(
            "\"{}\" -i \"{}\" watch \"{}\" --interval {}",
            exe.display(),
            index_path.display(),
            canonical_root.display(),
            interval_secs.max(5)
        );
        if let Some(ds) = zfs_dataset {
            exec.push_str(&format!(" --zfs-dataset \"{ds}\""));
        }
        let target_section = if is_user {
            "default.target"
        } else {
            "multi-user.target"
        };
        let unit = format!(
            "[Unit]\nDescription=Disk Query (dq) live index watcher ({})\nAfter=local-fs.target\n\n[Service]\nType=simple\nExecStart={exec}\nRestart=on-failure\nRestartSec=5\nNice=10\nIOSchedulingClass=idle\n\n[Install]\nWantedBy={target_section}\n",
            canonical_root.display()
        );

        let mut base_args: Vec<&str> = Vec::new();
        if is_user {
            base_args.push("--user");
        }

        if let Ok(existing) = fs::read_to_string(&unit_path) {
            if existing == unit {
                if let Ok(o) = Command::new("systemctl")
                    .args(&base_args)
                    .args(["is-active", "--quiet", &unit_name])
                    .output()
                {
                    if o.status.success() {
                        return Ok(format!(
                            "active ({unit_name} watching {})",
                            canonical_root.display()
                        ));
                    }
                }
            }
        }

        // Remove legacy single-service unit if present
        if let Ok((dir, _)) = systemd_dir() {
            let legacy = dir.join(LEGACY_SYSTEMD_UNIT);
            if legacy.exists() {
                let _ = Command::new("systemctl")
                    .args(&base_args)
                    .args(["disable", "--now", LEGACY_SYSTEMD_UNIT])
                    .output();
                let _ = fs::remove_file(&legacy);
            }
        }

        fs::write(&unit_path, unit).map_err(|e| format!("write {}: {e}", unit_path.display()))?;
        let _ = Command::new("systemctl")
            .args(&base_args)
            .arg("daemon-reload")
            .output();
        let out = Command::new("systemctl")
            .args(&base_args)
            .args(["enable", "--now", &unit_name])
            .output()
            .map_err(|e| format!("systemctl enable --now failed: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("systemctl enable --now failed: {}", err.trim()));
        }
        Ok(format!(
            "installed & running ({unit_name} watching {})",
            canonical_root.display()
        ))
    }

    #[cfg(windows)]
    {
        let _ = zfs_dataset;
        let task_name = format!("dq-watch-{}", service_key_for_root(canonical_root));
        let cmd_str = format!(
            "\"{}\" -i \"{}\" watch \"{}\" --interval {}",
            exe.display(),
            index_path.display(),
            canonical_root.display(),
            interval_secs.max(5),
        );
        let out = Command::new("schtasks")
            .args([
                "/Create",
                "/F",
                "/SC",
                "ONLOGON",
                "/TN",
                &task_name,
                "/TR",
                &cmd_str,
            ])
            .output()
            .map_err(|e| format!("schtasks /Create failed: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("schtasks /Create failed: {}", err.trim()));
        }
        let _ = Command::new("schtasks")
            .args(["/Run", "/TN", &task_name])
            .output();
        Ok(format!(
            "installed & running (Scheduled Task {} watching {})",
            task_name,
            canonical_root.display()
        ))
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = (canonical_root, index_path, exe, interval_secs, zfs_dataset);
        Err("dq service is only supported on macOS, Linux, and Windows".into())
    }
}

/// Remove the watcher for one specific root (called automatically when a narrower index is subsumed).
pub fn uninstall_watcher_for_root(canonical_root: &Path) {
    #[cfg(target_os = "macos")]
    {
        if let Ok((label, plist_path)) = launchd_plist_for(canonical_root) {
            let uid = unsafe { libc::getuid() };
            let _ = Command::new("launchctl")
                .args(["bootout", &format!("gui/{uid}/{label}")])
                .output();
            let _ = fs::remove_file(plist_path);
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok((unit_name, unit_path, is_user)) = systemd_unit_for(canonical_root) {
            let mut base_args: Vec<&str> = Vec::new();
            if is_user {
                base_args.push("--user");
            }
            let _ = Command::new("systemctl")
                .args(&base_args)
                .args(["disable", "--now", &unit_name])
                .output();
            let _ = fs::remove_file(unit_path);
            let _ = Command::new("systemctl")
                .args(&base_args)
                .arg("daemon-reload")
                .output();
        }
    }
    #[cfg(windows)]
    {
        let task_name = format!("dq-watch-{}", service_key_for_root(canonical_root));
        let _ = Command::new("schtasks")
            .args(["/End", "/TN", &task_name])
            .output();
        let _ = Command::new("schtasks")
            .args(["/Delete", "/F", "/TN", &task_name])
            .output();
    }
}

/// Stop and uninstall all background `dq watch` services (or a specific root if provided).
pub fn uninstall_service(root: Option<&Path>) -> Result<String, String> {
    if let Some(r) = root {
        let canonical = canonicalize_clean(r);
        uninstall_watcher_for_root(&canonical);
        return Ok(format!("Stopped and removed dq watcher for {}", canonical.display()));
    }

    #[cfg(target_os = "macos")]
    {
        let dir = launch_agents_dir()?;
        let uid = unsafe { libc::getuid() };
        let mut removed = Vec::new();
        if let Ok(rd) = fs::read_dir(&dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                let Some(fname) = p.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if fname == format!("{LEGACY_LAUNCHD_LABEL}.plist")
                    || (fname.starts_with(LAUNCHD_PREFIX) && fname.ends_with(".plist"))
                {
                    let label = fname.strip_suffix(".plist").unwrap_or(fname);
                    let _ = Command::new("launchctl")
                        .args(["bootout", &format!("gui/{uid}/{label}")])
                        .output();
                    let _ = fs::remove_file(&p);
                    removed.push(label.to_string());
                }
            }
        }
        if removed.is_empty() {
            Ok("No dq LaunchAgents installed.".into())
        } else {
            Ok(format!("Stopped and removed {} dq LaunchAgent(s): {}", removed.len(), removed.join(", ")))
        }
    }

    #[cfg(target_os = "linux")]
    {
        let (dir, is_user) = systemd_dir()?;
        let mut base_args: Vec<&str> = Vec::new();
        if is_user {
            base_args.push("--user");
        }
        let mut removed = Vec::new();
        if let Ok(rd) = fs::read_dir(&dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                let Some(fname) = p.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if fname == LEGACY_SYSTEMD_UNIT
                    || (fname.starts_with(SYSTEMD_PREFIX) && fname.ends_with(".service"))
                {
                    let _ = Command::new("systemctl")
                        .args(&base_args)
                        .args(["disable", "--now", fname])
                        .output();
                    let _ = fs::remove_file(&p);
                    removed.push(fname.to_string());
                }
            }
        }
        if !removed.is_empty() {
            let _ = Command::new("systemctl")
                .args(&base_args)
                .arg("daemon-reload")
                .output();
            Ok(format!("Stopped and removed {} dq systemd service(s): {}", removed.len(), removed.join(", ")))
        } else {
            Ok("No dq systemd services installed.".into())
        }
    }

    #[cfg(windows)]
    {
        let out = Command::new("schtasks")
            .args(["/Query", "/FO", "CSV", "/NH"])
            .output()
            .map_err(|e| format!("schtasks /Query failed: {e}"))?;
        let text = String::from_utf8_lossy(&out.stdout);
        let mut removed = Vec::new();
        for row in text.lines() {
            let cols: Vec<&str> = row.split(',').map(|c| c.trim_matches('"')).collect();
            if let Some(name) = cols.first() {
                let clean = name.trim_start_matches('\\');
                if clean.starts_with("dq-watch-") {
                    let _ = Command::new("schtasks").args(["/End", "/TN", clean]).output();
                    let _ = Command::new("schtasks")
                        .args(["/Delete", "/F", "/TN", clean])
                        .output();
                    removed.push(clean.to_string());
                }
            }
        }
        if removed.is_empty() {
            Ok("No dq Scheduled Tasks installed.".into())
        } else {
            Ok(format!(
                "Stopped and removed {} dq Scheduled Task(s): {}",
                removed.len(),
                removed.join(", ")
            ))
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        Err("dq service is only supported on macOS, Linux, and Windows".into())
    }
}

/// Check installation and runtime status of all background `dq watch` services.
pub fn service_status() -> Result<String, String> {
    #[cfg(target_os = "macos")]
    {
        let dir = launch_agents_dir()?;
        let uid = unsafe { libc::getuid() };
        let mut lines = Vec::new();
        if let Ok(rd) = fs::read_dir(&dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                let Some(fname) = p.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if fname == format!("{LEGACY_LAUNCHD_LABEL}.plist")
                    || (fname.starts_with(LAUNCHD_PREFIX) && fname.ends_with(".plist"))
                {
                    let label = fname.strip_suffix(".plist").unwrap_or(fname);
                    let target = format!("gui/{uid}/{label}");
                    let state = match Command::new("launchctl").args(["print", &target]).output() {
                        Ok(o) if o.status.success() => {
                            let txt = String::from_utf8_lossy(&o.stdout);
                            let pid = txt
                                .lines()
                                .find(|l| l.trim_start().starts_with("pid ="))
                                .map(|l| l.trim().to_string())
                                .unwrap_or_else(|| "loaded".into());
                            format!("running ({pid})")
                        }
                        _ => "installed (not running)".into(),
                    };
                    lines.push(format!("  {label}: {state}  ({})", p.display()));
                }
            }
        }
        if lines.is_empty() {
            Ok("No dq watchers installed (run `dq scan ~` to scan and auto-start watching).".into())
        } else {
            lines.sort();
            Ok(format!("Active dq LaunchAgents:\n{}", lines.join("\n")))
        }
    }

    #[cfg(target_os = "linux")]
    {
        let (dir, is_user) = systemd_dir()?;
        let mut base_args: Vec<&str> = Vec::new();
        if is_user {
            base_args.push("--user");
        }
        let mut lines = Vec::new();
        if let Ok(rd) = fs::read_dir(&dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                let Some(fname) = p.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if fname == LEGACY_SYSTEMD_UNIT
                    || (fname.starts_with(SYSTEMD_PREFIX) && fname.ends_with(".service"))
                {
                    let state = match Command::new("systemctl")
                        .args(&base_args)
                        .args(["is-active", fname])
                        .output()
                    {
                        Ok(o) => String::from_utf8_lossy(&o.stdout).trim().to_string(),
                        Err(_) => "unknown".into(),
                    };
                    lines.push(format!("  {fname}: {state}  ({})", p.display()));
                }
            }
        }
        if lines.is_empty() {
            Ok("No dq watchers installed (run `dq scan /` to scan and auto-start watching).".into())
        } else {
            lines.sort();
            Ok(format!("Active dq systemd services:\n{}", lines.join("\n")))
        }
    }

    #[cfg(windows)]
    {
        let out = Command::new("schtasks")
            .args(["/Query", "/FO", "CSV", "/NH"])
            .output()
            .map_err(|e| format!("schtasks /Query failed: {e}"))?;
        let text = String::from_utf8_lossy(&out.stdout);
        let mut lines = Vec::new();
        for row in text.lines() {
            let cols: Vec<&str> = row.split(',').map(|c| c.trim_matches('"')).collect();
            if let Some(name) = cols.first() {
                let clean = name.trim_start_matches('\\');
                if clean.starts_with("dq-watch-") {
                    let state = cols.get(2).copied().unwrap_or("unknown");
                    lines.push(format!("  {clean}: {state}"));
                }
            }
        }
        if lines.is_empty() {
            Ok("No dq watchers installed (run `dq scan C:\\` to scan and auto-start watching).".into())
        } else {
            lines.sort();
            Ok(format!("Active dq Scheduled Tasks:\n{}", lines.join("\n")))
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        Err("dq service is only supported on macOS, Linux, and Windows".into())
    }
}
