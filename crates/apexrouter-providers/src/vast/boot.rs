//! OWNER: unit P-04 (providers/src/vast/{rent,boot,stall}.rs). Do not edit outside that
//! unit.
//!
//! The boot watchdog. Polls no faster than `[providers.vast] poll_min_ms` (vast publishes no
//! rate limits), treats `exited | offline | unknown` as **terminal** — they never recover —
//! and auto-destroys a wedged instance at `max_boot_secs`.
//!
//! ## Why a watchdog at all
//!
//! A container that never reaches `running` still bills. `$3.34/hr` wedged overnight is the
//! whole account. So the deadline is not advisory: when it expires the instance is destroyed,
//! and if the destroy call itself fails that is a **`Critical`** alert carrying the exact
//! command a human must run, because at that point only a human can stop the meter.
//!
//! ## What "terminal" means
//!
//! `VastInstance::is_terminal` is `exited | offline | unknown`. Those never recover, so the
//! loop returns immediately rather than paying for another `max_boot_secs` of polling. Every
//! *other* unrecognised status is `Provisioning`, never `Failed`: a status vast added last
//! Tuesday is not evidence that a box we are paying for is dead.
//!
//! ## Pacing
//!
//! The gap between two instance polls is never shorter than `poll_min_ms`, measured from the
//! start of one poll to the start of the next, so a slow API response stretches the interval
//! rather than compressing it. The deadline is evaluated *after* the pacing sleep, so the
//! watchdog can fire up to one poll interval late — late is a bounded cost, and polling
//! faster than the floor to be punctual is how you get rate-limited by an API that publishes
//! no limits.

use super::api::VastApi;
use super::rent::backend_id;
use apexrouter_core::error::Result;
use apexrouter_protocol::{AlertLevel, BootPhase, Event, InstanceId, LogSource};
use std::time::Duration;
use tokio::sync::broadcast;
// tokio's clock, not std's: `start_paused` tests advance this one, and in production the two
// are the same monotonic reading.
use tokio::time::Instant;

/// The polling floor used by [`watch_boot`], mirroring `VastCfg::default().poll_min_ms`.
///
/// [`watch_boot`]'s published signature carries no config, so it uses the shipped default; a
/// daemon holding a [`apexrouter_core::config::VastCfg`] should call [`watch_boot_every`]
/// with the operator's value instead. A unit test asserts the two numbers have not drifted.
pub const DEFAULT_POLL_MIN_MS: u64 = 5_000;

/// How long an **identical, fatal-looking** `status_msg` may repeat — with no phase advance —
/// before the boot is called dead and the watchdog stops the meter.
///
/// The R1 lemon sat in `loading/pulling` for the whole boot budget while `status_msg` carried
/// the containerd I/O error the vast dashboard was showing all along; `vast ls`/`watch`
/// showed "pending" and the operator paid to wait (GARDEN-RUNS.md). Two minutes of the same
/// error is a verdict; a *changing* message ("retrying 2/5…") resets the clock, so a host
/// that is genuinely recovering is never shot mid-retry.
pub const FATAL_STATUS_SECS: u64 = 120;

/// However low `poll_min_ms` is configured, never poll faster than this. Vast publishes no
/// rate-limit headers, so the only safe policy is a floor we choose ourselves.
pub const POLL_FLOOR_MS: u64 = 250;

/// Drive one instance's boot state machine to a terminal phase, broadcasting each transition.
///
/// Returns the phase the machine ended in: [`BootPhase::Healthy`] when it came up,
/// [`BootPhase::Destroyed`] when the instance vanished from the fleet, or
/// [`BootPhase::Failed`] when vast reported a terminal status or the watchdog expired. A
/// wedged instance is **destroyed** at `max_secs`, because a box that never boots still bills.
///
/// Polling errors are not fatal: an unreachable API is a reason to retry until the deadline,
/// never a reason to conclude anything about a machine that is currently charging money.
pub async fn watch_boot(
    api: &dyn VastApi,
    id: InstanceId,
    max_secs: u64,
    tx: &broadcast::Sender<Event>,
) -> Result<BootPhase> {
    watch_boot_every(api, id, max_secs, DEFAULT_POLL_MIN_MS, tx).await
}

/// What the watchdog does when the boot budget expires.
///
/// Ordinary rent uses [`WatchdogExpire::Destroy`] (D10: a wedged create still bills).
/// Studio uses [`WatchdogExpire::Repark`] — S9 forbids auto-destroy of a paid studio box
/// (audit F014).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum WatchdogExpire {
    /// `api.destroy` — the published [`watch_boot`] path.
    Destroy,
    /// `set_target_state(false)` — GPUs off, disk held. Studio only.
    Repark,
}

/// [`watch_boot`] with the operator's configured `[providers.vast] poll_min_ms`.
///
/// This is the form the daemon uses; [`watch_boot`] is the published signature and delegates
/// here with [`DEFAULT_POLL_MIN_MS`].
pub async fn watch_boot_every(
    api: &dyn VastApi,
    id: InstanceId,
    max_secs: u64,
    poll_min_ms: u64,
    tx: &broadcast::Sender<Event>,
) -> Result<BootPhase> {
    watch_boot_on_expire(api, id, max_secs, poll_min_ms, tx, WatchdogExpire::Destroy).await
}

/// [`watch_boot_every`] with an explicit expire policy.
///
/// Studio must pass [`WatchdogExpire::Repark`]. Everyone else keeps Destroy.
pub async fn watch_boot_on_expire(
    api: &dyn VastApi,
    id: InstanceId,
    max_secs: u64,
    poll_min_ms: u64,
    tx: &broadcast::Sender<Event>,
    on_expire: WatchdogExpire,
) -> Result<BootPhase> {
    let poll = Duration::from_millis(poll_min_ms.max(POLL_FLOOR_MS));
    let deadline = Instant::now() + Duration::from_secs(max_secs);
    let mut last: Option<BootPhase> = None;
    let mut consecutive_errors: u32 = 0;
    // The truth channel: when an *identical* fatal-looking status line repeats past
    // [`FATAL_STATUS_SECS`] with the boot not advancing, the box is dead, not pending.
    let mut fatal_note: Option<(String, Instant)> = None;
    let mut last_note: Option<String> = None;

    loop {
        let polled_at = Instant::now();

        match api.instance(id).await {
            Ok(Some(inst)) => {
                consecutive_errors = 0;
                let phase = inst.phase();
                let note = inst.status_note();
                if last.as_ref() != Some(&phase) {
                    emit_phase(tx, id, &phase, note.clone());
                    last = Some(phase.clone());
                } else if note.is_some() && note != last_note {
                    // Same phase, new words: stream them. This is the line the dashboard
                    // shows and our surfaces historically did not.
                    let _ = tx.send(Event::LogLine {
                        source: LogSource::Instance { id },
                        line: note.clone().unwrap_or_default(),
                    });
                }
                last_note = note.clone();

                // `exited | offline | unknown` never recover. Stop paying to watch.
                if inst.is_terminal() {
                    let _ = tx.send(Event::Alert {
                        level: AlertLevel::Serious,
                        message: format!(
                            "vast instance {} reported `{}` and will not recover",
                            id.0,
                            inst.actual_status.as_deref().unwrap_or("terminal")
                        ),
                        action: Some(format!("apexrouter vast destroy {} --yes", id.0)),
                        id: format!("vast.terminal.{}", id.0),
                    });
                    return Ok(phase);
                }
                if matches!(
                    phase,
                    BootPhase::Healthy | BootPhase::Parked | BootPhase::Destroyed
                ) {
                    return Ok(phase);
                }

                // The fatal-status clock: starts when a fatal-looking line appears, resets
                // when the line *changes* (a retry counter is progress) or stops looking
                // fatal. A healthy or advancing box never reaches the expiry above.
                if inst.status_looks_fatal() {
                    match (&fatal_note, &note) {
                        (Some((seen, since)), Some(now)) if seen == now => {
                            if since.elapsed() >= Duration::from_secs(FATAL_STATUS_SECS) {
                                return expire(
                                    api,
                                    id,
                                    format!(
                                        "the host reported the same error for \
                                         {FATAL_STATUS_SECS}s while the boot made no \
                                         progress: {now}"
                                    ),
                                    tx,
                                    on_expire,
                                )
                                .await;
                            }
                        }
                        _ => fatal_note = note.clone().map(|n| (n, Instant::now())),
                    }
                } else {
                    fatal_note = None;
                }
            }
            // Gone from the fleet: somebody else destroyed it, or it never existed.
            Ok(None) => {
                emit_phase(tx, id, &BootPhase::Destroyed, None);
                return Ok(BootPhase::Destroyed);
            }
            Err(e) => {
                consecutive_errors = consecutive_errors.saturating_add(1);
                tracing::warn!(
                    instance = id.0,
                    attempts = consecutive_errors,
                    error = %e,
                    "vast poll failed; the instance is still billing, so we keep watching"
                );
                let _ = tx.send(Event::LogLine {
                    source: LogSource::Instance { id },
                    line: format!("vast API unreachable ({e}); retrying"),
                });
            }
        }

        // Pace from the start of the poll, so a slow response stretches the gap instead of
        // compressing the next one.
        let elapsed = polled_at.elapsed();
        if elapsed < poll {
            tokio::time::sleep(poll - elapsed).await;
        }

        if Instant::now() >= deadline {
            return expire(
                api,
                id,
                format!("not healthy after {max_secs}s"),
                tx,
                on_expire,
            )
            .await;
        }
    }
}

/// The watchdog gave up — deadline expired, or the host repeated the same fatal status
/// while the boot made no progress.
///
/// [`WatchdogExpire::Destroy`] stops the meter. A destroy that fails is the one case
/// where software cannot stop it, so that is a `Critical` alert carrying the command a
/// human has to run. [`WatchdogExpire::Repark`] releases the GPUs and keeps the disk
/// (studio / S9).
async fn expire(
    api: &dyn VastApi,
    id: InstanceId,
    why: String,
    tx: &broadcast::Sender<Event>,
    on_expire: WatchdogExpire,
) -> Result<BootPhase> {
    let reason = match on_expire {
        WatchdogExpire::Destroy => expire_destroy(api, id, &why, tx).await,
        WatchdogExpire::Repark => expire_repark(api, id, &why, tx).await,
    };

    let phase = BootPhase::Failed { reason };
    emit_phase(tx, id, &phase, None);
    Ok(phase)
}

async fn expire_destroy(
    api: &dyn VastApi,
    id: InstanceId,
    why: &str,
    tx: &broadcast::Sender<Event>,
) -> String {
    tracing::warn!(
        instance = id.0,
        why,
        "boot watchdog expired; destroying the instance so it stops billing"
    );
    match api.destroy(id).await {
        Ok(()) => {
            let _ = tx.send(Event::Alert {
                level: AlertLevel::Serious,
                message: format!(
                    "vast instance {} never became healthy ({why}) and was destroyed",
                    id.0
                ),
                action: None,
                id: format!("vast.watchdog.{}", id.0),
            });
            format!("boot watchdog: {why}; the instance was destroyed")
        }
        Err(e) => {
            let _ = tx.send(Event::Alert {
                level: AlertLevel::Critical,
                message: format!(
                    "vast instance {} is wedged and the destroy call FAILED ({e}) — \
                     it is still billing",
                    id.0
                ),
                action: Some(format!("apexrouter vast destroy {} --yes", id.0)),
                id: format!("vast.watchdog.{}", id.0),
            });
            format!(
                "boot watchdog: {why} and the destroy call failed ({e}); the instance may \
                 still be billing"
            )
        }
    }
}

async fn expire_repark(
    api: &dyn VastApi,
    id: InstanceId,
    why: &str,
    tx: &broadcast::Sender<Event>,
) -> String {
    tracing::warn!(
        instance = id.0,
        why,
        "boot watchdog expired; re-parking so the GPUs stop billing (studio must not auto-destroy)"
    );
    match api.set_target_state(id, false).await {
        Ok(()) => {
            let _ = tx.send(Event::Alert {
                level: AlertLevel::Serious,
                message: format!(
                    "vast instance {} never became healthy ({why}) and was parked — \
                     disk is still held; destroy it by hand if you mean to stop storage billing",
                    id.0
                ),
                action: Some(format!("apexrouter vast destroy {} --yes", id.0)),
                id: format!("vast.watchdog.{}", id.0),
            });
            format!("boot watchdog: {why}; the instance was parked")
        }
        Err(e) => {
            let _ = tx.send(Event::Alert {
                level: AlertLevel::Critical,
                message: format!(
                    "vast instance {} is wedged and the re-park call FAILED ({e}) — \
                     it may start billing when GPUs free up",
                    id.0
                ),
                action: Some(format!(
                    "apexrouter vast park {0} ; apexrouter vast destroy {0} --yes",
                    id.0
                )),
                id: format!("vast.watchdog.{}", id.0),
            });
            format!(
                "boot watchdog: {why} and the re-park call failed ({e}); the instance may \
                 still be armed"
            )
        }
    }
}

/// Broadcast one boot transition. Best effort: nobody listening is not an error.
fn emit_phase(
    tx: &broadcast::Sender<Event>,
    id: InstanceId,
    phase: &BootPhase,
    line: Option<String>,
) {
    if let Ok(backend) = backend_id(id) {
        let _ = tx.send(Event::BootProgress {
            backend,
            phase: phase.clone(),
            line,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vast::rent::tests::MockVast;
    use apexrouter_core::config::VastCfg;

    fn channel() -> (broadcast::Sender<Event>, broadcast::Receiver<Event>) {
        broadcast::channel(64)
    }

    fn phases(rx: &mut broadcast::Receiver<Event>) -> Vec<BootPhase> {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let Event::BootProgress { phase, .. } = ev {
                out.push(phase);
            }
        }
        out
    }

    #[test]
    fn the_default_poll_floor_matches_the_shipped_config() {
        assert_eq!(DEFAULT_POLL_MIN_MS, VastCfg::default().poll_min_ms);
    }

    #[tokio::test(start_paused = true)]
    async fn a_healthy_boot_reports_every_transition_once() {
        let api = MockVast::new().with_statuses(&[
            Some("created"),
            Some("created"),
            Some("loading"),
            Some("running"),
        ]);
        let (tx, mut rx) = channel();

        let phase = watch_boot_every(&api, InstanceId(7), 600, 5_000, &tx)
            .await
            .expect("watch");
        assert_eq!(phase, BootPhase::Healthy);
        assert_eq!(
            phases(&mut rx),
            vec![
                BootPhase::Provisioning,
                BootPhase::Pulling,
                BootPhase::Healthy
            ],
            "a repeated status must not re-broadcast"
        );
        assert!(!api.destroyed(), "a healthy boot must never be destroyed");
    }

    #[tokio::test(start_paused = true)]
    async fn it_never_polls_faster_than_the_configured_floor() {
        let api = MockVast::new().with_statuses(&[
            Some("created"),
            Some("created"),
            Some("created"),
            Some("running"),
        ]);
        let (tx, _rx) = channel();

        watch_boot_every(&api, InstanceId(7), 3_600, 5_000, &tx)
            .await
            .expect("watch");

        let gaps = api.poll_gaps();
        assert_eq!(gaps.len(), 3, "four polls means three gaps");
        for gap in gaps {
            assert!(
                gap >= Duration::from_millis(5_000),
                "polled after only {gap:?}, faster than poll_min_ms"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_terminal_status_stops_the_loop_at_once() {
        for terminal in ["exited", "offline", "unknown"] {
            let api = MockVast::new().with_statuses(&[Some("created"), Some(terminal)]);
            let (tx, mut rx) = channel();

            let phase = watch_boot_every(&api, InstanceId(7), 86_400, 1_000, &tx)
                .await
                .expect("watch");
            assert!(
                matches!(phase, BootPhase::Failed { .. }),
                "{terminal} -> {phase:?}"
            );
            assert_eq!(api.instance_calls(), 2, "{terminal} kept polling");
            assert!(
                !api.destroyed(),
                "{terminal} is already dead; destroying it is not this loop's call"
            );

            let alerts = std::iter::from_fn(|| rx.try_recv().ok())
                .filter(|e| matches!(e, Event::Alert { .. }))
                .count();
            assert_eq!(alerts, 1, "{terminal} must raise exactly one alert");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_instance_that_vanished_reads_as_destroyed() {
        let api = MockVast::new().with_statuses(&[None]);
        let (tx, mut rx) = channel();

        let phase = watch_boot_every(&api, InstanceId(7), 600, 1_000, &tx)
            .await
            .expect("watch");
        assert_eq!(phase, BootPhase::Destroyed);
        assert_eq!(phases(&mut rx), vec![BootPhase::Destroyed]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_wedged_instance_is_destroyed_at_the_deadline() {
        // Never leaves `created`.
        let api = MockVast::new().stuck(Some("created"));
        let (tx, mut rx) = channel();

        let phase = watch_boot_every(&api, InstanceId(7), 30, 5_000, &tx)
            .await
            .expect("watch");

        match &phase {
            BootPhase::Failed { reason } => {
                assert!(reason.contains("watchdog"), "{reason}");
                assert!(reason.contains("destroyed"), "{reason}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert!(api.destroyed(), "the watchdog must stop the meter");

        let levels: Vec<AlertLevel> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|e| match e {
                Event::Alert { level, .. } => Some(level),
                _ => None,
            })
            .collect();
        assert_eq!(levels, vec![AlertLevel::Serious]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_studio_watchdog_re_parks_instead_of_destroying() {
        let api = MockVast::new().stuck(Some("created"));
        let (tx, _rx) = channel();

        let phase =
            watch_boot_on_expire(&api, InstanceId(7), 30, 5_000, &tx, WatchdogExpire::Repark)
                .await
                .expect("watch");

        match &phase {
            BootPhase::Failed { reason } => {
                assert!(reason.contains("watchdog"), "{reason}");
                assert!(reason.contains("parked"), "{reason}");
                assert!(!reason.contains("destroyed"), "{reason}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert!(!api.destroyed(), "S9: studio must not auto-destroy");
        assert_eq!(api.set_state_calls(), vec![false], "GPUs released");
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_destroy_at_the_deadline_is_a_critical_alert_with_the_command() {
        let api = MockVast::new().stuck(Some("created")).destroy_fails();
        let (tx, mut rx) = channel();

        let phase = watch_boot_every(&api, InstanceId(41), 20, 5_000, &tx)
            .await
            .expect("watch");
        match &phase {
            BootPhase::Failed { reason } => {
                assert!(reason.contains("still be billing"), "{reason}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }

        let alert = std::iter::from_fn(|| rx.try_recv().ok())
            .find_map(|e| match e {
                Event::Alert {
                    level,
                    action,
                    message,
                    ..
                } => Some((level, action, message)),
                _ => None,
            })
            .expect("an alert");
        assert_eq!(alert.0, AlertLevel::Critical);
        assert_eq!(
            alert.1.as_deref(),
            Some("apexrouter vast destroy 41 --yes"),
            "a human must be told the exact command"
        );
        assert!(alert.2.contains("still billing"), "{}", alert.2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_repeating_fatal_status_msg_is_death_not_pending() {
        // The R1 lemon: `loading` forever, the containerd error sitting in status_msg the
        // whole time. The old watcher paid the full boot budget to learn nothing.
        let api = MockVast::new()
            .stuck(Some("loading"))
            .with_msg_script(&[Some(
                "error creating task for container: input/output error",
            )]);
        let (tx, mut rx) = channel();

        // Budget far above FATAL_STATUS_SECS: the *status verdict* must fire, not the
        // deadline.
        let phase = watch_boot_every(&api, InstanceId(7), 3_600, 5_000, &tx)
            .await
            .expect("watch");
        match &phase {
            BootPhase::Failed { reason } => {
                assert!(reason.contains("input/output error"), "{reason}");
                assert!(reason.contains("no progress"), "{reason}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert!(api.destroyed(), "a provably dead boot must stop the meter");
        // Well before the 3600 s deadline: ~FATAL_STATUS_SECS of polls plus slack.
        assert!(
            api.instance_calls() <= (FATAL_STATUS_SECS / 5 + 3) as usize,
            "took {} polls",
            api.instance_calls()
        );

        let alerts: Vec<AlertLevel> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|e| match e {
                Event::Alert { level, .. } => Some(level),
                _ => None,
            })
            .collect();
        assert_eq!(alerts, vec![AlertLevel::Serious]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_changing_error_message_is_a_retry_not_a_verdict() {
        // "retrying 1/5", "retrying 2/5", …: fatal-looking words, but the message keeps
        // changing — the host is making progress and must not be shot mid-retry.
        let msgs: Vec<String> = (0..40)
            .map(|n| format!("pull failed, retrying {n}/40"))
            .collect();
        let mut script: Vec<Option<&str>> = msgs.iter().map(|m| Some(m.as_str())).collect();
        script.push(None);
        let api = MockVast::new()
            .with_statuses(&{
                let mut s = vec![Some("loading"); 40];
                s.push(Some("running"));
                s
            })
            .with_msg_script(&script);
        let (tx, _rx) = channel();

        let phase = watch_boot_every(&api, InstanceId(7), 3_600, 5_000, &tx)
            .await
            .expect("watch");
        assert_eq!(phase, BootPhase::Healthy);
        assert!(
            !api.destroyed(),
            "a recovering host must never be destroyed"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_changed_status_line_streams_as_a_log_line_without_rebroadcasting_the_phase() {
        let api = MockVast::new()
            .with_statuses(&[Some("loading"), Some("loading"), Some("running")])
            .with_msg_script(&[Some("Extracting 1/9"), Some("Extracting 5/9"), None]);
        let (tx, mut rx) = channel();

        watch_boot_every(&api, InstanceId(7), 600, 5_000, &tx)
            .await
            .expect("watch");

        let mut phases = Vec::new();
        let mut lines = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            match ev {
                Event::BootProgress { phase, .. } => phases.push(phase),
                Event::LogLine { line, .. } => lines.push(line),
                _ => {}
            }
        }
        assert_eq!(
            phases,
            vec![BootPhase::Pulling, BootPhase::Healthy],
            "a new status line must not re-broadcast the phase"
        );
        assert!(
            lines.iter().any(|l| l.contains("Extracting 5/9")),
            "the changed line must stream: {lines:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_parked_instance_ends_the_watch_without_destroying_anything() {
        let api = MockVast::new().with_statuses(&[Some("created"), Some("stopped")]);
        let (tx, _rx) = channel();
        let phase = watch_boot_every(&api, InstanceId(7), 600, 5_000, &tx)
            .await
            .expect("watch");
        assert_eq!(phase, BootPhase::Parked);
        assert!(
            !api.destroyed(),
            "parked is an operator's choice, not a defect"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_polling_error_is_retried_rather_than_treated_as_a_verdict() {
        let api = MockVast::new().errors_then(2, &[Some("running")]);
        let (tx, _rx) = channel();

        let phase = watch_boot_every(&api, InstanceId(7), 600, 1_000, &tx)
            .await
            .expect("transient errors are not fatal");
        assert_eq!(phase, BootPhase::Healthy);
        assert_eq!(api.instance_calls(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unrecognised_status_is_never_read_as_failure() {
        let api = MockVast::new().stuck(Some("a-status-vast-added-tuesday"));
        let (tx, mut rx) = channel();
        // 0 s of budget: one poll still happens, then the watchdog fires.
        let phase = watch_boot_every(&api, InstanceId(7), 0, 1_000, &tx)
            .await
            .expect("watch");
        assert!(matches!(phase, BootPhase::Failed { .. }));
        assert_eq!(api.instance_calls(), 1, "at least one poll always happens");
        assert_eq!(
            phases(&mut rx).first(),
            Some(&BootPhase::Provisioning),
            "an unknown status is Provisioning, never Failed"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn watch_boot_uses_the_shipped_poll_default() {
        let api = MockVast::new().with_statuses(&[Some("created"), Some("running")]);
        let (tx, _rx) = channel();
        watch_boot(&api, InstanceId(7), 600, &tx).await.expect("ok");
        let gaps = api.poll_gaps();
        assert_eq!(gaps.len(), 1);
        assert!(
            gaps[0] >= Duration::from_millis(DEFAULT_POLL_MIN_MS),
            "{gaps:?}"
        );
    }
}
