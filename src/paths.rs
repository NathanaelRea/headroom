use std::{
    env,
    ffi::OsStr,
    fs::{self, Metadata},
    io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
};

#[derive(Clone)]
pub(crate) struct Executable {
    path: PathBuf,
    running: Metadata,
}

impl Executable {
    pub fn current() -> io::Result<Self> {
        let running = fs::metadata("/proc/self/exe")?;
        // Keep a verified invocation symlink (such as ~/.local/bin/hr) as-is.
        let invoked = env::args_os()
            .next()
            .filter(|arg| arg.as_bytes().contains(&b'/'))
            .and_then(|arg| std::path::absolute(arg).ok())
            .filter(|path| fs::metadata(path).is_ok_and(|file| same_file(&file, &running)));
        let path = if let Some(path) = invoked {
            path
        } else {
            let path = env::current_exe()?;
            if let Some(original) = path.as_os_str().as_bytes().strip_suffix(b" (deleted)")
                && !fs::metadata(&path).is_ok_and(|file| same_file(&file, &running))
            {
                PathBuf::from(OsStr::from_bytes(original))
            } else {
                path
            }
        };
        Ok(Self { path, running })
    }

    fn checked_metadata(&self) -> io::Result<Metadata> {
        let result = (|| -> io::Result<Metadata> {
            let file = fs::metadata(&self.path)?;
            if !file.is_file() {
                return Err(io::Error::other("expected a regular file"));
            }
            rustix::fs::access(&self.path, rustix::fs::Access::EXEC_OK)?;
            Ok(file)
        })();
        result.map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("headroom executable {}: {error}", self.path.display()),
            )
        })
    }

    pub fn checked_path(&self) -> io::Result<&Path> {
        self.checked_metadata()?;
        Ok(self.path())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn replaced(&self) -> bool {
        self.checked_metadata()
            .is_ok_and(|file| !same_file(&file, &self.running))
    }
}

fn same_file(left: &Metadata, right: &Metadata) -> bool {
    (left.dev(), left.ino()) == (right.dev(), right.ino())
}

pub(crate) struct Paths {
    pub instance: String,
    pub runtime: PathBuf,
    pub control: PathBuf,
    pub state: PathBuf,
    pub config: PathBuf,
    pub prefix: String,
    pub slice: String,
}

pub fn attempt_token(id: i64, attempt: u32) -> String {
    if attempt == 1 {
        id.to_string()
    } else {
        format!("{id}-attempt-{attempt}")
    }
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
    pub fn unit(&self, id: i64, attempt: u32) -> String {
        format!("{}{}.service", self.prefix, attempt_token(id, attempt))
    }
}

fn override_path(name: &str, default: PathBuf) -> PathBuf {
    env::var_os(name).map(PathBuf::from).unwrap_or(default)
}
