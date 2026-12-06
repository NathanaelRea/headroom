//! See docs/scheduler-redesign.md.

use crate::{
    config,
    host::{CpuSample, CpuTopology, HostSnapshot},
};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::Arc;

const GIB: f64 = (1_u64 << 30) as f64;
const CPU_HYSTERESIS: f64 = 0.5;

#[derive(Clone, Debug)]
pub struct Config {
    pub concurrent_spikes: usize,
    pub desktop_reserve_floor_gib: f64,
    pub memory_some_avg10_limit: f64,
    pub quiet_seconds: f64,
    pub quiet_idle_cpus: f64,
    pub quiet_core_busy_percent: f64,
    pub max_parallel: Option<usize>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            desktop_reserve_floor_gib: 1.,
            concurrent_spikes: 1,
            memory_some_avg10_limit: 5.,
            quiet_seconds: 10.,
            quiet_idle_cpus: 1.5,
            quiet_core_busy_percent: 50.,
            max_parallel: None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Reservation {
    pub cpus: f64,
    pub memory_bytes: u64,
}

impl Reservation {
    pub fn new(config: &config::Config, cpus: usize, memory_bytes: u64) -> Self {
        Self {
            cpus: cpus as f64 * config.user_reserve_cpu_fraction,
            memory_bytes: (memory_bytes as f64 * config.user_reserve_memory_fraction) as u64,
        }
    }

    pub fn description(self) -> String {
        let cpu_unit = if self.cpus == 1. { "CPU" } else { "CPUs" };
        format!(
            "{} {cpu_unit} / {} GiB reserved for user",
            gib_text(self.cpus),
            gib_text(self.memory_bytes as f64 / GIB)
        )
    }

    fn cpu_limit(self, cpus: usize) -> Option<f64> {
        (self.cpus > 0.).then_some(cpus as f64 - self.cpus)
    }

    fn reason(self, shortfall: Option<f64>) -> WaitReason {
        WaitReason::new(
            format!("waiting: {}", self.description()),
            "user_reservation",
            shortfall,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinRequest {
    Auto,
    Explicit(usize),
}

#[derive(Clone, Debug)]
pub struct RunningJob<'a> {
    pub id: i64,
    pub memory_gib: f64,
    pub spike_gib: f64,
    pub used_bytes: u64,
    pub quiet: bool,
    pub pin_cpu: Option<usize>,
    pub exclusive: &'a [String],
    /// Predicted seconds left in this run. Negative once it overruns; `None` without history.
    pub remaining_seconds: Option<f64>,
    /// Launched ahead of a waiting quiet job.
    pub backfilled: bool,
}

#[derive(Clone, Debug)]
pub struct WaitingJob<'a> {
    pub id: i64,
    pub memory_gib: f64,
    pub spike_gib: f64,
    pub quiet: bool,
    pub pin_cpu: Option<PinRequest>,
    pub quiet_window: QuietWindow,
    pub exclusive: &'a [String],
    pub awaiting_caller: bool,
    /// Predicted runtime from the rule's successful history.
    pub runtime_seconds: Option<f64>,
}

pub struct AdmissionInput<'a> {
    pub config: &'a Config,
    pub host: &'a HostSnapshot,
    /// Empty when neither held nor foreground-blocked.
    pub hold_reason: &'a str,
    pub reservation: Option<Reservation>,
    pub outside: OutsideResources,
    pub running: &'a [RunningJob<'a>],
    pub allowed_cpus: &'a BTreeSet<usize>,
    pub topology: &'a CpuTopology,
    /// Monotonic seconds, on the same clock as previous ticks.
    pub now: f64,
    pub generation: &'a str,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WaitReason {
    pub message: String,
    pub category: String,
    pub shortfall_gib: Option<f64>,
}

impl WaitReason {
    fn plain(message: &str) -> Self {
        Self::new(message.into(), message, None)
    }

    fn new(message: String, category: &str, shortfall_gib: Option<f64>) -> Self {
        Self {
            message,
            category: category.into(),
            shortfall_gib,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    Launch { pin_cpu: Option<usize> },
    Wait(WaitReason),
    Error(String),
}

#[derive(Clone, Debug)]
pub struct JobDecision {
    pub id: i64,
    pub decision: Decision,
    /// Carry into the next tick for waiting jobs.
    pub quiet_window: QuietWindow,
    /// Predicted runtime when the job launches ahead of a waiting quiet job.
    pub backfill_seconds: Option<f64>,
}

pub fn order_reason(
    quiet: bool,
    running: &[RunningJob<'_>],
    earlier_quiet: bool,
) -> Option<&'static str> {
    if running.iter().any(|job| job.quiet) {
        Some("quiet benchmark running")
    } else if earlier_quiet {
        Some("waiting for an earlier quiet benchmark")
    } else if quiet && !running.is_empty() {
        Some("quiet benchmark waiting for running jobs to finish")
    } else {
        None
    }
}

// Use six significant digits for memory estimates in admission messages.
fn gib_text(value: f64) -> String {
    let scientific = format!("{value:.5e}");
    let Some((mantissa, exponent)) = scientific.split_once('e') else {
        return scientific;
    };
    let exponent: i32 = exponent.parse().expect("formatted decimal exponent");
    let trim = |s: String| s.trim_end_matches('0').trim_end_matches('.').to_owned();
    if !(-4..6).contains(&exponent) {
        return format!("{}e{exponent:+03}", trim(mantissa.into()));
    }
    let precision = (5 - exponent) as usize;
    let fixed = format!("{value:.precision$}");
    if precision == 0 { fixed } else { trim(fixed) }
}

struct MemoryRequest {
    candidate_gib: f64,
    candidate_peak_gib: f64,
    unspent_gib: f64,
    spike_buffer_gib: f64,
}

fn memory_request(
    cfg: &Config,
    host: &HostSnapshot,
    job: &WaitingJob<'_>,
    running: &[RunningJob<'_>],
) -> MemoryRequest {
    let candidate_peak_gib = job.memory_gib + job.spike_gib;
    if cfg.concurrent_spikes == 0 {
        let committed = running
            .iter()
            .map(|job| job.memory_gib + job.spike_gib)
            .sum();
        return MemoryRequest {
            candidate_gib: candidate_peak_gib,
            candidate_peak_gib,
            unspent_gib: legacy_unspent(host, committed),
            spike_buffer_gib: 0.,
        };
    }
    let mut spikes = vec![job.spike_gib];
    let mut unspent_gib = 0.;
    for job in running {
        let used = job.used_bytes as f64 / GIB;
        if used <= job.memory_gib {
            unspent_gib += job.memory_gib - used;
            spikes.push(job.spike_gib);
        }
    }
    spikes.sort_unstable_by(|a, b| b.total_cmp(a));
    MemoryRequest {
        candidate_gib: job.memory_gib,
        candidate_peak_gib,
        unspent_gib,
        spike_buffer_gib: spikes.into_iter().take(cfg.concurrent_spikes).sum(),
    }
}

fn legacy_unspent(host: &HostSnapshot, committed_gib: f64) -> f64 {
    (committed_gib - host.batch_used_bytes as f64 / GIB).max(0.)
}

fn memory_reason(
    cfg: &Config,
    host: &HostSnapshot,
    request: MemoryRequest,
    outside_growth_bytes: u64,
    user: Option<(Reservation, u64)>,
) -> Result<Option<WaitReason>, String> {
    let need = request.candidate_gib + request.spike_buffer_gib;
    let need_bytes = need * GIB;
    let spike_note = if request.spike_buffer_gib > 0. {
        format!(" and {:.1} GiB spike buffer", request.spike_buffer_gib)
    } else {
        String::new()
    };
    let limits = || {
        host.cgroups.iter().flat_map(|group| {
            [
                ("memory.max", group.memory_max),
                ("memory.high", group.memory_high),
            ]
            .into_iter()
            .filter_map(move |(name, limit)| Some((group, name, limit? as f64)))
        })
    };
    for (group, name, limit) in limits() {
        if limit <= request.candidate_peak_gib * GIB {
            return Err(format!(
                "{} GiB request cannot fit under {}/{name}",
                gib_text(request.candidate_peak_gib),
                group.name
            ));
        }
    }
    let available = host.mem_available_bytes as f64 / GIB;
    let reserve = cfg
        .desktop_reserve_floor_gib
        .max(outside_growth_bytes as f64 / GIB);
    let required = need + reserve + request.unspent_gib;
    if available < required {
        return Ok(Some(WaitReason::new(
            format!(
                "{available:.1} GiB available; {required:.1} GiB needed including desktop reserve{spike_note}"
            ),
            "host_memory",
            Some(required - available),
        )));
    }
    for (group, name, limit) in limits() {
        let current = group.used_bytes as f64 + request.unspent_gib * GIB;
        if limit - current < need_bytes {
            let category = format!("{}/{name}", group.name);
            return Ok(Some(WaitReason::new(
                format!(
                    "waiting for {} GiB under {category}{}",
                    gib_text(need),
                    if request.spike_buffer_gib > 0. {
                        format!(
                            " including {:.1} GiB spike buffer",
                            request.spike_buffer_gib
                        )
                    } else {
                        String::new()
                    }
                ),
                &category,
                Some((need_bytes + current - limit) / GIB),
            )));
        }
    }
    let avg = host.memory_some_avg10;
    if avg >= cfg.memory_some_avg10_limit {
        return Ok(Some(WaitReason::new(
            format!("host memory pressure {avg:.1}%"),
            "memory_pressure",
            None,
        )));
    }
    Ok(user.and_then(|(reservation, outside_memory)| {
        let extra = reservation.memory_bytes.saturating_sub(outside_memory) as f64 / GIB;
        let shortfall = required + extra - available;
        (shortfall > 0.).then(|| reservation.reason(Some(shortfall)))
    }))
}

pub fn cpu_load(before: &CpuSample, after: &CpuSample) -> (f64, f64) {
    if after.is_empty() || before.keys().ne(after.keys()) {
        return (after.len() as f64, 100.);
    }
    let mut total_busy = 0.;
    let mut busiest = f64::NEG_INFINITY;
    for (cpu, &(total, idle)) in after {
        let (old_total, old_idle) = before[cpu];
        let delta = total.saturating_sub(old_total);
        let busy = if delta == 0 {
            100.
        } else {
            100. * (1. - (i128::from(idle) - i128::from(old_idle)) as f64 / delta as f64)
        };
        total_busy += busy;
        busiest = busiest.max(busy);
    }
    (total_busy / 100., busiest)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct OutsideResources {
    pub smoothed_cpus: f64,
    reserved_cpus: f64,
    memory_growth: u64,
    pub memory_bytes: u64,
}

impl OutsideResources {
    fn cpu_limit(self, cpus: usize) -> Option<f64> {
        (self.reserved_cpus > 0.).then(|| (cpus as f64 - self.reserved_cpus).max(1.))
    }

    pub fn batch_cpu_limit(self, cpus: usize, reservation: Option<Reservation>) -> Option<f64> {
        [
            self.cpu_limit(cpus),
            reservation.and_then(|r| r.cpu_limit(cpus)),
        ]
        .into_iter()
        .flatten()
        .reduce(f64::min)
        .map(|limit| limit.max(0.1))
    }

    fn slot_limit(self, cpus: usize) -> Option<usize> {
        self.cpu_limit(cpus).map(|limit| limit.floor() as usize)
    }

    fn cpu_reason(self) -> WaitReason {
        WaitReason::new(
            format!(
                "waiting: {:.1} CPUs busy outside Headroom",
                self.smoothed_cpus
            ),
            "outside_cpu",
            None,
        )
    }
}

#[derive(Default)]
pub struct OutsideUsage {
    previous: Option<(f64, CpuSample, Option<u64>)>,
    above_tolerance_seconds: f64,
    memory: VecDeque<(f64, u64)>,
    pub resources: OutsideResources,
    pub raw_cpus: Option<f64>,
}

impl OutsideUsage {
    pub fn has_sample(&self) -> bool {
        self.previous.is_some()
    }

    pub fn seed_cpu(&mut self, outside_cpus: f64, tolerance: f64) {
        self.resources.smoothed_cpus = outside_cpus;
        self.resources.reserved_cpus = (outside_cpus - tolerance).max(0.);
        self.above_tolerance_seconds = 0.;
    }

    pub fn observe(
        &mut self,
        now: f64,
        host: &HostSnapshot,
        batch_usec: Option<u64>,
        tolerance: f64,
        cpu_window_seconds: f64,
        memory_window_seconds: f64,
    ) {
        // MemAvailable already includes most reclaimable file cache.
        let outside_memory = host
            .mem_total_bytes
            .saturating_sub(host.mem_available_bytes)
            .saturating_sub(host.batch_non_file_bytes);
        if memory_window_seconds == 0. {
            self.memory.clear();
        } else {
            self.memory.push_back((now, outside_memory));
        }
        while self
            .memory
            .front()
            .is_some_and(|(then, _)| now - then > memory_window_seconds)
        {
            self.memory.pop_front();
        }
        let peak = self
            .memory
            .iter()
            .map(|&(_, bytes)| bytes)
            .max()
            .unwrap_or(outside_memory);
        self.resources.memory_growth = peak - outside_memory;
        self.resources.memory_bytes = outside_memory;
        self.raw_cpus = None;

        let before = self.previous.replace((now, host.cpus.clone(), batch_usec));
        let Some((then, cpus, previous_usec)) = before else {
            return;
        };
        let elapsed = now - then;
        // Skip an interval if the slice counter reset, or if host CPU accounting changed.
        let Some(batch_delta) = batch_usec
            .zip(previous_usec)
            .and_then(|(current, previous)| current.checked_sub(previous))
        else {
            self.above_tolerance_seconds = 0.;
            return;
        };
        if elapsed <= 0.
            || cpus.is_empty()
            || cpus.keys().ne(host.cpus.keys())
            || cpus
                .iter()
                .any(|(cpu, &(total, _))| host.cpus[cpu].0 <= total)
        {
            self.above_tolerance_seconds = 0.;
            return;
        }
        let (host_busy, _) = cpu_load(&cpus, &host.cpus);
        let outside = (host_busy - batch_delta as f64 / (elapsed * 1e6)).max(0.);
        self.raw_cpus = Some(outside);
        let weight = -(-elapsed / cpu_window_seconds).exp_m1();
        let resources = &mut self.resources;
        resources.smoothed_cpus += weight * (outside - resources.smoothed_cpus);
        let excess = (resources.smoothed_cpus - tolerance).max(0.);
        if outside > tolerance {
            self.above_tolerance_seconds += elapsed;
        } else {
            self.above_tolerance_seconds = 0.;
        }
        if resources.reserved_cpus == 0. {
            // Require sustained load before engaging even if a burst moves the average.
            if self.above_tolerance_seconds >= cpu_window_seconds / 4. && excess > 0. {
                resources.reserved_cpus = excess;
            }
        } else if outside <= tolerance && excess <= CPU_HYSTERESIS {
            resources.reserved_cpus = 0.;
        } else if (resources.reserved_cpus - excess).abs() >= CPU_HYSTERESIS {
            resources.reserved_cpus = excess;
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct QuietWindow {
    generation: String,
    samples: VecDeque<(f64, Arc<CpuSample>)>,
    retry: Option<RetryWindow>,
}

#[derive(Clone, Debug)]
struct RetryWindow {
    cpu_limit: f64,
    queued_at: f64,
}

impl QuietWindow {
    pub fn for_retry(mut self, cpu_limit: f64, queued_at: f64) -> Self {
        self.retry = Some(RetryWindow {
            cpu_limit,
            queued_at,
        });
        self
    }

    pub fn observe(
        &mut self,
        now: f64,
        sample: &CpuSample,
        generation: &str,
        blocked: bool,
        seconds: f64,
    ) {
        if blocked || self.generation != generation {
            self.samples.clear();
            generation.clone_into(&mut self.generation);
        }
        if self
            .retry
            .as_ref()
            .is_some_and(|retry| blocked || now < retry.queued_at)
        {
            return;
        }
        if self.samples.back().is_none_or(|(last, _)| *last != now) {
            self.samples.push_back((now, Arc::new(sample.clone())));
        }
        while self.samples.len() > 2 && now - self.samples[1].0 >= seconds {
            self.samples.pop_front();
        }
    }

    pub fn reason(&self, cfg: &Config) -> Option<WaitReason> {
        if let (Some((began, first)), Some((now, last))) =
            (self.samples.front(), self.samples.back())
            && now - began >= cfg.quiet_seconds
        {
            let (total, busiest) = cpu_load(first, last);
            let limit = self.retry.as_ref().map_or(cfg.quiet_idle_cpus, |retry| {
                retry.cpu_limit.min(cfg.quiet_idle_cpus)
            });
            return (total > limit || busiest > cfg.quiet_core_busy_percent).then(||
                WaitReason::new(
                    format!("waiting for quiet CPU (outside load {total:.1} CPUs, busiest core {busiest:.0}%)"),
                    "quiet_cpu_busy", None,
                ));
        }
        Some(WaitReason::plain("waiting for quiet CPU window"))
    }
}

pub fn available_pin(
    request: PinRequest,
    used: &BTreeSet<usize>,
    allowed: &BTreeSet<usize>,
    topology: &CpuTopology,
) -> Result<Option<usize>, String> {
    if let PinRequest::Explicit(cpu) = request {
        if !allowed.contains(&cpu) {
            return Err(format!("CPU {cpu} is outside the service affinity mask"));
        }
        return Ok((!used.contains(&cpu)).then_some(cpu));
    }
    let mut free = allowed.difference(used).copied();
    Ok(free
        .clone()
        .find(|cpu| {
            topology
                .get(cpu)
                .is_none_or(|siblings| siblings.is_disjoint(used))
        })
        .or_else(|| free.next()))
}

fn evaluate(
    input: &AdmissionInput<'_>,
    job: &WaitingJob<'_>,
    running: &[RunningJob<'_>],
    earlier_quiet: Option<i64>,
    exclusive: Option<WaitReason>,
) -> JobDecision {
    let mut quiet_window = job.quiet_window.clone();
    let early_gate = || {
        if !input.hold_reason.is_empty() {
            return Ok(Some(WaitReason::plain(input.hold_reason)));
        }
        if exclusive.is_some() {
            return Ok(exclusive);
        }
        if let Some(reason) = order_reason(job.quiet, running, earlier_quiet.is_some()) {
            let mut wait = WaitReason::plain(reason);
            if reason == "waiting for an earlier quiet benchmark"
                && let Some(id) = earlier_quiet
            {
                wait.message = format!("{reason} #{id}");
            }
            return Ok(Some(wait));
        }
        if let Some(reservation) = input.reservation.filter(|_| job.quiet) {
            return Ok(Some(reservation.reason(None)));
        }
        memory_reason(
            input.config,
            input.host,
            memory_request(input.config, input.host, job, running),
            input.outside.memory_growth,
            input.reservation.map(|r| (r, input.outside.memory_bytes)),
        )
    };
    let gate = early_gate();
    if job.quiet {
        quiet_window.observe(
            input.now,
            &input.host.cpus,
            input.generation,
            !matches!(gate, Ok(None)),
            input.config.quiet_seconds,
        );
    }
    let decision = match gate {
        Err(message) => Decision::Error(message),
        Ok(reason) => match reason.or_else(|| {
            job.quiet
                .then(|| quiet_window.reason(input.config))
                .flatten()
        }) {
            Some(reason) => Decision::Wait(reason),
            None => match job.pin_cpu {
                None => Decision::Launch { pin_cpu: None },
                Some(request) => {
                    let used = running.iter().filter_map(|job| job.pin_cpu).collect();
                    match available_pin(request, &used, input.allowed_cpus, input.topology) {
                        Ok(Some(cpu)) => Decision::Launch { pin_cpu: Some(cpu) },
                        Ok(None) => {
                            Decision::Wait(WaitReason::plain("waiting for an available pinned CPU"))
                        }
                        Err(message) => Decision::Error(message),
                    }
                }
            },
        },
    };
    JobDecision {
        id: job.id,
        decision,
        quiet_window,
        backfill_seconds: None,
    }
}

fn configured_slot_limit(input: &AdmissionInput<'_>) -> usize {
    input
        .config
        .max_parallel
        .unwrap_or(input.allowed_cpus.len())
        .max(1)
}

pub fn slot_limit(input: &AdmissionInput<'_>) -> usize {
    let (user, outside) = resource_slot_limits(input);
    user.into_iter()
        .chain(outside)
        .fold(configured_slot_limit(input), usize::min)
}

fn resource_slot_limits(input: &AdmissionInput<'_>) -> (Option<usize>, Option<usize>) {
    let cpus = input.allowed_cpus.len();
    (
        input
            .reservation
            .and_then(|r| r.cpu_limit(cpus))
            .map(|limit| limit.floor() as usize),
        input.outside.slot_limit(cpus),
    )
}

fn slot_reason(
    input: &AdmissionInput<'_>,
    occupied: usize,
    configured: usize,
) -> Option<WaitReason> {
    let (user, outside) = resource_slot_limits(input);
    if let Some(cap) = user
        && cap <= outside.unwrap_or(usize::MAX)
        && cap <= configured
        && occupied >= cap
    {
        return input.reservation.map(|r| r.reason(None));
    }
    if outside.is_some_and(|cap| cap < configured && occupied >= cap) {
        return Some(input.outside.cpu_reason());
    }
    (occupied >= configured).then(|| {
        WaitReason::new(
            "waiting for an available job slot".into(),
            "max_parallel",
            None,
        )
    })
}

fn held_resources<'a>(running: &[RunningJob<'a>]) -> HashMap<&'a str, i64> {
    running
        .iter()
        .flat_map(|job| job.exclusive.iter().map(|name| (name.as_str(), job.id)))
        .collect()
}

fn exclusive_reason(
    resources: &[String],
    held: &HashMap<&str, i64>,
    queued: &HashMap<&str, i64>,
) -> Option<WaitReason> {
    let find = |owners: &HashMap<&str, i64>| {
        resources
            .iter()
            .find_map(|name| Some((name, *owners.get(name.as_str())?)))
    };
    let message = if let Some((name, id)) = find(held) {
        format!("job #{id} holds {name:?}")
    } else if let Some((name, id)) = find(queued) {
        format!("job #{id} is ahead for {name:?}")
    } else {
        return None;
    };
    Some(WaitReason::new(message, "exclusive", None))
}

/// Backfilled runs must finish this much sooner than the quiet job's predicted start.
const BACKFILL_RUNTIME_FACTOR: f64 = 1.25;
const BACKFILL_MARGIN_SECONDS: f64 = 5.;

/// Seconds until the running jobs are predicted to finish, when a waiting quiet job
/// can safely let shorter work run first. `None` disables backfilling: a quiet job is
/// running, a running job has no runtime history, or a backfilled job overran.
fn backfill_window(running: &[RunningJob<'_>]) -> Option<f64> {
    running.iter().try_fold(0_f64, |window, job| {
        let remaining = job.remaining_seconds?;
        (!job.quiet && !(job.backfilled && remaining < 0.)).then(|| window.max(remaining))
    })
}

fn fits_backfill(job: &WaitingJob<'_>, window: Option<f64>) -> Option<f64> {
    let runtime = job.runtime_seconds?;
    (!job.quiet && runtime * BACKFILL_RUNTIME_FACTOR + BACKFILL_MARGIN_SECONDS <= window?)
        .then_some(runtime)
}

pub fn admit(input: &AdmissionInput<'_>, waiting: &[WaitingJob<'_>]) -> Vec<JobDecision> {
    let configured = configured_slot_limit(input);
    let mut running = input.running.to_vec();
    let mut held = held_resources(&running);
    let mut queued = HashMap::new();
    let mut earlier_quiet = None;
    // Fixed when the first quiet job starts waiting, so backfilled launches cannot extend it.
    let mut quiet_window = None;
    let mut decisions = Vec::with_capacity(waiting.len());
    for job in waiting {
        let exclusive = exclusive_reason(job.exclusive, &held, &queued);
        // A quiet job only starts draining the queue once its resources are available.
        let drains_queue = job.quiet && exclusive.is_none();
        if job.awaiting_caller {
            if drains_queue {
                break;
            }
            for name in job.exclusive {
                queued.entry(name.as_str()).or_insert(job.id);
            }
            continue;
        }
        let backfill = earlier_quiet.and_then(|_| fits_backfill(job, quiet_window));
        let ahead_of = if backfill.is_some() {
            None
        } else {
            earlier_quiet
        };
        let mut result = evaluate(input, job, &running, ahead_of, exclusive);
        if matches!(result.decision, Decision::Launch { .. })
            && let Some(reason) = slot_reason(input, running.len(), configured)
        {
            result.decision = Decision::Wait(reason);
        }
        match result.decision {
            Decision::Launch { pin_cpu } => {
                held.extend(job.exclusive.iter().map(|name| (name.as_str(), job.id)));
                result.backfill_seconds = backfill;
                running.push(RunningJob {
                    id: job.id,
                    memory_gib: job.memory_gib,
                    spike_gib: job.spike_gib,
                    used_bytes: 0,
                    quiet: job.quiet,
                    pin_cpu,
                    exclusive: job.exclusive,
                    remaining_seconds: job.runtime_seconds,
                    backfilled: backfill.is_some(),
                });
            }
            Decision::Wait(_) => {
                for name in job.exclusive {
                    queued.entry(name.as_str()).or_insert(job.id);
                }
                if drains_queue && earlier_quiet.is_none() {
                    earlier_quiet = Some(job.id);
                    quiet_window = backfill_window(&running);
                }
            }
            Decision::Error(_) => {}
        }
        decisions.push(result);
    }
    decisions
}

/// Evaluate the first waiting job without the configured job cap or changes to its stored window.
pub fn extra_slot(input: &AdmissionInput<'_>, waiting: &[WaitingJob<'_>]) -> Option<Decision> {
    let job = waiting.first()?;
    let exclusive = exclusive_reason(
        job.exclusive,
        &held_resources(input.running),
        &HashMap::new(),
    );
    let decision = evaluate(input, job, input.running, None, exclusive).decision;
    if matches!(decision, Decision::Launch { .. })
        && let Some(reason) = slot_reason(input, input.running.len(), usize::MAX)
    {
        return Some(Decision::Wait(reason));
    }
    Some(decision)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy_memory_reason(
        cfg: &Config,
        host: &HostSnapshot,
        need: f64,
        outside_growth_bytes: u64,
        user: Option<(Reservation, u64)>,
        committed_gib: f64,
    ) -> Result<Option<WaitReason>, String> {
        memory_reason(
            cfg,
            host,
            MemoryRequest {
                candidate_gib: need,
                candidate_peak_gib: need,
                unspent_gib: legacy_unspent(host, committed_gib),
                spike_buffer_gib: 0.,
            },
            outside_growth_bytes,
            user,
        )
    }

    use crate::host::CgroupMemory;

    fn sample(total: u64, busy: &[u64]) -> CpuSample {
        busy.iter()
            .enumerate()
            .map(|(cpu, busy)| (cpu, (total, total - busy)))
            .collect()
    }

    #[test]
    fn memory_admission_shares_the_largest_spikes() {
        let mut host = HostSnapshot {
            mem_available_bytes: 14 << 30,
            batch_used_bytes: 8 << 30,
            cgroups: vec![CgroupMemory {
                name: "batch".into(),
                used_bytes: 8 << 30,
                memory_max: Some(21 << 30),
                memory_high: Some(21 << 30),
            }],
            ..HostSnapshot::default()
        };
        let mut running = [1, 2].map(|id| RunningJob {
            id,
            memory_gib: 6.,
            spike_gib: if id == 1 { 3. } else { 2. },
            used_bytes: 4 << 30,
            quiet: false,
            pin_cpu: None,
            exclusive: &[],
            remaining_seconds: None,
            backfilled: false,
        });
        let job = WaitingJob {
            id: 3,
            memory_gib: 6.,
            spike_gib: 1.,
            quiet: false,
            pin_cpu: None,
            quiet_window: QuietWindow::default(),
            exclusive: &[],
            awaiting_caller: false,
            runtime_seconds: None,
        };
        let check = |k, host: &HostSnapshot, running: &[RunningJob<'_>]| {
            let cfg = Config {
                concurrent_spikes: k,
                ..Config::default()
            };
            let request = memory_request(&cfg, host, &job, running);
            memory_reason(&cfg, host, request, 0, None).unwrap()
        };
        assert_eq!(check(1, &host, &running), None);
        assert_eq!(
            check(0, &host, &running),
            legacy_memory_reason(&Config::default(), &host, 7., 0, None, 17.).unwrap()
        );
        assert_eq!(check(0, &host, &running).unwrap().shortfall_gib, Some(3.));
        let reason = check(2, &host, &running).unwrap();
        assert_eq!(reason.shortfall_gib, Some(2.));
        assert!(reason.message.contains("5.0 GiB spike buffer"));
        host.mem_available_bytes = 17 << 30;
        let reason = check(2, &host, &running).unwrap();
        assert_eq!(reason.category, "batch/memory.max");
        assert_eq!(reason.shortfall_gib, Some(2.));
        assert!(reason.message.contains("5.0 GiB spike buffer"));
        host.cgroups[0].memory_max = None;
        assert_eq!(
            check(2, &host, &running).unwrap().category,
            "batch/memory.high"
        );

        running[0].used_bytes = 9 << 30;
        host.mem_available_bytes = 12 << 30;
        host.batch_used_bytes = 13 << 30;
        host.cgroups[0].used_bytes = 13 << 30;
        host.cgroups[0].memory_high = Some(24 << 30);
        assert_eq!(check(1, &host, &running), None);
        assert_eq!(check(2, &host, &running), None);
        host.mem_available_bytes = 11 << 30;
        assert_eq!(check(2, &host, &running).unwrap().shortfall_gib, Some(1.));
    }

    #[test]
    fn quiet_benchmarks_run_alone_and_drain_the_queue() {
        let mut running = vec![RunningJob {
            id: 1,
            memory_gib: 4.,
            spike_gib: 0.,
            used_bytes: 0,
            quiet: false,
            pin_cpu: None,
            exclusive: &[],
            remaining_seconds: None,
            backfilled: false,
        }];
        assert_eq!(order_reason(false, &running, false), None);
        assert_eq!(
            order_reason(true, &running, false),
            Some("quiet benchmark waiting for running jobs to finish")
        );
        for quiet in [false, true] {
            assert_eq!(
                order_reason(quiet, &running, true),
                Some("waiting for an earlier quiet benchmark")
            );
        }
        running[0].quiet = true;
        assert_eq!(
            order_reason(false, &running, false),
            Some("quiet benchmark running")
        );
    }

    #[test]
    fn unallocated_commitments_count_against_memory() {
        let cfg = Config {
            desktop_reserve_floor_gib: 6.,
            ..Config::default()
        };
        let host = HostSnapshot {
            mem_available_bytes: 16 << 30,
            batch_used_bytes: 1 << 30,
            ..HostSnapshot::default()
        };
        assert_eq!(legacy_memory_reason(&cfg, &host, 4., 0, None, 4.), Ok(None));
        let reason = legacy_memory_reason(&cfg, &host, 4., 0, None, 8.)
            .unwrap()
            .unwrap();
        assert_eq!(
            reason.message,
            "16.0 GiB available; 17.0 GiB needed including desktop reserve"
        );
        assert_eq!(reason.shortfall_gib, Some(1.));
    }

    #[test]
    fn memory_limits_and_pressure() {
        let cfg = Config::default();
        let mut host = HostSnapshot {
            mem_available_bytes: 32 << 30,
            cgroups: vec![CgroupMemory {
                name: "batch.slice".into(),
                used_bytes: 4 << 30,
                memory_max: Some(8 << 30),
                memory_high: Some(6 << 30),
            }],
            ..HostSnapshot::default()
        };
        let reason = legacy_memory_reason(&cfg, &host, 3., 0, None, 0.)
            .unwrap()
            .unwrap();
        assert_eq!(
            reason.message,
            "waiting for 3 GiB under batch.slice/memory.high"
        );
        assert_eq!(reason.category, "batch.slice/memory.high");
        assert_eq!(reason.shortfall_gib, Some(1.));
        assert_eq!(
            legacy_memory_reason(&cfg, &host, 8., 0, None, 0.).unwrap_err(),
            "8 GiB request cannot fit under batch.slice/memory.max"
        );
        host.cgroups.clear();
        host.memory_some_avg10 = cfg.memory_some_avg10_limit;
        assert_eq!(
            legacy_memory_reason(&cfg, &host, 3., 0, None, 0.)
                .unwrap()
                .unwrap()
                .category,
            "memory_pressure"
        );
    }

    #[test]
    fn cpu_load_reports_total_and_busiest_core() {
        assert_eq!(
            cpu_load(&sample(100, &[0, 0]), &sample(200, &[100, 0])),
            (1., 100.)
        );
    }

    fn observe_cpu(usage: &mut OutsideUsage, seconds: u64, ticks: &[u64], batch_usec: u64) {
        let host = HostSnapshot {
            cpus: sample(seconds * 100, ticks),
            ..HostSnapshot::default()
        };
        let memory_window = config::Config::default().outside_memory_window_seconds;
        usage.observe(
            seconds as f64,
            &host,
            Some(batch_usec),
            1.5,
            20.,
            memory_window,
        );
    }

    #[test]
    fn outside_cpu_subtracts_batch_usage_and_limits_admission() {
        let mut usage = OutsideUsage::default();
        for seconds in (0..=120).step_by(2) {
            // Twelve busy host CPUs include four accounted for by the batch slice.
            observe_cpu(
                &mut usage,
                seconds,
                &[seconds * 75; 16],
                seconds * 4_000_000,
            );
        }
        let config = Config::default();
        let host = HostSnapshot {
            mem_available_bytes: 64 << 30,
            ..HostSnapshot::default()
        };
        let cpus = (0..16).collect();
        let smaller_mask = (0..4).collect();
        let mut input = AdmissionInput {
            config: &config,
            host: &host,
            hold_reason: "",
            reservation: None,
            outside: usage.resources,
            running: &[],
            allowed_cpus: &cpus,
            topology: &CpuTopology::default(),
            now: 120.,
            generation: "",
        };
        let waiting: Vec<_> = (1..=16)
            .map(|id| WaitingJob {
                id,
                memory_gib: 1.,
                spike_gib: 0.,
                quiet: false,
                pin_cpu: None,
                quiet_window: QuietWindow::default(),
                exclusive: &[],
                awaiting_caller: false,
                runtime_seconds: None,
            })
            .collect();
        assert_eq!(slot_limit(&input), 9);
        let decisions = admit(&input, &waiting);
        assert!(
            decisions[..9]
                .iter()
                .all(|job| matches!(job.decision, Decision::Launch { .. }))
        );
        let reason = usage.resources.cpu_reason();
        assert_eq!(reason.message, "waiting: 8.0 CPUs busy outside Headroom");
        assert_eq!(reason.category, "outside_cpu");
        assert!(
            decisions[9..]
                .iter()
                .all(|job| job.decision == Decision::Wait(reason.clone()))
        );
        let running = vec![
            RunningJob {
                id: 0,
                memory_gib: 1.,
                spike_gib: 0.,
                used_bytes: 0,
                quiet: false,
                pin_cpu: None,
                exclusive: &[],
                remaining_seconds: None,
                backfilled: false,
            };
            9
        ];
        input.running = &running;
        assert_eq!(extra_slot(&input, &waiting), Some(Decision::Wait(reason)));

        input.allowed_cpus = &smaller_mask;
        input.running = &[];
        assert_eq!(slot_limit(&input), 1);
        assert!(matches!(
            admit(&input, &waiting)[0].decision,
            Decision::Launch { .. }
        ));
        assert_eq!(usage.resources.batch_cpu_limit(4, None), Some(1.));
        assert_eq!(
            usage.resources.batch_cpu_limit(
                16,
                Some(Reservation {
                    cpus: 10.,
                    memory_bytes: 0
                })
            ),
            Some(6.)
        );
    }

    #[test]
    fn outside_cpu_hysteresis_ignores_a_burst_and_recovers_after_sustained_load() {
        let mut usage = OutsideUsage::default();
        observe_cpu(&mut usage, 0, &[0; 32], 0);
        observe_cpu(&mut usage, 2, &[200; 32], 0);
        assert!(usage.resources.smoothed_cpus > 1.5);
        assert_eq!(usage.resources.batch_cpu_limit(32, None), None);
        observe_cpu(&mut usage, 4, &[200; 32], 0);
        assert_eq!(usage.resources.batch_cpu_limit(32, None), None);
        for seconds in (6..=124).step_by(2) {
            observe_cpu(&mut usage, seconds, &[200 + (seconds - 4) * 25; 32], 0);
        }
        let reduced = usage.resources.batch_cpu_limit(32, None).unwrap();
        assert!((25.5..26.).contains(&reduced));
        // A small change leaves the applied quota alone.
        observe_cpu(&mut usage, 126, &[3_254; 32], 0);
        assert_eq!(usage.resources.batch_cpu_limit(32, None), Some(reduced));
        // A single idle interval is not enough to remove the quota.
        observe_cpu(&mut usage, 128, &[3_254; 32], 0);
        assert!(usage.resources.batch_cpu_limit(32, None).is_some());
        for seconds in (130..=200).step_by(2) {
            observe_cpu(
                &mut usage,
                seconds,
                &[3_254; 32],
                (seconds - 128) * 1_000_000,
            );
        }
        // Batch time above host time is clamped to zero outside activity.
        assert!(usage.resources.smoothed_cpus >= 0.);
        assert_eq!(usage.resources.batch_cpu_limit(32, None), None);
    }

    #[test]
    fn adaptive_memory_reserve_uses_the_recent_outside_peak_and_floor() {
        let memory_window = config::Config::default().outside_memory_window_seconds;
        let mut usage = OutsideUsage::default();
        let mut host = HostSnapshot {
            mem_total_bytes: 32 << 30,
            mem_available_bytes: 15 << 30,
            batch_used_bytes: 3 << 30,
            batch_non_file_bytes: 3 << 30,
            ..HostSnapshot::default()
        };
        usage.observe(0., &host, None, 1.5, 20., memory_window);
        assert_eq!(usage.resources.memory_growth, 0);
        host.mem_available_bytes = 20 << 30;
        usage.observe(300., &host, None, 1.5, 20., memory_window);
        assert_eq!(usage.resources.memory_growth, 5 << 30);
        let mut config = Config::default();
        let required = |config: &Config, growth| {
            legacy_memory_reason(config, &host, 16., growth, None, 0.).unwrap()
        };
        assert_eq!(
            required(&config, usage.resources.memory_growth)
                .unwrap()
                .shortfall_gib,
            Some(1.)
        );
        config.desktop_reserve_floor_gib = 6.;
        assert_eq!(
            required(&config, usage.resources.memory_growth)
                .unwrap()
                .shortfall_gib,
            Some(2.)
        );
        usage.observe(302., &host, None, 1.5, 20., memory_window);
        assert_eq!(usage.resources.memory_growth, 0);
        assert!(required(&Config::default(), usage.resources.memory_growth).is_none());
    }

    #[test]
    fn outside_memory_window_expires_peaks_earlier_or_disables_growth() {
        let default_window = config::Config::default().outside_memory_window_seconds;
        for (window, initial_growth, later_growth) in
            [(default_window, 5, 5), (10., 5, 0), (0., 0, 0)]
        {
            let mut usage = OutsideUsage::default();
            let mut host = HostSnapshot {
                mem_total_bytes: 32 << 30,
                mem_available_bytes: 15 << 30,
                ..HostSnapshot::default()
            };
            usage.observe(0., &host, None, 1.5, 20., window);
            host.mem_available_bytes = 20 << 30;
            // A second sample at the same timestamp must still have zero growth
            // when the lookback is disabled.
            usage.observe(0., &host, None, 1.5, 20., window);
            assert_eq!(usage.resources.memory_growth, initial_growth << 30);
            usage.observe(11., &host, None, 1.5, 20., window);
            assert_eq!(usage.resources.memory_growth, later_growth << 30);
            assert_eq!(usage.resources.memory_bytes, 12 << 30);
        }
    }

    #[test]
    fn large_batch_file_cache_does_not_hide_outside_memory_growth() {
        let memory_window = config::Config::default().outside_memory_window_seconds;
        let mut usage = OutsideUsage::default();
        let mut host = HostSnapshot {
            mem_total_bytes: 32 << 30,
            mem_available_bytes: 25 << 30,
            // The batch holds 3 GiB of non-file memory and 15 GiB of file cache,
            // including 6 GiB of inactive file cache.
            batch_used_bytes: 12 << 30,
            batch_non_file_bytes: 3 << 30,
            ..HostSnapshot::default()
        };
        usage.observe(0., &host, None, 1.5, 20., memory_window);
        host.mem_available_bytes = 20 << 30;
        usage.observe(10., &host, None, 1.5, 20., memory_window);
        host.mem_available_bytes = 25 << 30;
        usage.observe(20., &host, None, 1.5, 20., memory_window);

        assert_eq!(usage.resources.memory_growth, 5 << 30);
        let reason = legacy_memory_reason(
            &Config::default(),
            &host,
            22.,
            usage.resources.memory_growth,
            None,
            0.,
        )
        .unwrap()
        .unwrap();
        assert_eq!(reason.shortfall_gib, Some(2.));
    }

    #[test]
    fn quiet_window_tolerates_desktop_spikes_but_not_sustained_load() {
        let cfg = Config::default();
        for (now, busy, expected) in [
            (10., [250, 50, 50, 50], ""),
            (10., [900, 0, 0, 0], "busiest core 90%"),
            (10., [500; 4], "outside load 2.0 CPUs"),
            (9., [0; 4], "waiting for quiet CPU window"),
        ] {
            let mut window = QuietWindow::default();
            window.observe(0., &sample(0, &[0; 4]), "", false, cfg.quiet_seconds);
            window.observe(now, &sample(1000, &busy), "", false, cfg.quiet_seconds);
            let reason = window.reason(&cfg);
            if expected.is_empty() {
                assert_eq!(reason, None);
            } else {
                assert!(reason.unwrap().message.contains(expected));
            }
        }
    }

    #[test]
    fn queued_benchmark_waits_for_a_full_quiet_window() {
        let cfg = Config {
            quiet_seconds: 2.,
            quiet_core_busy_percent: 40.,
            ..Config::default()
        };
        let mut window = QuietWindow::default();
        for (time, total, busy, blocked, category) in [
            (0., 0, 0, false, Some("waiting for quiet CPU window")),
            (1., 100, 100, false, Some("waiting for quiet CPU window")),
            (2., 200, 100, false, Some("quiet_cpu_busy")),
            (3., 300, 100, false, None),
            (4., 400, 100, true, Some("waiting for quiet CPU window")),
            (5., 500, 100, false, Some("waiting for quiet CPU window")),
            (6., 600, 100, false, None),
        ] {
            window.observe(
                time,
                &sample(total, &[busy]),
                "",
                blocked,
                cfg.quiet_seconds,
            );
            assert_eq!(
                window.reason(&cfg).as_ref().map(|r| r.category.as_str()),
                category
            );
        }
        window.observe(7., &sample(700, &[100]), "new", false, cfg.quiet_seconds);
        assert_eq!(
            window.reason(&cfg).unwrap().message,
            "waiting for quiet CPU window"
        );
    }

    #[test]
    fn retry_waits_for_fresh_samples_below_the_disturbance_threshold() {
        let cfg = Config {
            quiet_seconds: 2.,
            quiet_idle_cpus: 1.5,
            quiet_core_busy_percent: 100.,
            ..Config::default()
        };
        let mut window = QuietWindow::default().for_retry(0.5, 0.5);
        for (time, busy, blocked, reason) in [
            (0., 0, false, Some("waiting for quiet CPU window")),
            (1., 100, true, Some("waiting for quiet CPU window")),
            (2., 200, false, Some("waiting for quiet CPU window")),
            (3., 300, false, Some("waiting for quiet CPU window")),
            (4., 400, false, Some("quiet_cpu_busy")),
            (5., 450, false, Some("quiet_cpu_busy")),
            (6., 500, false, None),
        ] {
            window.observe(
                time,
                &sample(time as u64 * 100, &[busy]),
                "",
                blocked,
                cfg.quiet_seconds,
            );
            assert_eq!(
                window.reason(&cfg).as_ref().map(|r| r.category.as_str()),
                reason
            );
        }
    }

    #[test]
    fn auto_pin_spreads_jobs_and_reuses_released_cpu() {
        let allowed = BTreeSet::from([0, 1, 4, 5]);
        let topology = [(0, [0, 4]), (4, [0, 4]), (1, [1, 5]), (5, [1, 5])]
            .into_iter()
            .map(|(cpu, siblings)| (cpu, BTreeSet::from(siblings)))
            .collect();
        let mut used = BTreeSet::from([0]);
        for cpu in [1, 4, 5] {
            assert_eq!(
                available_pin(PinRequest::Auto, &used, &allowed, &topology),
                Ok(Some(cpu))
            );
            used.insert(cpu);
        }
        assert_eq!(
            available_pin(PinRequest::Auto, &used, &allowed, &topology),
            Ok(None)
        );
        used.remove(&1);
        assert_eq!(
            available_pin(PinRequest::Auto, &used, &allowed, &topology),
            Ok(Some(1))
        );
        assert_eq!(
            available_pin(PinRequest::Explicit(2), &used, &allowed, &topology).unwrap_err(),
            "CPU 2 is outside the service affinity mask"
        );
    }

    #[test]
    fn queue_walk_counts_launches_and_stops_at_waiting_quiet_job() {
        let cfg = Config {
            desktop_reserve_floor_gib: 6.,
            ..Config::default()
        };
        let host = HostSnapshot {
            mem_available_bytes: 17 << 30,
            ..HostSnapshot::default()
        };
        let input = AdmissionInput {
            config: &cfg,
            host: &host,
            hold_reason: "",
            reservation: None,
            outside: OutsideResources::default(),
            running: &[],
            allowed_cpus: &BTreeSet::from([0, 1, 2, 3, 4]),
            topology: &CpuTopology::default(),
            now: 0.,
            generation: "",
        };
        let waiting: Vec<_> = (1..=5)
            .map(|id| WaitingJob {
                id,
                memory_gib: 4.,
                spike_gib: 0.,
                quiet: id == 4,
                pin_cpu: Some(PinRequest::Auto),
                quiet_window: QuietWindow::default(),
                exclusive: &[],
                awaiting_caller: false,
                runtime_seconds: None,
            })
            .collect();
        let decisions = admit(&input, &waiting);
        assert_eq!(decisions[0].decision, Decision::Launch { pin_cpu: Some(0) });
        assert_eq!(decisions[1].decision, Decision::Launch { pin_cpu: Some(1) });
        assert!(
            matches!(&decisions[2].decision, Decision::Wait(r) if r.category == "host_memory" && r.shortfall_gib == Some(1.))
        );
        assert!(
            matches!(&decisions[3].decision, Decision::Wait(r) if r.category == "quiet benchmark waiting for running jobs to finish")
        );
        assert!(
            matches!(&decisions[4].decision, Decision::Wait(r) if r.category == "waiting for an earlier quiet benchmark")
        );
    }

    #[test]
    fn backfills_only_work_predicted_to_finish_before_the_quiet_job_can_start() {
        let running = |remaining_seconds, backfilled| RunningJob {
            id: 1,
            memory_gib: 1.,
            spike_gib: 0.,
            used_bytes: 0,
            quiet: false,
            pin_cpu: None,
            exclusive: &[],
            remaining_seconds,
            backfilled,
        };
        let host = HostSnapshot {
            mem_available_bytes: 16 << 30,
            ..HostSnapshot::default()
        };
        let cpus = BTreeSet::from([0, 1, 2, 3]);
        let topology = CpuTopology::default();
        let config = Config::default();
        let input = |running| AdmissionInput {
            config: &config,
            host: &host,
            hold_reason: "",
            reservation: None,
            outside: OutsideResources::default(),
            running,
            allowed_cpus: &cpus,
            topology: &topology,
            now: 0.,
            generation: "",
        };
        let job = |id, runtime_seconds| WaitingJob {
            id,
            memory_gib: 1.,
            spike_gib: 0.,
            quiet: id == 2,
            pin_cpu: None,
            quiet_window: QuietWindow::default(),
            exclusive: &[],
            awaiting_caller: false,
            runtime_seconds,
        };
        // Job 3 fits before the running job ends. Job 4 has no history, job 5 would
        // finish too close to the quiet job's start, and job 6 fits after job 3 launched.
        let waiting = [
            job(2, Some(1.)),
            job(3, Some(60.)),
            job(4, None),
            job(5, Some(77.)),
            job(6, Some(10.)),
        ];
        let behind_quiet = |decision: &Decision| {
            matches!(decision, Decision::Wait(reason)
                if reason.message == "waiting for an earlier quiet benchmark #2")
        };
        let busy = [running(Some(100.), false)];
        let decisions = admit(&input(&busy), &waiting);
        assert!(matches!(&decisions[0].decision, Decision::Wait(reason)
            if reason.category == "quiet benchmark waiting for running jobs to finish"));
        assert_eq!(decisions[1].decision, Decision::Launch { pin_cpu: None });
        assert_eq!(decisions[1].backfill_seconds, Some(60.));
        assert!(behind_quiet(&decisions[2].decision));
        assert!(behind_quiet(&decisions[3].decision));
        assert_eq!(decisions[4].backfill_seconds, Some(10.));

        // Unknown or overrun predictions, and an idle batch, stop backfilling.
        let stopped = [
            vec![running(None, false)],
            vec![running(Some(100.), false), running(Some(-1.), true)],
            vec![],
        ];
        for running in &stopped {
            let decisions = admit(&input(running), &waiting);
            assert!(decisions[1..].iter().all(|job| behind_quiet(&job.decision)));
            assert!(decisions.iter().all(|job| job.backfill_seconds.is_none()));
        }
        // A non-backfilled job past its prediction leaves no room either.
        let late = [running(Some(-5.), false)];
        let decisions = admit(&input(&late), &waiting);
        assert!(decisions[1..].iter().all(|job| behind_quiet(&job.decision)));
    }

    #[test]
    fn exclusive_wait_preserves_resource_order_and_delays_the_quiet_barrier() {
        let gpu = ["gpu".into()];
        let artifacts = ["artifacts".into()];
        let both = ["artifacts".into(), "gpu".into()];
        let running = RunningJob {
            id: 1,
            memory_gib: 1.,
            spike_gib: 0.,
            used_bytes: 0,
            quiet: false,
            pin_cpu: None,
            exclusive: &gpu,
            remaining_seconds: None,
            backfilled: false,
        };
        let mut input = AdmissionInput {
            config: &Config::default(),
            host: &HostSnapshot {
                mem_available_bytes: 16 << 30,
                ..HostSnapshot::default()
            },
            hold_reason: "",
            reservation: None,
            outside: OutsideResources::default(),
            running: std::slice::from_ref(&running),
            allowed_cpus: &BTreeSet::from([0, 1, 2, 3]),
            topology: &CpuTopology::default(),
            now: 0.,
            generation: "",
        };
        let job = |id, exclusive| WaitingJob {
            id,
            memory_gib: 1.,
            spike_gib: 0.,
            quiet: id == 2,
            pin_cpu: None,
            quiet_window: QuietWindow::default(),
            exclusive,
            awaiting_caller: false,
            runtime_seconds: None,
        };
        let mut waiting = [job(2, &both), job(3, &artifacts), job(4, &[])];
        let decisions = admit(&input, &waiting);
        let gpu_busy = Decision::Wait(WaitReason::new(
            "job #1 holds \"gpu\"".into(),
            "exclusive",
            None,
        ));
        let artifacts_queued = Decision::Wait(WaitReason::new(
            "job #2 is ahead for \"artifacts\"".into(),
            "exclusive",
            None,
        ));
        assert_eq!(decisions[0].decision, gpu_busy);
        assert_eq!(extra_slot(&input, &waiting), Some(gpu_busy));
        assert_eq!(decisions[1].decision, artifacts_queued);
        assert_eq!(decisions[2].decision, Decision::Launch { pin_cpu: None });

        let unrelated = RunningJob {
            exclusive: &[],
            remaining_seconds: None,
            backfilled: false,
            ..running
        };
        input.running = std::slice::from_ref(&unrelated);
        let decisions = admit(&input, &waiting);
        assert!(matches!(&decisions[0].decision, Decision::Wait(reason)
            if reason.category == "quiet benchmark waiting for running jobs to finish"));
        assert_eq!(decisions[1].decision, artifacts_queued);
        assert!(matches!(&decisions[2].decision, Decision::Wait(reason)
            if reason.message == "waiting for an earlier quiet benchmark #2"));

        input.running = &[];
        waiting[0].quiet = false;
        waiting[0].awaiting_caller = true;
        let decisions = admit(&input, &waiting);
        assert_eq!(decisions.len(), 2);
        assert_eq!(decisions[0].id, 3);
        assert_eq!(decisions[0].decision, artifacts_queued);
        assert_eq!(decisions[1].decision, Decision::Launch { pin_cpu: None });

        waiting[0].awaiting_caller = false;
        let decisions = admit(&input, &waiting);
        assert_eq!(decisions[0].decision, Decision::Launch { pin_cpu: None });
        assert!(matches!(&decisions[1].decision, Decision::Wait(reason)
            if reason.message == "job #2 holds \"artifacts\""));
    }

    #[test]
    fn half_reservation_fits_cpu_slots_until_they_fill() {
        let cfg = Config::default();
        let host = HostSnapshot {
            mem_total_bytes: 32 << 30,
            mem_available_bytes: 24 << 30,
            ..HostSnapshot::default()
        };
        let cpus = (0..16).collect();
        let running = vec![
            RunningJob {
                id: 0,
                memory_gib: 0.5,
                spike_gib: 0.,
                used_bytes: 0,
                quiet: false,
                pin_cpu: None,
                exclusive: &[],
                remaining_seconds: None,
                backfilled: false,
            };
            7
        ];
        let reservation = Reservation::new(&config::Config::default(), 16, host.mem_total_bytes);
        let mut input = AdmissionInput {
            config: &cfg,
            host: &host,
            hold_reason: "",
            reservation: Some(reservation),
            outside: OutsideResources::default(),
            running: &running,
            allowed_cpus: &cpus,
            topology: &CpuTopology::default(),
            now: 0.,
            generation: "",
        };
        let waiting: Vec<_> = (1..=2)
            .map(|id| WaitingJob {
                id,
                memory_gib: 1.,
                spike_gib: 0.,
                quiet: false,
                pin_cpu: None,
                quiet_window: QuietWindow::default(),
                exclusive: &[],
                awaiting_caller: false,
                runtime_seconds: None,
            })
            .collect();
        assert_eq!(slot_limit(&input), 8);
        let decisions = admit(&input, &waiting);
        assert_eq!(decisions[0].decision, Decision::Launch { pin_cpu: None });
        let reason = reservation.reason(None);
        assert_eq!(reason.message, "waiting: 8 CPUs / 16 GiB reserved for user");
        assert_eq!(reason.category, "user_reservation");
        assert_eq!(decisions[1].decision, Decision::Wait(reason.clone()));
        let already_running = vec![running[0].clone(); 9];
        input.running = &already_running;
        assert_eq!(extra_slot(&input, &waiting), Some(Decision::Wait(reason)));
        assert_eq!(
            input.outside.batch_cpu_limit(16, input.reservation),
            Some(8.)
        );
        input.reservation = None;
        assert_eq!(
            extra_slot(&input, &waiting),
            Some(Decision::Launch { pin_cpu: None })
        );
        assert_eq!(input.outside.batch_cpu_limit(16, input.reservation), None);
    }

    #[test]
    fn half_reservation_adds_ram_headroom_and_credits_current_outside_usage() {
        let cfg = Config::default();
        let mut host = HostSnapshot {
            mem_total_bytes: 32 << 30,
            mem_available_bytes: 24 << 30,
            batch_used_bytes: 4 << 30,
            batch_non_file_bytes: 4 << 30,
            ..HostSnapshot::default()
        };
        let reservation = Reservation::new(&config::Config::default(), 16, host.mem_total_bytes);
        let memory_window = config::Config::default().outside_memory_window_seconds;
        let mut usage = OutsideUsage::default();
        usage.observe(0., &host, None, 1.5, 20., memory_window);
        let check = |host: &HostSnapshot, usage: &OutsideUsage, need| {
            legacy_memory_reason(
                &cfg,
                host,
                need,
                usage.resources.memory_growth,
                Some((reservation, usage.resources.memory_bytes)),
                6.,
            )
            .unwrap()
        };
        // 4 GiB already outside, 12 GiB still reserved, plus 1 GiB floor and 2 GiB unspent.
        assert_eq!(check(&host, &usage, 9.), None);
        assert_eq!(
            check(&host, &usage, 10.),
            Some(reservation.reason(Some(1.)))
        );
        host.mem_available_bytes -= 4 << 30;
        usage.observe(1., &host, None, 1.5, 20., memory_window);
        assert_eq!(check(&host, &usage, 9.), None);
        assert_eq!(
            check(&host, &usage, 10.),
            Some(reservation.reason(Some(1.)))
        );
        host.mem_available_bytes = 10 << 30;
        usage.observe(2., &host, None, 1.5, 20., memory_window);
        assert_eq!(check(&host, &usage, 7.), None);
        assert_eq!(check(&host, &usage, 8.).unwrap().category, "host_memory");
        host.mem_available_bytes = 24 << 30;
        usage.observe(3., &host, None, 1.5, 20., memory_window);
        // The adaptive reserve is still applied in addition to the user budget.
        assert_eq!(check(&host, &usage, 1.), Some(reservation.reason(Some(5.))));
    }
}
