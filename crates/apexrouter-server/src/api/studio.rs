//! OWNER: studio phase 7 (server/src/api/studio.rs).
//!
//! The one studio verb surface (STUDIO.md S1 / S9):
//!
//! * `GET  /v1/studio`       — status (facts + computed liveness)
//! * `GET  /v1/services`     — every ServiceRecord plus last probe (audit F033)
//! * `POST /v1/studio/up`    — wake → converge → rent (one resolution order)
//! * `POST /v1/studio/down`  — park only (never destroy)
//!
//! Money: rent and wake require `confirm` + `max_usd_per_hour` through
//! [`SpendApproval`]. Down is unconfirmed (reduces spend). Nothing auto-destroys.
//!
//! Comfy lanes are ServiceRecords, never Backends (S2). Only OpenAI-routed services
//! enter the routing table.

use super::{
    apply_routes, bind_alias, now_unix, register_started, render_issues, ApiError, ApiResult,
};
use crate::api::vast::{self, ensure_tunnel};
use crate::jobs::JobHandle;
use crate::state::AppState;
use apexrouter_core::catalog;
use apexrouter_core::ledger::Ledger;
use apexrouter_core::money::{ApprovalError, ApprovalSource, SpendApproval};
use apexrouter_core::studio::{
    plan_openai_services, qwen36_27b_q5_meta, studio_96gb_device_caps, DEFAULT_STUDIO_HEADROOM_MB,
    QWEN36_27B_Q5_WEIGHTS_BYTES,
};
use apexrouter_protocol::{
    Alias, BackendId, BootPhase, ContainerLaunch, ContainerRuntime, DesiredState, EndpointRecord,
    EndpointSpec, Event, ImageType, InstanceId, JobId, JobRecord, Money, NglPlan, RecipeId,
    RecipeKind, RentRequest, SearchProfile, ServiceId, ServiceLiveness, ServiceRecord,
    ServiceRouting, ServiceRuntime, ServiceStatus, StudioLaunch, StudioRecord, StudioStatus,
    StudioUpPath, StudioUpRequest, VastSpec,
};
use apexrouter_providers::vast::{
    search_unified, watch_boot_on_expire, QueryOverrides, VastApi, WatchdogExpire,
};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// Default recipe when the body omits `recipe_id`.
const DEFAULT_RECIPE: &str = "studio-96gb";

/// The `/v1/studio*` routes. Merged once by `crate::v1_routes` (S-01).
pub fn router() -> axum::Router<Arc<AppState>> {
    axum::Router::new()
        .route("/v1/services", get(list_services))
        .route("/v1/studio", get(status))
        .route("/v1/studio/up", post(up))
        .route("/v1/studio/down", post(down))
}

// ----------------------------------------------------------------------------------------
// status
// ----------------------------------------------------------------------------------------

/// `GET /v1/studio` — the whole studio as facts + computed liveness.
pub async fn status(State(s): State<Arc<AppState>>) -> ApiResult<StudioStatus> {
    Ok(Json(build_status(&s).await?))
}

/// `GET /v1/services` — every ServiceRecord plus the last probe, including unprobed rows.
///
/// Mounted on this router so S-01's `v1_routes()` does not change. Unprobed records
/// surface as `ServiceLiveness::Unknown` rather than disappearing from the list.
pub async fn list_services(State(s): State<Arc<AppState>>) -> ApiResult<Vec<ServiceStatus>> {
    let records = s.store.load_services().map_err(ApiError::from)?;
    let cached = s.service_status.all();
    let mut by_id: HashMap<_, _> = cached
        .into_iter()
        .map(|st| (st.record.id.clone(), st))
        .collect();
    let mut out = Vec::with_capacity(records.len());
    for record in records {
        match by_id.remove(&record.id) {
            Some(st) => out.push(st),
            None => out.push(ServiceStatus {
                record,
                liveness: ServiceLiveness::Unknown,
                observed_vram_mb: None,
                last_probe_unix: 0,
            }),
        }
    }
    Ok(Json(out))
}

async fn build_status(s: &Arc<AppState>) -> Result<StudioStatus, ApiError> {
    let studio = s.store.load_studio().map_err(ApiError::from)?;
    let all_services = s.store.load_services().map_err(ApiError::from)?;
    let services: Vec<ServiceRecord> = match &studio {
        Some(st) => all_services
            .into_iter()
            .filter(|svc| svc.instance_id == st.instance_id)
            .collect(),
        None => all_services,
    };
    let service_status = s
        .service_status
        .all()
        .into_iter()
        .filter(|st| services.iter().any(|r| r.id == st.record.id))
        .collect();
    let tunnels = s
        .store
        .load_tunnels()
        .map_err(ApiError::from)?
        .into_iter()
        .filter(|t| {
            studio
                .as_ref()
                .is_some_and(|st| t.spec.instance_id == st.instance_id)
        })
        .collect();

    let (instance_phase, dph_total, next_up_path, summary) = match &studio {
        None => (
            None,
            None,
            StudioUpPath::Rent,
            "no studio recorded — `studio up` will rent".to_owned(),
        ),
        Some(st) => {
            let mut inst = s
                .fleet_cache()
                .instances
                .iter()
                .find(|i| i.id == st.instance_id)
                .cloned();
            if inst.is_none() {
                if let Some(api) = vast::vast_api() {
                    inst = api.instance(st.instance_id).await.ok().flatten();
                }
            }
            match inst {
                None => (
                    None,
                    None,
                    StudioUpPath::Rent,
                    format!(
                        "studio names instance {} but it is not in the fleet — up will re-rent",
                        st.instance_id
                    ),
                ),
                Some(i) => {
                    let phase = i.phase();
                    let dph = i.dph_total;
                    let (path, summary) = match &phase {
                        BootPhase::Parked => (
                            StudioUpPath::Wake,
                            format!(
                                "instance {} is parked — up will wake and restore tunnels",
                                st.instance_id
                            ),
                        ),
                        BootPhase::Healthy => (
                            StudioUpPath::Converge,
                            format!(
                                "instance {} is running — up will converge tunnels + readiness",
                                st.instance_id
                            ),
                        ),
                        other => (
                            StudioUpPath::Converge,
                            format!(
                                "instance {} is in phase {other:?} — up will try to converge",
                                st.instance_id
                            ),
                        ),
                    };
                    (Some(phase), dph, path, summary)
                }
            }
        }
    };

    Ok(StudioStatus {
        studio,
        services,
        service_status,
        tunnels,
        instance_phase,
        dph_total,
        next_up_path,
        summary,
    })
}

// ----------------------------------------------------------------------------------------
// up
// ----------------------------------------------------------------------------------------

/// Query params shared with the vast money gate (`?source=cli`, `?approval=`).
#[derive(Debug, Default, Deserialize)]
pub struct StudioQuery {
    /// Approval source label. Omitted → [`ApprovalSource::Api`] (gated when the flag is on).
    #[serde(default)]
    pub source: Option<String>,
    /// A previously parked approval id a human has granted.
    #[serde(default)]
    pub approval: Option<String>,
}

/// `POST /v1/studio/up` — the one verb (S1).
pub async fn up(
    State(s): State<Arc<AppState>>,
    Query(q): Query<StudioQuery>,
    Json(req): Json<StudioUpRequest>,
) -> Result<Response, ApiError> {
    let snap = build_status(&s).await?;
    match snap.next_up_path {
        StudioUpPath::Wake => up_wake(s, q, req, snap).await,
        StudioUpPath::Converge => up_converge(s, snap).await,
        StudioUpPath::Rent => up_rent(s, q, req).await,
    }
}

async fn up_wake(
    s: Arc<AppState>,
    q: StudioQuery,
    req: StudioUpRequest,
    snap: StudioStatus,
) -> Result<Response, ApiError> {
    let studio = snap
        .studio
        .clone()
        .ok_or_else(|| ApiError::conflict("wake path without a studio record"))?;
    let id = studio.instance_id;
    let api = vast::require_vast()?;
    let cfg = s.cfg();
    let instance = api
        .instance(id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found(format!("no instance {}", id.0)))?;
    let dph = instance.dph_total.ok_or_else(|| {
        ApiError::conflict(format!(
            "instance {} does not publish dph_total — refusing to wake at an unknown rate",
            id.0
        ))
    })?;
    let credit = api.account().await.ok().map(|a| a.credit);

    if !req.confirm || !req.max_usd_per_hour.is_finite() || req.max_usd_per_hour <= 0.0 {
        return Ok(refuse_money(
            "confirmation_required",
            format!(
                "waking studio instance {} resumes billing at ${dph:.4}/hr — re-send with \
                 confirm:true and max_usd_per_hour",
                id.0
            ),
            dph,
            credit,
            StudioUpPath::Wake,
            None,
        ));
    }
    if dph > req.max_usd_per_hour {
        return Ok(refuse_money(
            "above_ceiling",
            format!(
                "instance bills ${dph:.4}/hr which exceeds max_usd_per_hour ${:.4}",
                req.max_usd_per_hour
            ),
            dph,
            credit,
            StudioUpPath::Wake,
            None,
        ));
    }

    let approval = match confirm_spend(
        &s,
        dph,
        &q,
        &cfg.vast,
        credit,
        format!("wake studio instance {}", id.0),
        StudioUpPath::Wake,
    ) {
        Ok(a) => a,
        Err(resp) => return Ok(*resp),
    };

    let ledger = Ledger::open(&s.paths).map_err(ApiError::from)?;
    let state = Arc::clone(&s);
    let max_boot = cfg.vast.max_boot_secs;
    let poll_min = cfg.vast.poll_min_ms;
    let snap_for_fallback = snap.clone();
    let job = s.jobs.spawn_with("studio.wake", move |h| async move {
        h.progress(Some(10.0), format!("waking instance {}", id.0));
        apexrouter_providers::vast::wake(
            api.as_ref(),
            &ledger,
            id,
            approval,
            &state.tx,
            max_boot,
            poll_min,
        )
        .await?;
        h.progress(Some(50.0), "restoring studio tunnels");
        converge(&state, api.as_ref(), &studio, &h).await?;
        crate::fleet::poll_once(&state).await;
        let status = build_status(&state).await.unwrap_or(snap_for_fallback);
        h.progress(Some(100.0), "studio awake");
        Ok(serde_json::to_value(status)?)
    });
    Ok(job_accepted(job))
}

async fn up_converge(s: Arc<AppState>, snap: StudioStatus) -> Result<Response, ApiError> {
    let studio = snap
        .studio
        .clone()
        .ok_or_else(|| ApiError::conflict("converge path without a studio record"))?;
    let api = vast::require_vast()?;
    let state = Arc::clone(&s);
    let snap_for_fallback = snap;
    let job = s.jobs.spawn_with("studio.converge", move |h| async move {
        h.progress(Some(20.0), "converging tunnels + service records");
        converge(&state, api.as_ref(), &studio, &h).await?;
        let status = build_status(&state).await.unwrap_or(snap_for_fallback);
        h.progress(Some(100.0), "studio converged");
        Ok(serde_json::to_value(status)?)
    });
    Ok(job_accepted(job))
}

async fn up_rent(
    s: Arc<AppState>,
    q: StudioQuery,
    req: StudioUpRequest,
) -> Result<Response, ApiError> {
    let cfg = s.cfg();
    let recipe_id = req.recipe_id.clone().unwrap_or_else(|| {
        const _: () = assert!(apexrouter_protocol::slug_is_valid(DEFAULT_RECIPE));
        RecipeId::from_seed(DEFAULT_RECIPE)
    });
    // Ensure seeds exist even if the daemon was upgraded mid-session.
    let _ = catalog::ensure_studio_seeds(&s.paths, &cfg.docker.studio);
    let cat = catalog::load(&s.paths).map_err(ApiError::from)?;
    let recipe = cat
        .recipes
        .iter()
        .find(|r| r.id == recipe_id)
        .cloned()
        .ok_or_else(|| {
            ApiError::not_found(format!(
                "no recipe `{recipe_id}` — daemon seeds studio-96gb on start"
            ))
        })?;
    let (profile_id, machine_id, mut launch) = match &recipe.kind {
        RecipeKind::VastStudio {
            profile,
            machine_id,
            launch,
        } => (profile.clone(), *machine_id, launch.clone()),
        _ => {
            return Err(ApiError::conflict(format!(
                "recipe `{recipe_id}` is not a VastStudio recipe"
            )));
        }
    };
    let machine_id = req.machine_id.or(machine_id);
    require_studio_digest(&cfg.docker, launch.image_type)?;
    plan_launch(&mut launch).map_err(|e| ApiError::conflict(e.to_string()))?;

    let api_opt = vast::vast_api();
    let credit = match api_opt.as_ref() {
        Some(api) => api.account().await.ok().map(|a| a.credit),
        None => None,
    };

    if !req.confirm || !req.max_usd_per_hour.is_finite() || req.max_usd_per_hour <= 0.0 {
        return Ok(refuse_money(
            "confirmation_required",
            format!(
                "renting studio recipe `{recipe_id}` costs money: re-send with confirm:true \
                 and a positive max_usd_per_hour (daemon ceiling ${:.2}/hr)",
                cfg.vast.max_usd_per_hour_ceiling
            ),
            req.max_usd_per_hour.max(0.0),
            credit,
            StudioUpPath::Rent,
            None,
        ));
    }

    let approval = match confirm_spend(
        &s,
        req.max_usd_per_hour,
        &q,
        &cfg.vast,
        credit,
        format!("rent studio recipe `{recipe_id}`"),
        StudioUpPath::Rent,
    ) {
        Ok(a) => a,
        Err(resp) => return Ok(*resp),
    };

    let api = api_opt.ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "vast_unavailable",
            "no vast client — configure a vast API key",
        )
    })?;

    let profile = cat
        .profiles
        .iter()
        .find(|p| p.id == profile_id)
        .cloned()
        .or_else(|| {
            catalog::default_profiles()
                .into_iter()
                .find(|p| p.id == profile_id)
        })
        .ok_or_else(|| ApiError::not_found(format!("no profile `{profile_id}`")))?;

    let offer = resolve_studio_offer(
        &s,
        api.as_ref(),
        &profile,
        machine_id,
        req.max_usd_per_hour,
        req.offer_id,
        req.offer_id.is_some() || req.machine_id.is_some(),
    )
    .await?;
    let offer_id = offer.id;
    // Prefer the offer's live machine_id over the recipe pin (pin may be off-market).
    let record_machine_id = offer.machine_id.or(machine_id);

    let container = studio_to_container(&launch, &cfg.docker);
    let rent_req = RentRequest {
        profile: Some(profile_id.clone()),
        offer_id: Some(offer_id),
        launch: container,
        confirm: true,
        max_usd_per_hour: req.max_usd_per_hour,
        auto_tunnel: false,
        bind_alias: None,
    };

    let ledger = Ledger::open(&s.paths).map_err(ApiError::from)?;
    let state = Arc::clone(&s);
    let max_boot = cfg.vast.max_boot_secs;
    let poll_min = cfg.vast.poll_min_ms;
    let recipe_id_job = recipe.id.clone();
    let job = s.jobs.spawn_with("studio.rent", move |h| async move {
        h.progress(
            Some(5.0),
            format!("reserving offer {offer_id} (${:.4}/hr)", offer.dph_total),
        );
        // rent_with_offer: vast id-equality search is flaky; use the offer we just ranked.
        let id = apexrouter_providers::vast::rent_with_offer(
            api.as_ref(),
            &ledger,
            &rent_req,
            &offer,
            approval,
            &state.tx,
        )
        .await?;
        h.progress(Some(30.0), format!("instance {} created; booting", id.0));
        let phase = watch_boot_on_expire(
            api.as_ref(),
            id,
            max_boot,
            poll_min,
            &state.tx,
            WatchdogExpire::Repark,
        )
        .await?;
        if phase != BootPhase::Healthy {
            crate::fleet::poll_once(&state).await;
            anyhow::bail!("studio instance {} reached {phase:?}, not Healthy", id.0);
        }

        let studio = StudioRecord {
            instance_id: id,
            machine_id: record_machine_id,
            recipe_id: Some(recipe_id_job),
            profile_id: Some(profile_id),
            service_ids: Vec::new(),
            endpoint_ids: Vec::new(),
            created_at_unix: now_unix(),
            updated_at_unix: now_unix(),
        };
        state
            .store
            .save_studio(Some(&studio))
            .map_err(|e| anyhow::anyhow!(e))?;

        h.progress(Some(60.0), "opening studio tunnels");
        converge(&state, api.as_ref(), &studio, &h).await?;

        crate::fleet::poll_once(&state).await;
        let status = build_status(&state).await.unwrap_or(StudioStatus {
            studio: Some(studio),
            services: vec![],
            service_status: vec![],
            tunnels: vec![],
            instance_phase: Some(BootPhase::Healthy),
            dph_total: None,
            next_up_path: StudioUpPath::Converge,
            summary: "studio rented".into(),
        });
        h.progress(Some(100.0), "studio up");
        Ok(serde_json::to_value(status)?)
    });
    Ok(job_accepted(job))
}

// ----------------------------------------------------------------------------------------
// down = park
// ----------------------------------------------------------------------------------------

/// `POST /v1/studio/down` — park the studio box. Never destroys (S9).
pub async fn down(State(s): State<Arc<AppState>>) -> Result<Response, ApiError> {
    let studio = s
        .store
        .load_studio()
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("no active studio to park"))?;
    let api = vast::require_vast()?;
    let id = studio.instance_id;
    let ledger = Ledger::open(&s.paths).map_err(ApiError::from)?;
    let cfg = s.cfg();

    unbind_studio_lanes(&s).map_err(|e| ApiError::internal(e.to_string()))?;

    if let Ok(tunnels) = s.store.load_tunnels() {
        if tunnels.iter().any(|t| t.spec.instance_id == id) {
            let sup = vast::require_tunnels()?;
            sup.down(id).await.map_err(ApiError::from)?;
            let rest: Vec<_> = tunnels
                .into_iter()
                .filter(|t| t.spec.instance_id != id)
                .collect();
            s.store.save_tunnels(&rest).map_err(ApiError::from)?;
        }
    }

    let parked = apexrouter_providers::vast::park(
        api.as_ref(),
        &ledger,
        id,
        &s.tx,
        90,
        cfg.vast.poll_min_ms,
    )
    .await
    .map_err(ApiError::from)?;

    let mut services = s.store.load_services().map_err(ApiError::from)?;
    for svc in &mut services {
        if svc.instance_id == id {
            svc.desired = DesiredState::Stopped;
        }
    }
    s.store.save_services(&services).map_err(ApiError::from)?;
    if let Some(mut st) = s.store.load_studio().map_err(ApiError::from)? {
        st.updated_at_unix = now_unix();
        s.store.save_studio(Some(&st)).map_err(ApiError::from)?;
    }

    crate::fleet::poll_once(&s).await;
    Ok(Json(serde_json::json!({
        "instance_id": id,
        "phase": parked.phase(),
        "disk_gb": parked.disk_space,
        "weekly_disk_usd": apexrouter_providers::vast::weekly_disk_usd(&parked),
        "note": "studio parked — disk held; run studio up to wake",
    }))
    .into_response())
}

// ----------------------------------------------------------------------------------------
// converge: tunnels + ServiceRecords + OpenAI backends
// ----------------------------------------------------------------------------------------

async fn converge(
    state: &Arc<AppState>,
    api: &dyn VastApi,
    studio: &StudioRecord,
    h: &JobHandle,
) -> anyhow::Result<()> {
    let mut launch = launch_for(state, studio)?;
    h.progress(
        Some(55.0),
        format!("tunnels for {} services", launch.services.len()),
    );
    plan_launch(&mut launch)?;
    let studio = write_services_and_tunnels(state, api, studio, &launch).await?;
    h.progress(Some(80.0), "registering OpenAI lanes");
    register_openai_lanes(state, api, &studio, &launch).await?;
    h.progress(Some(90.0), "waiting for every studio service to answer");
    wait_for_studio_ready(
        state,
        &studio.service_ids,
        Duration::from_secs(180),
        Duration::from_millis(state.cfg().supervisor.health_interval_ms.max(500)),
        Some(h),
    )
    .await?;
    let mut st = studio;
    st.updated_at_unix = now_unix();
    state.store.save_studio(Some(&st))?;
    let _ = state.tx.send(Event::StudioChanged {
        studio: Some(Box::new(st)),
    });
    Ok(())
}

fn launch_for(state: &Arc<AppState>, studio: &StudioRecord) -> anyhow::Result<StudioLaunch> {
    if let Some(rid) = &studio.recipe_id {
        if let Ok(cat) = catalog::load(&state.paths) {
            if let Some(r) = cat.recipes.iter().find(|r| r.id == *rid) {
                if let RecipeKind::VastStudio { launch, .. } = &r.kind {
                    return Ok(launch.clone());
                }
            }
        }
    }
    // Fall back to the seed services so converge still works without a recipe.
    Ok(StudioLaunch {
        image: state.cfg().docker.studio_ref(),
        image_type: ImageType::Studio,
        disk_gb: 250,
        env: Default::default(),
        onstart: "bash /app/studio.sh > /var/log/studio.log 2>&1 &".into(),
        host: "127.0.0.1".into(),
        expose_public: false,
        services: apexrouter_protocol::studio_96gb_services(),
    })
}

async fn write_services_and_tunnels(
    state: &Arc<AppState>,
    api: &dyn VastApi,
    studio: &StudioRecord,
    launch: &StudioLaunch,
) -> anyhow::Result<StudioRecord> {
    let id = studio.instance_id;
    let mut service_ids = Vec::new();
    let mut records = Vec::new();
    let now = now_unix();

    for spec in &launch.services {
        let local = match ensure_tunnel(state, api, id, spec.local_port, Some(spec.port)).await {
            Ok(t) => t.spec.local_port,
            Err(e) => {
                state.alert(
                    apexrouter_protocol::AlertLevel::Serious,
                    &format!("studio.tunnel.{}.{}.{}", id.0, spec.name, spec.port),
                    format!(
                        "studio tunnel for `{}` (remote {}) failed: {}; instance {} is billing",
                        spec.name, spec.port, e.body.message, id.0
                    ),
                );
                anyhow::bail!(
                    "tunnel for service `{}` remote_port {} failed: {}",
                    spec.name,
                    spec.port,
                    e.body.message
                );
            }
        };

        let sid =
            ServiceId::parse(&format!("studio-{}", spec.name)).map_err(|e| anyhow::anyhow!(e))?;
        service_ids.push(sid.clone());
        records.push(ServiceRecord {
            id: sid,
            instance_id: id,
            name: spec.name.clone(),
            runtime: spec.runtime,
            remote_port: spec.port,
            local_port: local,
            health: spec.health.clone(),
            devices: spec.devices.clone(),
            reserved_mb: spec.reserved_mb,
            desired: DesiredState::Running,
            started_at_unix: now,
        });
        if let Some(last) = records.last() {
            let _ = state.tx.send(Event::ServiceChanged {
                service: Box::new(last.clone()),
            });
        }
    }

    // Replace services for this instance; keep any orphan unrelated rows.
    let mut all = state.store.load_services().unwrap_or_default();
    all.retain(|r| r.instance_id != id);
    all.extend(records);
    state.store.save_services(&all)?;

    let mut st = studio.clone();
    st.service_ids = service_ids;
    st.updated_at_unix = now;
    state.store.save_studio(Some(&st))?;
    Ok(st)
}

async fn register_openai_lanes(
    state: &Arc<AppState>,
    api: &dyn VastApi,
    studio: &StudioRecord,
    launch: &StudioLaunch,
) -> anyhow::Result<()> {
    let id = studio.instance_id;
    let inst = api
        .instance(id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("instance {} gone during register", id.0))?;

    let mut endpoint_ids = studio.endpoint_ids.clone();
    for spec in &launch.services {
        let ServiceRouting::OpenAi { alias } = &spec.routing else {
            continue;
        };
        let local = state
            .store
            .load_services()?
            .into_iter()
            .find(|r| r.instance_id == id && r.name == spec.name)
            .map(|r| r.local_port)
            .unwrap_or(spec.local_port.unwrap_or(0));
        if local == 0 {
            continue;
        }

        let vast_spec = VastSpec {
            instance_id: id,
            runtime: match spec.runtime {
                ServiceRuntime::Vllm => ContainerRuntime::Vllm,
                _ => ContainerRuntime::LlamaCpp,
            },
            launch: studio_to_container(launch, &state.cfg().docker),
            tunnel: state
                .store
                .load_tunnels()?
                .into_iter()
                .find(|t| t.spec.instance_id == id && t.spec.remote_port == spec.port)
                .map(|t| t.spec),
        };
        let mut backend = apexrouter_providers::vast::rented_backend(&inst, &vast_spec)?;
        // Force loopback URL to the tunnel local port for this service.
        backend.base_url = format!("http://127.0.0.1:{local}");
        let bid = backend.id.clone();
        if !endpoint_ids.contains(&bid) {
            endpoint_ids.push(bid.clone());
        }
        let bound_alias = alias
            .clone()
            .or_else(|| Alias::parse(&format!("studio-{}", spec.name)).ok());
        state.store.put_endpoint(&EndpointRecord {
            id: bid.clone(),
            spec: EndpointSpec::Vast(vast_spec),
            desired: DesiredState::Running,
            proc: None,
            port: Some(local),
            log_path: None,
            started_at_unix: now_unix(),
            fit: spec.fit.clone(),
            adopted: false,
            alias_bindings: bound_alias.iter().cloned().collect(),
        })?;
        register_started(state, backend);

        if let Some(a) = bound_alias {
            bind_alias(state, &a, &bid).map_err(|report| {
                anyhow::anyhow!(
                    "binding studio alias `{a}` to `{bid}` failed: {}",
                    render_issues(&report)
                )
            })?;
        }
    }

    let mut st = studio.clone();
    st.endpoint_ids = endpoint_ids;
    st.updated_at_unix = now_unix();
    state.store.save_studio(Some(&st))?;
    Ok(())
}

// ----------------------------------------------------------------------------------------
// offer resolution + container conversion
// ----------------------------------------------------------------------------------------

async fn resolve_studio_offer(
    state: &Arc<AppState>,
    api: &dyn VastApi,
    profile: &SearchProfile,
    machine_id: Option<u64>,
    max_usd: f64,
    pin_offer_id: Option<u64>,
    explicit: bool,
) -> Result<apexrouter_protocol::Offer, ApiError> {
    let overrides = QueryOverrides::none().with_max_dph(max_usd).with_limit(80);
    let mut result = search_unified(api, profile, &overrides)
        .await
        .map_err(ApiError::from)?;
    vast::apply_favorites(state, &mut result, explicit);
    let offers = result.offers;
    // An explicit offer_id is searched on the full ranked list, not the ≥40 GB pool
    // (F046): a pin that happens to be a 24 GB card must still resolve.
    if let Some(oid) = pin_offer_id {
        return offers.into_iter().find(|o| o.id == oid).ok_or_else(|| {
            ApiError::conflict(format!(
                "offer {oid} is not in the current ranked page for profile `{}` \
                     (re-run `vast offers` — market rows churn)",
                profile.id
            ))
        });
    }
    // Prefer ≥40 GiB/card so 23k/32k MiB Comfy reservations fit (stock 24GB 4090s will not).
    let fat: Vec<_> = offers
        .iter()
        .filter(|o| o.gpu_ram >= 40_000)
        .cloned()
        .collect();
    let pool = if fat.is_empty() { offers } else { fat };
    if let Some(mid) = machine_id {
        if let Some(o) = pool.iter().find(|o| o.machine_id == Some(mid)).cloned() {
            return Ok(o);
        }
        tracing::warn!(
            machine_id = mid,
            "studio machine pin not in market; falling back to ranked search"
        );
    }
    pool.into_iter().next().ok_or_else(|| {
        ApiError::conflict(format!(
            "no offers matched profile `{}` under ${max_usd:.2}/hr (need ~48GB/card)",
            profile.id
        ))
    })
}

fn studio_to_container(
    launch: &StudioLaunch,
    docker: &apexrouter_core::config::DockerCfg,
) -> ContainerLaunch {
    let image = if launch.image.is_empty() {
        match launch.image_type {
            ImageType::StudioH3 => docker.studio_h3_ref(),
            _ => docker.studio_ref(),
        }
    } else {
        let digest = match launch.image_type {
            ImageType::StudioH3 => &docker.studio_h3_digest,
            _ => &docker.studio_digest,
        };
        apexrouter_core::config::pin_image_digest(&launch.image, digest)
    };
    let mut env = launch.env.clone();
    if let Some(plan) = launch
        .services
        .iter()
        .find(|s| matches!(s.routing, ServiceRouting::OpenAi { .. }))
        .and_then(|s| s.fit.as_ref())
    {
        env.insert("CTX".into(), plan.ctx.to_string());
        env.insert("PARALLEL".into(), plan.parallel.to_string());
        env.insert("KV_TYPE".into(), plan.kv_type.as_flag().to_owned());
        match plan.ngl {
            NglPlan::All => {
                env.insert("N_GPU_LAYERS".into(), "999".into());
            }
            NglPlan::Layers(n) => {
                env.insert("N_GPU_LAYERS".into(), n.to_string());
            }
            NglPlan::Auto => {}
        }
    }
    let runtime = if launch
        .services
        .iter()
        .any(|s| matches!(s.runtime, apexrouter_protocol::ServiceRuntime::VllmOmni))
    {
        ContainerRuntime::Vllm
    } else {
        ContainerRuntime::LlamaCpp
    };
    ContainerLaunch {
        runtime,
        image,
        image_type: launch.image_type,
        disk_gb: launch.disk_gb,
        env,
        onstart: launch.onstart.clone(),
        host: launch.host.clone(),
        port: 8000,
        expose_public: launch.expose_public,
    }
}

// ----------------------------------------------------------------------------------------
// helpers
// ----------------------------------------------------------------------------------------

/// Drop `studio-*` aliases and stop accepting on studio backends.
///
/// Called on park, destroy, forget, and startup when `studio.json` is empty (audit F004).
pub(crate) fn unbind_studio_lanes(state: &Arc<AppState>) -> anyhow::Result<()> {
    let mut file = state.store.load_routes()?;
    let before = file.routes.len();
    file.routes
        .retain(|r| !r.alias.as_str().starts_with("studio-"));
    if file.routes.len() != before {
        if let Err(report) = apply_routes(state, &file) {
            // A leftover route may not compile (empty targets, dangling id). Still persist
            // the drop so a ghost `studio-*` alias cannot survive a failed compile.
            state.store.save_routes(&file)?;
            tracing::warn!(
                error = %render_issues(&report),
                "unbound studio-* routes but the remaining table did not compile"
            );
        }
    }
    if let Ok(Some(studio)) = state.store.load_studio() {
        for id in &studio.endpoint_ids {
            if let Some(live) = state.router.registry().get(id) {
                live.accepting.store(false, Ordering::Release);
            }
        }
    }
    Ok(())
}

/// If this instance is the recorded studio box, unbind lanes and clear `studio.json`.
pub(crate) fn teardown_if_instance(state: &Arc<AppState>, id: InstanceId) -> Result<(), ApiError> {
    let Some(studio) = state.store.load_studio().map_err(ApiError::from)? else {
        drop_orphan_studio_routes(state).map_err(|e| ApiError::internal(e.to_string()))?;
        return Ok(());
    };
    if studio.instance_id != id {
        return Ok(());
    }
    unbind_studio_lanes(state).map_err(|e| ApiError::internal(e.to_string()))?;
    if let Ok(mut services) = state.store.load_services() {
        services.retain(|s| s.instance_id != id);
        state
            .store
            .save_services(&services)
            .map_err(ApiError::from)?;
    }
    state.store.save_studio(None).map_err(ApiError::from)?;
    let _ = state.tx.send(Event::StudioChanged { studio: None });
    Ok(())
}

/// Startup: empty `studio.json` must not keep ghost `studio-*` routes.
pub(crate) fn drop_orphan_studio_routes(state: &Arc<AppState>) -> anyhow::Result<()> {
    if state.store.load_studio()?.is_some() {
        return Ok(());
    }
    unbind_studio_lanes(state)
}

/// S5: services that name 8811/8812 keep those ports. A stranger holding one is a
/// loud fail, never a silent remap (audit F031).
pub(crate) fn studio_port_conflicts(state: &Arc<AppState>) -> anyhow::Result<Vec<(u16, String)>> {
    use apexrouter_core::proc::port_free;
    use apexrouter_protocol::is_studio_reserved_port;
    let services = state.store.load_services()?;
    let tunnels = state.store.load_tunnels().unwrap_or_default();
    let mut conflicts = Vec::new();
    for svc in services {
        if !is_studio_reserved_port(svc.local_port) {
            continue;
        }
        if port_free(svc.local_port) {
            continue;
        }
        let ours = tunnels
            .iter()
            .any(|t| t.spec.local_port == svc.local_port && t.up && t.proc.is_some());
        if !ours {
            conflicts.push((
                svc.local_port,
                format!(
                    "studio port {} for `{}` is held by a stranger — will not remap",
                    svc.local_port, svc.name
                ),
            ));
        }
    }
    Ok(conflicts)
}

fn require_studio_digest(
    docker: &apexrouter_core::config::DockerCfg,
    image_type: ImageType,
) -> Result<(), ApiError> {
    match image_type {
        ImageType::Studio if !docker.studio_digest_is_pinned() => Err(ApiError::conflict(format!(
            "studio image `{}` has no pinned [docker] studio_digest (need sha256: + 64 hex) \
             — refusing to rent a floating tag (a 401 pull still bills the box)",
            docker.studio
        ))),
        ImageType::StudioH3 if !docker.studio_h3_digest_is_pinned() => {
            Err(ApiError::conflict(format!(
                "studio H3 image `{}` has no pinned [docker] studio_h3_digest (need sha256: + 64 hex) \
                 — refusing to rent a floating tag (build vastai-h3:cu128 via GHA and pin its digest)",
                docker.studio_h3
            )))
        }
        _ => Ok(()),
    }
}

fn plan_launch(launch: &mut StudioLaunch) -> anyhow::Result<()> {
    plan_openai_services(
        &mut launch.services,
        &studio_96gb_device_caps(),
        DEFAULT_STUDIO_HEADROOM_MB,
        QWEN36_27B_Q5_WEIGHTS_BYTES,
        &qwen36_27b_q5_meta(),
    )?;
    Ok(())
}

/// S8: the job is not 100% until every service answers. No-progress deadline; never destroys.
async fn wait_for_studio_ready(
    state: &Arc<AppState>,
    service_ids: &[ServiceId],
    idle: Duration,
    poll: Duration,
    h: Option<&JobHandle>,
) -> anyhow::Result<()> {
    if service_ids.is_empty() {
        return Ok(());
    }
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(1))
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap_or_default();
    let mut last: HashMap<ServiceId, ServiceLiveness> = HashMap::new();
    let mut last_progress = Instant::now();
    loop {
        let _ = crate::svc_prober::probe_round(state, &http).await;
        let mut all_ready = true;
        for id in service_ids {
            let live = state
                .service_status
                .get(id)
                .map(|s| s.liveness)
                .unwrap_or(ServiceLiveness::Unknown);
            if liveness_progress(last.get(id), &live) {
                last_progress = Instant::now();
                if let Some(h) = h {
                    h.progress(Some(92.0), format!("service `{id}` → {live:?}"));
                }
            }
            last.insert(id.clone(), live.clone());
            if !service_has_answered(&live) {
                all_ready = false;
            }
        }
        if all_ready {
            return Ok(());
        }
        if last_progress.elapsed() >= idle {
            anyhow::bail!(
                "studio readiness barrier: no progress for {}s (last {:?}) — box is still \
                 billing; park or wait, do not destroy",
                idle.as_secs(),
                last
            );
        }
        tokio::time::sleep(poll).await;
    }
}

fn service_has_answered(l: &ServiceLiveness) -> bool {
    matches!(
        l,
        ServiceLiveness::Ready | ServiceLiveness::ExceedsReservation { .. }
    )
}

fn liveness_progress(prev: Option<&ServiceLiveness>, now: &ServiceLiveness) -> bool {
    match prev {
        None => !matches!(now, ServiceLiveness::Unknown),
        Some(p) => p != now,
    }
}

fn approval_source(s: &Arc<AppState>, q: &StudioQuery) -> ApprovalSource {
    vast::approval_source_from_params(s, q.source.as_deref(), q.approval.as_deref())
}

/// Run the money gate. A human-gate refusal parks an approval the operator can grant.
fn confirm_spend(
    s: &Arc<AppState>,
    usd: f64,
    q: &StudioQuery,
    vast_cfg: &apexrouter_core::config::VastCfg,
    credit: Option<f64>,
    what: String,
    path: StudioUpPath,
) -> Result<SpendApproval, Box<Response>> {
    match SpendApproval::confirm(
        Money::from_usd(usd),
        approval_source(s, q),
        vast_cfg,
        credit,
    ) {
        Ok(a) => Ok(a),
        Err(e) => {
            let (kind, pending) = match &e {
                ApprovalError::AboveCeiling { .. } => ("above_ceiling", None),
                ApprovalError::InsufficientCredit { .. } => ("insufficient_credit", None),
                ApprovalError::HumanConfirmationRequired { pending } => {
                    vast::park_pending_approval(
                        s,
                        *pending,
                        what,
                        usd,
                        credit,
                        q.source.as_deref().unwrap_or("api"),
                    );
                    ("approval_required", Some(*pending))
                }
            };
            Err(Box::new(refuse_money(
                kind,
                e.to_string(),
                usd,
                credit,
                path,
                pending,
            )))
        }
    }
}

fn refuse_money(
    kind: &str,
    message: String,
    dph: f64,
    credit: Option<f64>,
    path: StudioUpPath,
    pending: Option<JobId>,
) -> Response {
    (
        StatusCode::CONFLICT,
        Json(serde_json::json!({
            "error": {
                "kind": kind,
                "message": message,
                "param": "confirm",
                "code": pending.map(|p| p.to_string()),
            },
            "path": path,
            "dph_total": dph,
            "credit": credit,
            "burn_down_hours": credit.filter(|_| dph > 0.0).map(|c| c / dph),
        })),
    )
        .into_response()
}

fn job_accepted(job: JobRecord) -> Response {
    (StatusCode::ACCEPTED, Json(job)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use apexrouter_protocol::studio_96gb_services;

    #[test]
    fn studio_to_container_uses_studio_image_type() {
        let launch = StudioLaunch {
            image: "ghcr.io/buckster123/vastai-studio:cu128".into(),
            image_type: ImageType::Studio,
            disk_gb: 250,
            env: Default::default(),
            onstart: "bash /app/studio.sh &".into(),
            host: "127.0.0.1".into(),
            expose_public: false,
            services: studio_96gb_services(),
        };
        let docker = apexrouter_core::config::DockerCfg::default();
        let c = studio_to_container(&launch, &docker);
        assert_eq!(c.image_type, ImageType::Studio);
        assert_eq!(c.port, 8000);
        assert_eq!(
            c.image, launch.image,
            "an unpinned digest must not rewrite a catalog tag"
        );
        assert!(!c.expose_public);
    }

    #[test]
    fn studio_to_container_pins_a_catalog_tag() {
        let launch = StudioLaunch {
            image: "ghcr.io/buckster123/vastai-studio:cu128".into(),
            image_type: ImageType::Studio,
            disk_gb: 250,
            env: Default::default(),
            onstart: "bash /app/studio.sh &".into(),
            host: "127.0.0.1".into(),
            expose_public: false,
            services: studio_96gb_services(),
        };
        let docker = apexrouter_core::config::DockerCfg {
            studio_digest: apexrouter_core::config::PUBLISHED_STUDIO_DIGEST.to_owned(),
            ..Default::default()
        };
        let c = studio_to_container(&launch, &docker);
        assert_eq!(
            c.image,
            format!(
                "{}@{}",
                launch.image,
                apexrouter_core::config::PUBLISHED_STUDIO_DIGEST
            )
        );
    }

    #[test]
    fn omitted_studio_source_is_api_not_cli() {
        assert_eq!(vast::parse_approval_source(None), ApprovalSource::Api);
        assert_eq!(
            vast::parse_approval_source(Some("web")),
            ApprovalSource::Api
        );
        assert_eq!(
            vast::parse_approval_source(Some("cli")),
            ApprovalSource::Cli
        );
    }

    #[test]
    fn default_recipe_id_parses() {
        assert_eq!(
            RecipeId::parse(DEFAULT_RECIPE).unwrap().as_str(),
            "studio-96gb"
        );
    }

    #[test]
    fn unpublished_studio_image_is_refused() {
        let docker = apexrouter_core::config::DockerCfg::default();
        let err = require_studio_digest(&docker, ImageType::Studio).expect_err("empty digest");
        assert!(
            err.body.message.contains("studio_digest"),
            "{}",
            err.body.message
        );
        let mut pinned = docker;
        pinned.studio_digest = "sha256:abc".into();
        require_studio_digest(&pinned, ImageType::Studio).expect_err("a placeholder is not a pin");
        pinned.studio_digest = apexrouter_core::config::PUBLISHED_STUDIO_DIGEST.to_owned();
        require_studio_digest(&pinned, ImageType::Studio).expect("pinned");

        // StudioH3 obeys the exact same fail-closed digest gate, independently of studio_digest.
        let h3_err = require_studio_digest(&pinned, ImageType::StudioH3)
            .expect_err("empty studio_h3_digest must fail closed");
        assert!(
            h3_err.body.message.contains("studio_h3_digest"),
            "{}",
            h3_err.body.message
        );
        pinned.studio_h3_digest =
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into();
        require_studio_digest(&pinned, ImageType::StudioH3).expect("pinned h3");
        let h3_recipe = apexrouter_core::catalog::default_studio_h3_96gb_recipe(&pinned.studio_h3);
        let apexrouter_protocol::RecipeKind::VastStudio { launch, .. } = h3_recipe.kind else {
            panic!("expected VastStudio");
        };
        let c = studio_to_container(&launch, &pinned);
        assert_eq!(c.image_type, ImageType::StudioH3);
        assert_eq!(c.runtime, apexrouter_protocol::ContainerRuntime::Vllm);
        assert!(c.image.ends_with(&pinned.studio_h3_digest));
    }

    #[test]
    fn barrier_counts_http_answers_and_vram_alerts_as_ready() {
        assert!(service_has_answered(&ServiceLiveness::Ready));
        assert!(service_has_answered(&ServiceLiveness::ExceedsReservation {
            observed_mb: 24_000,
            reserved_mb: 23_000,
        }));
        assert!(!service_has_answered(&ServiceLiveness::Unknown));
        assert!(!service_has_answered(&ServiceLiveness::Starting {
            detail: None
        }));
        assert!(liveness_progress(
            Some(&ServiceLiveness::Starting {
                detail: Some("connection refused".into())
            }),
            &ServiceLiveness::Starting {
                detail: Some("http 503".into())
            }
        ));
        assert!(!liveness_progress(
            Some(&ServiceLiveness::Starting {
                detail: Some("connection refused".into())
            }),
            &ServiceLiveness::Starting {
                detail: Some("connection refused".into())
            }
        ));
    }

    #[tokio::test]
    async fn empty_studio_json_drops_ghost_studio_routes() {
        use crate::api::testkit::{app, test_config};
        use apexrouter_protocol::{
            BackendSelector, ModelRoute, RetryPolicy, RouteFile, RouteFilter, RouteTarget, Strategy,
        };
        let state = app(test_config());
        let file = RouteFile {
            schema_version: 1,
            default_alias: Alias::parse("auto").expect("alias"),
            routes: vec![ModelRoute {
                alias: Alias::parse("studio-llm").expect("alias"),
                targets: vec![RouteTarget {
                    backend: BackendSelector::Id(BackendId::parse("vast-1").expect("id")),
                    model: None,
                    weight: 1,
                }],
                strategy: Strategy::FirstHealthy,
                filter: RouteFilter::default(),
                retry: RetryPolicy::default(),
                is_default: false,
                description: None,
            }],
        };
        state.store.save_routes(&file).expect("save");
        drop_orphan_studio_routes(&state).expect("drop");
        let kept = state.store.load_routes().expect("load");
        assert!(
            kept.routes
                .iter()
                .all(|r| !r.alias.as_str().starts_with("studio-")),
            "{:?}",
            kept.routes
        );
    }

    #[tokio::test]
    async fn get_v1_services_answers_an_empty_list() {
        use crate::api::testkit::{app, test_config};
        let state = app(test_config());
        let app = axum::Router::new()
            .merge(super::router())
            .with_state(Arc::clone(&state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let res = reqwest::Client::new()
            .get(format!("http://{addr}/v1/services"))
            .send()
            .await
            .expect("get");
        assert_eq!(res.status(), 200, "GET /v1/services must be mounted");
        let body: Vec<apexrouter_protocol::ServiceStatus> = res.json().await.expect("json");
        assert!(body.is_empty(), "{body:?}");
    }

    #[tokio::test]
    async fn unpublished_studio_image_is_409_before_any_vast_call() {
        use crate::api::testkit::{app, test_config};
        let state = app(test_config());
        let app = axum::Router::new()
            .merge(super::router())
            .with_state(Arc::clone(&state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let res = reqwest::Client::new()
            .post(format!("http://{addr}/v1/studio/up"))
            .json(&serde_json::json!({
                "confirm": true,
                "max_usd_per_hour": 1.20
            }))
            .send()
            .await
            .expect("post");
        assert_eq!(res.status(), 409, "unpublished tag must not reach rent");
        let body: serde_json::Value = res.json().await.expect("json");
        let msg = body["error"]["message"].as_str().unwrap_or_default();
        assert!(
            msg.contains("studio_digest"),
            "digest refuse must name the pin: {body}"
        );
    }

    #[tokio::test]
    async fn readiness_barrier_fails_on_idle_and_does_not_destroy() {
        use crate::api::testkit::{app, test_config};
        let state = app(test_config());
        let err = wait_for_studio_ready(
            &state,
            &[ServiceId::parse("studio-llm").expect("id")],
            Duration::from_millis(40),
            Duration::from_millis(10),
            None,
        )
        .await
        .expect_err("idle");
        assert!(err.to_string().contains("do not destroy"), "{err}");
        assert!(
            state.store.load_studio().expect("studio").is_none(),
            "barrier must not invent a studio record"
        );
    }

    #[tokio::test]
    async fn a_skulled_cheapest_offer_is_dropped_unless_explicitly_pinned() {
        use crate::api::testkit::{app, test_config};
        use apexrouter_protocol::{FavoriteHost, FavoriteVerdict, Offer, OfferSearchResult};
        let state = app(test_config());
        state
            .store
            .save_favorites(&[FavoriteHost {
                machine_id: 999,
                verdict: FavoriteVerdict::Skull,
                note: Some("containerd".into()),
                gpu_name: None,
                geolocation: None,
                added_at_unix: 0,
            }])
            .expect("favorites");
        let skull = Offer {
            id: 1,
            ask_contract_id: None,
            machine_id: Some(999),
            gpu_name: "RTX 4090".into(),
            num_gpus: 2,
            gpu_ram: 48_000,
            gpu_total_ram: 96_000,
            dph_total: 0.10,
            dph_base: None,
            storage_cost: None,
            inet_down_cost: None,
            inet_up_cost: None,
            cpu_ram: None,
            cpu_cores_effective: None,
            cpu_name: None,
            mobo_name: None,
            host_id: None,
            disk_space: None,
            cuda_max_good: None,
            driver_version: None,
            geolocation: None,
            inet_down: None,
            inet_up: None,
            reliability2: None,
            direct_port_count: None,
            static_ip: None,
            rented: None,
            rentable: None,
            dlperf: None,
            dlperf_per_dphtotal: None,
            duration: None,
            end_date: None,
            extra: serde_json::Map::new(),
        };
        let other = Offer {
            id: 2,
            machine_id: Some(140_330),
            dph_total: 1.20,
            ..skull.clone()
        };
        let mut anon = OfferSearchResult {
            offers: vec![skull.clone(), other.clone()],
            relaxations: vec![],
            queried_at_unix: 0,
            gpu_name_vocabulary: vec![],
        };
        vast::apply_favorites(&state, &mut anon, false);
        assert_eq!(
            anon.offers.iter().map(|o| o.id).collect::<Vec<_>>(),
            vec![2],
            "anonymous studio rent must drop the skull even when it is cheapest"
        );
        let mut pinned = OfferSearchResult {
            offers: vec![skull, other],
            relaxations: vec![],
            queried_at_unix: 0,
            gpu_name_vocabulary: vec![],
        };
        vast::apply_favorites(&state, &mut pinned, true);
        assert_eq!(
            pinned.offers.iter().map(|o| o.id).collect::<Vec<_>>(),
            vec![1, 2],
            "an explicit pin keeps the skull and warns"
        );
        assert!(
            pinned
                .relaxations
                .iter()
                .any(|r| r.contains("burned") && r.contains("999")),
            "{:?}",
            pinned.relaxations
        );
    }

    #[tokio::test]
    async fn a_stranger_on_a_studio_port_is_a_conflict_not_a_remap() {
        use crate::api::testkit::{app, test_config};
        use apexrouter_protocol::{ServiceHealthProbe, ServiceRecord, STUDIO_IMAGE_PORT};
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", STUDIO_IMAGE_PORT))
            .await
            .expect("bind 8812");
        let state = app(test_config());
        state
            .store
            .save_services(&[ServiceRecord {
                id: ServiceId::parse("studio-image").expect("id"),
                instance_id: InstanceId(1),
                name: "image".into(),
                runtime: ServiceRuntime::ComfyUi,
                remote_port: 8189,
                local_port: STUDIO_IMAGE_PORT,
                health: ServiceHealthProbe::ComfySystemStats,
                devices: vec!["1".into()],
                reserved_mb: 32_000,
                desired: DesiredState::Running,
                started_at_unix: 0,
            }])
            .expect("save");
        let conflicts = studio_port_conflicts(&state).expect("check");
        assert!(
            conflicts.iter().any(|(p, _)| *p == STUDIO_IMAGE_PORT),
            "{conflicts:?}"
        );
        drop(listener);
    }
}
