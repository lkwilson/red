//! Lifecycle controls + restore points for `auto` mc servers.
//!
//! Every write here is runtime state the mc chart deliberately doesn't own, so
//! nothing desyncs from Flux: the replica count (the chart re-renders whatever
//! is live for `auto` servers) and two annotations on the server's game Service
//! (the chart never sets them). `on`/`off` servers are refused because
//! there the chart does own the replica count.
//!
//! The k8s Role is namespace-wide, so keeping an action to one server is this
//! module's job: every object name is derived from a StatefulSet that was just
//! looked up by its exact name and checked to be an `auto` server.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use chrono::DateTime;
use k8s_openapi::api::apps::v1::StatefulSet;
use k8s_openapi::api::batch::v1::{Job, JobSpec};
use k8s_openapi::api::core::v1::{Container, EnvVar, Pod, PodSpec, PodTemplateSpec, Service};
use kube::api::{
    Api, AttachParams, ListParams, LogParams, ObjectMeta, Patch, PatchParams, PostParams,
};
use kube::Client;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::AsyncReadExt;
use tracing::{info, warn};

use super::{bad_gateway, server_mode, unavailable, valid_name, McState};

/// The itzg/mc-backup sidecar's container name in the mc chart.
const BACKUP_CONTAINER: &str = "backup";

/// mc-router watches Services live: `"false"` stops a join from waking the
/// server (paused); removing it restores the router's default (wake on join).
const AUTO_SCALE_UP: &str = "mc-router.itzg.me/autoScaleUp";

/// Set on the game Service from just before a restore until the world is known
/// to be whole again. It outlives red, so a half-swapped world can't be booted.
const RESTORING: &str = "mc.endsy.me/restoring";

/// Pod label on Jobs that use a stopped server's world, so a running one is found
/// even after a red restart.
const WORLD_JOB_LABEL: &str = "mc.endsy.me/world-job";

const WORLD_SCRIPT: &str = include_str!("world.sh");
/// Prefix of the script's progress lines.
const JOB_SAY: &str = "mc-ui: ";
/// The progress line after which the live world is being modified.
const RESTORE_SWAPPING: &str = "mc-ui: swapping";
const RESTORE_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const JOB_POLL: Duration = Duration::from_secs(3);

/// The client has no read timeout (log tails need that), so bound plain calls.
const K8S_CALL_TIMEOUT: Duration = Duration::from_secs(15);

/// `backup now` also runs a repo check and a prune, so allow for a slow one.
const CHECKPOINT_TIMEOUT: Duration = Duration::from_secs(20 * 60);

/// The chart's terminationGracePeriodSeconds is 60; leave generous slack.
const STOP_TIMEOUT: Duration = Duration::from_secs(180);
const STOP_POLL: Duration = Duration::from_secs(3);

const RESTORE_POINTS_TIMEOUT: Duration = Duration::from_secs(60);
const RESTORE_POINTS_TTL: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Action {
    /// Scale to 1 now instead of waiting for a join.
    Wake,
    /// Scale to 0. The next join wakes it.
    Sleep,
    /// Scale to 0 if running, and stop joins from waking it.
    Pause,
    /// Let joins wake it again. Doesn't boot it.
    Resume,
    /// Save a restore point, leaving the server as it was.
    Checkpoint,
    /// Replace a paused server's world with a restore point.
    Restore,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum OpState {
    Running,
    Done,
    Failed,
}

/// The latest action on a server. In memory only: after a red restart the live
/// replica count and annotations still tell the truth.
#[derive(Clone, Debug, Serialize)]
pub(super) struct Operation {
    action: Action,
    state: OpState,
    /// What it is doing now, or how it ended.
    message: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RestorePoint {
    id: String,
    /// RFC 3339.
    time: String,
    /// Size of the world at that point; absent on snapshots without a summary.
    size_bytes: Option<u64>,
}

type PointsCache = Arc<tokio::sync::Mutex<Option<(Instant, Vec<RestorePoint>)>>>;

#[derive(Default)]
pub(super) struct Control {
    ops: Mutex<HashMap<String, Operation>>,
    /// One async lock per server, held across the fetch so concurrent requests
    /// share a single Job.
    points: Mutex<HashMap<String, PointsCache>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Control {
    pub(super) fn operation(&self, name: &str) -> Option<Operation> {
        lock(&self.ops).get(name).cloned()
    }

    /// Claim the server for one action; false if one is already running.
    fn begin(&self, name: &str, action: Action) -> bool {
        let mut ops = lock(&self.ops);
        if ops.get(name).is_some_and(|o| o.state == OpState::Running) {
            return false;
        }
        ops.insert(
            name.to_string(),
            Operation {
                action,
                state: OpState::Running,
                message: "starting".to_string(),
            },
        );
        true
    }

    fn update(&self, name: &str, state: OpState, message: impl Into<String>) {
        if let Some(op) = lock(&self.ops).get_mut(name) {
            op.state = state;
            op.message = message.into();
        }
    }

    fn abandon(&self, name: &str) {
        lock(&self.ops).remove(name);
    }

    fn points_cache(&self, name: &str) -> PointsCache {
        lock(&self.points)
            .entry(name.to_string())
            .or_default()
            .clone()
    }
}

/// Bound a single k8s API call.
async fn call<T>(fut: impl Future<Output = kube::Result<T>>) -> Result<T> {
    Ok(tokio::time::timeout(K8S_CALL_TIMEOUT, fut)
        .await
        .context("k8s call timed out")??)
}

/// What the annotations on a server's game Service say about it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Flags {
    /// Joining won't wake it.
    pub(super) paused: bool,
    /// A restore is running, or died part-way through swapping the world.
    pub(super) restoring: bool,
}

impl Flags {
    fn of(service: &Service) -> Self {
        let annotation = |key: &str| service.metadata.annotations.as_ref()?.get(key);
        Self {
            paused: annotation(AUTO_SCALE_UP).is_some_and(|v| v == "false"),
            restoring: annotation(RESTORING).is_some(),
        }
    }
}

/// Every Service's flags, keyed by Service name.
pub(super) async fn service_flags(client: &Client, ns: &str) -> Result<HashMap<String, Flags>> {
    let services: Api<Service> = Api::namespaced(client.clone(), ns);
    let list = call(services.list(&ListParams::default())).await?;
    Ok(list
        .into_iter()
        .filter_map(|s| Some((s.metadata.name.clone()?, Flags::of(&s))))
        .collect())
}

fn backup_container(set: &StatefulSet) -> Option<&Container> {
    set.spec
        .as_ref()?
        .template
        .spec
        .as_ref()?
        .containers
        .iter()
        .find(|c| c.name == BACKUP_CONTAINER)
}

fn desired_replicas(set: &StatefulSet) -> i32 {
    set.spec.as_ref().and_then(|s| s.replicas).unwrap_or(0)
}

/// Why `action` can't run on this server right now, if it can't.
fn refuse(set: &StatefulSet, flags: Flags, action: Action) -> Option<&'static str> {
    let replicas = desired_replicas(set);
    if server_mode(set.metadata.labels.as_ref(), replicas) != "auto" {
        return Some("only auto servers can be controlled here; change the others in home-infra");
    }
    let running = replicas > 0;
    if flags.restoring && action != Action::Restore {
        return Some("a restore didn't finish; restore a point again first");
    }
    match action {
        Action::Wake if flags.paused => return Some("server is paused; resume it first"),
        Action::Wake if running => return Some("server is already awake"),
        Action::Resume if !flags.paused => return Some("server isn't paused"),
        Action::Restore if !flags.paused || running => return Some("pause the server first"),
        Action::Checkpoint | Action::Restore if backup_container(set).is_none() => {
            return Some("backups are disabled on this server")
        }
        Action::Sleep if !running => return Some("server is already asleep"),
        Action::Pause if flags.paused && !running => return Some("server is already paused"),
        _ => {}
    }
    // The sidecar's backup needs a server that answers RCON.
    let ready = set.status.as_ref().and_then(|s| s.ready_replicas);
    if action == Action::Checkpoint && running && ready.unwrap_or(0) == 0 {
        return Some("server is still starting; try again once it is ready");
    }
    None
}

/// A restic snapshot id, short or full. Excludes names like `latest`.
fn valid_point(id: &str) -> bool {
    (8..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit())
}

#[derive(Deserialize)]
pub(super) struct ActionRequest {
    action: Action,
    /// Restore point id; required for `restore`, ignored otherwise.
    point: Option<String>,
}

/// POST /api/mc/servers/:name/action `{"action":"pause"}` (see `Action`; restore
/// also takes `"point"`) -> 202; progress shows up as `operation` in the server list. The JSON content type is
/// required, which also makes browsers preflight (and so block) cross-site posts.
pub(super) async fn handle_action(
    Path(name): Path<String>,
    State(state): State<Arc<McState>>,
    Json(req): Json<ActionRequest>,
) -> Response {
    if !valid_name(&name) {
        return (StatusCode::BAD_REQUEST, "invalid server name").into_response();
    }
    let Some(client) = state.client.clone() else {
        return unavailable();
    };
    let action = req.action;
    let point = req.point.unwrap_or_default();
    if action == Action::Restore && !valid_point(&point) {
        return (StatusCode::BAD_REQUEST, "invalid restore point").into_response();
    }
    if !state.control.begin(&name, action) {
        return (
            StatusCode::CONFLICT,
            "another action is already running on this server",
        )
            .into_response();
    }

    // Detached so a closed browser tab can't abandon a half-finished action (or
    // leave the claim above stuck). The preflight verdict comes back over `tx`.
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let server = Server::new(&client, &state, &name);
        let set = match server.preflight(action).await {
            Ok(Ok(set)) => set,
            Ok(Err((status, why))) => {
                state.control.abandon(&name);
                let _ = tx.send((status, why).into_response());
                return;
            }
            Err(err) => {
                state.control.abandon(&name);
                let _ = tx.send(bad_gateway(&err));
                return;
            }
        };
        let _ = tx.send(StatusCode::ACCEPTED.into_response());

        info!("mc: {action:?} {name}: started");
        let result = match action {
            Action::Wake => server.wake().await,
            Action::Resume => server.resume().await,
            Action::Restore => server.restore(&set, &point).await,
            Action::Sleep | Action::Pause => server.shut_down(action).await,
            Action::Checkpoint => server.checkpoint(&set).await,
        };
        match result {
            Ok(message) => {
                info!("mc: {action:?} {name}: {message}");
                state.control.update(&name, OpState::Done, message);
            }
            Err(err) => {
                warn!("mc: {action:?} {name} failed: {err:#}");
                state
                    .control
                    .update(&name, OpState::Failed, format!("{err:#}"));
            }
        }
    });
    rx.await
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// One server's k8s handles. `object` (`mc-<name>`) names both its StatefulSet
/// and its game Service in the chart.
struct Server<'a> {
    control: &'a Control,
    name: &'a str,
    object: String,
    sets: Api<StatefulSet>,
    services: Api<Service>,
    pods: Api<Pod>,
    jobs: Api<Job>,
}

impl<'a> Server<'a> {
    fn new(client: &Client, state: &'a McState, name: &'a str) -> Self {
        let ns = &state.namespace;
        Self {
            control: &state.control,
            name,
            object: format!("mc-{name}"),
            sets: Api::namespaced(client.clone(), ns),
            services: Api::namespaced(client.clone(), ns),
            pods: Api::namespaced(client.clone(), ns),
            jobs: Api::namespaced(client.clone(), ns),
        }
    }

    fn step(&self, message: &str) {
        self.control.update(self.name, OpState::Running, message);
    }

    /// Look the server up and decide whether `action` may run. The outer error is
    /// an upstream failure; the inner one is a refusal.
    async fn preflight(
        &self,
        action: Action,
    ) -> Result<std::result::Result<StatefulSet, (StatusCode, &'static str)>> {
        let Some(set) = call(self.sets.get_opt(&self.object)).await? else {
            return Ok(Err((StatusCode::NOT_FOUND, "no such server")));
        };
        // `off` servers have no Service; `refuse` rejects those by mode.
        let service = call(self.services.get_opt(&self.object)).await?;
        let flags = service.as_ref().map(Flags::of).unwrap_or_default();
        if let Some(why) = refuse(&set, flags, action) {
            return Ok(Err((StatusCode::CONFLICT, why)));
        }
        // Two writers on one world would wreck it, so check for real pods too.
        if action == Action::Restore && self.pod_exists().await? {
            return Ok(Err((StatusCode::CONFLICT, "server is still stopping")));
        }
        // red tracks its own actions; this catches a Job that outlived a restart.
        let jobs = ListParams::default().labels(&format!("{WORLD_JOB_LABEL}={}", self.name));
        if call(self.pods.list(&jobs)).await?.iter().any(is_active) {
            return Ok(Err((
                StatusCode::CONFLICT,
                "a checkpoint or restore is still running on this server",
            )));
        }
        Ok(Ok(set))
    }

    async fn pod_exists(&self) -> Result<bool> {
        let pod = call(self.pods.get_opt(&format!("{}-0", self.object))).await?;
        Ok(pod.is_some())
    }

    /// Set or (with `None`) remove an annotation on the game Service.
    async fn annotate(&self, key: &str, value: Option<&str>) -> Result<()> {
        // A merge patch deletes keys set to null.
        let patch = json!({ "metadata": { "annotations": { key: value } } });
        call(
            self.services
                .patch(&self.object, &PatchParams::default(), &Patch::Merge(&patch)),
        )
        .await
        .with_context(|| format!("updating {key}"))?;
        Ok(())
    }

    async fn set_paused(&self, paused: bool) -> Result<()> {
        self.annotate(AUTO_SCALE_UP, paused.then_some("false"))
            .await
    }

    /// Goes through the scale subresource, so red never needs (or has) write
    /// access to a server's pod template.
    async fn scale(&self, replicas: i32) -> Result<()> {
        let patch = json!({ "spec": { "replicas": replicas } });
        call(
            self.sets
                .patch_scale(&self.object, &PatchParams::default(), &Patch::Merge(&patch)),
        )
        .await
        .with_context(|| format!("scaling to {replicas}"))?;
        Ok(())
    }

    async fn wake(&self) -> Result<String> {
        self.scale(1).await?;
        Ok("server is starting".to_string())
    }

    async fn resume(&self) -> Result<String> {
        self.set_paused(false).await?;
        Ok("joining wakes the server again".to_string())
    }

    /// Clean shutdown: the chart's preStop hook runs `stop`, which saves the world.
    async fn shut_down(&self, action: Action) -> Result<String> {
        self.step("stopping the server");
        // Before scaling, so a join can't wake it in between.
        self.set_paused(action == Action::Pause).await?;
        if let Err(err) = self.scale(0).await {
            if action == Action::Pause {
                // Don't leave a running server that won't wake next time.
                if let Err(undo) = self.set_paused(false).await {
                    warn!("mc: unpausing {}: {undo:#}", self.name);
                }
            }
            return Err(err);
        }
        self.wait_stopped(action).await?;
        Ok(match action {
            Action::Pause => "server paused",
            _ => "server asleep",
        }
        .to_string())
    }

    async fn checkpoint(&self, set: &StatefulSet) -> Result<String> {
        self.step("taking a checkpoint");
        let saved = if desired_replicas(set) > 0 {
            self.checkpoint_running().await
        } else {
            self.checkpoint_stopped(set).await
        };
        *self.control.points_cache(self.name).lock().await = None;
        Ok(format!("checkpoint {} saved", saved?))
    }

    /// Back up a stopped world straight from disk, without booting it. Joins are
    /// kept from waking the server meanwhile: files changing under restic would
    /// make a torn snapshot.
    async fn checkpoint_stopped(&self, set: &StatefulSet) -> Result<String> {
        let service = call(self.services.get(&self.object)).await?;
        let was_paused = Flags::of(&service).paused;
        if !was_paused {
            self.set_paused(true).await?;
        }
        let saved = self.run_checkpoint_job(set).await;
        if !was_paused {
            self.set_paused(false)
                .await
                .context("couldn't turn auto start back on; press Resume")?;
        }
        saved
    }

    async fn run_checkpoint_job(&self, set: &StatefulSet) -> Result<String> {
        // Recheck now that joins are off: one may have just woken it.
        let replicas = desired_replicas(&call(self.sets.get(&self.object)).await?);
        if replicas > 0 || self.pod_exists().await? {
            bail!("server is starting or stopping; try again in a minute");
        }
        let job = world_job(self.name, set, WorldTask::Checkpoint)?;
        match self.run_job(&job, CHECKPOINT_TIMEOUT).await? {
            JobEnd::Succeeded(logs) => checkpoint_result(true, &logs),
            JobEnd::Failed(logs) => bail!("{}", tail(&logs)),
        }
    }

    /// Run the sidecar's on-demand backup and return the new snapshot id.
    async fn checkpoint_running(&self) -> Result<String> {
        let params = AttachParams::default()
            .container(BACKUP_CONTAINER)
            .stdout(true)
            .stderr(true);
        let run = async {
            let mut proc = self
                .pods
                .exec(&format!("{}-0", self.object), ["backup", "now"], &params)
                .await?;
            let mut stdout = proc.stdout().context("no stdout from exec")?;
            let mut stderr = proc.stderr().context("no stderr from exec")?;
            let status = proc.take_status().context("no status from exec")?;
            let (mut out, mut err) = (Vec::new(), Vec::new());
            tokio::try_join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err))?;
            let ok = status
                .await
                .is_some_and(|s| s.status.as_deref() == Some("Success"));
            out.extend(err);
            anyhow::Ok((ok, String::from_utf8_lossy(&out).into_owned()))
        };
        let (ok, output) = tokio::time::timeout(CHECKPOINT_TIMEOUT, run)
            .await
            .context("timed out")??;
        checkpoint_result(ok, &output)
    }

    /// Wait for the pod to be gone. A `Pause` must also stay at 0: a Helm upgrade
    /// or router wake already in flight could put the replica back, so re-assert
    /// it and only finish after two quiet polls in a row.
    async fn wait_stopped(&self, action: Action) -> Result<()> {
        let deadline = Instant::now() + STOP_TIMEOUT;
        let mut quiet = 0;
        while quiet < 2 {
            if Instant::now() > deadline {
                bail!("server had not stopped after {}s", STOP_TIMEOUT.as_secs());
            }
            tokio::time::sleep(STOP_POLL).await;
            let replicas = desired_replicas(&call(self.sets.get(&self.object)).await?);
            if replicas > 0 {
                if action == Action::Sleep {
                    return Ok(()); // A player already woke it again.
                }
                warn!("mc: {} was scaled back up during pause", self.name);
                self.scale(0).await?;
                quiet = 0;
            } else if self.pod_exists().await? {
                quiet = 0;
            } else {
                quiet += 1;
            }
        }
        Ok(())
    }

    /// Run the restore Job to completion. The server stays paused either way.
    async fn restore(&self, set: &StatefulSet, point: &str) -> Result<String> {
        self.step("preparing the restore");
        // After an interrupted swap the current world isn't worth saving.
        let service = call(self.services.get(&self.object)).await?;
        let save_current = !Flags::of(&service).restoring;
        let task = WorldTask::Restore {
            point,
            save_current,
        };
        let job = world_job(self.name, set, task)?;
        self.annotate(RESTORING, Some(point)).await?;

        // If this errors the outcome is unknown, so the marker stays: at worst that
        // costs having to restore again.
        let end = self.run_job(&job, RESTORE_TIMEOUT).await;
        *self.control.points_cache(self.name).lock().await = None;
        match RestoreOutcome::of(end.context("restore again before resuming")?) {
            RestoreOutcome::Restored => {
                self.annotate(RESTORING, None).await?;
                Ok(format!("restored {point}; resume when ready"))
            }
            RestoreOutcome::Untouched(why) => {
                // Still broken if an earlier restore already half-swapped it.
                if save_current {
                    self.annotate(RESTORING, None).await?;
                }
                bail!("restore failed before changing the world: {why}")
            }
            RestoreOutcome::HalfSwapped(why) => {
                bail!("restore failed part-way, restore again before resuming: {why}")
            }
        }
    }

    /// Create a world Job and follow it to the end, relaying its progress lines.
    async fn run_job(&self, job: &Job, timeout: Duration) -> Result<JobEnd> {
        let created = call(self.jobs.create(&PostParams::default(), job))
            .await
            .context("starting the job")?;
        let job_name = created.metadata.name.context("created job has no name")?;
        let selector =
            ListParams::default().labels(&format!("batch.kubernetes.io/job-name={job_name}"));
        // The Job's own deadline fires first; the slack is for noticing that.
        let deadline = Instant::now() + timeout + Duration::from_secs(120);
        while Instant::now() < deadline {
            tokio::time::sleep(JOB_POLL).await;
            // A blip here must not abandon a Job that is still running.
            match self.poll_job(&selector).await {
                Ok(Some(end)) => return Ok(end),
                Ok(None) => {}
                Err(err) => warn!("mc: following {job_name}: {err:#}"),
            }
        }
        bail!("lost track of {job_name}")
    }

    async fn poll_job(&self, selector: &ListParams) -> Result<Option<JobEnd>> {
        let Some(pod) = call(self.pods.list(selector)).await?.into_iter().next() else {
            return Ok(None);
        };
        let phase = pod.status.and_then(|s| s.phase).unwrap_or_default();
        if phase == "Pending" {
            return Ok(None);
        }
        let pod_name = pod.metadata.name.context("job pod has no name")?;
        let logs = call(self.pods.logs(&pod_name, &LogParams::default())).await?;
        Ok(match phase.as_str() {
            "Succeeded" => Some(JobEnd::Succeeded(logs)),
            "Failed" => Some(JobEnd::Failed(logs)),
            _ => {
                if let Some(line) = logs.lines().rev().find_map(|l| l.strip_prefix(JOB_SAY)) {
                    self.step(line);
                }
                None
            }
        })
    }
}

/// How a Job ended, with its logs.
enum JobEnd {
    Succeeded(String),
    Failed(String),
}

#[derive(Debug, PartialEq, Eq)]
enum RestoreOutcome {
    Restored,
    /// Failed, but the live world was never modified.
    Untouched(String),
    HalfSwapped(String),
}

impl RestoreOutcome {
    fn of(end: JobEnd) -> Self {
        match end {
            JobEnd::Succeeded(_) => Self::Restored,
            JobEnd::Failed(logs) if logs.lines().any(|l| l.starts_with(RESTORE_SWAPPING)) => {
                Self::HalfSwapped(tail(&logs))
            }
            JobEnd::Failed(logs) => Self::Untouched(tail(&logs)),
        }
    }
}

/// Not finished yet, so it may still be writing.
fn is_active(pod: &Pod) -> bool {
    let phase = pod.status.as_ref().and_then(|s| s.phase.as_deref());
    !matches!(phase, Some("Succeeded" | "Failed"))
}

/// `backup now` logs a failed restic run but can still exit 0, so the exit
/// status alone isn't proof: also require restic's own confirmation line.
fn checkpoint_result(exited_ok: bool, output: &str) -> Result<String> {
    let saved = output.lines().rev().find_map(|l| {
        let (_, rest) = l.split_once("snapshot ")?;
        let id = rest.strip_suffix(" saved")?;
        (!id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit())).then(|| id.to_string())
    });
    match saved {
        Some(id) if exited_ok && !output.contains("Backup failed") => Ok(id),
        _ => Err(anyhow!("{}", tail(output))),
    }
}

/// The last few lines of command output, for error messages.
fn tail(output: &str) -> String {
    let lines: Vec<&str> = output.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return "no output".to_string();
    }
    lines[lines.len().saturating_sub(4)..].join("\n")
}

/// GET /api/mc/servers/:name/restore-points -> `{"points":[...]}`, newest first.
pub(super) async fn handle_restore_points(
    Path(name): Path<String>,
    State(state): State<Arc<McState>>,
) -> Response {
    if !valid_name(&name) {
        return (StatusCode::BAD_REQUEST, "invalid server name").into_response();
    }
    let Some(client) = state.client.clone() else {
        return unavailable();
    };
    let cache = state.control.points_cache(&name);
    let mut cached = cache.lock().await;
    if let Some((at, points)) = cached.as_ref() {
        if at.elapsed() < RESTORE_POINTS_TTL {
            return Json(json!({ "points": points })).into_response();
        }
    }

    let sets: Api<StatefulSet> = Api::namespaced(client.clone(), &state.namespace);
    let set = match call(sets.get_opt(&format!("mc-{name}"))).await {
        Ok(Some(set)) => set,
        Ok(None) => return (StatusCode::NOT_FOUND, "no such server").into_response(),
        Err(err) => return bad_gateway(&err),
    };
    let Some(container) = backup_container(&set) else {
        return (StatusCode::NOT_FOUND, "backups are disabled on this server").into_response();
    };
    let job = restore_points_job(&name, container);
    let fetch = fetch_restore_points(&client, &state.namespace, &job);
    match tokio::time::timeout(RESTORE_POINTS_TIMEOUT, fetch).await {
        Ok(Ok(points)) => {
            let response = Json(json!({ "points": points })).into_response();
            *cached = Some((Instant::now(), points));
            response
        }
        Ok(Err(err)) => bad_gateway(&err),
        Err(_) => bad_gateway(&anyhow!("listing restore points for {name} timed out")),
    }
}

/// A one-off Job container borrowing the sidecar's image, repository and
/// credentials from the live StatefulSet (a sleeping server has no sidecar).
fn restic_container(backup: &Container, command: Vec<String>) -> Container {
    Container {
        name: "restic".to_string(),
        image: backup.image.clone(),
        image_pull_policy: Some("IfNotPresent".to_string()),
        command: Some(command),
        env: backup.env.clone(),
        env_from: backup.env_from.clone(),
        resources: backup.resources.clone(),
        ..Default::default()
    }
}

/// Never give these pods an `app` label: that label is how Services, logs and the
/// server list find a server's pod.
fn one_off_job(prefix: String, timeout: Duration, template: PodTemplateSpec) -> Job {
    let mut template = template;
    if let Some(spec) = template.spec.as_mut() {
        spec.restart_policy = Some("Never".to_string());
        spec.automount_service_account_token = Some(false);
    }
    Job {
        metadata: ObjectMeta {
            generate_name: Some(prefix),
            ..Default::default()
        },
        spec: Some(JobSpec {
            backoff_limit: Some(0),
            active_deadline_seconds: Some(timeout.as_secs() as i64),
            ttl_seconds_after_finished: Some(600),
            template,
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// `restic snapshots`, with no access to the world.
fn restore_points_job(name: &str, backup: &Container) -> Job {
    let command = ["restic", "snapshots", "--json", "--no-lock", "--no-cache"];
    let template = PodTemplateSpec {
        spec: Some(PodSpec {
            containers: vec![restic_container(backup, command.map(String::from).to_vec())],
            ..Default::default()
        }),
        ..Default::default()
    };
    one_off_job(
        format!("mc-restore-points-{name}-"),
        RESTORE_POINTS_TIMEOUT,
        template,
    )
}

#[derive(Clone, Copy)]
enum WorldTask<'a> {
    Checkpoint,
    Restore { point: &'a str, save_current: bool },
}

/// `world.sh` with the server's world mounted at /data, writable only to restore.
fn world_job(name: &str, set: &StatefulSet, task: WorldTask) -> Result<Job> {
    let (kind, timeout, point, save_current) = match task {
        WorldTask::Checkpoint => ("checkpoint", CHECKPOINT_TIMEOUT, "", true),
        WorldTask::Restore {
            point,
            save_current,
        } => ("restore", RESTORE_TIMEOUT, point, save_current),
    };
    let backup = backup_container(set).context("server has no backup sidecar")?;
    let mut mount = backup
        .volume_mounts
        .iter()
        .flatten()
        .find(|m| m.mount_path == "/data")
        .context("backup sidecar has no /data mount")?
        .clone();
    mount.read_only = matches!(task, WorldTask::Checkpoint).then_some(true);
    let pod = set.spec.as_ref().and_then(|s| s.template.spec.as_ref());
    let volume = pod
        .and_then(|p| p.volumes.as_ref())
        .into_iter()
        .flatten()
        .find(|v| v.name == mount.name)
        .context("world volume not found")?
        .clone();

    let script = ["bash", "-c", WORLD_SCRIPT].map(String::from).to_vec();
    let mut container = restic_container(backup, script);
    container.volume_mounts = Some(vec![mount]);
    // Values go through the environment, never into the script text.
    for (key, value) in [
        ("SNAPSHOT", point.to_string()),
        ("SAVE_CURRENT", save_current.to_string()),
        // What the sidecar records, so restic sees one continuous history.
        ("BACKUP_HOST", format!("mc-{name}-0")),
    ] {
        container.env.get_or_insert_with(Vec::new).push(EnvVar {
            name: key.to_string(),
            value: Some(value),
            ..Default::default()
        });
    }
    let template = PodTemplateSpec {
        metadata: Some(ObjectMeta {
            labels: Some(BTreeMap::from([(
                WORLD_JOB_LABEL.to_string(),
                name.to_string(),
            )])),
            ..Default::default()
        }),
        spec: Some(PodSpec {
            affinity: pod.and_then(|p| p.affinity.clone()),
            containers: vec![container],
            volumes: Some(vec![volume]),
            ..Default::default()
        }),
    };
    Ok(one_off_job(format!("mc-{kind}-{name}-"), timeout, template))
}

async fn fetch_restore_points(client: &Client, ns: &str, job: &Job) -> Result<Vec<RestorePoint>> {
    let jobs: Api<Job> = Api::namespaced(client.clone(), ns);
    let pods: Api<Pod> = Api::namespaced(client.clone(), ns);
    let created = call(jobs.create(&PostParams::default(), job)).await?;
    let job_name = created.metadata.name.context("created job has no name")?;
    let selector =
        ListParams::default().labels(&format!("batch.kubernetes.io/job-name={job_name}"));
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let Some(pod) = call(pods.list(&selector)).await?.into_iter().next() else {
            continue;
        };
        let phase = pod.status.and_then(|s| s.phase).unwrap_or_default();
        if phase != "Succeeded" && phase != "Failed" {
            continue;
        }
        let pod_name = pod.metadata.name.context("job pod has no name")?;
        let output = call(pods.logs(&pod_name, &LogParams::default())).await?;
        if phase == "Failed" {
            bail!("restic snapshots failed: {}", tail(&output));
        }
        return parse_restore_points(&output);
    }
}

#[derive(Deserialize)]
struct Snapshot {
    short_id: String,
    time: String,
    summary: Option<SnapshotSummary>,
}

#[derive(Deserialize)]
struct SnapshotSummary {
    total_bytes_processed: Option<u64>,
}

/// Pod logs interleave stderr, so pick out the line holding the JSON array.
fn parse_restore_points(output: &str) -> Result<Vec<RestorePoint>> {
    let line = output
        .lines()
        .find(|l| l.starts_with('['))
        .with_context(|| format!("no snapshot list in restic output: {}", tail(output)))?;
    let mut dated = serde_json::from_str::<Vec<Snapshot>>(line)?
        .into_iter()
        .map(|s| Ok((DateTime::parse_from_rfc3339(&s.time)?, s)))
        .collect::<Result<Vec<_>>>()?;
    dated.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    Ok(dated
        .into_iter()
        .map(|(_, s)| RestorePoint {
            id: s.short_id,
            time: s.time,
            size_bytes: s.summary.and_then(|s| s.total_bytes_processed),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(mode: &str, replicas: i32, ready: i32, backup: bool) -> StatefulSet {
        let mut containers = vec![json!({ "name": "minecraft-server" })];
        if backup {
            containers.push(json!({
                "name": "backup",
                "image": "itzg/mc-backup:1",
                "env": [{ "name": "RESTIC_REPOSITORY", "value": "s3:repo" }],
                "envFrom": [{ "secretRef": { "name": "mc-backup-secret" } }],
                "volumeMounts": [{ "name": "world", "mountPath": "/data", "readOnly": true }],
            }));
        }
        serde_json::from_value(json!({
            "metadata": { "name": "mc-x", "labels": { "mc.endsy.me/mode": mode } },
            "spec": {
                "replicas": replicas,
                "serviceName": "mc-x",
                "selector": {},
                "template": { "spec": {
                    "containers": containers,
                    "volumes": [{
                        "name": "world",
                        "persistentVolumeClaim": { "claimName": "mc-x-pvc" },
                    }],
                } },
            },
            "status": { "replicas": replicas, "readyReplicas": ready },
        }))
        .unwrap_or_default()
    }

    const ACTIONS: [Action; 6] = [
        Action::Wake,
        Action::Sleep,
        Action::Pause,
        Action::Resume,
        Action::Checkpoint,
        Action::Restore,
    ];

    fn flags(paused: bool, restoring: bool) -> Flags {
        Flags { paused, restoring }
    }

    fn allowed(set: &StatefulSet, flags: Flags) -> Vec<Action> {
        let ok = |a: &Action| refuse(set, flags, *a).is_none();
        ACTIONS.into_iter().filter(ok).collect()
    }

    #[test]
    fn each_state_offers_the_right_actions() {
        use Action::*;
        let (running, down) = (server("auto", 1, 1, true), server("auto", 0, 0, true));
        assert_eq!(
            allowed(&running, flags(false, false)),
            [Sleep, Pause, Checkpoint]
        );
        assert_eq!(
            allowed(&down, flags(false, false)),
            [Wake, Pause, Checkpoint]
        );
        assert_eq!(
            allowed(&down, flags(true, false)),
            [Resume, Checkpoint, Restore]
        );
        // After a half-finished restore the only way forward is another one.
        assert_eq!(allowed(&down, flags(true, true)), [Restore]);
    }

    #[test]
    fn only_auto_servers_are_controllable() {
        for paused in [false, true] {
            assert!(allowed(&server("on", 1, 1, true), flags(paused, false)).is_empty());
            assert!(allowed(&server("off", 0, 0, true), flags(paused, false)).is_empty());
        }
    }

    #[test]
    fn only_checkpoints_need_a_ready_server_and_backups() {
        use Action::*;
        let none = flags(false, false);
        assert_eq!(allowed(&server("auto", 1, 0, true), none), [Sleep, Pause]);
        assert_eq!(allowed(&server("auto", 1, 1, false), none), [Sleep, Pause]);
    }

    #[test]
    fn flags_come_from_the_service() {
        let service = |annotations| {
            let v = json!({ "metadata": { "annotations": annotations } });
            Flags::of(&serde_json::from_value(v).unwrap_or_default())
        };
        assert_eq!(service(json!(null)), flags(false, false));
        assert_eq!(
            service(json!({ AUTO_SCALE_UP: "true" })),
            flags(false, false)
        );
        assert_eq!(
            service(json!({ AUTO_SCALE_UP: "false" })),
            flags(true, false)
        );
        assert_eq!(
            service(json!({ RESTORING: "b284db70" })),
            flags(false, true)
        );
    }

    #[test]
    fn restore_point_ids_are_plain_hex() {
        assert!(valid_point("b284db70"));
        for bad in ["", "latest", "b284db7", "b284db70:/x", "--delete0"] {
            assert!(!valid_point(bad), "{bad}");
        }
    }

    #[test]
    fn restore_failures_say_whether_the_world_changed() {
        let before = "mc-ui: downloading the restore point\nFatal: no such snapshot";
        assert!(matches!(
            RestoreOutcome::of(JobEnd::Failed(before.to_string())),
            RestoreOutcome::Untouched(_)
        ));
        let during = "mc-ui: swapping in the restored world\nrsync error";
        assert!(matches!(
            RestoreOutcome::of(JobEnd::Failed(during.to_string())),
            RestoreOutcome::HalfSwapped(_)
        ));
        // The script has to keep printing the line this depends on.
        let say = RESTORE_SWAPPING.replace(JOB_SAY, "say \"");
        assert!(WORLD_SCRIPT.contains(&say));
    }

    const RESTORE: WorldTask = WorldTask::Restore {
        point: "b284db70",
        save_current: true,
    };

    #[test]
    fn restore_job_mounts_only_this_world_writable() {
        let set = server("auto", 0, 0, true);
        let job = world_job("x", &set, RESTORE).ok();
        let json = serde_json::to_value(job).unwrap_or_default();
        let pod = &json["spec"]["template"];
        let container = &pod["spec"]["containers"][0];
        assert_eq!(
            container["volumeMounts"],
            json!([{ "name": "world", "mountPath": "/data" }])
        );
        assert_eq!(
            pod["spec"]["volumes"][0]["persistentVolumeClaim"]["claimName"],
            "mc-x-pvc"
        );
        let env = container["env"].as_array().cloned().unwrap_or_default();
        assert!(env.contains(&json!({ "name": "SNAPSHOT", "value": "b284db70" })));
        assert!(env.contains(&json!({ "name": "BACKUP_HOST", "value": "mc-x-0" })));
        assert_eq!(pod["metadata"]["labels"], json!({ WORLD_JOB_LABEL: "x" }));
        assert_eq!(json["spec"]["backoffLimit"], 0);
        assert!(world_job("x", &server("auto", 0, 0, false), RESTORE).is_err());
    }

    #[test]
    fn checkpoint_job_cannot_write_to_the_world() {
        let job = world_job("x", &server("auto", 0, 0, true), WorldTask::Checkpoint).ok();
        let json = serde_json::to_value(job).unwrap_or_default();
        let container = &json["spec"]["template"]["spec"]["containers"][0];
        assert_eq!(container["volumeMounts"][0]["readOnly"], true);
        // An empty SNAPSHOT is what makes world.sh stop after saving.
        let env = container["env"].as_array().cloned().unwrap_or_default();
        assert!(env.contains(&json!({ "name": "SNAPSHOT", "value": "" })));
    }

    #[test]
    fn one_action_at_a_time_per_server() {
        let control = Control::default();
        assert!(control.begin("a", Action::Pause));
        assert!(!control.begin("a", Action::Wake));
        assert!(control.begin("b", Action::Wake));
        control.update("a", OpState::Failed, "nope");
        assert!(control.begin("a", Action::Wake));
    }

    #[test]
    fn checkpoint_requires_a_saved_snapshot() {
        let good = "2026-12-19T18:29:46+0000 INFO snapshot b284db70 saved\n\
                    2026-12-19T18:29:46+0000 INFO Command executed successfully rcon-cli save-on";
        assert_eq!(
            checkpoint_result(true, good).ok().as_deref(),
            Some("b284db70")
        );
        assert!(checkpoint_result(false, good).is_err());
        // The script exits 0 here even though restic failed.
        let swallowed = "INFO using parent snapshot da635a3c\n\
                         ERROR Backup failed with exit code 1";
        assert!(checkpoint_result(true, swallowed).is_err());
        // Exit code 3: a snapshot was saved but some files were unreadable.
        let partial = "INFO snapshot b284db70 saved\nERROR Backup failed with exit code 3";
        assert!(checkpoint_result(true, partial).is_err());
        assert!(checkpoint_result(true, "").is_err());
    }

    #[test]
    fn restore_points_are_newest_first() {
        let out = concat!(
            "some warning\n",
            r#"[{"time":"2026-12-19T10:00:00.5Z","short_id":"aaaa","paths":["/data"]},"#,
            r#"{"time":"2026-12-19T11:00:00Z","short_id":"bbbb","summary":{"total_bytes_processed":42}}]"#,
        );
        let points = parse_restore_points(out).unwrap_or_default();
        assert_eq!(points.len(), 2);
        assert_eq!(points[0].id, "bbbb");
        assert_eq!(points[0].size_bytes, Some(42));
        assert_eq!(points[1].id, "aaaa");
        assert_eq!(points[1].size_bytes, None);
        assert!(parse_restore_points("[]").is_ok_and(|p| p.is_empty()));
        assert!(parse_restore_points("Fatal: wrong password").is_err());
    }

    #[test]
    fn restore_points_job_borrows_credentials_but_not_the_world() {
        let set = server("auto", 0, 0, true);
        let job = backup_container(&set).map(|c| restore_points_job("x", c));
        let json = serde_json::to_value(job).unwrap_or_default();
        let pod = &json["spec"]["template"];
        let container = &pod["spec"]["containers"][0];
        assert_eq!(container["image"], "itzg/mc-backup:1");
        assert_eq!(container["env"][0]["value"], "s3:repo");
        assert_eq!(
            container["envFrom"][0]["secretRef"]["name"],
            "mc-backup-secret"
        );
        assert!(container["volumeMounts"].is_null());
        assert!(pod["spec"]["volumes"].is_null());
        assert!(pod["metadata"]["labels"]["app"].is_null());
    }
}
