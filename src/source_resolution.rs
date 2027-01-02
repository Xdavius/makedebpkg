// SPDX-License-Identifier: GPL-3.0-or-later

//! Resolve source metadata through the same paths used by ordinary builds.

use std::{collections::BTreeMap, path::Path};

use crate::cache::{Cache, CachePolicy};
use crate::debscript::Recipe;
use crate::recipe_lock::Pin;
use crate::releases::{GithubRelease, ReleaseSelection};
use rust_i18n::t;

#[derive(Default)]
pub(crate) struct Resolver {
    releases: BTreeMap<(String, ReleaseSelection), GithubRelease>,
    metadata: crate::artifact_metadata::Resolver,
    apt: crate::apt_artifact::Resolver,
}

impl Resolver {
    pub(crate) fn artifact(
        &mut self,
        recipe: &mut Recipe,
        arch: &str,
        cache: &Cache,
        policy: &CachePolicy,
    ) -> Result<Option<String>, String> {
        let mut reference = None;
        if let Some((repository, selection)) = crate::backends::artifact::release_source(recipe) {
            let release = match self
                .releases
                .entry((repository.to_ascii_lowercase(), selection))
            {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => entry.insert(
                    crate::releases::cached_latest_release(repository, selection, cache, policy)?,
                ),
            };
            let architecture = if recipe.arch.iter().any(|arch| arch == "all") {
                "all"
            } else {
                arch
            };
            let kind = recipe.kind.as_deref().expect("release artifact kind");
            let (asset, sha256) = release.artifact(
                repository,
                kind,
                architecture,
                recipe.filename.as_deref(),
                recipe.sha256.as_deref(),
            )?;
            reference = Some(release.tag());
            if recipe.fixed_pkgver().is_none() {
                recipe.pkgver = if kind == "deb" {
                    None
                } else {
                    Some(release.package_version()?)
                };
            }
            recipe.source = asset.browser_download_url.clone();
            recipe.sha256 = Some(sha256);
            recipe.from = None;
            recipe.release = None;
            recipe.tag = None;
            recipe.filename = None;
            if recipe.pkgver.is_some() {
                recipe.validate()?;
            }
        }
        if recipe.apt_artifact() {
            self.apt.resolve(recipe, arch, cache, policy)?;
        }
        self.metadata.resolve(recipe, cache, policy)?;
        Ok(reference)
    }

    pub(crate) fn pin_artifact(
        &mut self,
        original: &Recipe,
        arch: &str,
        cache: &Cache,
        policy: &CachePolicy,
        directory: &Path,
    ) -> Result<Pin, String> {
        let mut recipe = original.clone();
        let reference = self.artifact(&mut recipe, arch, cache, policy)?;
        let moving = original.from.as_deref() == Some("url");
        let mut pin = Pin {
            pkgver: recipe.fixed_pkgver().map(String::from),
            reference,
            ..Pin::default()
        };
        if recipe.kind.as_deref() == Some("meta") {
            return Ok(pin);
        }
        std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
        if let Some(tag) = &pin.reference {
            let (repository, _) =
                crate::backends::artifact::release_source(original).expect("resolved release");
            pin.commit = Some(crate::releases::release_commit(
                repository, tag, cache, policy,
            )?);
        }
        if recipe.sources.is_empty() {
            let artifact = directory.join("artifact.input");
            let checksum = if recipe.source.starts_with("https://")
                && (pin.pkgver.is_none() || recipe.sha256.as_deref() == Some("skip"))
            {
                crate::backends::artifact::acquire_native(
                    cache,
                    &recipe.source,
                    recipe.sha256.as_deref().unwrap_or("skip"),
                    &artifact,
                    policy,
                )?;
                if pin.pkgver.is_none() {
                    pin.pkgver = Some(if recipe.kind.as_deref() == Some("appimage") {
                        crate::backends::appimage_version::resolve_native(&artifact)?
                    } else {
                        crate::backends::artifact::native_deb_version(&artifact, &recipe, arch)?
                    });
                }
                Some(crate::output::digest(&artifact)?)
            } else {
                recipe.sha256.filter(|sha| sha != "skip")
            };
            if !moving && recipe.source.starts_with("https://") {
                pin.source = Some(recipe.source);
            }
            pin.sha256 = checksum;
        } else {
            for (name, source) in recipe.sources {
                let mut sha256 = source.sha256.filter(|sha| sha != "skip");
                let source = if source.source.starts_with("https://") {
                    if sha256.is_none() {
                        let artifact = directory.join("artifact.input");
                        crate::backends::artifact::acquire_native(
                            cache,
                            &source.source,
                            "skip",
                            &artifact,
                            policy,
                        )?;
                        sha256 = Some(crate::output::digest(&artifact)?);
                    }
                    Some(source.source)
                } else {
                    None
                };
                pin.sources.insert(
                    name,
                    Pin {
                        source,
                        sha256,
                        ..Pin::default()
                    },
                );
            }
        }
        Ok(pin)
    }
}

pub(crate) fn check_version(recipe: &Recipe, pin: &Pin) -> Result<(), String> {
    let version = pin
        .pkgver
        .as_deref()
        .ok_or_else(|| t!("lock.field", field = "pkgver").into_owned())?;
    if recipe.fixed_pkgver().is_some_and(|fixed| fixed != version) {
        return Err(t!("lock.field", field = "pkgver").into_owned());
    }
    Ok(())
}

fn apply_location(
    source: &mut String,
    sha256: &mut Option<String>,
    pin: &Pin,
    version: &str,
    redirected: bool,
) -> Result<(), String> {
    let declared_https = source.starts_with("https://");
    if let Some(resolved) = &pin.source {
        if !declared_https
            || (!redirected
                && crate::artifact_metadata::version_template(source, version)? != *resolved)
        {
            return Err(t!("lock.field", field = "source").into_owned());
        }
        *source = resolved.clone();
    } else if redirected {
        return Err(t!("lock.field", field = "source").into_owned());
    } else if declared_https {
        *source = crate::artifact_metadata::version_template(source, version)?;
    }
    if let Some(resolved) = &pin.sha256 {
        if sha256.as_deref().is_some_and(|fixed| {
            crate::artifact_metadata::digest(fixed) && !fixed.eq_ignore_ascii_case(resolved)
        }) {
            return Err(t!("lock.field", field = "sha256").into_owned());
        }
        *sha256 = Some(resolved.clone());
    }
    if declared_https
        && !sha256
            .as_deref()
            .is_some_and(crate::artifact_metadata::digest)
    {
        return Err(t!("lock.field", field = "sha256").into_owned());
    }
    Ok(())
}

pub(crate) fn apply_artifact(recipe: &mut Recipe, pin: &Pin) -> Result<(), String> {
    check_version(recipe, pin)?;
    let version = pin.pkgver.as_ref().expect("checked version");
    let manifest = recipe.rust_manifest.is_some();
    let redirected = recipe.apt_artifact()
        || manifest
        || crate::backends::artifact::release_source(recipe).is_some();
    if recipe.sources.is_empty() {
        apply_location(
            &mut recipe.source,
            &mut recipe.sha256,
            pin,
            version,
            redirected,
        )?;
    } else {
        for (name, source) in &mut recipe.sources {
            let input = pin
                .sources
                .get(name)
                .ok_or_else(|| t!("lock.field", field = name).into_owned())?;
            apply_location(
                &mut source.source,
                &mut source.sha256,
                input,
                version,
                manifest,
            )?;
            if let Some(directory) = &mut source.sourcedir {
                *directory = crate::artifact_metadata::version_template(directory, version)?;
            }
        }
    }
    if let Some(directory) = &mut recipe.sourcedir {
        *directory = crate::artifact_metadata::version_template(directory, version)?;
    }
    recipe.pkgver = Some(version.clone());
    recipe.from = None;
    recipe.release = None;
    recipe.tag = None;
    recipe.filename = None;
    recipe.rust_manifest = None;
    crate::artifact_metadata::expand_relations(recipe, version)?;
    recipe.validate()
}

pub(crate) fn apply_debian(recipe: &mut Recipe, pin: &Pin) -> Result<(), String> {
    let sha256 = pin
        .sha256
        .as_ref()
        .ok_or_else(|| t!("lock.field", field = "sha256").into_owned())?;
    if recipe
        .sha256
        .as_deref()
        .is_some_and(|fixed| !fixed.eq_ignore_ascii_case(sha256))
    {
        return Err(t!("lock.field", field = "sha256").into_owned());
    }
    if let Some(source) = &pin.source {
        if !source.ends_with(".dsc")
            || (recipe.source.ends_with(".dsc") && &recipe.source != source)
        {
            return Err(t!("lock.field", field = "source").into_owned());
        }
        recipe.source = source.clone();
    } else if !recipe.source.ends_with(".dsc") || recipe.source.starts_with("https://") {
        return Err(t!("lock.field", field = "source").into_owned());
    }
    recipe.sha256 = Some(sha256.clone());
    Ok(())
}
