// SPDX-License-Identifier: GPL-3.0-or-later

//! Local recipe fingerprints and published lock header validation.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io;
use std::path::Path;

use rust_i18n::t;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::debscript::Recipe;
use crate::sources::{digest_local_input, inspect_local_inputs, open_local_input};

// Git preserves owner executability across clones with different umasks.
const EXECUTABLE_BIT: u32 = 0o100;

pub(crate) fn recipe_sha256(path: &Path, recipe: &Recipe, text: &str) -> Result<String, String> {
    fingerprint(path, recipe, text).map(|fingerprint| fingerprint.sha256)
}

pub(crate) struct Fingerprint {
    pub(crate) sha256: String,
    inputs: BTreeMap<String, (String, u32)>,
}

impl Fingerprint {
    pub(crate) fn check_inputs(
        &self,
        inputs: &[crate::sources::InputRecord],
    ) -> Result<(), String> {
        for input in inputs {
            if !self
                .inputs
                .get(&input.declared)
                .is_some_and(|(digest, mode)| {
                    digest == &input.sha256 && *mode == input.mode & EXECUTABLE_BIT
                })
            {
                return Err(t!("lock.field", field = &input.declared).into_owned());
            }
        }
        Ok(())
    }
}

pub(crate) fn fingerprint(path: &Path, recipe: &Recipe, text: &str) -> Result<Fingerprint, String> {
    let path = path.canonicalize().map_err(|error| error.to_string())?;
    let directory = path.parent().expect("canonical recipe has a parent");
    let directory_fd = File::open(directory).map_err(|error| error.to_string())?;
    let sidecar = path.with_extension("lock");
    let mut inputs = BTreeMap::new();
    for binary in recipe.build_recipes()? {
        for input in inspect_local_inputs(&path, &binary)? {
            if input.path == sidecar || directory.join(&input.declared) == sidecar {
                return Err(t!("lock.local_input", path = sidecar.display()).into_owned());
            }
            inputs.entry(input.declared.clone()).or_insert(input);
        }
    }
    let mut digest = Sha256::new();
    digest.update(b"makedebpkg recipe sha256 v1\0");
    digest.update(Sha256::digest(text.as_bytes()));
    let mut verified = BTreeMap::new();
    for (name, input) in inputs {
        let (reader, mode) = open_local_input(directory, &directory_fd, &input)?;
        let checksum = digest_local_input(reader, io::sink())
            .map_err(|error| format!("{}: {error}", input.path.display()))?;
        digest.update((name.len() as u64).to_be_bytes());
        digest.update(name.as_bytes());
        digest.update((mode & EXECUTABLE_BIT).to_be_bytes());
        digest.update(checksum.as_bytes());
        verified.insert(name, (checksum, mode & EXECUTABLE_BIT));
    }
    Ok(Fingerprint {
        sha256: format!("{:x}", digest.finalize()),
        inputs: verified,
    })
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Fields {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pkgver: Option<ByArch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source: Option<ByArch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sha256: Option<ByArch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) commit: Option<ByArch>,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub(crate) reference: Option<ByArch>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) package: BTreeMap<String, Fields>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) sources: BTreeMap<String, Fields>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) git_sources: BTreeMap<String, Fields>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum ByArch {
    Shared(String),
    Architecture(BTreeMap<String, String>),
}

impl ByArch {
    fn get(&self, arch: &str) -> Option<&String> {
        match self {
            Self::Shared(value) => Some(value),
            Self::Architecture(values) => values.get(arch).or_else(|| values.get("all")),
        }
    }

    fn insert(value: &mut Option<Self>, arch: &str, text: &str) {
        if value.is_none() {
            *value = Some(Self::Architecture(BTreeMap::new()));
        }
        match value.as_mut().expect("initialized value") {
            Self::Architecture(values) => {
                values.insert(arch.into(), text.into());
            }
            Self::Shared(shared) => {
                if shared != text {
                    *value = Some(Self::Architecture(
                        [("all".into(), shared.clone()), (arch.into(), text.into())].into(),
                    ));
                }
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Pin {
    pub(crate) pkgver: Option<String>,
    pub(crate) source: Option<String>,
    pub(crate) sha256: Option<String>,
    pub(crate) commit: Option<String>,
    pub(crate) reference: Option<String>,
    pub(crate) sources: BTreeMap<String, Pin>,
    pub(crate) git_sources: BTreeMap<String, Pin>,
}

impl Fields {
    fn overlay(&self, pin: &mut Pin, arch: &str) {
        for (field, value) in [
            (&mut pin.pkgver, &self.pkgver),
            (&mut pin.source, &self.source),
            (&mut pin.sha256, &self.sha256),
            (&mut pin.commit, &self.commit),
            (&mut pin.reference, &self.reference),
        ] {
            if let Some(value) = value.as_ref().and_then(|value| value.get(arch)) {
                *field = Some(value.clone());
            }
        }
        for (pins, fields) in [
            (&mut pin.sources, &self.sources),
            (&mut pin.git_sources, &self.git_sources),
        ] {
            for (name, field) in fields {
                field.overlay(pins.entry(name.clone()).or_default(), arch);
            }
        }
    }

    fn record(&mut self, arch: &str, pin: &Pin) {
        for (field, value) in [
            (&mut self.pkgver, &pin.pkgver),
            (&mut self.source, &pin.source),
            (&mut self.sha256, &pin.sha256),
            (&mut self.commit, &pin.commit),
            (&mut self.reference, &pin.reference),
        ] {
            if let Some(value) = value {
                ByArch::insert(field, arch, value);
            }
        }
        for (fields, pins) in [
            (&mut self.sources, &pin.sources),
            (&mut self.git_sources, &pin.git_sources),
        ] {
            for (name, pin) in pins {
                fields.entry(name.clone()).or_default().record(arch, pin);
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Lock {
    schema: u32,
    pub(crate) recipe_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    verified: Vec<VerifiedTarget>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    target: BTreeMap<String, Fields>,
    #[serde(flatten)]
    fields: Fields,
}

#[derive(Serialize, Deserialize)]
struct VerifiedTarget {
    suite: String,
    arch: String,
    verified_at: String,
}

fn timestamp(value: &str) -> bool {
    value
        .parse::<toml::value::Datetime>()
        .is_ok_and(|value| value.date.is_some() && value.time.is_some() && value.offset.is_some())
}

impl Lock {
    pub(crate) fn new(recipe_sha256: String) -> Self {
        Self {
            schema: 1,
            recipe_sha256,
            updated_at: None,
            verified: Vec::new(),
            target: BTreeMap::new(),
            fields: Fields::default(),
        }
    }

    pub(crate) fn pin(&self, suite: &str, arch: &str, package: Option<&str>) -> Pin {
        let mut pin = Pin::default();
        for fields in [Some(&self.fields), self.target.get(suite)]
            .into_iter()
            .flatten()
        {
            fields.overlay(&mut pin, arch);
            if let Some(package) = package.and_then(|name| fields.package.get(name)) {
                package.overlay(&mut pin, arch);
            }
        }
        pin
    }

    pub(crate) fn record(&mut self, suite: &str, arch: &str, package: Option<&str>, pin: &Pin) {
        if self.fields.pkgver.is_none() {
            self.fields.pkgver = pin.pkgver.clone().map(ByArch::Shared);
        }
        let fields = self.target.entry(suite.into()).or_default();
        match package {
            Some(package) => fields
                .package
                .entry(package.into())
                .or_default()
                .record(arch, pin),
            None => fields.record(arch, pin),
        }
    }

    pub(crate) fn covers(&self, suite: &str, arch: &str, published: bool) -> bool {
        if published {
            self.verified
                .iter()
                .any(|target| target.suite == suite && target.arch == arch)
        } else {
            self.target.get(suite).is_some_and(|fields| {
                let has_arch = |fields: &Fields| match &fields.pkgver {
                    Some(ByArch::Architecture(values)) => values.contains_key(arch),
                    _ => false,
                };
                has_arch(fields) || fields.package.values().any(has_arch)
            })
        }
    }

    pub(crate) fn verify_target(&mut self, suite: &str, arch: &str, time: &str) {
        self.updated_at = Some(time.into());
        self.verified
            .retain(|entry| entry.suite != suite || entry.arch != arch);
        self.verified.push(VerifiedTarget {
            suite: suite.into(),
            arch: arch.into(),
            verified_at: time.into(),
        });
        self.verified
            .sort_by(|a, b| (&a.suite, &a.arch).cmp(&(&b.suite, &b.arch)));
    }

    pub(crate) fn update_default_version(
        &mut self,
        version: &str,
        rebuilt: impl Fn(&str, &str) -> bool,
    ) {
        if self
            .verified
            .iter()
            .all(|target| rebuilt(&target.suite, &target.arch))
        {
            self.fields.pkgver = Some(ByArch::Shared(version.into()));
        }
    }

    pub(crate) fn read(path: &Path, published: bool) -> Result<Option<Self>, String> {
        let contents = match fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        let parse = || {
            let lock: Self = toml::from_str(&contents).map_err(|error| error.to_string())?;
            lock.validate(published)?;
            Ok(lock)
        };
        parse()
            .map(Some)
            .map_err(|error: String| format!("{}: {error}", path.display()))
    }

    fn validate(&self, published: bool) -> Result<(), String> {
        if self.schema != 1 {
            return Err(t!("lock.schema", schema = self.schema).into_owned());
        }
        if !crate::artifact_metadata::digest(&self.recipe_sha256)
            || !matches!(&self.fields.pkgver, Some(ByArch::Shared(version)) if crate::dependencies::valid_version(version))
            || (published
                && (self.verified.is_empty() || !self.updated_at.as_deref().is_some_and(timestamp)))
            || (!published && (self.updated_at.is_some() || !self.verified.is_empty()))
        {
            return Err(t!("lock.header").into_owned());
        }
        let mut targets = BTreeSet::new();
        for item in &self.verified {
            if !concrete_suite(&item.suite)
                || !concrete_arch(&item.arch)
                || !timestamp(&item.verified_at)
                || !targets.insert((&item.suite, &item.arch))
            {
                return Err(t!("lock.target", suite = &item.suite, arch = &item.arch).into_owned());
            }
        }
        for (suite, fields) in &self.target {
            if !concrete_suite(suite) {
                return Err(t!("lock.target", suite = suite, arch = "*").into_owned());
            }
            fields.validate()?;
        }
        self.fields.validate()
    }

    pub(crate) fn toml(&self) -> Result<String, String> {
        toml::to_string_pretty(self).map_err(|error| error.to_string())
    }

    pub(crate) fn check_fingerprint(&self, actual: &str) -> Result<(), String> {
        if !actual.eq_ignore_ascii_case(&self.recipe_sha256) {
            return Err(
                t!("lock.stale", expected = self.recipe_sha256, actual = actual).into_owned(),
            );
        }
        Ok(())
    }
}

impl Fields {
    fn validate(&self) -> Result<(), String> {
        for (field, value, valid) in [
            (
                "pkgver",
                &self.pkgver,
                crate::dependencies::valid_version as fn(&str) -> bool,
            ),
            ("source", &self.source, valid_source),
            ("sha256", &self.sha256, crate::artifact_metadata::digest),
            ("commit", &self.commit, crate::sources::is_commit),
            ("ref", &self.reference, |value| {
                !value.is_empty()
                    && !value.starts_with('-')
                    && !value
                        .chars()
                        .any(|ch| ch.is_control() || ch.is_whitespace())
            }),
        ] {
            let valid = match value {
                None => true,
                Some(ByArch::Shared(value)) => valid(value),
                Some(ByArch::Architecture(values)) => values
                    .iter()
                    .all(|(arch, value)| (arch == "all" || concrete_arch(arch)) && valid(value)),
            };
            if !valid {
                return Err(t!("lock.field", field = field).into_owned());
            }
        }
        for child in self
            .package
            .values()
            .chain(self.sources.values())
            .chain(self.git_sources.values())
        {
            child.validate()?;
        }
        Ok(())
    }
}

pub(crate) fn valid_source(value: &str) -> bool {
    value
        .strip_prefix("https://")
        .is_some_and(|suffix| !suffix.is_empty())
        && !value
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
}

pub(crate) fn concrete_suite(value: &str) -> bool {
    concrete_arch(value)
        && !matches!(
            value,
            "stable" | "oldstable" | "oldoldstable" | "testing" | "unstable"
        )
}

fn concrete_arch(value: &str) -> bool {
    crate::config::valid_target(value) && !matches!(value, "all" | "any")
}

pub(crate) fn validate_sidecar(path: &Path, recipe: &Recipe, text: &str) -> Result<(), String> {
    if recipe.is_translated() {
        return Ok(());
    }
    let path = path
        .canonicalize()
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let lock_path = path.with_extension("lock");
    let Some(lock) = Lock::read(&lock_path, true)? else {
        return Ok(());
    };
    let actual = recipe_sha256(&path, recipe, text)?;
    lock.check_fingerprint(&actual)
        .map_err(|error| format!("{}: {error}", lock_path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_shared_suite_package_and_architecture_fields() {
        let lock: Lock = toml::from_str(
            r#"
schema = 1
recipe_sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
pkgver = "1.0"
commit = "0123456789abcdef0123456789abcdef01234567"

[package.driver]
ref = "refs/heads/main"

[target.trixie]
pkgver = "1.1"

[target.trixie.package.driver]
pkgver.amd64 = "1.2"
ref = "refs/heads/legacy"
"#,
        )
        .unwrap();
        lock.validate(false).unwrap();
        let amd64 = lock.pin("trixie", "amd64", Some("driver"));
        let i386 = lock.pin("trixie", "i386", Some("driver"));
        let forky = lock.pin("forky", "amd64", Some("driver"));
        assert_eq!(amd64.pkgver.as_deref(), Some("1.2"));
        assert_eq!(i386.pkgver.as_deref(), Some("1.1"));
        assert_eq!(forky.pkgver.as_deref(), Some("1.0"));
        assert_eq!(amd64.reference.as_deref(), Some("refs/heads/legacy"));
        assert_eq!(forky.reference.as_deref(), Some("refs/heads/main"));
        assert_eq!(amd64.commit, forky.commit);
    }
}
