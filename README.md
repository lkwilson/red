# red

A Rust/axum backend hosting scoped APIs for countdown, Minecraft, systems, and
Herd, plus an optional Codex wrapper bridge.

Uses the canonical `home-infra/templates/rust` CI and release template.
PRs run native format, strict Clippy, tests, and development builds without
Docker. Labelled merges create version tags; releases build and publish only
production linux/amd64 images to `zot.endsy.me/library/red` with immutable
version tags (no main, snapshot, or latest images).

The container runs `/app/bin/app` from `/app`. Mount the existing application
configuration at `/app/config.yaml` as before.

## Endpoints

- `GET /` — liveness banner.
- `GET /health` — health probe.
- `GET /api/herd/status` — lightweight JSON status for the Herd frontend.

**Codex scope** (`src/codex.rs`):

- `GET /api/codex/status` — on-demand wrapper/App Server availability, with a
  two-second total deadline; stopped wrappers return HTTP 200 `inactive`.
- Other `/api/codex` HTTP requests — streaming proxy to the cat7 wrapper.
  Transport failures return HTTP 503 `inactive`; WebSocket upgrades return 501.
- `CODEX_WRAPPER_URL` defaults to `http://10.1.1.3:3000`. It does not affect
  Red health. Start the wrapper with `CODEX_WRAPPER_BIND=10.1.1.3:3000` in tmux.

See [docs/codex.md](docs/codex.md) for the status contract, timeout behavior,
startup instructions and supported protocols.

**Countdown scope** (`src/countdowns.rs`, redis-backed):

- `GET|POST /api/countdown/countdowns`, `GET|DELETE /api/countdown/countdowns/:name`.

**food scope** (`src/food.rs`, redis-backed) — recipes and a King Soopers grocery
list behind the `food` UI (`~/w/food`; its `docs/api.md` has the JSON shapes):

- `GET|POST /api/food/recipes`, `GET|PUT|PATCH|DELETE /api/food/recipes/:id`,
  `POST /api/food/recipes/:id/{tunings,corrections}`. Recipes are open JSON documents; only
  `title` is required, and `original` can't change once set.
- `GET|POST /api/food/inbox`, `DELETE /api/food/inbox/:id` — raw text waiting for
  an LLM to fold into recipes.
- `GET /api/food/products`, `PUT|DELETE /api/food/products/:upc` — exact products
  and the ingredient names each one covers.
- `GET|POST /api/food/grocery`, `PATCH|DELETE /api/food/grocery/:id`,
  `DELETE /api/food/grocery/checked`.

It never calls King Soopers; an agent looks products up while planning.

**mc scope** (`src/mc.rs`, in-cluster k8s client + RCON) — the Minecraft control
panel behind `mc-ui`:

- `GET /api/mc/servers` — list mc servers (from their StatefulSets/pods in ns `mc`), each with its chart `mode` (`on`/`off`/`auto`), whether it is `paused` or `restoring`, and its latest `operation`.
- `GET /api/mc/servers/:name/logs` — **WebSocket** streaming the live pod log
  (k8s `log_stream`, `minecraft-server` container).
- `GET /api/mc/servers/:name/rcon` — bidirectional **WebSocket** RCON console;
  each text frame is a command, each reply the response. Connects to the
  `mc-<name>-rcon` ClusterIP Service.
- `GET /api/mc/servers/:name/history` — previous-boot log history from Grafana
  Loki (ns `monitoring`, 90d retention), since k3s only keeps ~1 boot of
  container logs. Optional query params `?boots=<N>` (default 10),
  `?lines=<M>` (default 500), `?lookback_hours=<H>` (default 720 = 30d). Returns
  `{ "boots": [ { pod, id, startMs, endMs, lines } ] }`, newest boot first, each
  boot's `lines` a chronological tail. Only needs Loki (not the k8s client), so
  a scaled-to-0 server still returns history. Loki errors -> `502`.
- `POST /api/mc/servers/:name/action` — `{"action": ...}`, `auto` servers only.
  Returns `202`; follow `operation` in the server list. `409` if the server can't
  do that right now.
  - `wake` / `sleep` — scale to 1 / 0. Joining still wakes a sleeping server.
  - `pause` — scale to 0 and set `mc-router.itzg.me/autoScaleUp: "false"` on the
    game Service, so joining doesn't wake it. `resume` undoes that, and doesn't
    boot the server.
  - `restore` (with `"point": "<id>"`) — paused servers only. A Job runs
    `src/mc/world.sh`: save the current world as a new restore point, unpack
    the chosen one beside it, then swap it in. Jars, logs and the image's
    top-level dotfiles are kept as they are. If it dies mid-swap,
    `mc.endsy.me/restoring` stays on the Service and only another restore is
    allowed.
  - `checkpoint` — save a restore point and leave the server as it was. Running:
    `backup now` in the backup sidecar, trusted only if restic confirms the
    snapshot. Stopped: a Job backs up the files with the world mounted read-only;
    joins don't wake the server while it runs.
- `GET /api/mc/servers/:name/restore-points` — the server's restic snapshots,
  newest first, as `{ "points": [ { id, time, sizeBytes } ] }`. Runs a short
  `restic snapshots` Job, so it works on sleeping servers too; cached for 60s.

The mc scope needs an in-cluster ServiceAccount with least-privilege access to ns
`mc` (read pods/logs/services; exec, scale, annotate Services and create Jobs
for the two endpoints above): `home/red`, RBAC in home-infra
`clusters/brew7/apps/configs/red-mc-rbac.yaml`. Running locally without a
kubeconfig, `/api/mc/*` reports `503` and countdown still works. Config is via
env (`MC_NAMESPACE`, `RCON_PORT`, `RCON_PASSWORD`; defaults match the mc chart).
The `history` endpoint reads Loki at `LOKI_URL` (default
`http://loki.monitoring.svc.cluster.local:3100`); in-cluster cross-namespace DNS
makes the default correct in prod with no Deployment change.

**systems scope** (`src/systems.rs`, redis-backed) — a maintenance/chore tracker
with a **synthetic forcing function**: a non-terminating "keep doing X" goal is
turned into an accruing *deficit* that pages you via ntfy, so a skipped habit has
a real deadline instead of silently rotting.

Every track has a `kind` fixing how a logged session's `load` is computed:

- `box` — `{ duration_min, intensity }`, `load = duration_min * intensity`
  (high-variance, e.g. a workout).
- `check` — `{}`, `load = unit_load` (binary "did it").
- `loe` — `{ loe: "low"|"med"|"high" }`, `load = unit_load * {1,2,3}`.

Deficit/fitness is **never stored** — it's always recomputed from the raw session
log (EMA fitness vs a maintenance floor), so the model is restart-safe and
retunable. All config (tracks, tunables, schedules, ntfy settings) lives in redis
and is driven by the UI; this scope reads **no env beyond `REDIS_HOST`/`REDIS_PORT`**.

Endpoints (all under `/api/systems`, JSON):

- `GET|PUT /api/systems/settings` — global settings (ntfy URL, dashboard URL,
  `alert_hour`, `warmup_days`); GET returns defaults if unset.
- `GET /api/systems/overview` — one summary row per track.
- `GET|POST /api/systems/tracks` — list / create (server slugifies `name`->`id`,
  assigns `created_ms`, 409 if the id exists).
- `GET|PUT|DELETE /api/systems/tracks/:id` — fetch / update mutable fields (kind
  immutable) / delete (also drops its sessions/skips/scheduled/last_alert).
- `POST /api/systems/tracks/:id/session` — log a session (kind-specific body) ->
  `{ load }`.
- `POST /api/systems/tracks/:id/skip` — log a skip `{ scheduled_date, reason? }`;
  a null/empty reason is an *unlogged* skip (the relapse signal).
- `GET /api/systems/tracks/:id/dashboard` — full per-track model (fitness +
  daily-load series, floor, deficit, 14-day adherence).

A detached background task ticks every 15 min: past `alert_hour` it materializes
each track's due obligation, recomputes the deficit, and pages ntfy once per day
per track when `deficit_load > alert_threshold` OR there are unlogged skips.
Empty `ntfy_url` disables paging.

Redis keys (namespace `systems:`): `systems:settings` (JSON), `systems:tracks`
(hash `id -> track JSON`), `systems:sessions:<id>` / `systems:skips:<id>` (lists),
`systems:scheduled:<id>` (hash `date -> {materialized_ms}`), `systems:last_alert:<id>`
(string `YYYY-MM-DD`, same-day page dedupe).

Routes are registered in `src/server.rs` (`setup_countdowns` + `setup_mc` +
`setup_systems`).

## Checks

```bash
bash scripts/all.sh
```

This installs pinned tools and runs format, strict Clippy, all native tests,
and the development build for the host architecture. Set `AWS_ACCESS_KEY_ID`
and `AWS_SECRET_ACCESS_KEY` for the configured shared sccache store. Tests and
builds reuse compatible development artifacts; release builds use a separate
production cache. Repository settings are in `scripts/env.sh`; all other managed
files match the canonical template.
