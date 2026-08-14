//! OWNER: studio phase 7 (cli/src/cmd/studio.rs).
//!
//! `apexrouter studio up | down | status [--json]`
//!
//! The one verb (STUDIO.md S1): up resolves wake → converge → rent. Down parks only.
//! Money paths require `--yes` and a required `--max-hourly`; status is `Need::ReadState`.

use crate::cli::StudioCmd;
use crate::cmd::Ctx;
use crate::daemon::{Need, Serving};
use crate::render;
use apexrouter_core::store::Store;
use apexrouter_protocol::{
    JobRecord, ServedBy, ServiceLiveness, ServiceStatus, StudioStatus, StudioUpPath,
    StudioUpRequest,
};

/// Run `apexrouter studio …`.
///
/// # Errors
/// A daemon that will not answer, a money verb without `--yes`, or a control-plane refusal.
pub async fn run(ctx: &Ctx, cmd: &StudioCmd) -> anyhow::Result<()> {
    match cmd {
        StudioCmd::Status { json } => {
            let serving = ctx.serving(Need::ReadState).await?;
            let (st, served_by, stale) = match &serving {
                Serving::Daemon(c) => (c.get("/v1/studio").await?, ServedBy::Daemon, false),
                Serving::Offline(store) => (offline_studio_status(store)?, ServedBy::Offline, true),
                Serving::None(_) => (
                    offline_studio_status(&Store::new(ctx.paths.clone()))?,
                    ServedBy::Offline,
                    true,
                ),
            };
            if *json {
                return render::print_json(served_by, render::now_unix(), stale, &st);
            }
            if stale {
                render::print_offline_notice();
            }
            print_status(&st);
            Ok(())
        }
        StudioCmd::Up {
            yes,
            max_hourly,
            recipe,
            machine_id,
            offer_id,
            json,
        } => {
            let client = ctx.serving(Need::Mutate).await?.into_daemon()?;
            // Probe path first so we can refuse --yes-less with the right message and so
            // the operator sees the preview before any money moves.
            let preview: StudioStatus = client.get("/v1/studio").await?;
            render::print_line(&format!(
                "studio up preview: {} (ceiling ${max_hourly:.4}/hr)",
                preview.summary
            ));
            if !*yes {
                anyhow::bail!("{}", up_needs_yes(&preview));
            }
            let body = StudioUpRequest {
                recipe_id: recipe
                    .as_deref()
                    .map(apexrouter_protocol::RecipeId::parse)
                    .transpose()
                    .map_err(|e| anyhow::anyhow!(e))?,
                confirm: true,
                max_usd_per_hour: *max_hourly,
                machine_id: *machine_id,
                offer_id: *offer_id,
            };
            let raw: serde_json::Value = client
                .post("/v1/studio/up?source=cli", &body)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if *json {
                return render::print_json(ServedBy::Daemon, render::now_unix(), false, &raw);
            }
            if let Ok(job) = serde_json::from_value::<JobRecord>(raw.clone()) {
                render::print_line(&format!(
                    "studio up started (job {} · {}) — follow with `apexrouter studio status`",
                    job.id, job.kind
                ));
            } else {
                render::print_line(&format!("studio up: {raw}"));
            }
            Ok(())
        }
        StudioCmd::Down { json } => {
            let client = ctx.serving(Need::Mutate).await?.into_daemon()?;
            let raw: serde_json::Value = client
                .post("/v1/studio/down", &serde_json::json!({}))
                .await?;
            if *json {
                return render::print_json(ServedBy::Daemon, render::now_unix(), false, &raw);
            }
            let id = raw
                .get("instance_id")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let weekly = raw
                .get("weekly_disk_usd")
                .and_then(serde_json::Value::as_f64);
            render::print_line(&format!(
                "studio parked (instance {id}){}",
                weekly
                    .map(|w| format!(" — disk held at ~${w:.2}/week"))
                    .unwrap_or_default()
            ));
            render::print_line("wake with: apexrouter studio up --yes --max-hourly N");
            Ok(())
        }
    }
}

/// Assemble a [`StudioStatus`] from `$STATE` alone. Phase, dph and probes are absent;
/// `next_up_path` is conservative (Rent if no manifest, Converge if one exists — we cannot
/// see the fleet, and must not claim a spending Wake).
///
/// # Errors
/// A `$STATE` read failure.
fn offline_studio_status(store: &Store) -> anyhow::Result<StudioStatus> {
    let (studio, all_services, tunnels) = store.with_state_lock_shared(|| {
        Ok((
            store.load_studio()?,
            store.load_services()?,
            store.load_tunnels()?,
        ))
    })?;
    let services: Vec<_> = match &studio {
        Some(st) => all_services
            .into_iter()
            .filter(|svc| svc.instance_id == st.instance_id)
            .collect(),
        None => all_services,
    };
    let tunnels: Vec<_> = tunnels
        .into_iter()
        .filter(|t| {
            studio
                .as_ref()
                .is_some_and(|st| t.spec.instance_id == st.instance_id)
        })
        .collect();
    let service_status = services
        .iter()
        .map(|r| ServiceStatus {
            record: r.clone(),
            liveness: ServiceLiveness::Unknown,
            observed_vram_mb: None,
            last_probe_unix: 0,
        })
        .collect();
    let (next_up_path, summary) = match &studio {
        None => (
            StudioUpPath::Rent,
            "no studio recorded — `studio up` will rent (offline: start the daemon for live probes)"
                .to_owned(),
        ),
        Some(st) => (
            StudioUpPath::Converge,
            format!(
                "studio names instance {} — phase unknown offline; start the daemon for live probes",
                st.instance_id
            ),
        ),
    };
    Ok(StudioStatus {
        studio,
        services,
        service_status,
        tunnels,
        instance_phase: None,
        dph_total: None,
        next_up_path,
        summary,
    })
}

fn up_needs_yes(st: &StudioStatus) -> String {
    match st.next_up_path {
        StudioUpPath::Wake => format!("{} — re-run with --yes --max-hourly N", st.summary),
        StudioUpPath::Rent => format!(
            "{} — re-run with --yes --max-hourly N (daemon ceiling still applies)",
            st.summary
        ),
        StudioUpPath::Converge => {
            format!("{} — re-run with --yes to converge tunnels", st.summary)
        }
    }
}

fn print_status(st: &StudioStatus) {
    render::print_line(&st.summary);
    render::print_line(&format!("next up path: {:?}", st.next_up_path));
    if let Some(studio) = &st.studio {
        render::print_line(&format!(
            "instance {}  machine {}  recipe {}",
            studio.instance_id,
            studio
                .machine_id
                .map(|m| m.to_string())
                .unwrap_or_else(|| "-".into()),
            studio
                .recipe_id
                .as_ref()
                .map(|r| r.as_str().to_string())
                .unwrap_or_else(|| "-".into())
        ));
    }
    if let Some(phase) = &st.instance_phase {
        render::print_line(&format!("phase: {phase:?}"));
    }
    if let Some(dph) = st.dph_total {
        render::print_line(&format!("dph: ${dph:.4}/hr"));
    }
    if !st.services.is_empty() {
        render::print_table(
            &[
                "SERVICE",
                "RUNTIME",
                "LOCAL",
                "REMOTE",
                "RESERVED_MB",
                "DESIRED",
            ],
            st.services
                .iter()
                .map(|s| {
                    vec![
                        s.name.clone(),
                        format!("{:?}", s.runtime),
                        s.local_port.to_string(),
                        s.remote_port.to_string(),
                        s.reserved_mb.to_string(),
                        format!("{:?}", s.desired),
                    ]
                })
                .collect(),
        );
    }
    if !st.tunnels.is_empty() {
        render::print_table(
            &["UP", "LOCAL", "REMOTE", "RESTARTS"],
            st.tunnels
                .iter()
                .map(|t| {
                    vec![
                        if t.up { "yes" } else { "no" }.into(),
                        t.spec.local_port.to_string(),
                        t.spec.remote_port.to_string(),
                        t.restarts.to_string(),
                    ]
                })
                .collect(),
        );
    }
    for ss in &st.service_status {
        render::print_line(&format!(
            "  probe {}: {:?}{}",
            ss.record.name,
            ss.liveness,
            ss.observed_vram_mb
                .map(|m| format!(" ({m} MiB)"))
                .unwrap_or_default()
        ));
    }
}
