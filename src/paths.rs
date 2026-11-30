use std::{env, io, path::PathBuf};

pub(crate) struct Paths {
    pub instance: String,
    pub runtime: PathBuf,
    pub control: PathBuf,
    pub state: PathBuf,
    pub config: PathBuf,
    pub prefix: String,
    pub slice: String,
}

impl Paths {
    pub fn load() -> io::Result<Self> {
        let instance = env::var("HEADROOM_INSTANCE").unwrap_or_default();
        if !instance
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid HEADROOM_INSTANCE",
            ));
        }
        let name = if instance.is_empty() {
            "headroom".into()
        } else {
            format!("headroom-{instance}")
        };
        let home = PathBuf::from(env::var_os("HOME").unwrap_or_default());
        let runtime = env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(format!("/run/user/{}", rustix::process::getuid().as_raw()))
            });
        Ok(Self {
            runtime: override_path("HEADROOM_RUNTIME_DIR", runtime.join(&name)),
            control: runtime.join(format!("{name}-control")),
            state: override_path("HEADROOM_STATE_DIR", home.join(".local/state").join(name)),
            config: override_path("HEADROOM_CONFIG_DIR", home.join(".config/headroom")),
            prefix: format!("hr{instance}-job-"),
            slice: format!("background-headroom{instance}.slice"),
            instance,
        })
    }

    pub fn socket(&self) -> PathBuf {
        self.runtime.join("sock")
    }
    pub fn database(&self) -> PathBuf {
        self.state.join("scheduler.sqlite3")
    }
    pub fn unit(&self, id: i64) -> String {
        format!("{}{id}.service", self.prefix)
    }
}

fn override_path(name: &str, default: PathBuf) -> PathBuf {
    env::var_os(name).map(PathBuf::from).unwrap_or(default)
}
