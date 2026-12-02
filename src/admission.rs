//! See docs/scheduler-redesign.md.

use crate::host::{CpuSample, CpuTopology, HostSnapshot};
use std::collections::{BTreeSet, VecDeque};
use std::sync::Arc;

const GIB: f64 = (1_u64 << 30) as f64;

#[derive(Clone, Debug)]
pub struct Config {
    pub desktop_reserve_gib: f64,
    pub memory_some_avg10_limit: f64,
    pub quiet_seconds: f64,
    pub quiet_idle_cpus: f64,
    pub quiet_core_busy_percent: f64,
    pub max_parallel: Option<usize>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            desktop_reserve_gib: 2.,
            memory_some_avg10_limit: 5.,
            quiet_seconds: 10.,
            quiet_idle_cpus: 1.5,
            quiet_core_busy_percent: 50.,
            max_parallel: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Reservation {
    pub active: bool,
    pub extra_ram_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinRequest {
    Auto,
    Explicit(usize),
}

#[derive(Clone, Debug)]
pub struct RunningJob {
    pub memory_gib: f64,
    pub quiet: bool,
    pub pin_cpu: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct WaitingJob {
    pub id: i64,
    pub memory_gib: f64,
    pub quiet: bool,
    pub pin_cpu: Option<PinRequest>,
    pub quiet_window: QuietWindow,
}

pub struct AdmissionInput<'a> {
    pub config: &'a Config,
    pub host: &'a HostSnapshot,
    /// Empty when neither held nor foreground-blocked.
    pub hold_reason: &'a str,
    pub reservation: Reservation,
    pub running: &'a [RunningJob],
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
}

pub fn order_reason(
    quiet: bool,
    running: &[RunningJob],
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

pub fn memory_reason(
    cfg: &Config,
    host: &HostSnapshot,
    need: f64,
    extra_host_bytes: u64,
    committed_gib: f64,
) -> Result<Option<WaitReason>, String> {
    let need_bytes = need * GIB;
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
        if limit <= need_bytes {
            return Err(format!(
                "{} GiB request cannot fit under {}/{name}",
                gib_text(need),
                group.name
            ));
        }
    }
    let unspent = (committed_gib * GIB - host.batch_used_bytes as f64).max(0.);
    let available = host.mem_available_bytes as f64 / GIB;
    let required = need + cfg.desktop_reserve_gib + extra_host_bytes as f64 / GIB + unspent / GIB;
    if available < required {
        return Ok(Some(WaitReason::new(
            format!(
                "{available:.1} GiB available; {required:.1} GiB needed including desktop reserve"
            ),
            "host_memory",
            Some(required - available),
        )));
    }
    for (group, name, limit) in limits() {
        let current = group.used_bytes as f64 + unspent;
        if limit - current < need_bytes {
            let category = format!("{}/{name}", group.name);
            return Ok(Some(WaitReason::new(
                format!("waiting for {} GiB under {category}", gib_text(need)),
                &category,
                Some((need_bytes + current - limit) / GIB),
            )));
        }
    }
    let avg = host.memory_some_avg10;
    Ok((avg >= cfg.memory_some_avg10_limit).then(|| {
        WaitReason::new(
            format!("host memory pressure {avg:.1}%"),
            "memory_pressure",
            None,
        )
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

#[derive(Clone, Debug, Default)]
pub struct QuietWindow {
    generation: String,
    samples: VecDeque<(f64, Arc<CpuSample>)>,
}

impl QuietWindow {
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
            return (total > cfg.quiet_idle_cpus || busiest > cfg.quiet_core_busy_percent).then(||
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
    job: &WaitingJob,
    running: &[RunningJob],
    earlier_quiet: bool,
) -> JobDecision {
    let mut quiet_window = job.quiet_window.clone();
    let reservation = input.reservation;
    let early_gate = || {
        if !input.hold_reason.is_empty() {
            return Ok(Some(WaitReason::plain(input.hold_reason)));
        }
        if let Some(reason) = order_reason(job.quiet, running, earlier_quiet) {
            return Ok(Some(WaitReason::plain(reason)));
        }
        if job.quiet && reservation.active {
            return Ok(Some(WaitReason::plain(
                "quiet benchmark waiting for user reservation",
            )));
        }
        let extra = if reservation.active {
            reservation.extra_ram_bytes
        } else {
            0
        };
        memory_reason(
            input.config,
            input.host,
            job.memory_gib,
            extra,
            running.iter().map(|job| job.memory_gib).sum(),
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
    }
}

pub fn admit(input: &AdmissionInput<'_>, waiting: &[WaitingJob]) -> Vec<JobDecision> {
    let cap = input
        .config
        .max_parallel
        .unwrap_or(input.allowed_cpus.len());
    let mut running = input.running.to_vec();
    let mut earlier_quiet = false;
    waiting
        .iter()
        .map(|job| {
            let mut result = evaluate(input, job, &running, earlier_quiet);
            if let Decision::Launch { pin_cpu } = result.decision {
                if running.len() < cap {
                    running.push(RunningJob {
                        memory_gib: job.memory_gib,
                        quiet: job.quiet,
                        pin_cpu,
                    });
                } else {
                    result.decision = Decision::Wait(WaitReason::new(
                        "waiting for an available job slot".into(),
                        "max_parallel",
                        None,
                    ));
                }
            }
            earlier_quiet |= job.quiet && matches!(result.decision, Decision::Wait(_));
            result
        })
        .collect()
}

/// Evaluate the first waiting job with the cap removed and without changing its stored window.
pub fn extra_slot(input: &AdmissionInput<'_>, waiting: &[WaitingJob]) -> Option<Decision> {
    waiting
        .first()
        .map(|job| evaluate(input, job, input.running, false).decision)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::CgroupMemory;

    fn sample(total: u64, busy: &[u64]) -> CpuSample {
        busy.iter()
            .enumerate()
            .map(|(cpu, busy)| (cpu, (total, total - busy)))
            .collect()
    }

    #[test]
    fn quiet_benchmarks_run_alone_and_drain_the_queue() {
        let mut running = vec![RunningJob {
            memory_gib: 4.,
            quiet: false,
            pin_cpu: None,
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
            desktop_reserve_gib: 6.,
            ..Config::default()
        };
        let host = HostSnapshot {
            mem_available_bytes: 16 << 30,
            batch_used_bytes: 1 << 30,
            ..HostSnapshot::default()
        };
        assert_eq!(memory_reason(&cfg, &host, 4., 0, 4.), Ok(None));
        let reason = memory_reason(&cfg, &host, 4., 0, 8.).unwrap().unwrap();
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
        let reason = memory_reason(&cfg, &host, 3., 0, 0.).unwrap().unwrap();
        assert_eq!(
            reason.message,
            "waiting for 3 GiB under batch.slice/memory.high"
        );
        assert_eq!(reason.category, "batch.slice/memory.high");
        assert_eq!(reason.shortfall_gib, Some(1.));
        assert_eq!(
            memory_reason(&cfg, &host, 8., 0, 0.).unwrap_err(),
            "8 GiB request cannot fit under batch.slice/memory.max"
        );
        host.cgroups.clear();
        host.memory_some_avg10 = cfg.memory_some_avg10_limit;
        assert_eq!(
            memory_reason(&cfg, &host, 3., 0, 0.)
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
            desktop_reserve_gib: 6.,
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
            reservation: Reservation::default(),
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
                quiet: id == 4,
                pin_cpu: Some(PinRequest::Auto),
                quiet_window: QuietWindow::default(),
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
    fn timeline_extra_slot_and_user_reservation() {
        let cfg = Config {
            max_parallel: Some(1),
            ..Config::default()
        };
        let host = HostSnapshot {
            mem_available_bytes: 16 << 30,
            ..HostSnapshot::default()
        };
        let allowed = BTreeSet::from([0, 1]);
        let running = [RunningJob {
            memory_gib: 4.,
            quiet: false,
            pin_cpu: None,
        }];
        let topology = CpuTopology::default();
        let mut job = WaitingJob {
            id: 2,
            memory_gib: 4.,
            quiet: false,
            pin_cpu: None,
            quiet_window: QuietWindow::default(),
        };
        let mut input = AdmissionInput {
            config: &cfg,
            host: &host,
            hold_reason: "",
            reservation: Reservation::default(),
            running: &running,
            allowed_cpus: &allowed,
            topology: &topology,
            now: 0.,
            generation: "",
        };
        assert!(
            matches!(&admit(&input, std::slice::from_ref(&job))[0].decision, Decision::Wait(r) if r.category == "max_parallel")
        );
        assert_eq!(
            extra_slot(&input, std::slice::from_ref(&job)),
            Some(Decision::Launch { pin_cpu: None })
        );
        input.reservation = Reservation {
            active: true,
            extra_ram_bytes: 8 << 30,
        };
        assert!(
            matches!(extra_slot(&input, std::slice::from_ref(&job)), Some(Decision::Wait(r)) if r.category == "host_memory" && r.shortfall_gib == Some(2.))
        );
        input.running = &[];
        job.quiet = true;
        assert!(
            matches!(extra_slot(&input, std::slice::from_ref(&job)), Some(Decision::Wait(r)) if r.message == "quiet benchmark waiting for user reservation")
        );
        input.reservation = Reservation::default();
        assert!(
            matches!(extra_slot(&input, std::slice::from_ref(&job)), Some(Decision::Wait(r)) if r.message == "waiting for quiet CPU window")
        );
        let quiet_running = [RunningJob {
            quiet: true,
            ..running[0].clone()
        }];
        input.running = &quiet_running;
        assert!(
            matches!(extra_slot(&input, &[job]), Some(Decision::Wait(r)) if r.message == "quiet benchmark running")
        );
    }
}
