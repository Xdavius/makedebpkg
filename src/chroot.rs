// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared session preparation and the temporary mmdebstrap build path.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::{fs, time::SystemTime};

use rust_i18n::t;

use crate::planner::{Environment, Plan};

pub(crate) mod archives;
pub(crate) mod base;
pub(crate) mod overlay;

#[derive(Debug)]
pub struct Session {
    pub cache_directory: PathBuf,
    pub arguments: Vec<OsString>,
    build: Option<BuildSession>,
    policy: crate::cache::CachePolicy,
    on_disk: bool,
    repositories: Vec<PathBuf>,
    suite: String,
}

#[derive(Debug)]
struct BuildSession {
    inputs: PathBuf,
    output: PathBuf,
}

struct AptSession {
    _lock: fs::File,
    cache: crate::cache::Cache,
    started: SystemTime,
    fresh: bool,
    lists: PathBuf,
    exported_lists: tempfile::TempDir,
    exported_usage: tempfile::TempDir,
    repositories: tempfile::TempDir,
}

impl AptSession {
    fn record_archive_usage(&self) {
        archives::record(
            self.cache.root(),
            &self.exported_usage.path().join("selected"),
        );
    }

    fn publish(self) -> Result<(), String> {
        crate::cache::record_tree(self.exported_lists.path())?;
        fs::remove_dir_all(&self.lists).map_err(|error| error.to_string())?;
        fs::rename(self.exported_lists.path(), &self.lists).map_err(|error| error.to_string())?;
        if !self.fresh {
            self.cache.record_success("indexes", self.started)?;
        }
        Ok(())
    }
}

impl Session {
    /// Prepare arguments without creating directories or executing commands.
    pub fn check(
        environment: &Environment,
        jobs: usize,
        cache_root: &Path,
    ) -> Result<Self, String> {
        if jobs == 0
            || !cache_root.is_absolute()
            || !crate::config::valid_target(&environment.suite)
            || !crate::config::valid_target(&environment.architecture)
            || matches!(environment.suite.as_str(), "all" | "git")
            || matches!(environment.architecture.as_str(), "all" | "any")
        {
            return Err(t!("session.invalid").into_owned());
        }
        let mut key = bootstrap_key(environment);
        if !environment.repositories.is_empty() {
            use sha2::{Digest, Sha256};
            let mut digest = Sha256::new();
            for path in &environment.repositories {
                digest.update(std::fs::read(path).map_err(|e| e.to_string())?);
            }
            key.push_str(&format!("-{:x}", digest.finalize()));
        }
        let cache_directory = cache_root.join("apt").join(key);
        let archives = shell_quote(&cache_directory.join("archives"))?;
        let mut arguments = bootstrap_options(environment, "null", &archives);
        arguments.push(format!("--customize-hook=test \"$(chroot \"$1\" /usr/bin/dpkg --print-architecture)\" = '{}'", environment.architecture).into());
        arguments.push("--customize-hook=test ! -e \"$1/tmp/makedebpkg-rs-session-check\" && touch \"$1/tmp/makedebpkg-rs-session-check\"".into());
        for _ in 0..jobs {
            arguments.push("--customize-hook=test -f \"$1/tmp/makedebpkg-rs-session-check\" && chroot \"$1\" /usr/bin/test -x /usr/bin/apt-get".into());
        }
        arguments
            .push(format!("--customize-hook=sync-out /var/cache/apt/archives/ {archives}").into());
        arguments.extend(bootstrap_target(environment, Path::new("/dev/null")));
        Ok(Self {
            cache_directory,
            arguments,
            build: None,
            policy: crate::cache::CachePolicy::default(),
            on_disk: false,
            repositories: environment.repositories.clone(),
            suite: environment.suite.clone(),
        })
    }

    pub fn run(&self) -> Result<(), String> {
        self.run_with(Path::new("mmdebstrap"))
    }

    pub fn with_policy(mut self, policy: crate::cache::CachePolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn on_disk(mut self, enabled: bool) -> Self {
        self.on_disk = enabled;
        self
    }

    pub(crate) fn with_build(mut self, inputs: PathBuf, output: PathBuf) -> Self {
        self.build = Some(BuildSession { inputs, output });
        self
    }

    /// The tool override is intended for integration tests and installed tool
    /// locations. Recipe text is never interpolated into a shell command.
    pub fn run_with(&self, mmdebstrap: &Path) -> Result<(), String> {
        let cancellation = crate::process::Cancellation::new()?;
        let apt = self.prepare_apt(&cancellation)?;
        let mut arguments = self.temporary_arguments()?;
        let mut hooks = vec![
            format!(
                "--customize-hook=sync-out /var/lib/apt/lists/ {}",
                shell_quote(apt.exported_lists.path())?
            ),
            format!(
                "--customize-hook=copy-out /var/lib/makedebpkg-apt-usage/selected {}",
                shell_quote(apt.exported_usage.path())?
            ),
        ];
        if apt.fresh {
            hooks.push("--skip=update".into());
            hooks.push(format!(
                "--setup-hook=sync-in {} /var/lib/apt/lists/",
                shell_quote(&apt.lists)?
            ));
            hooks.push("--setup-hook=mkdir -p \"$1/build\" && touch \"$1/build/apt-fresh\"".into());
        }
        if !self.repositories.is_empty() {
            let customize = arguments
                .iter()
                .position(|argument| argument.to_string_lossy().starts_with("--customize-hook="))
                .expect("session check hook");
            arguments.splice(customize..customize, [
                format!("--customize-hook=sync-in {} /", shell_quote(apt.repositories.path())?).into(),
                "--customize-hook=if [ ! -f \"$1/build/apt-fresh\" ]; then chroot \"$1\" /usr/bin/apt-get -o APT::Update::Error-Mode=any update; fi".into(),
            ]);
        }
        hooks.push("--customize-hook=test ! -f \"$1/build/failed\"".into());
        let position = arguments
            .iter()
            .position(|argument| !argument.to_string_lossy().starts_with("--"))
            .expect("suite argument");
        arguments.splice(position..position, hooks.into_iter().map(OsString::from));
        let mut command = Command::new(mmdebstrap);
        command
            .args(arguments)
            .env("DEBIAN_FRONTEND", "noninteractive");
        if self.on_disk {
            command.env("TMPDIR", "/var/tmp");
        }
        let status = self
            .run_logged(&mut command)
            .map_err(|error| t!("session.start", error = error).into_owned());
        apt.record_archive_usage();
        let status = status?;
        if !status.success() {
            return Err(t!("session.failed", status = status).into_owned());
        }
        apt.publish()
    }

    fn prepare_apt(
        &self,
        cancellation: &crate::process::Cancellation,
    ) -> Result<AptSession, String> {
        fs::create_dir_all(self.cache_directory.join("archives"))
            .map_err(|error| format!("{}: {error}", self.cache_directory.display()))?;
        let lock = lock(&self.cache_directory.join("session.lock"), cancellation)?;
        let lists = self.cache_directory.join("lists");
        fs::create_dir_all(&lists).map_err(|error| error.to_string())?;
        let cache = crate::cache::Cache::new(self.cache_directory.clone());
        let started = SystemTime::now();
        let fresh = cache.status_at("indexes", &self.policy, started)?
            == crate::cache::Status::Fresh
            && lists.join(".integrity").is_file()
            && crate::cache::verify_tree(&lists).is_ok();
        // Never merge stale list files into a newly trusted cache.
        let exported_lists = tempfile::Builder::new()
            .prefix(".indexes-")
            .tempdir_in(&self.cache_directory)
            .map_err(|error| error.to_string())?;
        let exported_usage = tempfile::Builder::new()
            .prefix(".archive-usage-")
            .tempdir_in(&self.cache_directory)
            .map_err(|error| error.to_string())?;
        let repositories = tempfile::Builder::new()
            .prefix("makedebpkg-rs-repositories-")
            .tempdir()
            .map_err(|error| error.to_string())?;
        for path in &self.repositories {
            let recipe = crate::debscript::Recipe::load(path).map_err(|error| error.to_string())?;
            crate::repository::write_tree(path, &recipe, &self.suite, repositories.path())?;
        }
        Ok(AptSession {
            _lock: lock,
            cache,
            started,
            fresh,
            lists,
            exported_lists,
            exported_usage,
            repositories,
        })
    }

    fn run_logged(&self, command: &mut Command) -> Result<ExitStatus, String> {
        let logs = self.cache_directory.join("logs");
        fs::create_dir_all(&logs).map_err(|error| error.to_string())?;
        let (log, path) = tempfile::Builder::new()
            .prefix("session-")
            .suffix(".log")
            .tempfile_in(&logs)
            .map_err(|error| error.to_string())?
            .keep()
            .map_err(|error| error.to_string())?;
        eprintln!("{}", t!("session.log", path = path.display()));
        crate::process::session_logged(command, log)
    }

    fn temporary_arguments(&self) -> Result<Vec<OsString>, String> {
        let mut arguments = self.arguments.clone();
        let Some(build) = &self.build else {
            return Ok(arguments);
        };
        let cargo_cache = self.cache_directory.join("cargo");
        let sources_cache = self.cache_directory.join("sources");
        let quoted_cargo = shell_quote(&cargo_cache)?;
        let quoted_sources = shell_quote(&sources_cache)?;
        let inputs = shell_quote(&build.inputs)?;
        let output = shell_quote(&build.output)?;
        for directory in [&cargo_cache, &sources_cache] {
            std::fs::create_dir_all(directory)
                .map_err(|error| format!("{}: {error}", directory.display()))?;
        }
        let hooks = [
            "--customize-hook=mkdir -p \"$1/sources-cache\"".to_string(),
            format!("--customize-hook=sync-in {quoted_sources} /sources-cache/"),
            "--customize-hook=mkdir -p \"$1/build\" \"$1/output\" && chmod 700 \"$1/output\""
                .to_string(),
            format!("--customize-hook=sync-in {inputs} /build/"),
            "--customize-hook=mkdir -p \"$1/cargo-cache\"".to_string(),
            format!("--customize-hook=sync-in {quoted_cargo} /cargo-cache/"),
            "--customize-hook=\"$1/build/control\" --session-worker \"$1\" \"$1/build/work.json\""
                .to_string(),
            format!("--customize-hook=sync-out /output/ {output}"),
            format!("--customize-hook=sync-out /cargo-cache/ {quoted_cargo}"),
            format!("--customize-hook=sync-out /sources-cache/ {quoted_sources}"),
        ];
        let position = arguments
            .iter()
            .position(|argument| {
                argument
                    .to_string_lossy()
                    .starts_with("--customize-hook=sync-out /var/cache/apt/archives/")
            })
            .expect("APT archive export hook");
        arguments.splice(position..position, hooks.into_iter().map(OsString::from));
        Ok(arguments)
    }
}

fn bootstrap_key(environment: &Environment) -> String {
    let policy = if environment.backports {
        "backports"
    } else {
        "base"
    };
    format!(
        "debian-v1-{}-{}-{policy}",
        environment.suite, environment.architecture
    )
}

fn bootstrap_options(environment: &Environment, format: &str, archives: &str) -> Vec<OsString> {
    let mut arguments: Vec<OsString> = [
        "--mode=unshare",
        "--variant=apt",
        "--components=main",
        "--keyring=/usr/share/keyrings/debian-archive-keyring.gpg",
        "--include=ca-certificates",
        "--skip=essential/unlink",
        "--aptopt=APT::Keep-Downloaded-Packages \"true\";",
        "--aptopt=Binary::apt::APT::Keep-Downloaded-Packages \"true\";",
        "--setup-hook=mkdir -p \"$1/var/cache/apt/archives\"",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    arguments.push(format!("--format={format}").into());
    arguments.push(format!("--architectures={}", environment.architecture).into());
    arguments.push(format!("--setup-hook=sync-in {archives} /var/cache/apt/archives/").into());
    arguments.push(
        format!(
            "--essential-hook=set -eu\n{}\nsetup_archive_usage \"$1\"\n{}",
            archives::SETUP_USAGE,
            archives::BOOTSTRAP_USAGE
        )
        .into(),
    );
    arguments
}

fn bootstrap_target(environment: &Environment, root: &Path) -> Vec<OsString> {
    let mut arguments = vec![
        environment.suite.clone().into(),
        root.as_os_str().to_owned(),
        "https://deb.debian.org/debian".into(),
    ];
    if environment.backports {
        arguments.push(
            format!(
                "deb https://deb.debian.org/debian {}-backports main",
                environment.suite
            )
            .into(),
        );
    }
    arguments
}

fn lock(path: &Path, cancellation: &crate::process::Cancellation) -> Result<std::fs::File, String> {
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    loop {
        cancellation.check()?;
        match rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(lock),
            Err(rustix::io::Errno::WOULDBLOCK) => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}

pub fn check_plan(plan: &Plan, config: &crate::config::Config) -> Result<(), String> {
    let cache_root = config
        .cache_dir
        .as_ref()
        .ok_or_else(|| t!("config.cache_missing").into_owned())?;
    let policy = config.cache_policy()?;
    // Validate every session specification before starting the first bootstrap.
    let sessions: Vec<_> = plan
        .groups
        .iter()
        .map(|(environment, jobs)| {
            Ok(Session::check(environment, jobs.len(), cache_root)?
                .with_policy(policy.clone())
                .on_disk(jobs.iter().any(|job| job.recipe.clean_build_on_disk)))
        })
        .collect::<Result<_, String>>()?;
    for (index, session) in sessions.iter().enumerate() {
        eprintln!(
            "{}",
            t!(
                "session.checking",
                index = index + 1,
                total = sessions.len()
            )
        );
        session.run()?;
    }
    Ok(())
}

fn shell_quote(path: &Path) -> Result<String, String> {
    let value = path
        .to_str()
        .filter(|value| !value.chars().any(char::is_control))
        .ok_or_else(|| t!("session.cache_path").into_owned())?;
    Ok(format!("'{}'", value.replace('\'', "'\\''")))
}
