//! Named sync-pair configuration (`~/.config/dq/sync.json`) and background
//! launchd (macOS) / systemd --user (Linux) daemon service management.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::platform::{canonicalize_clean, home_dir};
use crate::sync::engine::{
    parse_remote_spec, run_sync_watch, run_sync_watch_with_hooks, SyncOptions,
};
use crate::sync::state::SyncDirection;
use crate::updater::DirtyEvent;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncPairConfig {
    pub name: String,
    pub local: String,
    pub remote: String,
    #[serde(default = "default_true")]
    pub delete: bool,
    #[serde(default)]
    pub ignore: Vec<String>,
    #[serde(default)]
    pub include_ds_store: bool,
    #[serde(default = "default_zstd")]
    pub zstd_level: i32,
}

fn default_true() -> bool {
    true
}

fn default_zstd() -> i32 {
    1
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncConfigFile {
    #[serde(default)]
    pub pairs: Vec<SyncPairConfig>,
}

impl SyncConfigFile {
    pub fn config_path() -> io::Result<PathBuf> {
        let home = home_dir()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "home directory not found"))?;
        Ok(home.join(".config").join("dq").join("sync.json"))
    }

    pub fn load() -> io::Result<Self> {
        let p = Self::config_path()?;
        if !p.exists() {
            return Ok(Self::default());
        }
        let s = fs::read_to_string(&p)?;
        serde_json::from_str(&s).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    pub fn save(&self) -> io::Result<()> {
        let p = Self::config_path()?;
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent)?;
        }
        let s = serde_json::to_string_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        fs::write(&p, s)
    }

    pub fn upsert(&mut self, pair: SyncPairConfig) {
        if let Some(existing) = self.pairs.iter_mut().find(|p| p.name == pair.name) {
            *existing = pair;
        } else {
            self.pairs.push(pair);
        }
    }

    pub fn remove(&mut self, name: &str) -> bool {
        let before = self.pairs.len();
        self.pairs.retain(|p| p.name != name);
        self.pairs.len() < before
    }
}

pub fn add_pair(
    name: String,
    local: &Path,
    remote: String,
    ignore: Vec<String>,
    zstd_level: i32,
) -> io::Result<SyncPairConfig> {
    parse_remote_spec(&remote)?;
    fs::create_dir_all(local)?;
    let canon = canonicalize_clean(local);
    let pair = SyncPairConfig {
        name,
        local: canon.to_string_lossy().into_owned(),
        remote,
        delete: true,
        ignore,
        include_ds_store: false,
        zstd_level,
    };
    let mut cfg = SyncConfigFile::load()?;
    cfg.upsert(pair.clone());
    cfg.save()?;
    Ok(pair)
}

/// Run live watchers concurrently for every configured sync pair (used by `dq sync daemon`).
pub fn run_multi_pair_daemon(stop: Arc<AtomicBool>) -> io::Result<()> {
    let cfg = SyncConfigFile::load()?;
    if cfg.pairs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no sync pairs configured; add one with `dq sync add <name> <local_dir> <host:remote_dir>`",
        ));
    }

    let mut handles = Vec::new();
    for pair in cfg.pairs {
        let stop_c = Arc::clone(&stop);
        let opts = SyncOptions {
            local_root: PathBuf::from(&pair.local),
            remote_spec: pair.remote.clone(),
            direction: SyncDirection::Bidirectional,
            allow_delete: pair.delete,
            dry_run: false,
            ignore_patterns: pair.ignore.clone(),
            include_ds_store: pair.include_ds_store,
            zstd_level: pair.zstd_level,
            verbose: true,
            ..Default::default()
        };
        handles.push(std::thread::spawn(move || {
            if let Err(e) = run_sync_watch(&opts, stop_c) {
                eprintln!("[dq sync] pair `{}` exited with error: {e}", pair.name);
            }
        }));
    }

    for h in handles {
        let _ = h.join();
    }
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════════════
// Unified In-Process Sync Supervisor (embedded inside `dq watch`)
// ═══════════════════════════════════════════════════════════════════════════

struct ActivePairWorker {
    local_root: PathBuf,
    signature: String,
    dirty_queue: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
}

/// Supervises all `~/.config/dq/sync.json` pairs whose local directory lives inside the
/// parent `dq watch` daemon's `watch_root`. Shares the single kernel FSEvents/fanotify
/// stream and auto-reloads `sync.json` every 5 seconds with zero extra LaunchAgents!
pub struct SyncSupervisor {
    workers: Mutex<HashMap<String, ActivePairWorker>>,
}

impl SyncSupervisor {
    pub fn start(
        watch_root: PathBuf,
        index_pending: Arc<Mutex<Vec<DirtyEvent>>>,
        stop: Arc<AtomicBool>,
    ) -> Arc<Self> {
        let sup = Arc::new(Self {
            workers: Mutex::new(HashMap::new()),
        });
        let sup_bg = Arc::clone(&sup);
        std::thread::spawn(move || {
            let mut first = true;
            while !stop.load(Ordering::Relaxed) {
                if !first {
                    for _ in 0..50 {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                }
                first = false;
                sup_bg.reconcile_config(&watch_root, &index_pending);
            }
            // Shut down child pair workers on daemon exit.
            let g = sup_bg.workers.lock().unwrap();
            for w in g.values() {
                w.stop.store(true, Ordering::Relaxed);
            }
        });
        sup
    }

    /// Route filesystem events from `dq watch`'s single FSEvents/fanotify stream directly
    /// into any matching sync pair's dirty queue (zero extra kernel watchers!).
    pub fn notify_dirty_events(&self, events: &[DirtyEvent]) {
        if events.is_empty() {
            return;
        }
        let g = self.workers.lock().unwrap();
        if g.is_empty() {
            return;
        }
        for w in g.values() {
            let mut matched = Vec::new();
            for ev in events {
                if let Ok(rel) = ev.path.strip_prefix(&w.local_root) {
                    matched.push(rel.to_string_lossy().replace('\\', "/"));
                } else if w.local_root.starts_with(&ev.path) && ev.rescan_subtree {
                    matched.push(String::new());
                }
            }
            if !matched.is_empty() {
                w.dirty_queue.lock().unwrap().extend(matched);
            }
        }
    }

    fn reconcile_config(&self, watch_root: &Path, index_pending: &Arc<Mutex<Vec<DirtyEvent>>>) {
        let Ok(cfg) = SyncConfigFile::load() else {
            return;
        };
        let mut desired: HashMap<String, (SyncPairConfig, PathBuf, String)> = HashMap::new();
        for pair in cfg.pairs {
            let canon = canonicalize_clean(Path::new(&pair.local));
            if canon.starts_with(watch_root) {
                let sig = format!(
                    "{}|{}|{}|{}|{:?}|{}",
                    canon.display(),
                    pair.remote,
                    pair.delete,
                    pair.zstd_level,
                    pair.ignore,
                    pair.include_ds_store
                );
                desired.insert(pair.name.clone(), (pair, canon, sig));
            }
        }

        let mut g = self.workers.lock().unwrap();
        // Stop removed or modified pairs.
        let to_stop: Vec<String> = g
            .iter()
            .filter(|(name, w)| {
                desired
                    .get(*name)
                    .is_none_or(|(_, _, sig)| sig != &w.signature)
            })
            .map(|(k, _)| k.clone())
            .collect();
        for name in to_stop {
            if let Some(w) = g.remove(&name) {
                eprintln!("[dq sync] stopping embedded worker for pair `{name}`");
                w.stop.store(true, Ordering::Relaxed);
            }
        }

        // Start newly added or updated pairs.
        for (name, (pair, canon, sig)) in desired {
            if g.contains_key(&name) {
                continue;
            }
            let dirty_queue = Arc::new(Mutex::new(Vec::new()));
            let worker_stop = Arc::new(AtomicBool::new(false));
            let opts = SyncOptions {
                local_root: canon.clone(),
                remote_spec: pair.remote.clone(),
                direction: SyncDirection::Bidirectional,
                allow_delete: pair.delete,
                dry_run: false,
                ignore_patterns: pair.ignore.clone(),
                include_ds_store: pair.include_ds_store,
                zstd_level: pair.zstd_level,
                verbose: true,
                ..Default::default()
            };
            let q_clone = Arc::clone(&dirty_queue);
            let s_clone = Arc::clone(&worker_stop);
            let idx_pending = Arc::clone(index_pending);
            let name_log = name.clone();
            eprintln!(
                "[dq sync] starting embedded worker for `{name}` ({} <-> {}) inside shared dq watch service",
                canon.display(),
                pair.remote
            );
            std::thread::spawn(move || {
                let on_mutated: Arc<dyn Fn(&Path) + Send + Sync> = Arc::new(move |dir: &Path| {
                    idx_pending.lock().unwrap().push(DirtyEvent {
                        path: dir.to_path_buf(),
                        rescan_subtree: true,
                    });
                });
                if let Err(e) =
                    run_sync_watch_with_hooks(&opts, s_clone, Some(q_clone), Some(on_mutated))
                {
                    eprintln!("[dq sync] embedded worker `{name_log}` exited: {e}");
                }
            });
            g.insert(
                name,
                ActivePairWorker {
                    local_root: canon,
                    signature: sig,
                    dirty_queue,
                    stop: worker_stop,
                },
            );
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// Background Service Install / Uninstall / Status (unified with `dq service`)
// ═══════════════════════════════════════════════════════════════════════════

#[cfg(target_os = "macos")]
const MACOS_SYNC_LABEL: &str = "io.revofusion.dq.sync";

/// Unifies background sync into the single shared `dq service` (`dq watch`) daemon:
/// removes any legacy standalone `io.revofusion.dq.sync` agent and ensures the shared
/// `dq service` watcher is installed & running for every configured sync pair.
pub fn install_sync_service() -> io::Result<String> {
    // Clean up legacy standalone sync agent so only ONE shared dq service runs.
    let _ = uninstall_legacy_standalone_sync_service();
    let cfg = SyncConfigFile::load()?;
    let home = home_dir()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "home directory not found"))?;
    let target_root = if cfg
        .pairs
        .iter()
        .all(|p| canonicalize_clean(Path::new(&p.local)).starts_with(&home))
    {
        home
    } else if let Some(first) = cfg.pairs.first() {
        canonicalize_clean(Path::new(&first.local))
    } else {
        home
    };
    crate::service::install_service(&target_root, None, 60, None)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e))
}

fn uninstall_legacy_standalone_sync_service() -> io::Result<()> {
    let Some(home) = home_dir() else {
        return Ok(());
    };
    #[cfg(target_os = "macos")]
    {
        let plist_path = home
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{MACOS_SYNC_LABEL}.plist"));
        let uid = unsafe { libc::getuid() };
        let domain = format!("gui/{uid}");
        let _ = Command::new("launchctl")
            .args(["bootout", &domain, &plist_path.to_string_lossy()])
            .output();
        if plist_path.exists() {
            let _ = fs::remove_file(&plist_path);
        }
    }
    #[cfg(target_os = "linux")]
    {
        let _ = Command::new("systemctl")
            .args(["--user", "disable", "--now", "dq-sync.service"])
            .output();
        let unit_path = home
            .join(".config")
            .join("systemd")
            .join("user")
            .join("dq-sync.service");
        if unit_path.exists() {
            let _ = fs::remove_file(&unit_path);
        }
        let _ = Command::new("systemctl").args(["--user", "daemon-reload"]).status();
    }
    Ok(())
}

pub fn uninstall_sync_service() -> io::Result<String> {
    uninstall_legacy_standalone_sync_service()?;
    Ok("removed standalone sync service (sync pairs are now hosted by the shared `dq service` watcher; remove pairs with `dq sync remove <name>`)".to_string())
}

pub fn sync_service_status() -> io::Result<String> {
    crate::service::service_status().map_err(|e| io::Error::new(io::ErrorKind::Other, e))
}
