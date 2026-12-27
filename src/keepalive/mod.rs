//! Per-device CPU keepalive. Commands are durable revisions, not a daemon separate
//! from the agent. One controller owns all duty-cycle threads and joins on drop.
mod load;
pub(crate) use load::observe;
mod platform;
use crate::config::Config;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Smart,
    Fixed,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Settings {
    enabled: bool,
    mode: Mode,
    target_centi: u32,
    duration_secs: u32,
    resume: bool,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: Mode::Smart,
            target_centi: 30,
            duration_secs: 0,
            resume: false,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Desired {
    revision: String,
    config: Settings,
    issued_at: u64,
}
impl Desired {
    fn expires_at(&self) -> Option<u64> {
        (self.config.duration_secs != 0).then(|| {
            self.issued_at
                .saturating_add(self.config.duration_secs as u64)
        })
    }
    fn valid(&self, cap: u32, now: u64) -> bool {
        crate::runtime_config::valid_revision(&self.revision)
            && self.issued_at > 0
            && self.issued_at <= now.saturating_add(300)
            && matches!(self.config.duration_secs, 0 | 1800 | 3600 | 21600)
            && self.config.target_centi > 0
            && (!self.config.enabled || self.config.target_centi <= cap)
    }
}
#[derive(Serialize, Deserialize)]
struct Record {
    device: String,
    desired: Desired,
}

pub(crate) fn path(config: &Path) -> PathBuf {
    let mut p = config.as_os_str().to_owned();
    p.push(".keepalive.json");
    PathBuf::from(p)
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(crate) struct Controller {
    file: PathBuf,
    device: String,
    desired: Option<Desired>,
    resume_pending: bool,
    active: Option<load::Load>,
    error: Option<&'static str>,
}
impl Controller {
    pub(crate) fn new(cfg: &Config) -> Self {
        let file = path(&cfg.config_path);
        // Bind saved consent to one installation, without storing credentials.
        let device = hex::encode(
            Sha256::new()
                .chain_update(cfg.endpoint.as_bytes())
                .chain_update([0])
                .chain_update(cfg.token.as_bytes())
                .finalize(),
        );
        let mut this = Self {
            file,
            device,
            desired: None,
            resume_pending: false,
            active: None,
            error: None,
        };
        if let Some(r) = std::fs::read(&this.file)
            .ok()
            .and_then(|b| serde_json::from_slice::<Record>(&b).ok())
            .filter(|r| {
                r.device == this.device
                    && crate::runtime_config::valid_revision(&r.desired.revision)
            })
        {
            let mut d = r.desired;
            // A stopped revision is acknowledged but cannot start again on reconnect.
            this.resume_pending = cfg.allow_commands
                && d.config.enabled
                && d.config.resume
                && d.expires_at().is_none_or(|e| e > now());
            if d.config.enabled && !this.resume_pending {
                d.config.enabled = false;
                this.desired = Some(d);
                this.persist();
            } else {
                this.desired = Some(d);
            }
        }
        this
    }
    fn persist(&mut self) -> bool {
        let Some(d) = self.desired.as_ref() else {
            return true;
        };
        let saved = Record {
            device: self.device.clone(),
            desired: d.clone(),
        };
        if serde_json::to_vec(&saved)
            .ok()
            .is_some_and(|bytes| crate::storage::write_private(&self.file, &bytes).is_ok())
        {
            return true;
        }
        self.error = Some("keepalive_storage_error");
        false
    }
    fn stop(&mut self) {
        self.active = None;
        self.resume_pending = false;
        if let Some(d) = self.desired.as_mut() {
            if d.config.enabled {
                d.config.enabled = false;
                self.persist();
            }
        }
    }
    pub(crate) fn report(&self) -> serde_json::Value {
        let cap = platform::capacity();
        let mut config = self.desired.as_ref().map(|d| d.config).unwrap_or_default();
        config.target_centi = config.target_centi.clamp(1, cap);
        let reading = self.active.as_ref().map(|w| w.reading());
        let running = reading.as_ref().is_some_and(|v| v.running);
        let error = self
            .error
            .or_else(|| reading.as_ref().and_then(|v| v.error));
        if !running {
            config.enabled = false;
        }
        serde_json::json!({"revision":self.desired.as_ref().map(|d|&d.revision),"config":config,
            "capacity_centi":cap,"running":running,"natural_centi":reading.as_ref().map_or_else(||load::sampled().min(cap),|v|v.natural.min(cap)),
            "extra_centi":reading.as_ref().map_or(0,|v|v.extra.min(cap)),
            "expires_at":self.desired.as_ref().and_then(|d|d.expires_at()).filter(|_|reading.is_some() && error.is_none()),"error":error})
    }
    // Only an explicit grant from the authenticated exchange may start work.
    // A transport failure is not a new grant, nor a request to change a live job.
    pub(crate) fn apply(&mut self, allowed: Option<bool>, incoming: Option<Desired>) -> bool {
        if allowed == Some(false) {
            let changed = self.resume_pending || self.active.is_some();
            self.stop();
            return changed;
        }
        if allowed != Some(true) {
            return false;
        }
        let incoming = incoming.filter(|d| {
            self.desired
                .as_ref()
                .is_none_or(|old| old.revision != d.revision)
        });
        if incoming.is_none() && !self.resume_pending {
            return false;
        }
        let restoring = incoming.is_none();
        let Some(mut d) = incoming.or_else(|| self.desired.clone()) else {
            return false;
        };
        self.resume_pending = false;
        self.active = None;
        self.error = None;
        let t = now();
        let cap = platform::capacity();
        if !crate::runtime_config::valid_revision(&d.revision) {
            self.error = Some("keepalive_invalid_revision");
            self.stop();
            return true;
        }
        if !d.valid(cap, t) {
            self.error = Some("keepalive_invalid_settings");
            d.config = Settings::default();
        }
        if d.config.enabled
            && ((!restoring && t.saturating_sub(d.issued_at) > 900)
                || d.expires_at().is_some_and(|e| e <= t))
        {
            self.error = Some("keepalive_expired");
            d.config.enabled = false;
        }
        d.config.target_centi = d.config.target_centi.clamp(1, cap);
        self.desired = Some(d.clone());
        if !self.persist() {
            self.stop();
            return true;
        }
        if d.config.enabled {
            match load::Load::start(d.config, d.expires_at()) {
                Ok(worker) => self.active = Some(worker),
                Err(_) => {
                    self.error = Some("keepalive_start_failed");
                    self.stop();
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    struct Fixture(Config);
    impl Fixture {
        fn new() -> Self {
            let mut cfg = crate::config::test_config();
            let mut bytes = [0_u8; 16];
            getrandom::getrandom(&mut bytes).unwrap();
            cfg.config_path =
                std::env::temp_dir().join(format!("agent-cpu-test-{}.json", hex::encode(bytes)));
            cfg.allow_commands = true;
            Self(cfg)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(path(&self.0.config_path));
        }
    }
    fn order(rev: u32, resume: bool) -> Desired {
        Desired {
            revision: format!("{rev:032x}"),
            issued_at: now(),
            config: Settings {
                enabled: true,
                target_centi: 1,
                resume,
                ..Settings::default()
            },
        }
    }
    #[test]
    fn disabled_by_default_and_missing_grant_cannot_enable() {
        let f = Fixture::new();
        let mut k = Controller::new(&f.0);
        let r = k.report();
        assert_eq!(r["running"], false);
        assert!(r["revision"].is_null());
        assert_eq!(r["config"]["enabled"], false);
        assert!(!k.apply(None, Some(order(1, true))));
        assert!(!k.apply(Some(false), Some(order(1, true))));
        assert!(!k.file.exists());
    }
    #[test]
    fn requires_new_revision_after_stop_or_non_resuming_restart() {
        let f = Fixture::new();
        let mut k = Controller::new(&f.0);
        assert!(k.apply(Some(true), Some(order(1, false))));
        assert_eq!(k.report()["running"], true);
        drop(k);
        let mut k = Controller::new(&f.0);
        assert!(!k.apply(Some(true), Some(order(1, false))));
        assert_eq!(k.report()["running"], false);
        assert!(k.apply(Some(true), Some(order(2, true))));
        drop(k);
        let mut k = Controller::new(&f.0);
        assert!(!k.apply(None, None));
        assert_eq!(k.report()["running"], false);
        assert!(k.apply(Some(true), None));
        assert_eq!(k.report()["running"], true);
        assert!(k.apply(Some(false), None));
        assert_eq!(k.report()["running"], false);
        drop(k);
        let mut k = Controller::new(&f.0);
        assert!(!k.apply(Some(true), Some(order(2, true))));
        assert_eq!(k.report()["running"], false);
    }
    #[test]
    fn invalid_quota_stale_start_or_unwritable_file_stay_off() {
        let f = Fixture::new();
        let mut k = Controller::new(&f.0);
        let mut d = order(1, false);
        d.config.target_centi = platform::capacity() + 1;
        k.apply(Some(true), Some(d));
        assert_eq!(k.report()["error"], "keepalive_invalid_settings");
        let mut d = order(2, false);
        d.issued_at -= 901;
        k.apply(Some(true), Some(d));
        assert_eq!(k.report()["error"], "keepalive_expired");
        assert_eq!(k.report()["running"], false);
        k.file = k.file.join("blocked");
        k.apply(Some(true), Some(order(3, true)));
        assert_eq!(k.report()["error"], "keepalive_storage_error");
        assert_eq!(k.report()["running"], false);
    }
    #[test]
    fn identity_binding_and_local_opt_out() {
        let mut f = Fixture::new();
        let mut k = Controller::new(&f.0);
        k.apply(Some(true), Some(order(1, true)));
        drop(k);
        let mut different = f.0.clone();
        different.endpoint = "http://localhost:1234".into();
        let mut k = Controller::new(&different);
        assert!(!k.apply(Some(true), None));
        assert!(k.report()["revision"].is_null());
        f.0.allow_commands = false;
        let mut k = Controller::new(&f.0);
        assert!(!k.apply(Some(true), None));
        assert_eq!(k.report()["running"], false);
    }
    #[tokio::test]
    async fn config_exchange_applies_then_acknowledges_without_restarting_sampler() {
        use crate::direct::tests::{read_request, respond};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut f = Fixture::new();
        f.0.endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for turn in 0..4 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (_, body) = read_request(&mut socket).await;
                let r = &body["keepalive"];
                assert_eq!(r["running"], turn == 1 || turn == 2);
                if turn > 0 {
                    assert_eq!(
                        r["revision"],
                        format!("{:032x}", if turn == 3 { 2 } else { 1 })
                    );
                }
                let request = match turn {
                    0 => Some(order(1, false)),
                    2 => {
                        let mut d = order(2, false);
                        d.config.enabled = false;
                        Some(d)
                    }
                    _ => None,
                };
                respond(
                    &mut socket,
                    200,
                    json!({"runtime_config":null,"keepalive_allowed":true,"keepalive":request}),
                )
                .await;
            }
        });
        let mut state = crate::runtime_config::SyncState::new(&f.0);
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let (tx, _rx) = tokio::sync::mpsc::channel(2);
        for _ in 0..2 {
            assert!(!state.synchronize(&client, &mut f.0, &tx).await.unwrap());
        }
        server.await.unwrap();
    }
}
