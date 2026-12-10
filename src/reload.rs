// Live configuration reload: generation-pinned applied config, the reload
// supervisor behind the admin HTTP trigger (SIGHUP lands in PR 3), and the
// atomic swap primitives they share.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use arc_swap::ArcSwap;
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;
use tracing::{error, info, warn};

use crate::{auth::AuthManager, catalog::Catalog, config::Config, storage};

/// Where the currently-applied config came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplySource {
    Boot,
    Reload,
}

/// Runtime stamp of the applied config. NOT a TOML field.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ConfigStamp {
    pub path: PathBuf,
    /// Hex of the exact applied bytes.
    pub sha256: String,
    /// Live file mtime captured at apply time.
    pub mtime_unix: u64,
    pub applied_at_unix: u64,
    pub source: ApplySource,
}

/// Everything that changes atomically on boot-success and reload-success.
pub struct AppliedConfig {
    pub config: Arc<Config>,
    /// Same shape as the boot `config_error` used to be: flattened one-line
    /// error chain. `None` = clean. Set when a boot fell back to the
    /// last-known-good snapshot or a reload was rejected; cleared on success.
    pub error: Option<String>,
    pub stamp: ConfigStamp,
    /// Monotonic from 1; boot = 1.
    pub generation: u64,
}

impl std::ops::Deref for AppliedConfig {
    type Target = Config;

    fn deref(&self) -> &Config {
        &self.config
    }
}

/// Shared handle to the single atomic config store. `ArcSwapAny` is not
/// `Clone`, so holders (AppState, ProbeManager, refresh task) share one head
/// through an `Arc`; cloning stays a pointer clone, as before.
pub type ConfigSwap = Arc<ArcSwap<AppliedConfig>>;

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|age| age.as_secs())
        .unwrap_or(0)
}

/// Stamp for `bytes` as applied from `path`; mtime falls back to 0 when the
/// file metadata is unavailable (the bytes, not the path, are authoritative).
pub fn stamp_from_bytes(path: PathBuf, bytes: &[u8], source: ApplySource) -> ConfigStamp {
    let mtime_unix = std::fs::metadata(&path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|age| age.as_secs())
        .unwrap_or(0);
    ConfigStamp {
        path,
        sha256: sha256_hex(bytes),
        mtime_unix,
        applied_at_unix: now_unix(),
        source,
    }
}

/// Install `applied` as the newest generation and return it. Boot (PR 1) and
/// the reload supervisor (PR 2/3) are the only writers; handles loaded before
/// the swap keep reading their own generation.
pub(crate) fn apply(swap: &ArcSwap<AppliedConfig>, applied: AppliedConfig) -> Arc<AppliedConfig> {
    let next = Arc::new(applied);
    swap.store(next.clone());
    next
}

/// Guardrail: a configuration beyond this size is rejected instead of parsed.
pub const MAX_CONFIG_BYTES: usize = 2 * 1024 * 1024;

/// Bounded read retries absorb a file mid-rename; a genuinely missing file
/// still fails after the retries are exhausted.
const READ_MAX_RETRIES: usize = 2;
const READ_RETRY_DELAY_MS: u64 = 100;

/// Result of one reload attempt, returned to the HTTP trigger and logged for
/// SIGHUP. `applied` and `no_change` are mutually exclusive; on rejection
/// `error` mirrors the `/health` `config_error` string.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ReloadOutcome {
    pub applied: bool,
    pub no_change: bool,
    /// Generation now applied (unchanged after a rejection).
    pub generation: u64,
    pub sha256: String,
    pub duration_ms: u64,
    pub diff: ReloadDiff,
    /// Cold fields that changed and only take effect at the next boot.
    pub needs_restart: Vec<String>,
    pub error: Option<String>,
}

/// Cheap name-based section diff: added/removed/changed by id.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct ReloadDiff {
    pub providers_added: usize,
    pub providers_removed: usize,
    pub providers_changed: usize,
    pub routes_added: usize,
    pub routes_removed: usize,
    pub routes_changed: usize,
    pub pools_added: usize,
    pub pools_removed: usize,
    pub pools_changed: usize,
}

/// Process-wide reload counters, exposed in the `/reload` response.
#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct ReloadCounters {
    pub successes: u64,
    pub failures: u64,
    pub no_change: u64,
}

/// A reload is already running. Concurrent triggers get this instead of
/// queueing; the HTTP endpoint maps it to 409 `reload_in_progress`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReloadBusy;

/// Single owner of reload state: one config path, one swap, one busy gate.
/// The admin endpoint calls `try_reload` now; the SIGHUP watcher (PR 3) will
/// call the same function. Concurrent triggers get `ReloadBusy`, never a
/// queue.
pub struct ReloadSupervisor {
    live_path: PathBuf,
    last_good_path: Option<PathBuf>,
    swap: ConfigSwap,
    catalog: Arc<RwLock<Catalog>>,
    client: reqwest::Client,
    auth: AuthManager,
    busy: AtomicBool,
    successes: AtomicU64,
    failures: AtomicU64,
    no_change: AtomicU64,
    last_needs_restart: std::sync::Mutex<Vec<String>>,
    /// Test seam: replaces live catalog discovery so unit tests need no
    /// network. Production always leaves this `None`.
    discover: Option<Arc<dyn Fn(Arc<Config>) -> Catalog + Send + Sync>>,
    /// Test seam (cfg(test) only): a one-shot simulated rejection for the
    /// PUT rollback path. Production never sets this.
    #[cfg(test)]
    test_reload_error: std::sync::Mutex<Option<String>>,
}

impl ReloadSupervisor {
    pub fn new(
        live_path: PathBuf,
        last_good_path: Option<PathBuf>,
        swap: ConfigSwap,
        catalog: Arc<RwLock<Catalog>>,
        client: reqwest::Client,
        auth: AuthManager,
    ) -> Self {
        Self {
            live_path,
            last_good_path,
            swap,
            catalog,
            client,
            auth,
            busy: AtomicBool::new(false),
            successes: AtomicU64::new(0),
            failures: AtomicU64::new(0),
            no_change: AtomicU64::new(0),
            last_needs_restart: std::sync::Mutex::new(Vec::new()),
            discover: None,
            #[cfg(test)]
            test_reload_error: std::sync::Mutex::new(None),
        }
    }

    /// Run one reload pass against the live config file. Returns
    /// `Err(ReloadBusy)` while another reload is running (never queues).
    pub async fn try_reload(&self) -> Result<ReloadOutcome, ReloadBusy> {
        if self.busy.swap(true, Ordering::AcqRel) {
            return Err(ReloadBusy);
        }
        let outcome = self.run_reload().await;
        self.busy.store(false, Ordering::Release);
        Ok(outcome)
    }

    pub fn reload_counters(&self) -> ReloadCounters {
        ReloadCounters {
            successes: self.successes.load(Ordering::Acquire),
            failures: self.failures.load(Ordering::Acquire),
            no_change: self.no_change.load(Ordering::Acquire),
        }
    }

    pub fn last_needs_restart(&self) -> Vec<String> {
        self.last_needs_restart
            .lock()
            .map(|fields| fields.clone())
            .unwrap_or_default()
    }

    /// The live configuration file this supervisor owns. The admin PUT
    /// endpoint writes exactly this path and takes exactly its editor lock.
    pub fn live_path(&self) -> &Path {
        &self.live_path
    }

    /// Test seam: the next reload pass fails once with this message, so the
    /// PUT rollback path can be exercised without a real TOCTOU race.
    #[cfg(test)]
    pub(crate) fn arm_test_reload_failure(&self, message: &str) {
        *self.test_reload_error.lock().expect("test seam mutex") = Some(message.to_owned());
    }

    async fn run_reload(&self) -> ReloadOutcome {
        let started = Instant::now();
        let old = self.swap.load();

        // Test seam: a one-shot simulated rejection (see field docs).
        #[cfg(test)]
        if let Some(error) = self
            .test_reload_error
            .lock()
            .expect("test seam mutex")
            .take()
        {
            return self.record_failure(started, &old, anyhow::anyhow!(error));
        }

        // Read the live file ONCE; parse, validate, stamp, and snapshot all
        // consume these same bytes, so no second read can mix generations.
        let bytes = match self.read_live_config().await {
            Ok(bytes) => bytes,
            Err(read_error) => {
                let error = anyhow::anyhow!(
                    "failed to read configuration at {}: {read_error}",
                    self.live_path.display()
                );
                return self.record_failure(started, &old, error);
            }
        };
        if bytes.len() > MAX_CONFIG_BYTES {
            let error = anyhow::anyhow!("configuration exceeds the 2 MiB limit");
            return self.record_failure(started, &old, error);
        }

        let sha = sha256_hex(&bytes);
        if sha == old.stamp.sha256 {
            // Byte-identical to what is applied. Clear a stale error (a boot
            // fallback whose live file was later restored to the snapshot
            // bytes) so /health stops reporting a config that now loads.
            if old.error.is_some() {
                apply(
                    &self.swap,
                    AppliedConfig {
                        config: old.config.clone(),
                        error: None,
                        stamp: old.stamp.clone(),
                        generation: old.generation,
                    },
                );
            }
            self.no_change.fetch_add(1, Ordering::AcqRel);
            info!(
                generation = old.generation,
                config = %self.live_path.display(),
                "configuration reload: no changes"
            );
            return ReloadOutcome {
                applied: false,
                no_change: true,
                generation: old.generation,
                sha256: sha,
                duration_ms: started.elapsed().as_millis() as u64,
                diff: ReloadDiff::default(),
                needs_restart: Vec::new(),
                error: None,
            };
        }

        let parsed = match Config::parse_bytes(&bytes, &self.live_path)
            .and_then(|config| config.validate_environment_keys().map(|()| config))
        {
            Ok(config) => config,
            Err(error) => return self.record_failure(started, &old, error),
        };
        let new_config = Arc::new(parsed);
        let (providers_added, providers_removed, providers_changed) =
            section_diff(&old.config.providers, &new_config.providers, |provider| {
                provider.id.as_str()
            });
        let (routes_added, routes_removed, routes_changed) =
            section_diff(&old.config.routes, &new_config.routes, |route| {
                route.id.as_str()
            });
        let (pools_added, pools_removed, pools_changed) =
            section_diff(&old.config.pools, &new_config.pools, |pool| {
                pool.id.as_str()
            });
        let diff = ReloadDiff {
            providers_added,
            providers_removed,
            providers_changed,
            routes_added,
            routes_removed,
            routes_changed,
            pools_added,
            pools_removed,
            pools_changed,
        };
        let needs_restart = cold_field_diff(&old.config, &new_config);

        // Ordering: swap the config first, then refresh the catalog. New
        // requests see the new generation immediately; discovery follows so
        // the two land close together. Discovery never fails a reload —
        // boot parity: boot runs the same Catalog::discover and proceeds even
        // when providers are unreachable (discover marks them unavailable and
        // warns), so a provider outage during reload degrades health exactly
        // like the same outage at boot.
        let refreshed = match &self.discover {
            Some(hook) => hook(new_config.clone()),
            None => {
                Catalog::discover(new_config.clone(), self.client.clone(), self.auth.clone()).await
            }
        };

        let applied = apply(
            &self.swap,
            AppliedConfig {
                config: new_config.clone(),
                error: None,
                stamp: stamp_from_bytes(self.live_path.clone(), &bytes, ApplySource::Reload),
                generation: old.generation + 1,
            },
        );
        *self.catalog.write().await = refreshed;

        // Last-known-good snapshot: the exact validated bytes, best-effort.
        // A failed snapshot write leaves the old snapshot in place while the
        // gateway keeps serving the new config (WARN only).
        if let Some(last_good) = &self.last_good_path {
            match storage::write_atomic(last_good, &bytes) {
                Ok(()) => info!(
                    generation = applied.generation,
                    "last-known-good snapshot refreshed"
                ),
                Err(error) => warn!(
                    %error,
                    "failed to refresh last-known-good snapshot after reload"
                ),
            }
        }

        self.successes.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut fields) = self.last_needs_restart.lock() {
            *fields = needs_restart.clone();
        }
        if !needs_restart.is_empty() {
            // Cold fields live in the swapped Config but only take effect at
            // the next boot: the socket is bound once, the refresh interval is
            // baked into the spawned task, and plugin child processes are
            // lifecycle-bound.
            warn!(
                fields = ?needs_restart,
                generation = applied.generation,
                config = %self.live_path.display(),
                "configuration fields require a restart"
            );
        }
        info!(
            generation = applied.generation,
            config = %self.live_path.display(),
            diff = ?diff,
            "configuration reload applied"
        );
        ReloadOutcome {
            applied: true,
            no_change: false,
            generation: applied.generation,
            sha256: sha,
            duration_ms: started.elapsed().as_millis() as u64,
            diff,
            needs_restart,
            error: None,
        }
    }

    /// Bounded retries: a file mid-rename can transiently vanish; a genuinely
    /// missing file still fails after `READ_MAX_RETRIES` sleeps.
    async fn read_live_config(&self) -> Result<Vec<u8>, std::io::Error> {
        let mut result = std::fs::read(&self.live_path);
        for _ in 0..READ_MAX_RETRIES {
            if result.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(READ_RETRY_DELAY_MS)).await;
            result = std::fs::read(&self.live_path);
        }
        result
    }

    /// Rejection path: the swap keeps the old config Arc, stamp, and
    /// generation, but carries the flattened error so `/health` and the
    /// status endpoint surface the rejection without changing what serves.
    fn record_failure(
        &self,
        started: Instant,
        old: &AppliedConfig,
        error: anyhow::Error,
    ) -> ReloadOutcome {
        let flattened = format!("{error:#}").replace('\n', " ");
        apply(
            &self.swap,
            AppliedConfig {
                config: old.config.clone(),
                error: Some(flattened.clone()),
                stamp: old.stamp.clone(),
                generation: old.generation,
            },
        );
        self.failures.fetch_add(1, Ordering::AcqRel);
        error!(
            error = %flattened,
            config = %self.live_path.display(),
            generation = old.generation,
            "configuration reload rejected; keeping previous configuration"
        );
        ReloadOutcome {
            applied: false,
            no_change: false,
            generation: old.generation,
            sha256: old.stamp.sha256.clone(),
            duration_ms: started.elapsed().as_millis() as u64,
            diff: ReloadDiff::default(),
            needs_restart: Vec::new(),
            error: Some(flattened),
        }
    }
}

/// Cheap name-based section diff: added/removed/changed by id; `changed`
/// compares full configs of sections present on both sides.
fn section_diff<T: PartialEq>(old: &[T], new: &[T], id: fn(&T) -> &str) -> (usize, usize, usize) {
    let old_ids: BTreeMap<&str, &T> = old.iter().map(|item| (id(item), item)).collect();
    let new_ids: BTreeMap<&str, &T> = new.iter().map(|item| (id(item), item)).collect();
    let added = new_ids
        .keys()
        .filter(|key| !old_ids.contains_key(*key))
        .count();
    let removed = old_ids
        .keys()
        .filter(|key| !new_ids.contains_key(*key))
        .count();
    let changed = new_ids
        .iter()
        .filter(|(key, item)| match old_ids.get(*key) {
            Some(old_item) => old_item != *item,
            None => false,
        })
        .count();
    (added, removed, changed)
}

/// Fields that cannot take effect live: the socket is bound once, the refresh
/// interval is baked into the spawned task, plugins own child processes, and
/// the key/id choices are identity-bound at boot. Changed cold fields are
/// reported under `needs_restart`; everything else in the swapped Config is
/// hot and applies wholesale.
fn cold_field_diff(old: &Config, new: &Config) -> Vec<String> {
    let mut fields = Vec::new();
    if old.server.listen != new.server.listen {
        fields.push("server.listen".to_owned());
    }
    if old.server.api_key_env != new.server.api_key_env {
        fields.push("server.api_key_env".to_owned());
    }
    if old.server.model_id_format != new.server.model_id_format {
        fields.push("server.model_id_format".to_owned());
    }
    if old.server.model_order != new.server.model_order {
        fields.push("server.model_order".to_owned());
    }
    if old.server.catalog_refresh_seconds != new.server.catalog_refresh_seconds {
        fields.push("server.catalog_refresh_seconds".to_owned());
    }
    if old.plugins != new.plugins {
        fields.push("plugins".to_owned());
    }
    fields
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_applied(generation: u64, error: Option<String>) -> AppliedConfig {
        AppliedConfig {
            config: Arc::new(toml::from_str("").unwrap()),
            error,
            stamp: stamp_from_bytes(
                PathBuf::from("/nonexistent/infernaut.toml"),
                b"abc",
                ApplySource::Boot,
            ),
            generation,
        }
    }

    #[test]
    fn applied_handles_pin_their_generation_across_swaps() {
        let swap = ArcSwap::from_pointee(test_applied(1, None));
        let pinned = swap.load();
        let next = apply(&swap, test_applied(2, Some("rejected".to_owned())));

        assert_eq!(pinned.generation, 1);
        assert_eq!(pinned.error, None);
        assert_eq!(swap.load().generation, 2);
        assert_eq!(swap.load().error.as_deref(), Some("rejected"));
        assert_eq!(next.generation, 2);
    }

    #[test]
    fn stamp_records_sha256_and_mtime_of_the_applied_bytes() {
        let dir = std::env::temp_dir().join(format!("infernaut-reload-{}", rand::random::<u128>()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("infernaut.toml");
        let bytes = b"abc";
        std::fs::write(&path, bytes).unwrap();

        let before = now_unix();
        let stamp = stamp_from_bytes(path.clone(), bytes, ApplySource::Reload);
        let after = now_unix();

        // Known SHA-256 of b"abc", independent of the helper under test.
        assert_eq!(
            stamp.sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(stamp.mtime_unix > 0);
        assert!((before..=after).contains(&stamp.applied_at_unix));
        assert_eq!(stamp.source, ApplySource::Reload);
        assert_eq!(stamp.path, path);

        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    use crate::auth::AuthManager;
    use std::fs;
    use std::path::Path;

    const BASE: &str = r#"
[[providers]]
id = "lmstudio"
base_url = "http://127.0.0.1:1/v1"
"#;

    const ADDED_ROUTE: &str = r#"
[[routes]]
id = "hot"
candidates = ["lmstudio/alpha"]
"#;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "infernaut-reload-{tag}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn boot_applied(live: &Path, bytes: &str, error: Option<String>) -> AppliedConfig {
        AppliedConfig {
            config: Arc::new(
                Config::parse_bytes(bytes.as_bytes(), live).expect("test config parses"),
            ),
            error,
            stamp: stamp_from_bytes(live.to_path_buf(), bytes.as_bytes(), ApplySource::Boot),
            generation: 1,
        }
    }

    fn supervisor(
        dir: &Path,
        swap: ConfigSwap,
        last_good: Option<PathBuf>,
        discover: Option<Arc<dyn Fn(Arc<Config>) -> Catalog + Send + Sync>>,
    ) -> ReloadSupervisor {
        ReloadSupervisor {
            live_path: dir.join("infernaut.toml"),
            last_good_path: last_good,
            swap,
            catalog: Arc::new(RwLock::new(Catalog::default())),
            client: reqwest::Client::new(),
            auth: AuthManager::at(dir.join("auth.json")),
            busy: AtomicBool::new(false),
            successes: AtomicU64::new(0),
            failures: AtomicU64::new(0),
            no_change: AtomicU64::new(0),
            last_needs_restart: std::sync::Mutex::new(Vec::new()),
            discover,
            test_reload_error: std::sync::Mutex::new(None),
        }
    }

    #[tokio::test]
    async fn valid_reload_swaps_and_bumps_generation() {
        let dir = temp_dir("valid");
        let live = dir.join("infernaut.toml");
        let last_good = dir.join("state").join("config-latest-good.toml");
        let bytes = format!(
            "{BASE}{ADDED_ROUTE}\n[[providers]]\nid = \"vllm\"\nbase_url = \"http://127.0.0.1:2/v1\"\n\n[[pools]]\nid = \"chat\"\nmembers = [\"lmstudio/alpha\"]\n"
        );
        fs::write(&live, &bytes).unwrap();
        let boot = format!("# boot marker\n{BASE}");
        let swap: ConfigSwap = Arc::new(ArcSwap::from_pointee(boot_applied(&live, &boot, None)));
        let sup = supervisor(&dir, swap.clone(), Some(last_good.clone()), None);

        let outcome = sup.try_reload().await.expect("reload runs");

        assert!(outcome.applied);
        assert!(!outcome.no_change);
        assert_eq!(outcome.generation, 2);
        assert_eq!(outcome.sha256, sha256_hex(bytes.as_bytes()));
        assert_eq!(outcome.diff.routes_added, 1);
        assert_eq!(outcome.diff.providers_added, 1);
        assert_eq!(outcome.diff.pools_added, 1);
        assert_eq!(outcome.diff.providers_removed, 0);
        assert_eq!(outcome.diff.providers_changed, 0);
        assert_eq!(outcome.diff.routes_removed, 0);
        assert_eq!(outcome.diff.routes_changed, 0);
        assert_eq!(outcome.diff.pools_removed, 0);
        assert_eq!(outcome.diff.pools_changed, 0);
        assert!(outcome.error.is_none());

        let applied = swap.load();
        assert_eq!(applied.generation, 2);
        assert_eq!(applied.config.routes.len(), 1);
        assert_eq!(applied.config.routes[0].id, "hot");
        assert!(applied.error.is_none());
        assert_eq!(sup.reload_counters().successes, 1);

        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn unchanged_file_is_no_change_debounce_and_clears_stale_error() {
        let dir = temp_dir("nochange");
        let live = dir.join("infernaut.toml");
        fs::write(&live, BASE).unwrap();
        // Boot fell back to a snapshot whose bytes equal the (later restored)
        // live file: the debounce must notice and clear the stale error.
        let swap: ConfigSwap = Arc::new(ArcSwap::from_pointee(boot_applied(
            &live,
            BASE,
            Some("boot fallback error".to_owned()),
        )));
        let sup = supervisor(&dir, swap.clone(), None, None);

        let outcome = sup.try_reload().await.expect("reload runs");

        assert!(outcome.no_change);
        assert!(!outcome.applied);
        assert_eq!(outcome.generation, 1);
        assert!(outcome.error.is_none());
        assert!(swap.load().error.is_none(), "stale boot error cleared");
        let counters = sup.reload_counters();
        assert_eq!(
            (counters.successes, counters.failures, counters.no_change),
            (0, 0, 1)
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn invalid_toml_keeps_old_config_and_sets_single_line_error() {
        let dir = temp_dir("invalid");
        let live = dir.join("infernaut.toml");
        fs::write(&live, "this is not = = toml").unwrap();
        let last_good = dir.join("state").join("config-latest-good.toml");
        let swap: ConfigSwap = Arc::new(ArcSwap::from_pointee(boot_applied(&live, BASE, None)));
        let old = swap.load();
        let sup = supervisor(&dir, swap.clone(), Some(last_good.clone()), None);

        let outcome = sup.try_reload().await.expect("reload runs");

        assert!(!outcome.applied);
        let error = outcome.error.expect("failure records the error");
        assert!(
            !error.contains('\n'),
            "error must stay single-line: {error}"
        );
        assert!(
            error.contains("infernaut.toml"),
            "error names the path: {error}"
        );
        let after = swap.load();
        assert_eq!(after.generation, old.generation, "generation unchanged");
        assert!(
            Arc::ptr_eq(&after.config, &old.config),
            "old config still serving"
        );
        assert_eq!(after.error.as_deref(), Some(error.as_str()));
        assert_eq!(sup.reload_counters().failures, 1);
        assert!(
            !last_good.exists(),
            "rejected reload does not touch the snapshot"
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn unknown_field_is_rejected() {
        let dir = temp_dir("unknown");
        let live = dir.join("infernaut.toml");
        fs::write(
            &live,
            format!(
                "{BASE}[[clients]]\nid = \"cli\"\napi_key_env = \"INFERNAUT_RELOAD_TEST_UNUSED\"\nbogus = 1\n"
            ),
        )
        .unwrap();
        let swap: ConfigSwap = Arc::new(ArcSwap::from_pointee(boot_applied(&live, BASE, None)));
        let sup = supervisor(&dir, swap.clone(), None, None);
        let outcome = sup.try_reload().await.expect("reload runs");

        assert!(!outcome.applied);
        let error = outcome.error.expect("failure records the error");
        assert!(error.contains("bogus"), "unknown field named: {error}");
        assert_eq!(sup.reload_counters().failures, 1);

        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn pool_member_with_unknown_provider_is_rejected() {
        let dir = temp_dir("poolmember");
        let live = dir.join("infernaut.toml");
        fs::write(
            &live,
            format!("{BASE}[[pools]]\nid = \"chat\"\nmembers = [\"ghost/alpha\"]\n"),
        )
        .unwrap();
        let swap: ConfigSwap = Arc::new(ArcSwap::from_pointee(boot_applied(&live, BASE, None)));
        let sup = supervisor(&dir, swap.clone(), None, None);
        let outcome = sup.try_reload().await.expect("reload runs");

        assert!(!outcome.applied);
        let error = outcome.error.expect("failure records the error");
        assert!(
            error.contains("ghost/alpha"),
            "offending member named: {error}"
        );
        assert_eq!(sup.reload_counters().failures, 1);

        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn missing_env_key_is_rejected() {
        let dir = temp_dir("missingenv");
        let live = dir.join("infernaut.toml");
        let env_name = format!("INFERNAUT_RELOAD_TEST_MISSING_{}", rand::random::<u64>());
        fs::write(
            &live,
            format!("{BASE}[[clients]]\nid = \"cli\"\napi_key_env = \"{env_name}\"\n"),
        )
        .unwrap();
        let swap: ConfigSwap = Arc::new(ArcSwap::from_pointee(boot_applied(&live, BASE, None)));
        let sup = supervisor(&dir, swap.clone(), None, None);
        let outcome = sup.try_reload().await.expect("reload runs");

        assert!(!outcome.applied);
        let error = outcome.error.expect("failure records the error");
        assert!(error.contains("cli"), "names the client: {error}");
        assert!(error.contains(&env_name), "names the env var: {error}");
        assert_eq!(sup.reload_counters().failures, 1);

        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn duplicate_resolved_key_is_rejected() {
        let dir = temp_dir("dupkey");
        let live = dir.join("infernaut.toml");
        let env_name = format!("INFERNAUT_RELOAD_TEST_DUP_{}", rand::random::<u64>());
        // SAFETY: unique variable name per run; only this test reads it, so
        // no other test can observe the mutation.
        unsafe { std::env::set_var(&env_name, "shared-secret") };
        fs::write(
            &live,
            format!(
                "{BASE}[server]\napi_key_env = \"{env_name}\"\n[[clients]]\nid = \"cli\"\napi_key_env = \"{env_name}\"\n"
            ),
        )
        .unwrap();
        let swap: ConfigSwap = Arc::new(ArcSwap::from_pointee(boot_applied(&live, BASE, None)));
        let sup = supervisor(&dir, swap.clone(), None, None);
        let outcome = sup.try_reload().await.expect("reload runs");

        assert!(!outcome.applied);
        let error = outcome.error.expect("failure records the error");
        assert!(error.contains("cli"), "names the client: {error}");
        assert!(
            error.contains("already used"),
            "reports the collision: {error}"
        );
        assert_eq!(sup.reload_counters().failures, 1);

        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn busy_guard_rejects_concurrent_triggers_without_queueing() {
        let dir = temp_dir("busy");
        let live = dir.join("infernaut.toml");
        fs::write(&live, BASE).unwrap();
        let boot = format!("# boot marker\n{BASE}");
        let swap: ConfigSwap = Arc::new(ArcSwap::from_pointee(boot_applied(&live, &boot, None)));
        let sup = supervisor(&dir, swap.clone(), None, None);

        // Hold the gate as an in-flight reload would.
        sup.busy.store(true, Ordering::SeqCst);
        assert!(matches!(sup.try_reload().await, Err(ReloadBusy)));
        sup.busy.store(false, Ordering::SeqCst);

        sup.try_reload()
            .await
            .expect("reload runs once the gate frees");
        assert!(
            !sup.busy.load(Ordering::SeqCst),
            "gate released after the pass"
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn toctou_single_read_applies_the_bytes_it_read() {
        let dir = temp_dir("toctou");
        let live = dir.join("infernaut.toml");
        let last_good = dir.join("state").join("config-latest-good.toml");
        fs::write(&live, BASE).unwrap();
        let boot = format!("# boot marker\n{BASE}");
        let swap: ConfigSwap = Arc::new(ArcSwap::from_pointee(boot_applied(&live, &boot, None)));
        // Replace the live file mid-reload (during catalog discovery): the
        // applied config, stamp, and snapshot must all still hold the bytes
        // read at trigger time, never the replacement.
        let late = format!("{BASE}{ADDED_ROUTE}");
        let late_live = live.clone();
        let hook = Arc::new(move |_: Arc<Config>| -> Catalog {
            fs::write(&late_live, late.as_bytes()).unwrap();
            Catalog::default()
        });
        let sup = supervisor(&dir, swap.clone(), Some(last_good.clone()), Some(hook));

        let outcome = sup.try_reload().await.expect("reload runs");

        assert!(outcome.applied);
        assert_eq!(outcome.sha256, sha256_hex(BASE.as_bytes()));
        let applied = swap.load();
        assert!(
            applied.config.routes.is_empty(),
            "mid-reload replacement was ignored"
        );
        assert_eq!(
            fs::read(&last_good).unwrap(),
            BASE.as_bytes(),
            "snapshot holds the bytes read at trigger time"
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn cold_field_change_reports_needs_restart_and_still_applies() {
        let dir = temp_dir("cold");
        let live = dir.join("infernaut.toml");
        fs::write(
            &live,
            format!("[server]\nlisten = \"127.0.0.1:45999\"\n{BASE}{ADDED_ROUTE}"),
        )
        .unwrap();
        let swap: ConfigSwap = Arc::new(ArcSwap::from_pointee(boot_applied(&live, BASE, None)));
        let sup = supervisor(&dir, swap.clone(), None, None);
        let outcome = sup.try_reload().await.expect("reload runs");

        assert!(outcome.applied);
        assert_eq!(outcome.needs_restart, ["server.listen"]);
        assert_eq!(outcome.generation, 2);
        assert_eq!(outcome.diff.routes_added, 1);
        // The hot part applied even though the cold field needs a restart.
        assert_eq!(swap.load().config.routes.len(), 1);
        assert_eq!(sup.last_needs_restart(), ["server.listen"]);

        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn snapshot_refreshed_on_success_with_exact_bytes() {
        let dir = temp_dir("snapshot");
        let live = dir.join("infernaut.toml");
        let last_good = dir.join("state").join("config-latest-good.toml");
        // Quirky formatting must survive verbatim: the snapshot holds the
        // validated bytes, not a re-rendered config.
        let bytes = format!("\n\n{BASE}\n\n# trailing comment\n\n");
        fs::write(&live, &bytes).unwrap();
        let boot = format!("# boot\n{BASE}");
        let swap: ConfigSwap = Arc::new(ArcSwap::from_pointee(boot_applied(&live, &boot, None)));
        let sup = supervisor(&dir, swap.clone(), Some(last_good.clone()), None);

        sup.try_reload().await.expect("reload runs");

        assert_eq!(fs::read(&last_good).unwrap(), bytes.as_bytes());

        fs::remove_dir_all(dir).unwrap();
    }
}
