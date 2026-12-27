// SPDX-License-Identifier: GPL-3.0-or-later

//! DKMS source packaging and module metadata.

use crate::{
    debscript::Recipe, dependencies::package_name, packaging::make_quote, sources::PreparedRecipe,
};
use rust_i18n::t;
use std::{collections::BTreeMap, fmt::Write, path::Path};

// The generic Debian virtual package selects the default flavor on each
// architecture. Alternate header metapackages satisfy the same dependency.
pub(crate) const HEADER_METAPACKAGES: &[&str] = &[
    "linux-headers-generic",
    "linux-headers-cloud-amd64",
    "linux-headers-cloud-arm64",
    "linux-headers-rt-amd64",
    "linux-headers-rt-arm64",
    "linux-headers-rt-armmp",
    "linux-headers-arm64-16k",
    "linux-headers-armmp-lpae",
    "linux-headers-powerpc64le-64k",
    "linux-headers-rpi",
    "linux-headers",
];

pub(crate) fn module_for<'a>(recipe: &'a Recipe, name: &'a str, single: bool) -> Option<&'a str> {
    let default = name.strip_suffix("-dkms").unwrap_or(name);
    match recipe.package.get(name) {
        Some(package) if package.dkms_config.is_some() => {
            Some(package.dkms_name.as_deref().unwrap_or(default))
        }
        _ if single => Some(recipe.dkms_name.as_deref().unwrap_or(default)),
        _ => None,
    }
}

pub(crate) fn validate(recipe: &Recipe, names: &[String]) -> Result<(), String> {
    let global = recipe.dkms_name.is_some()
        || recipe.dkms_config.is_some()
        || !recipe.dkms_sources.is_empty();
    let scoped = recipe.package.values().any(|package| {
        package.dkms_name.is_some()
            || package.dkms_config.is_some()
            || !package.dkms_sources.is_empty()
    });
    if recipe.kind.as_deref() != Some("dkms") {
        if global || scoped {
            return Err(t!("recipe.dkms_fields").into_owned());
        }
        if recipe
            .package
            .values()
            .any(|package| !package.conflicts.is_empty())
        {
            return Err(t!("recipe.dkms_package_conflicts").into_owned());
        }
        return Ok(());
    }

    let single = names.len() == 1;
    if global && (!single || scoped)
        || !single && !scoped
        || recipe.package.values().any(|package| {
            (package.dkms_name.is_some() || !package.dkms_sources.is_empty())
                && package.dkms_config.is_none()
        })
    {
        return Err(t!("recipe.dkms_outputs").into_owned());
    }

    let mut modules: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for name in names {
        if let Some(module) = module_for(recipe, name, single) {
            if !package_name(module) {
                return Err(t!("backend.dkms_config").into_owned());
            }
            modules.entry(module).or_default().push(name);
        }
    }
    for (module, outputs) in modules {
        for &name in &outputs {
            for &other in &outputs {
                if name != other
                    && !recipe.package[name]
                        .conflicts
                        .iter()
                        .any(|value| value == other)
                {
                    return Err(t!(
                        "recipe.dkms_conflict",
                        module = module,
                        package = name,
                        other = other
                    )
                    .into_owned());
                }
            }
        }
    }
    Ok(())
}

pub fn rules(prepared: &PreparedRecipe, debian: &Path, version: &str) -> Result<String, String> {
    let recipe = &prepared.recipe;
    let names = recipe.binary_names();
    validate(recipe, &names)?;
    let checkout = prepared
        .source
        .directory
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let mut rules = format!(
        "#!/usr/bin/make -f\n\n%:\n\tdh $@\n\noverride_dh_auto_configure:\noverride_dh_auto_clean:\noverride_dh_auto_build:\noverride_dh_auto_test:\n\noverride_dh_dkms:\n\tdh_dkms -V {}\n\noverride_dh_auto_install:\n",
        make_quote(version)
    );

    for name in &names {
        let Some(module) = module_for(recipe, name, names.len() == 1) else {
            continue;
        };
        let package = recipe
            .package
            .get(name)
            .filter(|package| package.dkms_config.is_some());
        // Existing single-output fields are interpreted from the checkout root.
        let (directory, config, entries) = if let Some(package) = package {
            (
                package.sourcedir.as_deref().unwrap_or("."),
                package.dkms_config.as_deref().unwrap_or("dkms.conf"),
                &package.dkms_sources,
            )
        } else {
            (
                ".",
                recipe.dkms_config.as_deref().unwrap_or("dkms.conf"),
                &recipe.dkms_sources,
            )
        };
        let root = prepared.source.source_directory(directory)?;
        if root.starts_with(checkout.join("debian")) || root.starts_with(checkout.join(".git")) {
            return Err(t!("backend.dkms_config").into_owned());
        }
        let config_path = root
            .join(config)
            .canonicalize()
            .map_err(|error| error.to_string())?;
        if !config_path.starts_with(&root) || !config_path.is_file() {
            return Err(t!("backend.dkms_config").into_owned());
        }

        let mut text = format!("PACKAGE_NAME=\"{module}\"\nPACKAGE_VERSION=\"#MODULE_VERSION#\"\n");
        for line in std::fs::read_to_string(config_path)
            .map_err(|error| error.to_string())?
            .lines()
        {
            let trimmed = line.trim_start();
            if ["PACKAGE_NAME", "PACKAGE_VERSION"].iter().any(|key| {
                trimmed
                    .strip_prefix(key)
                    .is_some_and(|tail| tail.trim_start().starts_with('='))
            }) {
                continue;
            }
            writeln!(text, "{line}").unwrap();
        }
        std::fs::write(debian.join(format!("{name}.dkms")), text)
            .map_err(|error| error.to_string())?;

        let destination = format!("debian/{name}/usr/src/{module}-{version}");
        let target = make_quote(&destination);
        writeln!(rules, "\tinstall -d {target}").unwrap();
        write!(
            rules,
            "\ttar -C {} --exclude=./debian --exclude=./.git --exclude=./dkms.conf -cf - --",
            make_quote(directory)
        )
        .unwrap();
        if entries.is_empty() {
            rules.push_str(" '.'");
        }
        for entry in entries {
            let path = root
                .join(entry)
                .canonicalize()
                .map_err(|error| error.to_string())?;
            if !path.starts_with(&root)
                || path.starts_with(checkout.join("debian"))
                || path.starts_with(checkout.join(".git"))
            {
                return Err(t!("backend.dkms_config").into_owned());
            }
            write!(rules, " {}", make_quote(entry)).unwrap();
        }
        writeln!(rules, " | tar -xf - -C {target}").unwrap();
        writeln!(
            rules,
            "\tprintf '%s\\n' {} > {}",
            make_quote(version),
            make_quote(&format!("{destination}/VERSION"))
        )
        .unwrap();
    }
    Ok(rules)
}
