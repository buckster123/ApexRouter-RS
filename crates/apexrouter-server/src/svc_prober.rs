//! OWNER: studio phase 6 (server/src/svc_prober.rs).
//!
//! Probes **ServiceRecords** (Comfy lanes + co-resident facts). Never touches the routing
//! table — ComfyUI is not a Backend (STUDIO.md S2). Liveness is computed on read from
//! HTTP through the local tunnel port; nothing is written into the ServiceRecord.
//!
//! Probe shapes (from [`ServiceHealthProbe`]):
//! * `ComfySystemStats` → `GET http://127.0.0.1:{local}/system_stats`
//! * `OpenAiModels`     → `GET http://127.0.0.1:{local}/v1/models`
//! * `HttpGet`          → `GET` the declared path
//!
//! When Comfy reports VRAM above the static reservation, emit a `Serious` alert (S7). The
//! barrier / studio verb (phase 7) consumes the same status cache.

use crate::state::AppState;
use apexrouter_protocol::{
    AlertLevel, Event, ServiceHealthProbe, ServiceId, ServiceLiveness, ServiceRecord, ServiceStatus,
};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::Duration;

/// Floor on the probe interval (same spirit as the OpenAI prober).
const MIN_INTERVAL: Duration = Duration::from_millis(500);
/// Cap on one probe RTT.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// How long a connect-refused `Starting` may make no progress before it is `Down`.
/// Matches the studio readiness barrier (F011), not `health_deadline_ms` — that is
/// no-progress on a *loading* gate and is too short for Comfy torch import (F026).
const STARTING_NO_PROGRESS_SECS: i64 = 180;

/// In-process cache of last probe results. Facts stay on disk; this is computed state.
#[derive(Default)]
pub struct ServiceStatusCache {
    inner: RwLock<HashMap<ServiceId, ServiceStatus>>,
    /// First `Starting` unix timestamp per service. Cleared on Ready/Down/Exceeds.
    starting_since: RwLock<HashMap<ServiceId, i64>>,
    /// Park-hint alert ids already emitted this process (F032).
    idle_hinted: RwLock<HashSet<ServiceId>>,
}

impl ServiceStatusCache {
    /// Snapshot every known status (`GET /v1/services` and `GET /v1/studio`).
    pub fn all(&self) -> Vec<ServiceStatus> {
        self.inner
            .read()
            .map(|g| g.values().cloned().collect())
            .unwrap_or_default()
    }

    /// One service, if we have probed it.
    pub fn get(&self, id: &ServiceId) -> Option<ServiceStatus> {
        self.inner.read().ok().and_then(|g| g.get(id).cloned())
    }

    fn put(&self, status: ServiceStatus) {
        if let Ok(mut g) = self.inner.write() {
            g.insert(status.record.id.clone(), status);
        }
    }

    fn mark_starting(&self, id: &ServiceId, now: i64) -> i64 {
        if let Ok(mut g) = self.starting_since.write() {
            *g.entry(id.clone()).or_insert(now)
        } else {
            now
        }
    }

    fn clear_starting(&self, id: &ServiceId) {
        if let Ok(mut g) = self.starting_since.write() {
            g.remove(id);
        }
    }

    fn mark_idle_hint(&self, id: &ServiceId) -> bool {
        self.idle_hinted
            .write()
            .map(|mut g| g.insert(id.clone()))
            .unwrap_or(true)
    }
}

/// Run for the daemon's lifetime. No-op when `services.json` is empty.
pub async fn service_prober(state: Arc<AppState>) {
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(1))
        .timeout(PROBE_TIMEOUT)
        .pool_max_idle_per_host(2)
        .build()
        .unwrap_or_default();

    loop {
        let interval =
            Duration::from_millis(state.cfg.load().supervisor.health_interval_ms).max(MIN_INTERVAL);
        if let Err(e) = probe_round(&state, &http).await {
            tracing::debug!(error = %e, "svc_prober round failed");
        }
        tokio::time::sleep(interval).await;
    }
}

/// One pass over every ServiceRecord. Crate-visible for tests.
pub(crate) async fn probe_round(
    state: &Arc<AppState>,
    http: &reqwest::Client,
) -> anyhow::Result<()> {
    let records = state.store.load_services().unwrap_or_default();
    if records.is_empty() {
        return Ok(());
    }
    let now = chrono::Utc::now().timestamp();
    for rec in records {
        let mut status = probe_one(http, &rec, now).await;
        status = apply_starting_budget(&state.service_status, &rec, status, now);
        maybe_idle_park_hint(state, http, &rec, &status).await;
        if let ServiceLiveness::ExceedsReservation {
            observed_mb,
            reserved_mb,
        } = &status.liveness
        {
            state.alert(
                AlertLevel::Serious,
                &format!("studio.vram.{}", rec.id),
                format!(
                    "service `{}` observed {observed_mb} MiB VRAM > reserved {reserved_mb} MiB \
                     — the co-resident llm may OOM; re-measure the recipe (S7)",
                    rec.name
                ),
            );
        }
        // Broadcast only on change so a 1 Hz prober does not drown the bus.
        let prev = state.service_status.get(&rec.id);
        let changed = prev.as_ref().map(|p| p.liveness != status.liveness) != Some(false);
        state.service_status.put(status.clone());
        if changed {
            let _ = state.tx.send(Event::ServiceChanged {
                service: Box::new(rec),
            });
        }
    }
    Ok(())
}

async fn probe_one(http: &reqwest::Client, rec: &ServiceRecord, now: i64) -> ServiceStatus {
    let url = match &rec.health {
        ServiceHealthProbe::ComfySystemStats => {
            format!("http://127.0.0.1:{}/system_stats", rec.local_port)
        }
        ServiceHealthProbe::OpenAiModels => {
            format!("http://127.0.0.1:{}/v1/models", rec.local_port)
        }
        ServiceHealthProbe::HttpGet { path, .. } => {
            let path = if path.starts_with('/') {
                path.clone()
            } else {
                format!("/{path}")
            };
            format!("http://127.0.0.1:{}{path}", rec.local_port)
        }
    };

    let response = http.get(&url).send().await;
    let (liveness, observed) = match response {
        Ok(resp) if resp.status().is_success() => {
            let body = resp.text().await.unwrap_or_default();
            let vram = match rec.health {
                ServiceHealthProbe::ComfySystemStats => parse_comfy_vram_mb(&body, &rec.devices),
                _ => None,
            };
            let live = match (&rec.health, vram) {
                (ServiceHealthProbe::ComfySystemStats, Some(obs))
                    if rec.reserved_mb > 0 && obs > rec.reserved_mb =>
                {
                    ServiceLiveness::ExceedsReservation {
                        observed_mb: obs,
                        reserved_mb: rec.reserved_mb,
                    }
                }
                _ => ServiceLiveness::Ready,
            };
            // Optional body_contains check for HttpGet.
            if let ServiceHealthProbe::HttpGet {
                body_contains: Some(needle),
                ..
            } = &rec.health
            {
                if !body.contains(needle.as_str()) {
                    (
                        ServiceLiveness::Down {
                            detail: format!("body missing expected substring {needle:?}"),
                        },
                        vram,
                    )
                } else {
                    (live, vram)
                }
            } else {
                (live, vram)
            }
        }
        Ok(resp) => (
            ServiceLiveness::Starting {
                detail: Some(format!("http {}", resp.status().as_u16())),
            },
            None,
        ),
        Err(e) => {
            let detail = e.to_string();
            // Connection refused during Comfy torch import is progress, not death (S8).
            if detail.contains("Connection refused") || detail.contains("error trying to connect") {
                (
                    ServiceLiveness::Starting {
                        detail: Some(detail),
                    },
                    None,
                )
            } else {
                (ServiceLiveness::Down { detail }, None)
            }
        }
    };

    ServiceStatus {
        record: rec.clone(),
        liveness,
        observed_vram_mb: observed,
        last_probe_unix: now,
    }
}

/// Apply the no-progress budget to a `Starting` result (F026).
fn apply_starting_budget(
    cache: &ServiceStatusCache,
    rec: &ServiceRecord,
    mut status: ServiceStatus,
    now: i64,
) -> ServiceStatus {
    match &status.liveness {
        ServiceLiveness::Starting { detail } => {
            let since = cache.mark_starting(&rec.id, now);
            if now.saturating_sub(since) >= STARTING_NO_PROGRESS_SECS {
                let detail = format!(
                    "no progress for {STARTING_NO_PROGRESS_SECS}s: {}",
                    detail.as_deref().unwrap_or("still starting")
                );
                cache.clear_starting(&rec.id);
                status.liveness = ServiceLiveness::Down { detail };
            }
        }
        _ => cache.clear_starting(&rec.id),
    }
    status
}

/// Sample Comfy `/queue` after a Ready probe. Emit a one-shot park hint; never auto-park (F032).
async fn maybe_idle_park_hint(
    state: &Arc<AppState>,
    http: &reqwest::Client,
    rec: &ServiceRecord,
    status: &ServiceStatus,
) {
    if !matches!(rec.health, ServiceHealthProbe::ComfySystemStats) {
        return;
    }
    if !matches!(status.liveness, ServiceLiveness::Ready) {
        return;
    }
    let url = format!("http://127.0.0.1:{}/queue", rec.local_port);
    let Ok(resp) = http.get(&url).send().await else {
        return;
    };
    if !resp.status().is_success() {
        return;
    }
    let Ok(body) = resp.text().await else {
        return;
    };
    if !comfy_queue_is_idle(&body) {
        return;
    }
    if !state.service_status.mark_idle_hint(&rec.id) {
        return;
    }
    state.alert(
        AlertLevel::Info,
        &format!("studio.idle.{}", rec.id),
        format!(
            "service `{}` queue is empty — consider `apexrouter studio down` if the box is idle \
             (hint only; nothing is auto-parked)",
            rec.name
        ),
    );
}

/// JSON presence check: both `queue_running` and `queue_pending` empty. Not a graph parse.
fn comfy_queue_is_idle(body: &str) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    let running_empty = v
        .get("queue_running")
        .and_then(|x| x.as_array())
        .is_some_and(Vec::is_empty);
    let pending_empty = v
        .get("queue_pending")
        .and_then(|x| x.as_array())
        .is_some_and(Vec::is_empty);
    running_empty && pending_empty
}

/// Best-effort parse of ComfyUI `/system_stats` for **one** device VRAM figure, MiB.
///
/// Comfy returns JSON with `devices[].vram_total` / `vram_free` in **bytes**. We attribute
/// by `devices[0]` (CUDA index / `cuda:N` name), never a sum across cards (F025). An
/// inverted `free > total` (ROCm) saturates to used = 0.
fn parse_comfy_vram_mb(body: &str, devices: &[String]) -> Option<u32> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let arr = v.get("devices")?.as_array()?;
    let chosen = pick_comfy_device(arr, devices)?;
    let total = chosen.get("vram_total").and_then(|x| x.as_u64())?;
    if total == 0 {
        return None;
    }
    let free = chosen
        .get("vram_free")
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    let used = total.saturating_sub(free);
    Some((used / (1024 * 1024)) as u32)
}

fn pick_comfy_device<'a>(
    arr: &'a [serde_json::Value],
    devices: &[String],
) -> Option<&'a serde_json::Value> {
    if let Some(want) = devices.first() {
        for (i, d) in arr.iter().enumerate() {
            let name = d.get("name").and_then(|n| n.as_str()).unwrap_or("");
            if name == want.as_str()
                || name == format!("cuda:{want}")
                || name.ends_with(&format!(":{want}"))
                || want.parse::<usize>().ok() == Some(i)
            {
                return Some(d);
            }
        }
    }
    arr.first()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_comfy_system_stats_vram() {
        let body = r#"{
            "system": {"os": "linux"},
            "devices": [
                {"name": "cuda:0", "type": "cuda", "vram_total": 51539607552, "vram_free": 28991029248}
            ]
        }"#;
        // used = 51539607552 - 28991029248 = 22548578304 ≈ 21504 MiB
        let mb = parse_comfy_vram_mb(body, &["0".into()]).expect("vram");
        assert!((21_000..22_000).contains(&mb), "got {mb}");
    }

    #[test]
    fn parse_attributes_vram_to_the_named_device_not_the_sum() {
        let body = r#"{
            "devices": [
                {"name": "cuda:0", "vram_total": 10737418240, "vram_free": 5368709120},
                {"name": "cuda:1", "vram_total": 51539607552, "vram_free": 0}
            ]
        }"#;
        // cuda:0 used = 5 GiB ≈ 5120 MiB — must not include cuda:1's 48 GiB.
        let mb = parse_comfy_vram_mb(body, &["0".into()]).expect("vram");
        assert!((5_000..5_300).contains(&mb), "got {mb}");
        let other = parse_comfy_vram_mb(body, &["1".into()]).expect("vram");
        assert!(other > 40_000, "cuda:1 should be the fat card, got {other}");
    }

    #[test]
    fn parse_saturates_inverted_free_gt_total() {
        let body = r#"{
            "devices": [
                {"name": "cuda:0", "vram_total": 1000, "vram_free": 2000}
            ]
        }"#;
        assert_eq!(parse_comfy_vram_mb(body, &["0".into()]), Some(0));
    }

    #[test]
    fn parse_rejects_garbage() {
        assert!(parse_comfy_vram_mb("not json", &[]).is_none());
        assert!(parse_comfy_vram_mb("{}", &[]).is_none());
    }

    #[test]
    fn starting_becomes_down_after_the_no_progress_budget() {
        use apexrouter_protocol::{DesiredState, InstanceId, ServiceRuntime};
        let rec = ServiceRecord {
            id: ServiceId::parse("studio-video").expect("id"),
            instance_id: InstanceId(1),
            name: "video".into(),
            runtime: ServiceRuntime::ComfyUi,
            remote_port: 8188,
            local_port: 8811,
            health: ServiceHealthProbe::ComfySystemStats,
            devices: vec!["0".into()],
            reserved_mb: 0,
            desired: DesiredState::Running,
            started_at_unix: 0,
        };
        let cache = ServiceStatusCache::default();
        let starting = ServiceStatus {
            record: rec.clone(),
            liveness: ServiceLiveness::Starting {
                detail: Some("error trying to connect".into()),
            },
            observed_vram_mb: None,
            last_probe_unix: 0,
        };
        let t0 = 1_000;
        let still = apply_starting_budget(&cache, &rec, starting.clone(), t0);
        assert!(matches!(still.liveness, ServiceLiveness::Starting { .. }));
        let later = apply_starting_budget(&cache, &rec, starting, t0 + STARTING_NO_PROGRESS_SECS);
        match later.liveness {
            ServiceLiveness::Down { detail } => {
                assert!(detail.contains("no progress"), "{detail}");
            }
            other => panic!("expected Down, got {other:?}"),
        }
    }

    #[test]
    fn comfy_queue_idle_is_json_presence_not_a_graph_parse() {
        assert!(comfy_queue_is_idle(
            r#"{"queue_running": [], "queue_pending": []}"#
        ));
        assert!(!comfy_queue_is_idle(
            r#"{"queue_running": [[1, {}]], "queue_pending": []}"#
        ));
        assert!(!comfy_queue_is_idle("not json"));
    }
}
