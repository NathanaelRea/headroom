use crate::{
    db::{Fallible, Job},
    paths::{Executable, Paths},
};
use futures_util::StreamExt;
use std::{fs::File, os::fd::BorrowedFd, time::Duration};
use zbus::{Fd, OwnedObjectPath, Variant as Value, proxy};

type Unit = (
    String,
    String,
    String,
    String,
    String,
    String,
    OwnedObjectPath,
    u32,
    String,
    OwnedObjectPath,
);
type Properties<'a> = Vec<(&'a str, Value<'a>)>;

#[proxy(
    interface = "org.freedesktop.systemd1.Manager",
    default_service = "org.freedesktop.systemd1",
    default_path = "/org/freedesktop/systemd1"
)]
pub(crate) trait Manager {
    #[zbus(property)]
    fn control_group(&self) -> zbus::Result<String>;
    fn subscribe(&self) -> zbus::Result<()>;
    fn start_transient_unit(
        &self,
        name: &str,
        mode: &str,
        properties: Properties<'_>,
        auxiliary: Vec<(&str, Properties<'_>)>,
    ) -> zbus::Result<OwnedObjectPath>;
    fn stop_unit(&self, name: &str, mode: &str) -> zbus::Result<OwnedObjectPath>;
    fn kill_unit(&self, name: &str, whom: &str, signal: i32) -> zbus::Result<()>;
    fn list_units_by_patterns(
        &self,
        states: Vec<&str>,
        patterns: Vec<&str>,
    ) -> zbus::Result<Vec<Unit>>;
    #[zbus(signal)]
    fn job_removed(
        &self,
        id: u32,
        job: OwnedObjectPath,
        unit: String,
        result: String,
    ) -> zbus::Result<()>;
}

pub async fn launch(
    manager: &ManagerProxy<'_>,
    paths: &Paths,
    executable: &Executable,
    job: &Job,
    memory_high_factor: Option<f64>,
    streams: Option<[BorrowedFd<'_>; 2]>,
) -> Fallible<()> {
    let binary = executable
        .checked_path()?
        .to_str()
        .ok_or("headroom executable path is not valid UTF-8")?;
    let mut signals = manager.receive_job_removed().await?;
    // A binary replacement can occur before either hook runs. Keep the helper
    // arguments and their runtime payload and result formats compatible.
    let command = |action: &str| {
        vec![(
            binary.to_owned(),
            vec![
                binary.to_owned(),
                action.into(),
                job.id.to_string(),
                paths.runtime.to_string_lossy().into_owned(),
                if action == "_exec" {
                    paths.instance.clone()
                } else {
                    paths.state.to_string_lossy().into_owned()
                },
            ],
            false,
        )]
    };
    let mut props = vec![
        ("Type", Value::from("exec")),
        ("Slice", Value::from(paths.slice.as_str())),
        ("WorkingDirectory", Value::from(job.cwd.as_str())),
        ("ExecStart", Value::from(command("_exec"))),
        ("ExecStopPost", Value::from(command("_record"))),
        ("KillMode", Value::from("control-group")),
        ("TimeoutStopUSec", Value::from(10_000_000u64)),
        ("SendSIGKILL", Value::from(true)),
        ("OOMPolicy", Value::from("kill")),
        ("CollectMode", Value::from("inactive-or-failed")),
    ];
    if let Some(cpu) = job.pin_cpu {
        let mut mask = vec![0u8; cpu as usize / 8 + 1];
        mask[cpu as usize / 8] = 1 << (cpu % 8);
        props.push(("CPUAffinity", Value::from(mask)));
    }
    if let Some(factor) = memory_high_factor {
        props.push((
            "MemoryHigh",
            Value::from((factor * job.memory_gib * (1u64 << 30) as f64) as u64),
        ));
    }
    let null;
    if let Some([stdout, stderr]) = streams {
        use std::os::fd::AsFd;
        null = File::open("/dev/null")?;
        props.extend([
            (
                "StandardInputFileDescriptor",
                Value::from(Fd::from(null.as_fd())),
            ),
            (
                "StandardOutputFileDescriptor",
                Value::from(Fd::from(stdout)),
            ),
            ("StandardErrorFileDescriptor", Value::from(Fd::from(stderr))),
        ]);
    } else {
        props.extend([
            ("StandardInput", Value::from("null")),
            (
                "StandardOutputFileToAppend",
                Value::from(job.log_path.as_str()),
            ),
            (
                "StandardErrorFileToAppend",
                Value::from(job.log_path.as_str()),
            ),
        ]);
    }
    tokio::time::timeout(Duration::from_secs(30), async {
        let path = manager
            .start_transient_unit(&paths.unit(job.id, job.attempt), "fail", props, vec![])
            .await?;
        while let Some(signal) = signals.next().await {
            let args = signal.args()?;
            if args.job == path {
                return if args.result == "done" {
                    Ok(())
                } else {
                    Err(format!("systemd start job: {}", args.result).into())
                };
            }
        }
        Err("systemd signal stream closed".into())
    })
    .await?
}

pub async fn units(manager: &ManagerProxy<'_>, paths: &Paths) -> Fallible<Vec<String>> {
    Ok(manager
        .list_units_by_patterns(vec![], vec![&format!("{}*.service", paths.prefix)])
        .await?
        .into_iter()
        .map(|unit| unit.0)
        .collect())
}
