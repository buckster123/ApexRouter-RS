# ApexRouter-RS — First-pass audit (post-studio)

**Date:** 2026-08-14
**Branch:** `audit/2026-08-14-first-pass` (cut from `main` @ `eb2b24e`)
**Scope:** Whole workspace, with extra weight on code that landed *after* the 2026-08-07 audit
**Mode:** Read-only review + live loopback probes against the already-running daemon
**Money:** No vast create / modify / destroy. No writes to `~/.vastai-gguf`.
**Method:** Four parallel specialist passes (studio/money/docker, request-path/auth, control-plane composition, core/providers/hermeticity) + orchestrator verification of every Critical/High claim against current source and the live process.

Companion: [`2026-08-14-tracker.md`](./2026-08-14-tracker.md) (packaged backlog). Predecessor: [`2026-08-07-full-repo-audit.md`](./2026-08-07-full-repo-audit.md) (packages a–c closed that day).

---

## 0. Executive summary

The 2026-08-07 audit closed the composition holes it named (proxy mutation gate, rent `dph` vs approval, single destroy path, ledger `fsync`, jobs-at-start, `register_started`, `retry_bucket`, File creds off the hot path). Those remediations **still hold** on the surfaces they patched.

What this pass found is the next instance of the same two house failure modes, now on the **studio / metrics / wake** work that shipped the same evening and has never been reviewed:

1. **Implemented, unit-tested, never composed** — `studio_budget()` / `fit()` never called from `studio up`; `TunnelSupervisor::supervise` never started; readiness barrier described in STUDIO.md S8 and absent in code; MCP/UI still describe a pre-studio daemon.
2. **Two authorities for money and “what is running”** — SpendApproval prices search-time GPU `dph` only; create then sends `disk_gb`. Studio HTTP defaults `?source=` to `Cli` (re-opens H3). The OpenAI lane is memory + `routes.json` with no `EndpointRecord`. `forget` treats a vast transport error as “not on the fleet.”

**Live, right now, on this machine:**

| Fact | Value |
|---|---|
| Daemon | `apexrouter serve --foreground` pid 605250, uptime **6d 17h** |
| CPU | **~170%** (the `/metrics` attach is eating its own `RequestFinished` events) |
| `apexrouter_requests_total{alias="studio-llm",status="200"}` | **585,658,388,496** and still climbing (~8–10 M/s with no client traffic) |
| `$STATE/studio.json` | empty (0 bytes) |
| `GET /v1/endpoints` | `[]` |
| `GET /v1/routes` | **`studio-llm` → `vast-47113540` still armed** |
| Ledger 47113540 | approved **$1.20/hr**; parked at **$2.92/hr**, **2000 GB**, **~$306.64/week** disk; then destroyed |

The 2000-vs-250 disk hole is not hypothetical. It already billed. The seed was later patched to 250 GB; the converge fallback in `launch_for` still hard-codes 2000.

**Overall grade: A− foundations (unchanged), C+ studio composition, D live `/metrics`.** The mk1 request path and the library rent path are still the disciplined product the last audit described. The week of studio/metrics/forget work re-introduced the “one-line call never written” class on a surface that spends money.

The single best sentence:

> **`Telemetry::record` must not broadcast `RequestFinished` to a subscriber whose job is to call `record` — and `SpendApproval` must price the disk the create call actually sends.**

---

## 1. Inventory

| Metric | Value |
|---|---|
| HEAD | `eb2b24e` (2026-08-07 23:30) `fix(studio): seed disk_gb 250 instead of 2000` |
| Since prior audit (`4ff55a8`) | 15 commits, +5351 / −390 across 69 files |
| New unreviewed surface | `api/studio.rs` (~873 lines), `svc_prober.rs`, `core/src/studio.rs`, `docker/studio/*`, vast forget/reconcile, `/metrics` attach, multi-tunnel foundation |
| Crates | 9 (slint still out of `default-members`) |
| Live control | `GET :2739/health` → house envelope, product `apexrouter` 0.1.0 |
| Live proxy | `GET :8888/health` → legacy LocalRouter shape |
| MCP | 24 tools, **zero** `studio_*` / park / wake / tunnel / forget |

---

## 2. Prior remediations (2026-08-07) — still hold?

| ID | Claim | Verdict | Evidence |
|---|---|---|---|
| **C1** | Proxy `mutation_gate` + `ListenerBind` | **Hold** | `lib.rs` `proxy_app` layers both. Live `POST /switch` + foreign Host/Origin → **403** (handler did not run). Hermetic test `proxy_switch_refuses_a_dns_rebinding_host` still present. |
| **H1** | Rent refuses offer `dph_total` > approval | **Hold** (GPU rate only) | `rent_resolved` compares live offer `dph_total` to approval and request ceiling (`rent.rs:366–384`). **Disk is a new hole beside it** (F002). |
| **H2** | HTTP destroy = library `destroy_within` | **Hold** for HTTP | `DELETE /v1/vast/instances/{id}` calls `destroy_within`. Residual: boot `expire()` still `api.destroy` (F014 / prior accepted D10). |
| **H3** | `?source=` cannot bypass human gate | **Hold on `/v1/vast/*`; broken on studio** | Vast defaults omitted source to `Api`. Studio defaults to `Cli` (F003). |
| **H4** | New-process start uses `register_started` | **Hold on endpoints/vast; broken on studio** | Studio converge calls `register_backend` (F004). |
| **H5** | `jobs.ensure_wired` at `build_state` | **Hold** | Still called before return. `spawn_with` persists. |
| **H6** | `retry_bucket.try_take` on retry legs | **Hold** | `handler.rs:415–423`. `PreFlight` still not `Clone`. |
| **H7** | Ledger append `fsync` | **Hold** | `ledger.rs:108–114` `write_all` then `sync_all()`. |
| **H8** | `ImplicitMulti` alert | **Hold** (not one-shot) | Emitted; no process-level dedup (L-class). |
| **H9** | File creds off request path | **Hold** for Env/File | Materialised at upsert. `Managed` / `Instance` still `None` (M-class). |
| **M3** | `/metrics` unmounted | **Closed as a mount; open as a loop** | Live 200. `PENDING` empty. Counters are physically impossible (F001). |
| **M7** | Honest route stamps | **Hold** / small residual | NoHealthy stamps the alias; reason token still hard-coded `alias`. |

Do not re-litigate H1/H2/H5–H9. The new work copied the *old* shapes (`register_backend`, default-`Cli`, disk-blind approval) onto a new noun.

---

## 3. Invariant compliance

| # | Invariant | Verdict | Notes |
|---|---|---|---|
| 1 | **One resolver** | **Pass** | Single `RoutingTable::resolve`. Handler, models-by-id, compat `active_view`, control route-test/compare/checks/prober share it. |
| 2 | **Request path never touches FS** | **Pass** on handler/attempt/relay. **Fail** on legacy `GET /providers` (still reads credential chain + routes). `/health` uptime reads `/proc`. |
| 3 | **Persisted facts, never status** | **Pass** | Endpoint/Service/Studio records hold desire + identity. Liveness computed. Studio empty JSON deserializes as none. |
| 4 | **Money safety** | **Partial fail** | Library rent: SpendApproval + reserve-before-create + `new_contract` still sound. Gaps: disk not in the ceiling (already billed); wake PUTs `target_state` before the ledger row; studio `?source=` default; `forget` on transport error; watchdog destroy still ledger-less. |
| 5 | **One XDG state dir** | **Pass** | `mirror_usage_log` default off. Docker scripts do not write `~/.vastai-gguf`. |

---

## 4. Critical findings

### F001 — `/metrics` attach re-broadcasts `RequestFinished` and livelocks the counters

**Severity:** Critical
**Confidence:** Certain (code + **live process**)
**Class:** Composition — subscriber calls a function that emits the event it is subscribed to

**Where**

- Attach: `crates/apexrouter-server/src/lib.rs` `attach_telemetry` (~299–314)
- Re-emit: `crates/apexrouter-router/src/telemetry.rs` `Telemetry::record` (~168–176)
- Same channel: `AppState` builds `Telemetry::new(tx.clone(), …)` on `state.tx`; attach subscribes to `state.tx`

**What**

`record()` calls private `observe()` **and**, if `tx.receiver_count() > 0`, sends another `Event::RequestFinished` on that same bus. `attach_telemetry` is itself a receiver (so is `api::requests::attach`), so `receiver_count()` is never zero after `build_state`. Every finish is re-observed and re-emitted until the broadcast lags.

`api::requests::attach` writes a ring and does **not** re-broadcast — the loop is specific to `Telemetry::record`. `usage.jsonl` is written from the request path, not this subscriber, and is a sane 2583 lines / 806 KB. Memory stays bounded (ring + counters). CPU does not.

**Live (2026-08-14, pid 605250, 6d 17h uptime)**

```
apexrouter_requests_total{alias="studio-llm",backend="vast-47113540",status="200"} 585658388496
apexrouter_requests_total{alias="studio-llm",backend="vast-47113540",status="404"} 702910070130
apexrouter_tokens_total{kind="prompt"} 9883969023645709
```

Two seconds later the 200-counter had moved by ~17.6 million with no client. `ps` reports **170% CPU**, 50 MB RSS. `GET /v1/studio` is `studio: null`. The ghost alias (F004) is what labelled the two records that have been spinning since the studio box died.

**Impact:** `/metrics` is a lie. Prometheus scrapes are garbage. The laptop has burned more than a core for the better part of a week. A WS client subscribed to the bus is flooded. `tok_per_s` EWMA (38.9) is equally fictional.

**Fix**

`attach_telemetry` must increment counters only. Make `observe` `pub(crate)` (or add `record_silent`) and call that. `record()`’s re-broadcast is for callers that *are* the request path, not for subscribers of the event they would emit.

Add a test: subscribe → `record` one `RequestFinished` → assert `requests_total == 1` after a yield. Today that test fails by construction.

**Do not** restart the current binary expecting a cure: counters reset, then the next real `RequestFinished` restarts the spin. Restart is CPU relief only, after a patched build.

**Priority:** P0 — ship today, then restart this daemon.

---

### F002 — `SpendApproval` is GPU-`dph` only; create sends `disk_gb`; 2000 GB already billed

**Severity:** Critical
**Confidence:** Certain (code + **this account’s ledger**)
**Class:** Two authorities — approval prices the search snapshot; create prices the disk

**Where**

- Approval / `rent_resolved`: `providers/src/vast/rent.rs` (~366–384) — compares `offer.dph_total` only
- Create payload: `providers/src/vast/api.rs` (~413) — `"disk": launch.disk_gb`
- Seed (patched): `core/src/catalog.rs:654–656` — `disk_gb: 250` with a comment that 2000 GB costs ~$1.8/hr storage
- Converge fallback (unpatched): `server/src/api/studio.rs:557` — `disk_gb: 2000`

**What**

Preview already admits storage is “charged separately” and never folds it into the ceiling. Vast’s live contract rate includes storage. A caller can pass H1 (`offer.dph_total ≤ $1.20`) and still create a 2000 GB disk that the parked row priced at **~$306.64/week**.

**Live ledger, instance 47113540, profile `studio-96gb`:**

```
seq 32 confirmed  approved_max_dph: 1.2
seq 33 parked     dph: 2.9185  assumption: "one week of held disk at the instance's storage price (2000 GB)"
                  est ~$306.64/week
seq 34–35         destroy_requested / destroyed
```

Three numbers still disagree: seed 250, `launch_for` fallback 2000, profile `min_disk_gb` 800, STUDIO.md “2 TB”.

**Impact:** The house money-leak shape, already paid. H1 is not wrong; it is incomplete. The 250 patch closed the *seed* and left the *fallback* loaded.

**Fix**

1. Before reserve/create, price `offer.dph_total` **plus** `storage_cost × disk_gb` (and treat missing storage price as refuse, not warn).
2. Refuse if that all-in rate exceeds the approval *or* `req.max_usd_per_hour`.
3. Delete the 2000 fallback; one number in seed + `launch_for` + docs.
4. Test: 250 vs 2000 changes whether a $1.20 approval may create.

**Priority:** P0 — before the next `studio up`.

---

## 5. High findings

### F003 — Studio `?source=` defaults to `Cli` (H3 regression on the new surface)

**Location:** `server/src/api/studio.rs:802–811`
**Confidence:** High

Vast’s `approval_source` maps omitted/`?source=` → `Api` (gated when `require_human_confirm`). Studio maps `_` → `ApprovalSource::Cli` (human-cleared). Aliases `web` / `slint` are also accepted. No `?approval=` grant path; `HumanConfirmationRequired` becomes a bare 409 with no parked job.

**Fix:** Share vast’s helper. Default `_` → `Api`. Add the vast-style “bare call is 409 when the flag is on” test against `POST /v1/studio/up`.

**Why:** Operators who set the flag believe agents cannot spend alone. `POST /v1/studio/up` is the most expensive verb.

---

### F004 — Studio OpenAI lane is memory + `routes.json`; ghost `studio-llm` is live

**Location:** `server/src/api/studio.rs:681`, `710`; contrast `api/vast.rs:728–744`
**Confidence:** Certain (code + live)

Vast rent writes `put_endpoint` then `register_started`. Studio `register_backend`s and `let _ = apply_routes(...)`. Local reconcile skips `EndpointSpec::Vast`. After destroy:

- Live: 0 endpoints, 0 instances, empty `studio.json`, alias **`studio-llm` → `vast-47113540`**, backend Down on `:8800`
- Metrics still increment those labels (F001’s fuel)
- `down` / vast `DELETE` never unbind the alias

This is 2026-08-07 **H4** on a new surface, plus a swallowed persist (the “optional side-effect” class).

**Fix:** One finish chain: `put_endpoint` + `register_started` + `apply_routes(...)?`. On park/destroy/forget: drop `studio-*` aliases and registry rows. Startup: if `studio.json` is empty, do not keep `studio-*` routes. Clean the live ghost by hand (`route` delete / backend remove) — this audit did not mutate state.

---

### F005 — `forget` treats a vast transport error as “not on the fleet”

**Location:** `server/src/api/vast.rs:555–573`
**Confidence:** High

```rust
if let Ok(Some(_)) = api.instance(id).await {
    return Err(ApiError::conflict(...));
}
// Err OR Ok(None) → mark_gone
```

`Ok(None)` (confirmed gone) and `Err(_)` (timeout / 5xx) both clear the ledger. A forgotten live box keeps billing and drops out of `active()`; startup reconcile will not alert on a forgotten id. The confirm text claims “vast does not list it,” which is a lie on `Err`.

**Fix:** `mark_gone` only on `Ok(None)`. `Err` → 503. Reconcile already requires `instances()` to succeed — keep that stricter than forget, not looser.

**Why:** Forgetting a live box is how a leak becomes invisible. The comment on the route says that is the thing it exists to prevent.

---

### F006 — Proxy Host allowlist is not applied to the data plane; inference POSTs skip Origin

**Location:** `server/src/auth.rs:281–284` (Read bypass); `lib.rs` `proxy_app`
**Confidence:** High (code + live)

`mutation_gate` returns immediately for `Scope::Read`. Inference POSTs and `GET /v1/models` are Read on purpose. Control-plane `authorize()` still Host-checks reads; the proxy does not.

**Live:**

| Probe | Result |
|---|---|
| `POST /switch` + `Host: evil.example.com:8888` | **403** (C1 holds) |
| `GET /v1/models` + same Host | **200**, full list |
| `GET /v1/snapshot` + foreign Host | **403** |
| `GET /metrics` + foreign Host | **200** (F018) |

A rebound page is same-origin with the evil Host, so Rule 2 never runs on `/switch` *because Rule 1 now does* — and never runs on chat because the gate never runs at all. CORS simple requests (`Content-Type: text/plain`) are delivered without preflight; the handler peeks raw bytes as JSON. The attacker does not need the response for a paid Together pin to be billed. Live snapshot: backend `together` is **Ready**.

`proxy_cors_origins` only adds ACAO on the way out. Default empty blocks *reading* JSON; it does not block *sending* a simple POST.

**Fix:** Always run `require_host_allowlist` in `mutation_gate` (same as `authorize` does for reads). Apply Rule 2 to proxy POSTs that are not same-origin, unless `Origin` is in `proxy_cors_origins`. Do not treat “inference mutates nothing this process owns” as “inference cannot spend.”

This is the C1 discipline, applied to the spend path. No exploit steps; the live `GET /v1/models` probe is enough.

---

### F007 — `GET /ws` is Read: Origin is not gated

**Location:** `lib.rs` (mounted inside `v1_routes` + `require_auth`); `auth.rs` GET → Read; `ws.rs` upgrade with no Origin check
**Confidence:** High

Control mutations correctly run `require_mutation_origin` *before* loopback bypass. `GET /ws` is Read, so only Host is checked. A page on another origin that talks to `ws://127.0.0.1:2739/ws` presents a legal Host; loopback bypass grants Admin. WebSocket is not CORS. First frame is a full `Snapshot` (backends, routes, endpoints, `credential_present`, jobs, studio, fleet), then the live `Event` stream — currently a firehose because of F001.

**Fix:** Before `on_upgrade`, require same-origin `Origin` (or an explicit allowlist). Treat `/ws` as a mutation-equivalent read of the whole rig.

---

### F008 — Fleet Wake spends without `confirmMoney`

**Location:** `ui-web/app.js:1660` vs Destroy at `:1664` and Rent via `confirmMoney`
**Confidence:** Certain

The file says nothing spends except through `confirmMoney`. Destroy and Rent do. Wake does:

`POST /v1/vast/instances/{id}/wake?confirm=true&source=web_ui`

One click resumes hourly billing. The daemon accepts `?confirm=true` from `source=web_ui` without a typed word. Park is correctly ungated (reduces spend). Slint has no park/wake UI at all.

**Fix:** Route Wake through `confirmMoney` with rate, credit, and burn-down, same as Destroy.

---

### F009 — `studio_budget()` / `fit()` never run on `studio up` (S7 claimed shipped)

**Location:** `core/src/studio.rs:35` — only callers are its own tests
**Confidence:** High

Phase 6 amendment says `studio_budget()` feeds `fit()` for the LLM remainder. `rg studio_budget` hits only that file. Rent/converge never plan VRAM. Seed `llm.reserved_mb = 0` and `fit: None`. Live catalog was hand-set to `N_GPU_LAYERS=999` / `CTX=65536` — the operator, not the solver.

**Fix:** On rent, `studio_budget(caps, services, HEADROOM)` → `fit()` for each OpenAI service; persist the plan. Test that GPU0 remainder is what `fit()` sees.

**Why:** Classic “implemented, unit-tested, never composed.” A 27B on GPU0 next to Wan can OOM the thinker while the box bills.

---

### F010 — `TunnelSupervisor::supervise` is never started

**Location:** `providers/src/ssh.rs:488–496` (loop exists); `server/src/lib.rs:188–196` (`install_tunnels` stores `Arc<dyn Tunnels>`); trait exposes `up`/`down` only
**Confidence:** High

The reconnect loop is spawned **only in `ssh.rs` tests**. The server cannot start `supervise` without a trait change. S4/S5 “reclaim-by-owner on daemon start” / “wake restores all forwards” have no always-on supervisor. After `systemctl --user restart`, dead forwards stay dead until someone runs `studio up` (converge).

**Fix:** Spawn `supervise` next to `svc_prober`. Extend `Tunnels` or hold the concrete type. Test that a persisted down tunnel is re-upped without a handler call.

---

### F011 — Readiness barrier not implemented; `Healthy` is treated as the finish line

**Location:** `server/src/api/studio.rs:394–447`; STUDIO.md S8
**Confidence:** High

S8: the job is 100% only when every service answers; container `Healthy` is **not** the finish; the barrier never destroys. Shipped `studio.rent` does `watch_boot` → if not `Healthy`, bail → `converge` → **100%**. No wait on `/v1/models` or `/system_stats`. `svc_prober` comment says the barrier “consumes the same status cache” — nothing does.

**Fix:** After tunnels, poll `ServiceStatusCache` with a no-progress deadline (HTTP state change **or** pid alive). Partial resurrection fails the job loudly; do not destroy.

**Why:** `studio up` can return success while Comfy is still importing torch. Operators will send paid work into a dead lane.

---

### F012 — Studio rent skips `apply_favorites` (★/☠)

**Location:** `server/src/api/studio.rs` `resolve_studio_offer` vs `api/vast.rs` search
**Confidence:** High

S1: “favorites ★/skull guard applies.” HTTP `POST /v1/vast/offers/search` calls `apply_favorites`. Studio `search_unified` and takes `pool[0]`. No `favorites.json`. A burned host that relists cheapest can be auto-rented.

**Fix:** Call the same `apply_favorites`. Refuse ☠ on anonymous studio rent.

---

### F013 — Wake bills before the ledger row (invariant 4)

**Location:** `providers/src/vast/rent.rs:690` then `:763`
**Confidence:** High

`set_target_state(id, true)` first; `ledger.append(Running)` only after Healthy. Crash between them: GPUs billing, ledger still `Parked`. Rent path does reserve-before-create. Wake (including `studio.wake`) does not.

**Fix:** Append `WakeRequested` / `Running` **before** the PUT, same shape as `DestroyRequested`.

---

### F014 — Studio rent uses boot-watchdog auto-destroy; `expire()` skips the ledger

**Location:** `server/src/api/studio.rs:410–414`; `providers/src/vast/boot.rs:206–218`; STUDIO.md S9
**Confidence:** High

S9: “Destruction stays solely on `DELETE …?confirm=true` — nothing in the studio surface auto-destroys.” `studio.rent` calls `watch_boot` → `expire()` → `api.destroy` with no `DestroyRequested`/`Destroyed`. D10 (2026-08-07) carved this out for ordinary rent. S9 is later and stricter for studio.

A slow Comfy import (minutes, S8) can look “not Healthy” and consume the boot budget.

**Fix:** Amend S9 **or** studio-watch to re-park (wake’s doctrine) and alert, never destroy. If destroy stays, it must go through `destroy_within`. Either way, `expire()` should not skip the ledger.

---

### F015 — Seed cannot start the LLM; default image is unpublished

**Location:** `core/src/catalog.rs:651–668`; `docker/studio/studio.sh:148`; `docs/STUDIO.md` (“Not yet built/pushed”); live `ghcr.io/buckster123/vastai-studio:cu128` unauth HEAD **401**
**Confidence:** High

Seed env is `HOST`, `MODEL_SOURCE=hf`, `STUDIO_SERVICES`. No `MODEL_REPO`, `MODEL_QUANT`, `STUDIO_FETCH_FILES`. `start_llm` does `: "${MODEL_REPO:?...}"` and dies. `ensure_studio_seeds` leaves existing rows, so a hand-edited live catalog will never repair a fresh `$STATE`.

**Fix:** Put the measured R3 filenames in the seed (or fail validation if missing). Do not rent `ImageType::Studio` until a digest exists; doctor check; pin the digest in config.

**Why:** `studio up --yes` bills a box whose `onstart` cannot start the thinker; F014 may then destroy it.

---

## 6. Medium findings

| ID | Issue | Confidence |
|---|---|---|
| **F016** | Studio money errors do not park an approval job / no `?approval=` (vast does). | High |
| **F017** | Studio is REST+CLI+OpenAPI only. MCP: 24 tools, no `apexrouter_studio_*` / park / wake / tunnel / forget. UI: no `PANELS` entry, no `StudioChanged` handler. `API.md` silent. ARCHITECTURE §6.2/§7/§10 omit studio. Phase 7 over-claims the barrier. | Certain |
| **F018** | `/metrics` is `is_public` and skips Host. Live foreign Host → 200. Keep bearer-free for loopback scrapers; still run the allowlist. | High |
| **F019** | `Managed` / `Instance` credentials never land on `LiveBackend` (H9 residual). `/switch` and public-vast constructors produce a description the request path cannot use. Live Together happens to be `Env`. | High |
| **F020** | Legacy `GET /providers` still does filesystem I/O on the proxy (credential chain, including `~/.vastai-gguf/config.toml` when legacy-read is on). Scope::Read, so F006’s Host skip applies. | High |
| **F021** | Together credential authority is split: snapshot `credential_present` from File `~/.vastai-gguf/config.toml`; backend materialised from `TOGETHER_API_KEY`. Rotate one and the dashboard lies. | High (live snapshot) |
| **F022** | `studio down` swallows persist errors (`let _ =` on tunnels/services/studio) and does not unbind aliases (pairs with F004). | High |
| **F023** | Reconcile `mark_gone`s every unlinked reservation; `instances()` is one unpaginated GET. Startup `reconcile_ledger_once` is alert-only (good). Confirmed-path reconcile is not. | Med |
| **F024** | Wake skips the live-rate check when `dph_total` is `None`; HTTP/studio substitute the ceiling and then skip. | High |
| **F025** | `parse_comfy_vram` sums `total - free` across every device — ROCm-class inverted-reading risk, and a dual-GPU `/system_stats` false `ExceedsReservation`. | High |
| **F026** | `svc_prober`: connect error → `Starting` forever; no pid-file probe (S8). | High |
| **F027** | `apexrouter studio status` uses `Need::Mutate` and will autostart the daemon. Comment says status is free. | High |
| **F028** | ARCHITECTURE §6.2 still prints `GET /metrics [NOT MOUNTED YET]` and “one path above is not registered — `/metrics`.” §4.5 already says it is mounted. Same class of lie that hid Stage 4/5 404s. | Certain |
| **F029** | Three control-plane error envelopes: `ErrorEnvelope` (`kind`), auth `{"ok":false,"error":"<string>"}`, `control_not_found` uses `type` not `kind`. Live `GET /v1/no-such` is the `type` body. | Certain |
| **F030** | Docker: unpinned `nvidia/cuda:12.8.0-runtime-ubuntu24.04`; pip ranges; GHA retags floating `:cu128`; `install-custom-nodes.sh` `|| true`; `studio.sh` GGUF globs vs S6 “exact filenames”; `MODEL_SOURCE` defaults `modelscope` (script) / `hf` (seed) / `modelscope` (README). | High |
| **F031** | Studio ports 8811/8812 are skipped on allocate, not reclaimed on start (S5). Combined with F010, nothing brings studio forwards back. | High |
| **F032** | S9 idle “park it” alert (Comfy `/queue` + zero proxy requests) is not shipped. | High |
| **F033** | `GET /v1/services` is described in `svc_prober` (“for later”) and is live **404**. Folded into `GET /v1/studio` only. | High |

---

## 7. Low / nits / accepted charter risks

| ID | Issue |
|---|---|
| **F034** | `ImplicitMulti` alert is not one-shot in-process; quiet if nobody is subscribed (no `tracing::warn`). |
| **F035** | NoHealthy stamp reason is always `alias`; park records use `park_reason` and are more honest. |
| **F036** | Anthropic top-level `thinking` (budget) is dropped, not refused. Content `thinking` blocks are a loud 400; `count_tokens` is 501 (live). Docs/skill say thinking is 501. |
| **F037** | Dead knobs: `outbound_headers` extra allowlist always `&[]`; `capture_bodies` parsed and shown in Slint, never applied. `request_usage` is an honest tombstone. |
| **F038** | Ledger `append` still O(n) full scan under exclusive flock for seq (prior M10). |
| **F039** | Usage log still no `fsync` (prior M11). Honesty, not billing-leak class. |
| **F040** | Production `expect` on seed ids: `api/studio.rs:291`, `protocol/src/studio.rs:332`, `records.last().expect` at `studio.rs:615`. House rule. |
| **F041** | Legacy usage rows with `estimated: None` render as `Metered`. |
| **F042** | `providers/src/checks.rs` `ctx()` is a live-dial template (`Config::default()` + real `Paths::resolve()` + production together/vast URLs). Current Together tests inject wiremock or clear providers; the fixture is a footgun for the next test. |
| **F043** | Credit gate is still one hour of the approved rate (prior M12). Documented. |
| **F044** | D9 `legacy.traffic` doctor check still not in the registry. |
| **F045** | CLI `DEFAULT_MAX_HOURLY = 1.50` is silent; `--yes` without `--max-hourly` sends 1.50. Live rental approved 1.2 and billed 2.92 (F002). |
| **F046** | Studio offer resolve retries the same empty search; `pin_offer_id` is looked up only in the ≥40 GB pool. |
| **F047** | Studio (and HTTP vast rent) `watch_boot` ignores `[vast] poll_min_ms`; daemon form is `watch_boot_every`. |
| **F048** | Slint has rent+destroy confirm and no park/wake/studio. |

Accepted / do not “fix”:

- Loopback proxy open for inference — product.
- Single bearer is always Admin — documented mk1.
- `require_human_confirm` default **false**.
- CORS absent; mutation gate is the defence (when it runs).
- Studio S10–S18 / Phases 8–17 (Imaginarium seam, ComfyClient, cerebro hook, ApexOS packaging) correctly out of this repo (G2).
- Boot-watchdog destroy of a wedged *ordinary* rent — D10 carve-out. Studio’s use of it is F014, not a new D10 site.

---

## 8. What is solid (do not “fix”)

### Architecture & process

- Two listeners; proxy catch-all is `.fallback`, not a route.
- C1 composition: gate + `ListenerBind` + hermetic test + **live 403** on `/switch`.
- Control Host-on-reads: snapshot foreign Host **403**. Studio POST foreign Origin **403**.
- Children `setsid`; `kill_children_on_exit` default false; vast never destroyed on shutdown.
- Reconcile-before-bind for local endpoints; startup ledger↔fleet is **alert-only**.
- `mounted_routes.rs` still source-scans `src/api/*.rs` at test time. Studio is in the inventory because `studio.rs` exists. Live `OPTIONS /v1/studio` → 405 `Allow: GET,HEAD`; `OPTIONS /v1/studio/up` → 405 `Allow: POST`.

### Money (library rent path)

- `SpendApproval`: private fields, `#[non_exhaustive]`, only `confirm()`.
- Reserve → create → commit; Drop → `OrphanSuspect`; `new_contract` not `id`.
- H1 GPU-`dph` check is real. Do not re-open it; close the disk hole beside it.
- HTTP destroy = `destroy_within`. Parked boxes stay in `Ledger::active()`.
- Failed wake **re-parks**. Studio `down` = park, never destroy.
- Tests panic if money paths hit live create/destroy.

### Request path

- One `resolve()`. `PreFlight` not `Clone`; no retry past first committed byte.
- Timeouts: connect 5 s, headers 600 s, idle 300 s; **no total stream timeout**.
- Clean EOF without `data: [DONE]` → synthetic error frame.
- `X-Usage` buffered only; streams deferred (D8).
- `/slots` live **403** `redacted_endpoint`.
- `/v1` normalisation **adds** a missing prefix. Live `GET /models` → 200.
- Anthropic: tools default on; refused loudly when off; `max_tokens` required; `count_tokens` 501.
- Warm queue still encodes the 74,550-outage lesson (re-arm ≠ stopwatch).
- Outbound headers constructed; `authorization` / `cookie` / `x-api-key` never forwarded from the client.
- File/Env secrets materialised at upsert; chat path only `ArcSwap` loads.
- No production `unwrap`/`expect` on handler/attempt/relay/auth.

### Studio (the parts that landed correctly)

- **S2 held:** Comfy is `ServiceRecord` + `LocalOnly`; `svc_prober` never touches the routing table; probes are `127.0.0.1` only.
- **S3 records:** facts only (`desired`, ports, probe *spec*).
- **S4/S5 allocator:** tunnels keyed `(instance_id, remote_port)`; 8810–8819 skipped for ordinary leases.
- Seeds are additive and idempotent; hand edits win.
- Docker onstart posture: `HOST=127.0.0.1`, pid files, no `pkill`, no `sh -c` in the image scripts.
- CLI noun exists and is dispatched. REST requires `confirm` + `max_usd_per_hour` on wake/rent.

### Core craftsmanship

- Atomic store 0600 + fsync; Secret redacts Debug; argv-only exec; LAST `)` proc parse; `boot_id` identity.
- One `fit()`, one argv builder, `LD_LIBRARY_PATH=dirname(binary)`, cwd=`$STATE`.
- ROCm `free > total` clamped at discovery and in `spendable_free_mb`.
- Honesty types end-to-end. Together never silent-$0.
- Hermetic `test_config()` on the server. `mirror_usage_log` default off. Migrate tests hash the real `~/.vastai-gguf` before/after and do not write it.

---

## 9. Surface matrix

| Module | Merged | OpenAPI | CLI | MCP | UI |
|---|---|---|---|---|---|
| snapshot / backends / routes / endpoints | Y | Y | Y | partial | Y |
| rig / fit / catalog | Y | Y | Y | Y | Y |
| usage / requests / jobs | Y | Y | usage | usage | Y |
| vast (+ park/wake/tunnel/forget/orphans/favorites) | Y | Y | Y | offers/rent/destroy only | Fleet (Wake ungated) |
| hf / providers / checks / compare | Y | Y | Y | partial | Y |
| migrate | Y | Y | Y (offline Pure) | — | — |
| **studio** | **Y (live 200)** | **Y** | **Y** | **N** | **N** |
| `/metrics` | **Y (live 200, numbers are a lie)** | Y | N | N | N |
| `/ws` | Y (authed, no Origin) | Y | `vast watch` | — | WS stream |

`mounted_routes.rs` is still the real guard. OpenAPI ≈ mounted. Drift is `API.md` + ARCHITECTURE §6.2, not the YAML.

---

## 10. STUDIO charter vs shipped

| ID | Claim | Shipped? |
|---|---|---|
| **S1** | One verb wake→converge→rent; favorites | **Partial.** HTTP+CLI yes; MCP/UI no; favorites skipped (F012); barrier missing (F011) |
| **S2** | Comfy = ServiceRecord, never Backend | **Yes** |
| **S3** | Additive records, facts only, svc_prober | **Yes** (no `/v1/services`) |
| **S4** | Multi-tunnel; wake restores all | **Partial.** Keying yes; supervise loop not running (F010) |
| **S5** | 8811/8812 reserved + reclaim-by-owner | **Partial.** Allocator skip yes; no start reclaim (F031) |
| **S6** | Image + idempotent `studio.sh` | **Scaffold only.** Not pushed (F015); GGUF globs (F030) |
| **S7** | `studio_budget()` → `fit()` | **Dead code** (F009) |
| **S8** | No-progress barrier; never destroy | **Not implemented** (F011, F014) |
| **S9** | Approval both paths; ledger first; no auto-destroy; idle alert | **Partial.** Approval yes; disk/wake order/watchdog/idle no |
| **S10–S15** | Imaginarium / together / cerebro | **Out of repo** (correct) |
| **S16** | Studio PANELS entry | **No** (F017) |
| **S17–S18** | Operator skill / autonomy gates | **Out of repo** |
| **S19–S22** | Demand/geo/roster | **Docs only** |
| **Phase 7** | “readiness barrier, park-only down, OpenAI alias bind” | **Over-claim.** Down exists; barrier does not; alias persist is incomplete (F004) |
| **Phase 11** | MCP studio + park/wake/tunnel | **No** |
| **Phase 8** | Acceptance on ★140330 | **Open — do not run until F002/F015/F011 close** |

---

## 11. Hermeticity

**Strong on the server suite.** `test_config()` points together at `http://127.0.0.1:1/v1`. Vast fixtures panic on accidental destroy. Live vast is `#[ignore]` + env gate.

Residual footgun: `providers/src/checks.rs` `ctx()` uses `Config::default()` + real `Paths::resolve()` + production URLs (F042). Current Together tests happen to override it. `[compat] read_legacy_state` still defaults **true**.

No production `sh -c` / `.arg("-c")` (hits are llama.cpp `--ctx-size`). No test writes the real `~/.vastai-gguf`.

Studio server tests are **two serde/id checks**. No mock-vast job test for rent/wake/converge/down. That is why F004/F011/F012 shipped green.

---

## 12. Doc drift

| Claim | Reality 2026-08-14 |
|---|---|
| Mutation gate on **both** listeners | True for mutations. Proxy **reads** skip Host (F006). |
| `/metrics` not mounted (§6.2) | **False** — mounted, public, looping (F001, F028). |
| `/metrics` mounted (§4.5) | True as a route; false as a number. |
| Studio Phase 7 “barrier + alias bind” | Barrier absent; alias persist incomplete. |
| MCP 24 tools is the whole control plane | Studio and post-mk1 vast verbs exist on REST/CLI only. |
| Invariant 2 absolute | Legacy `/providers` exception. |
| Invariant 4 absolute | Disk-blind approval; wake-after-ledger; forget-on-error. |
| ARCHITECTURE last cross-check 2026-08-07 | Stale relative to studio / metrics attach / forget. |

---

## 13. Optimizable / sharp edges

1. **`launch_for` recipe miss → 2000 GB** is a loaded gun next to a 250 GB seed. Delete it even if F002’s pricing lands later.
2. **`Tunnels` trait cannot express `supervise`** — composition is impossible until the trait grows. Same shape as an unmounted `.merge`.
3. **`Telemetry::observe` is private** — that is why `attach_telemetry` called `record` and inherited the broadcast. The split already exists in the type; it is not on the API.
4. **`GET /v1/studio` may call `api.instance()`** (read-only, allowed). Slow vast makes status hang; the fleet cache is enough for `next_up_path`.
5. **Live catalog env is a hand patch.** `ensure_studio_seeds` will never reconcile it on another machine.
6. **CLI `DEFAULT_MAX_HOURLY = 1.50`** matches profile `max_dph` and is easy to rubber-stamp next to `--yes`.
7. **Ledger O(n) seq** under flock will start to matter once studio churns rows; not this week’s fire.
8. **Ghost `studio-llm` on this daemon** should be cleaned by a human after F001 is patched (`route` delete / backend remove). This audit did not mutate state.
9. **Restarting the current binary** resets counters and stops the spin until the next `RequestFinished`. It is not a fix.

---

## 14. Suggested work packaging

See [`2026-08-14-tracker.md`](./2026-08-14-tracker.md) for the working backlog.

| Package | Scope | Outcome |
|---|---|---|
| **(a) Stop the spin** | F001 | `/metrics` becomes a number again; CPU returns |
| **(b) Money honesty** | F002, F003, F005, F008, F013, F014, F016, F024 | Disk in the ceiling; forget cannot hide a bill; wake is ledger-first and UI-gated; studio source matches vast |
| **(c) Studio composition** | F004, F009, F010, F011, F012, F015, F022, F031 | One finish/teardown chain; budget actually runs; tunnels come back; seed can boot; image refused until it exists |
| **(d) Auth completeness** | F006, F007, F018 | Host on every proxy request; Origin on inference POSTs and `/ws`; Host on `/metrics` |
| **(e) Surfaces & docs** | F017, F028, F029, ARCHITECTURE re-cross-check | MCP/UI/docs match REST, or are marked PENDING the way `/metrics` once was |
| **(f) Hygiene** | F019–F021, F025–F027, F030, F032–F048 | Creds, prober, docker pins, D9 check, dead knobs |

**Do not** run Phase 8 acceptance on ★140330 until (a)+(b)+(c) land. That run is a paid box.

---

## 15. Bottom line

The 2026-08-07 audit’s sentence still applies, now to a new noun:

> **The next bugs are not in algorithms; they are in the one-line `.layer(...)` / `register_started` / `fsync` / `try_take` / `observe()` calls that unit tests of the module-in-isolation cannot see.**

This week added `studio` and `/metrics` and then described them as shipped. The library rent path and the proxy mutation gate stayed honest. The new surface did not.

Live-confirmed P0s: **split `observe` from `record`, then price the disk.**

---

## Appendix A — Live probes (2026-08-14)

| Probe | Result |
|---|---|
| `GET :2739/health` | 200 house shape, uptime 579268 s |
| `GET :8888/health` | 200 legacy shape |
| `GET :2739/v1/studio` | 200 `studio: null`, `next_up_path: "rent"` |
| `OPTIONS :2739/v1/studio` | 405 `Allow: GET,HEAD` |
| `OPTIONS :2739/v1/studio/up` | 405 `Allow: POST` |
| `POST :2739/v1/studio/up` `{}` | 422 missing `confirm` |
| `GET :2739/v1/services` | 404 |
| `GET :2739/v1/endpoints` | 200 `[]` |
| `GET :2739/v1/routes` | `studio-llm` → `vast-47113540` |
| `GET :2739/metrics` | 200, physically impossible counters, climbing |
| `GET :2739/metrics` + foreign Host | **200** |
| `GET :8888/v1/models` + foreign Host | **200** |
| `POST :8888/switch` + foreign Host/Origin | **403** gate |
| `POST :2739/v1/routes/default` + foreign Host | **403** |
| `GET :8888/slots` | 403 `redacted_endpoint` |
| MCP `tools/list` | 24 tools, no studio/park/wake |
| `$STATE/studio.json` | 0 bytes |
| Ledger 47113540 | approved $1.20; parked 2000 GB ~$306.64/week; destroyed |
| `ps` pid 605250 | **170% CPU**, 50 MB RSS, 6d 17h |

## Appendix B — Specialist agents

| Agent | Focus |
|---|---|
| Studio / money / docker | `api/studio.rs`, docker/studio, vast park/wake/forget, seeds, budget |
| Request path / auth | resolve, relay, mutation gate, WS, Anthropic, remediations C1/H6/H8/H9 |
| Control plane | `v1_routes`, CLI, MCP, UI, OpenAPI, jobs, `/metrics` attach |
| Core / providers | ledger, SpendApproval, hermeticity, fit/argv, honesty types |

No source files were modified by this audit. No vast mutate. No writes to `~/.vastai-gguf`. The live ghost alias and the spinning daemon were left as found.

## Appendix C — Relationship to the 2026-08-07 audit

Packages (a)(b)(c) from that audit landed in `3a42962`, `186a17c`, `3b0c83c`. Open leftovers it named (`/metrics` mount, startup ledger↔fleet alert, stamp completeness, ledger O(1) seq) are now:

- `/metrics` mounted **and broken** (F001)
- startup ledger↔fleet alert **shipped** (alert-only; good)
- stamp completeness mostly closed (F035 residual)
- ledger O(1) seq still open (F038)

Everything else in this document is new work or a regression on a new surface.
