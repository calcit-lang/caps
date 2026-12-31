//! CLI tool to download packages from github,
//! packages are defined in `deps.cirru` file
//!
//! immutable source revisions are stored under `~/.config/calcit/module-caches/` and
//! linked into each project's `.calcit/modules/` view.

mod caps_graph;
mod git;
mod lockfile;
mod workspace_plan;

use argh::{self, FromArgs};

use caps_graph::*;
use cirru_edn::Edn;
use colored::*;
use lockfile::{LOCKFILE_NAME, Lockfile};
use semver::{Version, VersionReq};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    thread,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WasiComponentSpec {
    pub(crate) component: String,
    pub(crate) wit: Option<String>,
    pub(crate) sha256: Option<String>,
    pub(crate) capabilities: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PackageDeps {
    version: Option<String>,
    calcit_version: Option<String>,
    dependencies: HashMap<Arc<str>, Arc<str>>,
    dev_dependencies: HashMap<Arc<str>, Arc<str>>,
    npm_dependencies: BTreeMap<String, String>,
    wasi_components: BTreeMap<String, WasiComponentSpec>,
}

impl TryFrom<Edn> for PackageDeps {
    type Error = String;

    fn try_from(value: Edn) -> Result<Self, Self::Error> {
        let deps_info = value.view_map()?;
        let dependencies = parse_dependency_group(&deps_info, "dependencies")?;
        let dev_dependencies = parse_dependency_group(&deps_info, "dev-dependencies")?;
        let npm_dependencies = parse_npm_dependencies(&deps_info)?;
        let wasi_components = parse_wasi_components(&deps_info)?;
        let expected_version: Option<String> = match deps_info.get_or_nil("calcit-version") {
            Edn::Str(s) => Some((*s).to_owned()),
            Edn::Nil => None,
            v => return Err(format!("invalid calcit-version: {v}")),
        };
        let package_version: Option<String> = match deps_info.get_or_nil("version") {
            // Treat an explicitly empty version like a missing version. This keeps
            // old projects migratable with `caps version set` instead of letting an
            // empty string reach SemVer parsing later in the command flow.
            Edn::Str(s) if s.trim().is_empty() || s.as_ref() == "|" => None,
            Edn::Str(s) => Some((*s).to_owned()),
            Edn::Nil => None,
            v => return Err(format!("invalid version: {v}")),
        };
        Ok(PackageDeps {
            version: package_version,
            calcit_version: expected_version,
            dependencies,
            dev_dependencies,
            npm_dependencies,
            wasi_components,
        })
    }
}

impl PackageDeps {
    fn root_dependencies(&self) -> Result<HashMap<Arc<str>, Arc<str>>, String> {
        let mut root = self.dependencies.clone();
        for (repository, reference) in &self.dev_dependencies {
            if let Some(runtime_reference) = root.get(repository)
                && runtime_reference != reference
            {
                return Err(format!(
                    "root dependency {repository} is declared in dependencies as {runtime_reference} and dev-dependencies as {reference}; keep one declaration or use the same ref"
                ));
            }
            root.insert(repository.clone(), reference.clone());
        }
        Ok(root)
    }
}

fn parse_dependency_group(
    deps_info: &cirru_edn::EdnMapView,
    field: &str,
) -> Result<HashMap<Arc<str>, Arc<str>>, String> {
    #[allow(clippy::mutable_key_type)]
    let dict = match deps_info.get_or_nil(field) {
        Edn::Nil => cirru_edn::EdnMapView::default().0,
        value => value.view_map()?.0,
    };
    let mut dependencies = HashMap::new();
    for (key, value) in &dict {
        match (key, value) {
            (Edn::Str(key), Edn::Str(value)) => {
                dependencies.insert(key.to_owned(), value.to_owned());
            }
            _ => return Err(format!("invalid {field} entry: {key} {value}")),
        }
    }
    Ok(dependencies)
}

fn is_safe_npm_package_name(name: &str) -> bool {
    if name.is_empty()
        || name.starts_with('/')
        || name.ends_with('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return false;
    }
    let parts: Vec<&str> = name.split('/').collect();
    match parts.as_slice() {
        [pkg] => !pkg.is_empty() && *pkg != "." && *pkg != ".." && !pkg.starts_with('@'),
        [scope, pkg] => {
            scope.starts_with('@')
                && scope.len() > 1
                && *scope != "@."
                && *scope != "@.."
                && !pkg.is_empty()
                && *pkg != "."
                && *pkg != ".."
        }
        _ => false,
    }
}

fn parse_npm_dependencies(
    deps_info: &cirru_edn::EdnMapView,
) -> Result<BTreeMap<String, String>, String> {
    #[allow(clippy::mutable_key_type)]
    let dict = match deps_info.get_or_nil("npm-dependencies") {
        Edn::Nil => return Ok(BTreeMap::new()),
        value => value.view_map()?.0,
    };
    let mut npm_dependencies = BTreeMap::new();
    for (key, value) in &dict {
        match (key, value) {
            (Edn::Str(pkg), Edn::Str(req_str)) => {
                if !is_safe_npm_package_name(pkg) {
                    return Err(format!("invalid npm-dependencies package name: '{pkg}'"));
                }
                VersionReq::parse(req_str).map_err(|error| {
                    format!(
                        "invalid npm-dependencies requirement for '{pkg}' ('{req_str}'): {error}"
                    )
                })?;
                npm_dependencies.insert(pkg.to_string(), req_str.to_string());
            }
            _ => return Err(format!("invalid npm-dependencies entry: {key} {value}")),
        }
    }
    Ok(npm_dependencies)
}

fn is_valid_wit_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn is_valid_wit_interface_id(id: &str) -> bool {
    let Some((namespace, rest)) = id.split_once(':') else {
        return false;
    };
    if rest.contains(':') {
        return false;
    }
    let Some((package, iface_and_ver)) = rest.split_once('/') else {
        return false;
    };
    if iface_and_ver.contains('/') {
        return false;
    }
    let (iface, version) = match iface_and_ver.split_once('@') {
        Some((iface, ver)) => {
            if ver.contains('@') || Version::parse(ver).is_err() {
                return false;
            }
            (iface, Some(ver))
        }
        None => (iface_and_ver, None),
    };
    let _ = version;
    is_valid_wit_segment(namespace) && is_valid_wit_segment(package) && is_valid_wit_segment(iface)
}

fn validate_safe_relative_path(raw: &str, field: &str, iface: &str) -> Result<String, String> {
    if raw.trim().is_empty() || raw.contains('\0') || raw.contains('\\') {
        return Err(format!(
            "invalid :wasi-components '{iface}' {field} path '{raw}': must be a non-empty relative path"
        ));
    }
    if raw.starts_with('/') || raw.as_bytes().get(1) == Some(&b':') {
        return Err(format!(
            "invalid :wasi-components '{iface}' {field} path '{raw}': absolute paths are not allowed"
        ));
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return Err(format!(
            "invalid :wasi-components '{iface}' {field} path '{raw}': absolute paths are not allowed"
        ));
    }
    let mut has_normal = false;
    for component in path.components() {
        match component {
            std::path::Component::Normal(_) => has_normal = true,
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                return Err(format!(
                    "invalid :wasi-components '{iface}' {field} path '{raw}': parent traversal ('..') is not allowed"
                ));
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                return Err(format!(
                    "invalid :wasi-components '{iface}' {field} path '{raw}': absolute paths are not allowed"
                ));
            }
        }
    }
    if !has_normal {
        return Err(format!(
            "invalid :wasi-components '{iface}' {field} path '{raw}': must reference a relative file or directory"
        ));
    }
    Ok(raw.to_owned())
}

fn is_valid_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn parse_wasi_components(
    deps_info: &cirru_edn::EdnMapView,
) -> Result<BTreeMap<String, WasiComponentSpec>, String> {
    #[allow(clippy::mutable_key_type)]
    let dict = match deps_info.get_or_nil("wasi-components") {
        Edn::Nil => return Ok(BTreeMap::new()),
        value => value.view_map()?.0,
    };
    let mut components = BTreeMap::new();
    for (key, value) in &dict {
        let Edn::Str(iface) = key else {
            return Err(format!(
                "invalid :wasi-components key {key}: expected WIT interface identifier string"
            ));
        };
        if !is_valid_wit_interface_id(iface) {
            return Err(format!(
                "invalid :wasi-components interface identifier '{iface}': expected '<ns>:<pkg>/<iface>' with optional '@<semver>'"
            ));
        }
        let spec_map = value.view_map().map_err(|error| {
            format!("invalid :wasi-components entry for '{iface}': expected map ({error})")
        })?;
        let component = match spec_map.get_or_nil("component") {
            Edn::Str(path) => validate_safe_relative_path(&path, ":component", iface)?,
            Edn::Nil => {
                return Err(format!(
                    "invalid :wasi-components entry for '{iface}': missing required :component path"
                ));
            }
            other => {
                return Err(format!(
                    "invalid :wasi-components entry for '{iface}': :component must be a relative path string, got {other}"
                ));
            }
        };
        let wit = match spec_map.get_or_nil("wit") {
            Edn::Nil => None,
            Edn::Str(path) => Some(validate_safe_relative_path(&path, ":wit", iface)?),
            other => {
                return Err(format!(
                    "invalid :wasi-components entry for '{iface}': :wit must be a relative path string, got {other}"
                ));
            }
        };
        let sha256 = match spec_map.get_or_nil("sha256") {
            Edn::Nil => None,
            Edn::Str(digest) => {
                if !is_valid_sha256_hex(&digest) {
                    return Err(format!(
                        "invalid :wasi-components entry for '{iface}': :sha256 must be a 64-character hex string, got '{digest}'"
                    ));
                }
                Some(digest.to_ascii_lowercase())
            }
            other => {
                return Err(format!(
                    "invalid :wasi-components entry for '{iface}': :sha256 must be a 64-character hex string, got {other}"
                ));
            }
        };
        let capabilities = match spec_map.get_or_nil("capabilities") {
            Edn::Nil => BTreeSet::new(),
            Edn::Set(set) => {
                let mut caps = BTreeSet::new();
                for item in &set.0 {
                    match item {
                        Edn::Tag(tag) if !tag.ref_str().is_empty() => {
                            caps.insert(tag.ref_str().to_owned());
                        }
                        other => {
                            return Err(format!(
                                "invalid :wasi-components entry for '{iface}': :capabilities must contain tags, got {other}"
                            ));
                        }
                    }
                }
                caps
            }
            other => {
                return Err(format!(
                    "invalid :wasi-components entry for '{iface}': :capabilities must be a set of tags, got {other}"
                ));
            }
        };
        components.insert(
            iface.to_string(),
            WasiComponentSpec {
                component,
                wit,
                sha256,
                capabilities,
            },
        );
    }
    Ok(components)
}

pub fn main() -> Result<(), String> {
    // parse deps.cirru

    let raw_args = std::env::args().collect::<Vec<_>>();
    if raw_args.get(1).is_some_and(|arg| arg == "__verify-native") {
        let path = raw_args
            .get(2)
            .ok_or_else(|| "missing native library path".to_string())?;
        verify_native_library(Path::new(path))?;
        return Ok(());
    }

    let cli_args: TopLevelCaps = argh::from_env();
    if cli_args.version {
        println!("caps {CAPS_VERSION}");
        return Ok(());
    }
    if let Some(SubCommand::Tree(opts)) = &cli_args.subcommand
        && let Some(workspace) = &opts.workspace
    {
        if !cli_args.overrides.is_empty() {
            return Err("--override cannot be combined with `tree --workspace`".to_owned());
        }
        if cli_args.locked {
            return Err("--locked cannot be combined with `tree --workspace`".to_owned());
        }
        workspace_plan::run_workspace_plan(
            workspace,
            opts.remote_evidence.as_deref(),
            opts.format.as_deref().unwrap_or("cirru"),
        )?;
        return Ok(());
    }
    if let Some(SubCommand::Tree(opts)) = &cli_args.subcommand
        && (opts.format.is_some() || opts.remote_evidence.is_some())
    {
        return Err("tree --format and --remote-evidence require --workspace".to_owned());
    }
    validate_override_command_scope(&cli_args)?;
    validate_locked_command_scope(&cli_args)?;
    let global_modules_dir = modules_dir(&cli_args)?;
    if cli_args.overrides.is_empty() {
        write_modules_agents(&global_modules_dir)?;
    }
    if cli_args.pull_branch {
        eprintln!(
            "[Warn] --pull-branch is deprecated; branch refs are always resolved from the remote"
        );
    }
    if matches!(&cli_args.subcommand, Some(SubCommand::Clean(_))) {
        let cleanup = clean_version_store(&global_modules_dir)?;
        println!(
            "cleaned global module cache: kept {} newest or linked revision(s) for {} module(s), removed {} old revision(s)",
            cleanup.kept, cleanup.modules, cleanup.removed
        );
        return Ok(());
    }
    if let Some(SubCommand::Outdated(opts)) = &cli_args.subcommand
        && opts.toolchain
    {
        if opts.yes {
            return Err(
                "cannot combine `caps outdated --toolchain` with `--yes`; `--toolchain` only checks local calcit and caps binaries against remote releases"
                    .to_owned(),
            );
        }
        check_toolchain_outdated(&cli_args, opts.pre, opts.format.as_deref())?;
        return Ok(());
    }
    if let Some(SubCommand::Download(dep_names)) = &cli_args.subcommand {
        if dep_names.packages.is_empty() {
            eprintln!("Error: no packages to download!");
            std::process::exit(1);
        }
        let dict: HashMap<Arc<str>, Arc<str>> = dep_names
            .packages
            .iter()
            .map(|s| {
                let (org_and_folder, version) = s.split_once('@').ok_or("invalid name")?;
                Ok((org_and_folder.to_owned().into(), version.to_owned().into()))
            })
            .collect::<Result<_, String>>()?;
        download_deps(
            PackageDeps {
                version: None,
                calcit_version: None,
                dependencies: dict,
                dev_dependencies: Default::default(),
                npm_dependencies: Default::default(),
                wasi_components: Default::default(),
            },
            cli_args,
            false,
            LockRefreshMode::Respect,
        )?;
        return Ok(());
    }

    // if file exists

    if Path::new(&cli_args.input).exists() {
        let content = fs::read_to_string(&cli_args.input).map_err(|e| e.to_string())?;
        let parsed = cirru_edn::parse(&content).map_err(|e| {
            eprintln!("\nFailed to parse '{}':", cli_args.input);
            eprintln!("{e}");
            format!("Failed to parse '{}'", cli_args.input)
        })?;
        let deps: PackageDeps = parsed.try_into()?;

        if deps.version.is_none() {
            eprintln!(
                "[Warn] {} has no usable :version (it is missing or empty); initialize the project version with `{}`",
                cli_args.input,
                version_init_hint(&cli_args.input)
            );
        }

        if let Some(expected) = &deps.calcit_version {
            match detected_calcit_version(&cli_args) {
                Ok(detected) => match calcit_version_matches(expected, &detected.version) {
                    Ok(true) => {}
                    Ok(false) => eprintln!(
                        "[Warn] calcit version mismatch, deps.cirru expected {expected}, detected {} from {}",
                        detected.version, detected.source
                    ),
                    Err(error) => {
                        eprintln!("[Warn] unable to verify deps.cirru :calcit-version: {error}")
                    }
                },
                Err(error) => {
                    eprintln!("[Warn] unable to verify deps.cirru :calcit-version: {error}")
                }
            }
        }

        match &cli_args.subcommand {
            Some(SubCommand::Outdated(opts)) => {
                if opts.pre || opts.format.is_some() {
                    return Err(
                        "`--pre` and `--format` on `caps outdated` are only supported together with `--toolchain`"
                            .to_owned(),
                    );
                }
                let calcit_version = detected_calcit_version(&cli_args)?.version;
                let updated = outdated_tags(deps, &cli_args.input, opts.yes, &calcit_version)?;
                if updated {
                    // Re-read deps.cirru and download updated dependencies
                    println!("\nDownloading updated dependencies...");
                    let content = fs::read_to_string(&cli_args.input).map_err(|e| e.to_string())?;
                    let parsed = cirru_edn::parse(&content).map_err(|e| {
                        eprintln!("\nFailed to parse '{}':", cli_args.input);
                        eprintln!("{e}");
                        format!("Failed to parse '{}'", cli_args.input)
                    })?;
                    let updated_deps: PackageDeps = parsed.try_into()?;
                    download_deps(updated_deps, cli_args, true, LockRefreshMode::Respect)?;
                }
            }
            Some(SubCommand::Upgrade(opts)) => {
                if opts.all && opts.lock {
                    return Err(
                        "cannot combine --all and --lock; --all already refreshes caps.lock.cirru"
                            .to_owned(),
                    );
                }
                if opts.all && !opts.packages.is_empty() {
                    return Err("cannot specify package names together with --all".to_owned());
                }
                if opts.lock {
                    let refresh_mode = if opts.packages.is_empty() {
                        LockRefreshMode::RefreshAll
                    } else {
                        let mut targeted = BTreeSet::new();
                        for raw in &opts.packages {
                            let (pkg, explicit_ref) = parse_upgrade_package_spec(raw)?;
                            if explicit_ref.is_some() {
                                return Err(
                                    "cannot specify an explicit ref ('@<ref>') together with --lock; --lock does not modify deps.cirru (omit --lock to update deps.cirru and caps.lock.cirru)"
                                        .to_owned(),
                                );
                            }
                            targeted.insert(pkg);
                        }
                        LockRefreshMode::RefreshPackages(targeted)
                    };
                    if opts.dry_run {
                        match &refresh_mode {
                            LockRefreshMode::RefreshAll => println!(
                                "[dry-run] would refresh all entries in {LOCKFILE_NAME} without modifying {}",
                                cli_args.input
                            ),
                            LockRefreshMode::RefreshPackages(pkgs) => println!(
                                "[dry-run] would refresh {} in {LOCKFILE_NAME} without modifying {}",
                                pkgs.iter().cloned().collect::<Vec<_>>().join(", "),
                                cli_args.input
                            ),
                            LockRefreshMode::Respect => {}
                        }
                        println!("[dry-run] no files were modified.");
                        return Ok(());
                    }
                    println!(
                        "Refreshing {LOCKFILE_NAME} without modifying {}...",
                        cli_args.input
                    );
                    download_deps(deps, cli_args, true, refresh_mode)?;
                } else {
                    let calcit_version = if opts.all {
                        detected_calcit_version(&cli_args)?.version
                    } else {
                        String::new()
                    };
                    let plan =
                        plan_upgrade_packages(&deps, &cli_args.input, opts, &calcit_version)?;
                    let deps_will_change =
                        !plan.outdated_packages.is_empty() || plan.calcit_version_needs_update;

                    if opts.dry_run {
                        if deps_will_change {
                            println!("\n[dry-run] would update {}:", cli_args.input);
                            for (pkg, old_ref, new_ref) in &plan.outdated_packages {
                                println!("  {pkg}: {old_ref} -> {new_ref}");
                            }
                            if plan.calcit_version_needs_update {
                                println!(
                                    "  :calcit-version: {} -> {}",
                                    deps.calcit_version.as_deref().unwrap_or("<missing>"),
                                    calcit_version
                                );
                            }
                        } else {
                            println!(
                                "\n[dry-run] direct dependencies in {} are already up to date.",
                                cli_args.input
                            );
                        }
                        if plan.procs_needs_sync {
                            println!(
                                "[dry-run] would sync @calcit/procs to {}",
                                plan.effective_calcit_version
                            );
                        }
                        println!("[dry-run] would refresh {LOCKFILE_NAME} and .calcit/modules.");
                        println!("[dry-run] no files were modified.");
                        return Ok(());
                    }

                    let mut updated_deps = deps;
                    if plan.calcit_version_needs_update {
                        updated_deps.calcit_version = Some(calcit_version.clone());
                    }
                    for (org_and_folder, _old_version, new_version) in &plan.outdated_packages {
                        if let Some(version) = updated_deps.dependencies.get_mut(org_and_folder) {
                            *version = new_version.clone().into();
                        }
                        if let Some(version) = updated_deps.dev_dependencies.get_mut(org_and_folder)
                        {
                            *version = new_version.clone().into();
                        }
                    }

                    if deps_will_change {
                        println!("\nDownloading updated dependencies...");
                    } else {
                        println!("\nRefreshing resolved graph and {LOCKFILE_NAME}...");
                    }
                    let deps_file = cli_args.input.clone();
                    download_deps(updated_deps, cli_args, true, plan.refresh_mode)?;

                    let mut updated = false;
                    if deps_will_change {
                        update_deps_file(
                            &plan.outdated_packages,
                            plan.calcit_version_needs_update,
                            &deps_file,
                            &calcit_version,
                        )?;
                        println!("deps.cirru updated successfully!");
                        updated = true;
                    }
                    if plan.procs_needs_sync {
                        let project_root = project_root_from_input(&deps_file)?;
                        sync_calcit_procs_package(&project_root, &plan.effective_calcit_version)?;
                        updated = true;
                    }
                    if !updated {
                        println!("Direct dependencies in deps.cirru are already up to date.");
                    }
                }
            }
            Some(SubCommand::Add(opts)) => {
                if opts.packages.is_empty() {
                    return Err("no packages to add".to_string());
                }

                let mut updated_deps = deps;
                for raw in &opts.packages {
                    let split_at = raw.rfind('@').filter(|index| {
                        let path_boundary = raw.rfind(['/', ':']).unwrap_or(0);
                        *index > path_boundary
                    });
                    let (package, inline_version) =
                        split_at.map_or((raw.as_str(), None), |index| {
                            let (package, version) = raw.split_at(index);
                            (
                                package,
                                version
                                    .strip_prefix('@')
                                    .filter(|version| !version.is_empty()),
                            )
                        });
                    let org_and_folder = normalize_package_name(package)?;
                    let target = if opts.dev {
                        &mut updated_deps.dev_dependencies
                    } else {
                        &mut updated_deps.dependencies
                    };
                    target.insert(
                        org_and_folder.into(),
                        inline_version.unwrap_or(&opts.version).to_owned().into(),
                    );
                }

                updated_deps.root_dependencies()?;
                write_deps_file(&cli_args.input, &updated_deps)?;
                println!("updated {}", cli_args.input.green());
                download_deps(updated_deps, cli_args, true, LockRefreshMode::Respect)?;
            }
            Some(SubCommand::Remove(opts)) => {
                if opts.packages.is_empty() {
                    return Err("no packages to remove".to_string());
                }

                let mut updated_deps = deps;
                for raw in &opts.packages {
                    let org_and_folder = normalize_package_name(raw)?;
                    let target = if opts.dev {
                        &mut updated_deps.dev_dependencies
                    } else {
                        &mut updated_deps.dependencies
                    };
                    target.remove(org_and_folder.as_str());
                }

                write_deps_file(&cli_args.input, &updated_deps)?;
                println!("updated {}", cli_args.input.green());
                download_deps(updated_deps, cli_args, true, LockRefreshMode::Respect)?;
            }
            Some(SubCommand::Status(_)) => {
                let graph = resolve_for_cli(&deps, &cli_args, false)?;
                print_warnings(&graph);
                let issues = check_project_view(&graph, &graph_options(&deps, &cli_args, false)?)?;
                if issues > 0 {
                    return Err(format!("{issues} module(s) are not in the expected state"));
                }
            }
            Some(SubCommand::Verify(opts)) => {
                if opts.toolchain {
                    verify_toolchain(&deps, &cli_args)?;
                }
                let required_target = resolve_verify_target_requirement(
                    opts.target.as_deref(),
                    opts.world.as_deref(),
                )?;
                let graph = resolve_for_cli(&deps, &cli_args, false)?;
                print_warnings(&graph);
                let options = graph_options(&deps, &cli_args, false)?;
                let mut issues = verify_project_view(&graph, &options)?;
                if let Some(required) = required_target.as_deref() {
                    issues += verify_module_targets(&graph, required)?;
                }
                issues += verify_npm_dependencies(&deps, &graph, &options.project_root)?;
                if let Err(wasi_err) = verify_wasi_components(&deps, &graph, &options.project_root)
                {
                    if issues == 0 {
                        return Err(wasi_err);
                    }
                    for line in wasi_err.lines() {
                        println!("{}", format!("! {line}").red());
                        issues += 1;
                    }
                }
                if issues > 0 {
                    return Err(format!("{issues} module verification issue(s) found"));
                }
            }
            Some(SubCommand::Tree(_)) => {
                let graph = resolve_for_cli(&deps, &cli_args, false)?;
                print_warnings(&graph);
                print_tree(&graph);
            }
            Some(SubCommand::Why(opts)) => {
                let graph = resolve_for_cli(&deps, &cli_args, false)?;
                print_warnings(&graph);
                print_why(&graph, &normalize_package_name(&opts.package)?)?;
            }
            Some(SubCommand::Version(opts)) => {
                handle_version_command(deps, &cli_args.input, opts)?;
            }
            Some(SubCommand::Reset(_)) => {
                let graph = resolve_for_cli(&deps, &cli_args, true)?;
                print_warnings(&graph);
                let graph_options = graph_options(&deps, &cli_args, true)?;
                install_project_view(&graph, &graph_options)?;
                if graph_options.local_overrides.is_empty() {
                    println!(
                        "restored {} module link(s) under {}",
                        graph.modules.len(),
                        graph_options.project_root.join(".calcit/modules").display()
                    );
                } else {
                    println!(
                        "restored {} module link(s) under {} (including {} local candidate override(s); run `caps reset` without --override to restore the published view)",
                        graph.modules.len(),
                        graph_options.project_root.join(".calcit/modules").display(),
                        graph_options.local_overrides.len()
                    );
                }
            }
            Some(SubCommand::Download(dep_names)) => {
                unreachable!("already handled: {:?}", dep_names);
            }
            Some(SubCommand::Clean(_)) => {
                unreachable!("already handled before reading deps.cirru");
            }
            None => {
                download_deps(deps, cli_args, true, LockRefreshMode::Respect)?;
            }
        }

        Ok(())
    } else if Path::new("package.cirru").exists() {
        eprintln!("{}", "Error: 'package.cirru' is deprecated!".red().bold());
        eprintln!("Please rename it to 'deps.cirru':");
        eprintln!("  {}", "mv package.cirru deps.cirru".yellow());
        std::process::exit(1);
    } else {
        eprintln!("Error: no {} found!", cli_args.input);
        std::process::exit(1);
    }
}

fn download_deps(
    deps: PackageDeps,
    options: TopLevelCaps,
    write_lockfile: bool,
    refresh_lock: LockRefreshMode,
) -> Result<(), String> {
    let mut graph_options = install_graph_options(&deps, &options)?;
    graph_options.refresh_lock = refresh_lock;
    let graph = resolve_graph(&deps, &graph_options)?;
    print_warnings(&graph);
    verify_wasi_components(&deps, &graph, &graph_options.project_root)?;
    install_project_view(&graph, &graph_options)?;
    if write_lockfile && graph_options.local_overrides.is_empty() && !graph_options.locked {
        let lockfile = Lockfile::from_graph(&graph)?;
        let lockfile_path = graph_options.project_root.join(LOCKFILE_NAME);
        if lockfile.write_if_changed(&lockfile_path)? {
            println!("updated {}", lockfile_path.display());
        }
    }
    if graph_options.local_overrides.is_empty() {
        println!(
            "installed {} module(s) into {}",
            graph.modules.len(),
            graph_options.project_root.join(".calcit/modules").display()
        );
    } else {
        println!(
            "installed {} module(s) into {} (including {} local candidate override(s); run `caps reset` to restore the published view)",
            graph.modules.len(),
            graph_options.project_root.join(".calcit/modules").display(),
            graph_options.local_overrides.len()
        );
    }
    Ok(())
}

fn validate_locked_command_scope(options: &TopLevelCaps) -> Result<(), String> {
    if !options.locked {
        return Ok(());
    }
    if !options.overrides.is_empty() {
        return Err("--locked cannot be combined with --override".to_owned());
    }
    match &options.subcommand {
        None
        | Some(SubCommand::Tree(_))
        | Some(SubCommand::Why(_))
        | Some(SubCommand::Status(_))
        | Some(SubCommand::Verify(_))
        | Some(SubCommand::Reset(_)) => Ok(()),
        Some(SubCommand::Add(_))
        | Some(SubCommand::Remove(_))
        | Some(SubCommand::Outdated(_))
        | Some(SubCommand::Upgrade(_))
        | Some(SubCommand::Version(_))
        | Some(SubCommand::Download(_))
        | Some(SubCommand::Clean(_)) => Err(
            "--locked is only supported for install, tree, why, status, verify, and reset; it forbids modifying deps.cirru or caps.lock.cirru"
                .to_owned(),
        ),
    }
}

fn validate_override_command_scope(options: &TopLevelCaps) -> Result<(), String> {
    if options.overrides.is_empty() {
        return Ok(());
    }
    match &options.subcommand {
        None
        | Some(SubCommand::Tree(_))
        | Some(SubCommand::Why(_))
        | Some(SubCommand::Status(_))
        | Some(SubCommand::Verify(_))
        | Some(SubCommand::Reset(_)) => Ok(()),
        Some(SubCommand::Add(_))
        | Some(SubCommand::Remove(_))
        | Some(SubCommand::Outdated(_))
        | Some(SubCommand::Upgrade(_))
        | Some(SubCommand::Version(_))
        | Some(SubCommand::Download(_))
        | Some(SubCommand::Clean(_)) => Err(
            "--override is only supported for install, tree, why, status, verify, and reset; it does not mutate deps.cirru or the global module store"
                .to_owned(),
        ),
    }
}

fn parse_local_overrides(
    raw_overrides: &[String],
    global_modules_dir: &Path,
) -> Result<BTreeMap<String, PathBuf>, String> {
    let mut overrides = BTreeMap::new();
    let cache_root = global_modules_dir
        .parent()
        .unwrap_or(global_modules_dir)
        .join("module-caches");
    let canonical_cache_root = fs::canonicalize(&cache_root).ok();
    for raw in raw_overrides {
        let Some((raw_package, raw_path)) = raw.split_once('=') else {
            return Err(format!(
                "invalid --override '{raw}', expected <owner/repo>=<local-path>"
            ));
        };
        if raw_package.trim().is_empty() || raw_path.trim().is_empty() {
            return Err(format!(
                "invalid --override '{raw}', expected <owner/repo>=<local-path>"
            ));
        }
        let repository = normalize_package_name(raw_package)?;
        let candidate_path = fs::canonicalize(raw_path).map_err(|error| {
            format!(
                "invalid --override for {repository}: local path '{raw_path}' cannot be resolved: {error}"
            )
        })?;
        if !candidate_path.is_dir() {
            return Err(format!(
                "invalid --override for {repository}: local path '{}' is not a directory",
                candidate_path.display()
            ));
        }
        if let Some(cache) = &canonical_cache_root
            && candidate_path.starts_with(cache)
        {
            return Err(format!(
                "invalid --override for {repository}: local path '{}' must not point inside the immutable module cache {}",
                candidate_path.display(),
                cache.display()
            ));
        }
        if overrides
            .insert(repository.clone(), candidate_path)
            .is_some()
        {
            return Err(format!(
                "duplicate --override for {repository}; specify each package at most once"
            ));
        }
    }
    Ok(overrides)
}

fn env_flag_enabled(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| {
        let trimmed = value.trim();
        trimmed == "1"
            || trimmed.eq_ignore_ascii_case("true")
            || trimmed.eq_ignore_ascii_case("yes")
    })
}

fn should_skip_native_build(options: &TopLevelCaps) -> bool {
    options.no_build || env_flag_enabled("CAPS_NO_BUILD")
}

fn install_graph_options(
    deps: &PackageDeps,
    options: &TopLevelCaps,
) -> Result<GraphOptions, String> {
    // `--ci` selects shallow HTTPS Git transport. Native realization remains part of
    // installation unless `--no-build` or `CAPS_NO_BUILD=1` is requested.
    graph_options(deps, options, !should_skip_native_build(options))
}

fn graph_options(
    _deps: &PackageDeps,
    options: &TopLevelCaps,
    build_native: bool,
) -> Result<GraphOptions, String> {
    let project_root = project_root_from_input(&options.input)?;
    let global_modules_dir = modules_dir(options)?;
    let local_overrides = parse_local_overrides(&options.overrides, &global_modules_dir)?;
    let strict_mode = if options.strict_exact {
        StrictMode::Exact
    } else if options.strict {
        StrictMode::SemVer
    } else {
        StrictMode::Off
    };
    let no_build = should_skip_native_build(options);
    Ok(GraphOptions {
        project_root,
        modules_dir: global_modules_dir,
        ci: options.ci,
        strict_mode,
        locked: options.locked,
        refresh_lock: LockRefreshMode::Respect,
        build_native: build_native && !no_build,
        no_build,
        local_overrides,
    })
}

fn project_root_from_input(input: &str) -> Result<PathBuf, String> {
    let input = PathBuf::from(input);
    let absolute_input = if input.is_absolute() {
        input
    } else {
        std::env::current_dir()
            .map_err(|error| error.to_string())?
            .join(input)
    };
    absolute_input
        .parent()
        .ok_or_else(|| {
            format!(
                "cannot determine project directory from {}",
                absolute_input.display()
            )
        })
        .map(Path::to_path_buf)
}

fn is_semver_comparator_prefix(spec: &str) -> bool {
    spec.starts_with(">=")
        || spec.starts_with("<=")
        || spec.starts_with('^')
        || spec.starts_with('~')
        || spec.starts_with('>')
        || spec.starts_with('<')
        || spec.starts_with('=')
}

fn validate_calcit_version_spec(expected: &str) -> Result<(), String> {
    let trimmed = expected.trim();
    if trimmed.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        Version::parse(trimmed)
            .map(|_| ())
            .map_err(|error| format!("invalid :calcit-version '{expected}': {error}"))
    } else if is_semver_comparator_prefix(trimmed) {
        VersionReq::parse(trimmed)
            .map(|_| ())
            .map_err(|error| format!("invalid :calcit-version '{expected}': {error}"))
    } else {
        Err(format!(
            "invalid :calcit-version '{expected}': expected exact SemVer (e.g. 0.79.0) or SemVer requirement (e.g. >=0.79.0, ^0.79.0)"
        ))
    }
}

fn calcit_version_matches(expected: &str, detected: &str) -> Result<bool, String> {
    let trimmed = expected.trim();
    if trimmed.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        Version::parse(trimmed)
            .map_err(|error| format!("invalid :calcit-version '{expected}': {error}"))?;
        Ok(detected == trimmed)
    } else if is_semver_comparator_prefix(trimmed) {
        let req = VersionReq::parse(trimmed)
            .map_err(|error| format!("invalid :calcit-version '{expected}': {error}"))?;
        let detected_ver = Version::parse(detected)
            .map_err(|error| format!("invalid detected Calcit version '{detected}': {error}"))?;
        Ok(req.matches(&detected_ver))
    } else {
        Err(format!(
            "invalid :calcit-version '{expected}': expected exact SemVer (e.g. 0.79.0) or SemVer requirement (e.g. >=0.79.0, ^0.79.0)"
        ))
    }
}

fn verify_toolchain(deps: &PackageDeps, options: &TopLevelCaps) -> Result<(), String> {
    let expected = deps.calcit_version.as_deref().ok_or_else(|| {
        format!(
            "{} has no :calcit-version; add the Calcit release used by this project",
            options.input
        )
    })?;
    validate_calcit_version_spec(expected)?;
    let detected = detected_calcit_version(options)?;
    if !calcit_version_matches(expected, &detected.version)? {
        return Err(format!(
            "Calcit toolchain mismatch: {} declares {expected}, but {} reports {}; install a matching Calcit release or upgrade deps.cirru",
            options.input, detected.source, detected.version
        ));
    }

    let project_root = graph_options(deps, options, false)?.project_root;
    let package_json = project_root.join("package.json");
    if !package_json.exists() {
        println!(
            "toolchain: Calcit {} verified (no package.json; skipped @calcit/procs)",
            detected.version
        );
        return Ok(());
    }

    if !verify_procs_manifest_spec(&package_json, &detected.version)? {
        println!(
            "toolchain: Calcit {} verified (no @calcit/procs in package.json; skipped @calcit/procs)",
            detected.version
        );
        return Ok(());
    }

    let output = Command::new("yarn")
    .args(["node", "-p", "require('@calcit/procs/package.json').version"])
    .current_dir(&project_root)
    .output()
    .map_err(|error| format!("failed to run `yarn node` to inspect @calcit/procs: {error}; run `yarn install` first"))?;
    if !output.status.success() {
        return Err(format!(
            "failed to resolve installed @calcit/procs with `yarn node`; run `yarn install` first: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let installed = String::from_utf8(output.stdout)
        .map_err(|error| format!("@calcit/procs version output was not UTF-8: {error}"))?
        .trim()
        .to_owned();
    verify_installed_procs_version(&installed, &detected.version)?;
    println!(
        "toolchain: Calcit and @calcit/procs are both {}",
        detected.version
    );
    Ok(())
}

fn verify_procs_manifest_spec(package_json: &Path, expected: &str) -> Result<bool, String> {
    let Some(spec) = read_procs_manifest_spec(package_json)? else {
        return Ok(false);
    };
    if spec != expected {
        return Err(format!(
            "Calcit toolchain mismatch: {} declares @calcit/procs@{spec}, expected {expected}; run `caps upgrade --all` or `yarn up @calcit/procs@{expected}`",
            package_json.display()
        ));
    }
    Ok(true)
}

fn verify_installed_procs_version(installed: &str, expected: &str) -> Result<(), String> {
    if installed == expected {
        Ok(())
    } else {
        Err(format!(
            "Calcit toolchain mismatch: installed @calcit/procs is {installed}, expected {expected}; run `yarn up @calcit/procs@{expected}` and commit the lockfile"
        ))
    }
}

fn read_procs_manifest_spec(package_json: &Path) -> Result<Option<String>, String> {
    let content = fs::read_to_string(package_json)
        .map_err(|error| format!("failed to read {}: {error}", package_json.display()))?;
    let package: serde_json::Value = serde_json::from_str(&content)
        .map_err(|error| format!("invalid {}: {error}", package_json.display()))?;
    let mut specs = Vec::new();
    for section in [
        "dependencies",
        "devDependencies",
        "peerDependencies",
        "optionalDependencies",
    ] {
        let Some(entries) = package.get(section) else {
            continue;
        };
        let Some(entries) = entries.as_object() else {
            return Err(format!(
                "invalid {}.{section}: expected an object",
                package_json.display()
            ));
        };
        let Some(value) = entries.get("@calcit/procs") else {
            continue;
        };
        let Some(spec) = value.as_str() else {
            return Err(format!(
                "invalid {}.{section}.@calcit/procs: expected a version string",
                package_json.display()
            ));
        };
        specs.push(spec.to_owned());
    }
    if specs.len() > 1 && specs.iter().any(|spec| spec != &specs[0]) {
        return Err(format!(
            "{} declares conflicting @calcit/procs versions across dependency sections",
            package_json.display()
        ));
    }
    Ok(specs.into_iter().next())
}

fn resolve_for_cli(
    deps: &PackageDeps,
    options: &TopLevelCaps,
    build_native: bool,
) -> Result<ResolvedGraph, String> {
    resolve_graph(deps, &graph_options(deps, options, build_native)?)
}

fn modules_dir(options: &TopLevelCaps) -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("CALCIT_MODULES_DIR") {
        return Ok(PathBuf::from(path));
    }
    let dir = if options.local_debug {
        ".config/calcit/test-modules"
    } else {
        ".config/calcit/modules"
    };
    Ok(dirs::home_dir().ok_or("no config dir")?.join(dir))
}

pub const CAPS_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, PartialEq, Eq)]
struct DetectedCalcitVersion {
    version: String,
    source: String,
}

fn detected_calcit_version(options: &TopLevelCaps) -> Result<DetectedCalcitVersion, String> {
    if let Some(version) = &options.calcit_version {
        Version::parse(version)
            .map_err(|error| format!("invalid --calcit-version '{version}': {error}"))?;
        return Ok(DetectedCalcitVersion {
            version: version.clone(),
            source: "--calcit-version override".to_string(),
        });
    }

    let mut failures = Vec::new();
    for argument in ["--version", "-v"] {
        match Command::new("calcit").arg(argument).output() {
            Ok(output) if output.status.success() => {
                let text = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                if let Some(version) = parse_calcit_version_output(&text) {
                    return Ok(DetectedCalcitVersion {
                        version,
                        source: format!("`calcit {argument}` on PATH"),
                    });
                }
                failures.push(format!("`calcit {argument}` returned no SemVer"));
            }
            Ok(output) => {
                failures.push(format!("`calcit {argument}` exited with {}", output.status))
            }
            Err(error) => failures.push(format!("failed to run `calcit {argument}`: {error}")),
        }
    }
    Err(format!(
        "could not detect the Calcit toolchain version ({}); install calcit or pass --calcit-version <version> from a verified CI/embedding environment",
        failures.join("; ")
    ))
}

fn parse_calcit_version_output(output: &str) -> Option<String> {
    output
        .split_whitespace()
        .map(|token| {
            token.trim_matches(|ch: char| {
                !ch.is_ascii_alphanumeric() && ch != '.' && ch != '-' && ch != '+'
            })
        })
        .find_map(|token| {
            Version::parse(token)
                .ok()
                .map(|version| version.to_string())
        })
}

#[derive(FromArgs, PartialEq, Debug, Clone)]
/// Top-level command.
struct TopLevelCaps {
    /// verbose mode
    #[argh(switch, short = 'v')]
    verbose: bool,

    /// print the caps package version and exit
    #[argh(switch)]
    version: bool,

    /// verified Calcit toolchain version override for CI or embedding
    #[argh(option)]
    calcit_version: Option<String>,

    /// outdated command
    #[argh(subcommand)]
    subcommand: Option<SubCommand>,

    /// deprecated compatibility flag; branch refs resolve remotely
    #[argh(switch)]
    pull_branch: bool,
    /// CI mode loads shallow repo via HTTPS
    #[argh(switch)]
    ci: bool,
    /// skip running dependency build.sh scripts (native dylib builds)
    #[argh(switch)]
    no_build: bool,
    /// debug mode, clone to test-modules/
    #[argh(switch)]
    local_debug: bool,

    /// reject breaking version conflicts, branch refs, and non-SemVer warnings
    #[argh(switch)]
    strict: bool,

    /// reject any version promotion or conflict warning (legacy exact-match strict mode)
    #[argh(switch)]
    strict_exact: bool,

    /// require caps.lock.cirru to exist and match deps.cirru without modification
    #[argh(switch)]
    locked: bool,

    /// temporarily override a dependency with a local candidate directory (`owner/repo=path`)
    #[argh(option, long = "override")]
    overrides: Vec<String>,

    /// input file
    #[argh(positional, default = "\"deps.cirru\".to_owned()")]
    input: String,
}

#[derive(FromArgs, PartialEq, Debug, Clone)]
#[argh(subcommand)]
enum SubCommand {
    /// show outdated versions
    Outdated(OutdatedCaps),
    Upgrade(UpgradeCaps),
    Download(DownloadCaps),
    Add(AddCaps),
    Remove(RemoveCaps),
    /// show the resolved recursive dependency graph
    Tree(TreeCaps),
    /// explain why a module is present
    Why(WhyCaps),
    /// read or update the package version in deps.cirru
    Version(VersionCaps),
    /// check installed modules for local modifications and version mismatches
    Status(StatusCaps),
    /// verify store contents, project links, and native receipts
    Verify(VerifyCaps),
    /// rebuild the project module links from resolved immutable store entries
    Reset(ResetCaps),
    /// remove old immutable revisions from the global module cache
    Clean(CleanCaps),
}

#[derive(FromArgs, PartialEq, Debug, Clone)]
/// check installed module versions and local modifications
#[argh(subcommand, name = "status")]
struct StatusCaps {}

#[derive(FromArgs, PartialEq, Debug, Clone)]
/// verify store contents, project links, native receipts, and optionally the JS runtime toolchain or module targets
#[argh(subcommand, name = "verify")]
struct VerifyCaps {
    /// require :calcit-version, caps, the exact @calcit/procs manifest version, and its installed version to agree
    #[argh(switch)]
    toolchain: bool,
    /// require resolved modules declaring :targets in calcit.cirru to support this target (browser, node, native, wasm)
    #[argh(option)]
    target: Option<String>,
    /// require resolved modules declaring :targets in calcit.cirru to support this WASI world (command, http, realtime)
    #[argh(option)]
    world: Option<String>,
}

#[derive(FromArgs, PartialEq, Debug, Clone)]
/// rebuild the project module links from resolved immutable store entries
#[argh(subcommand, name = "reset")]
struct ResetCaps {}

#[derive(FromArgs, PartialEq, Debug, Clone)]
/// remove old immutable revisions from the global module cache, keeping the newest revision per module
#[argh(subcommand, name = "clean")]
struct CleanCaps {}

#[derive(FromArgs, PartialEq, Debug, Clone)]
/// show the resolved recursive dependency graph
#[argh(subcommand, name = "tree")]
struct TreeCaps {
    /// cirru EDN workspace inventory to plan instead of resolving one project
    #[argh(option)]
    workspace: Option<String>,

    /// timestamped Cirru EDN or JSON remote evidence to reconcile
    #[argh(option)]
    remote_evidence: Option<String>,

    /// workspace output format: cirru (default) or json
    #[argh(option)]
    format: Option<String>,
}

#[derive(FromArgs, PartialEq, Debug, Clone)]
/// explain why a module is present in the resolved graph
#[argh(subcommand, name = "why")]
struct WhyCaps {
    /// package in owner/repo form
    #[argh(positional)]
    package: String,
}

#[derive(FromArgs, PartialEq, Debug, Clone)]
/// read or update the package version in deps.cirru
#[argh(subcommand, name = "version")]
struct VersionCaps {
    #[argh(subcommand)]
    command: VersionSubcommand,
}

#[derive(FromArgs, PartialEq, Debug, Clone)]
#[argh(subcommand)]
enum VersionSubcommand {
    Get(VersionGetCaps),
    Set(VersionSetCaps),
    Bump(VersionBumpCaps),
}

#[derive(FromArgs, PartialEq, Debug, Clone)]
/// print the package version
#[argh(subcommand, name = "get")]
struct VersionGetCaps {}

#[derive(FromArgs, PartialEq, Debug, Clone)]
/// set the package version
#[argh(subcommand, name = "set")]
struct VersionSetCaps {
    /// exact SemVer version
    #[argh(positional)]
    version: String,
}

#[derive(FromArgs, PartialEq, Debug, Clone)]
/// bump the package version
#[argh(subcommand, name = "bump")]
struct VersionBumpCaps {
    /// one of major, minor, or patch
    #[argh(positional)]
    level: String,
}

#[derive(FromArgs, PartialEq, Debug, Clone)]
/// upgrade dependencies and refresh caps.lock.cirru
#[argh(subcommand, name = "upgrade")]
struct UpgradeCaps {
    /// packages to upgrade (`org/repo` for latest SemVer tag, or `org/repo@<ref>` for an explicit ref)
    #[argh(positional)]
    packages: Vec<String>,
    /// upgrade all direct dependencies, :calcit-version, @calcit/procs, and caps.lock.cirru
    #[argh(switch)]
    all: bool,
    /// refresh transitive dependencies and caps.lock.cirru without modifying deps.cirru
    #[argh(switch)]
    lock: bool,
    /// preview planned upgrades without modifying deps.cirru, caps.lock.cirru, or .calcit/modules
    #[argh(switch)]
    dry_run: bool,
}

#[derive(FromArgs, PartialEq, Debug, Clone)]
/// show outdated versions
#[argh(subcommand, name = "outdated")]
struct OutdatedCaps {
    /// update deps.cirru directly without interactive confirmation
    #[argh(switch, short = 'y', long = "yes")]
    yes: bool,
    /// check whether local calcit and caps binaries match the latest remote releases
    #[argh(switch)]
    toolchain: bool,
    /// include pre-release SemVer tags when checking --toolchain
    #[argh(switch)]
    pre: bool,
    /// output format for --toolchain: human (default), edn, or json
    #[argh(option)]
    format: Option<String>,
}

#[derive(FromArgs, PartialEq, Debug, Clone)]
/// download named packages with org/repo@branch
#[argh(subcommand, name = "download")]
struct DownloadCaps {
    /// packages to download, in format of `org/repo@branch`
    #[argh(positional)]
    packages: Vec<String>,
}

#[derive(FromArgs, PartialEq, Debug, Clone)]
/// add dependencies to deps.cirru then run default download flow
#[argh(subcommand, name = "add")]
struct AddCaps {
    /// packages in format `org/repo` or github URL
    #[argh(positional)]
    packages: Vec<String>,
    /// version/branch written to deps.cirru
    #[argh(option, short = 'r', default = "\"main\".to_string()")]
    version: String,
    /// add packages to dev-dependencies
    #[argh(switch)]
    dev: bool,
}

#[derive(FromArgs, PartialEq, Debug, Clone)]
/// remove dependencies from deps.cirru then run default download flow
#[argh(subcommand, name = "remove")]
struct RemoveCaps {
    /// packages in format `org/repo` or github URL
    #[argh(positional)]
    packages: Vec<String>,
    /// remove packages from dev-dependencies
    #[argh(switch)]
    dev: bool,
}

fn err_println(msg: String) {
    if msg.chars().nth(1) == Some(' ') {
        println!("{}", msg.truecolor(255, 80, 80));
    } else {
        println!("  {}", msg.replace('\n', "\n  ").truecolor(255, 80, 80));
    }
}

fn indent4(msg: &str) -> String {
    let ret = msg
        .trim()
        .lines()
        .map(|line| format!("    {line}"))
        .collect::<Vec<String>>()
        .join("\n");
    format!("\n{ret}\n")
}

fn normalize_package_name(raw: &str) -> Result<String, String> {
    let mut s = raw.trim().to_string();

    if let Some(rest) = s.strip_prefix("https://github.com/") {
        s = rest.to_string();
    } else if let Some(rest) = s.strip_prefix("http://github.com/") {
        s = rest.to_string();
    } else if let Some(rest) = s.strip_prefix("git@github.com:") {
        s = rest.to_string();
    }

    if s.ends_with(".git") {
        s.truncate(s.len() - 4);
    }
    s = s.trim_end_matches('/').to_string();

    let (org, repo) = validated_module_parts(&s).map_err(|_| {
        format!("invalid package '{raw}', expected canonical org/repo or github URL")
    })?;
    Ok(format!("{org}/{repo}"))
}

fn module_folder(name: &str) -> Result<&str, String> {
    validated_module_parts(name).map(|(_, repo)| repo)
}

fn validated_module_parts(name: &str) -> Result<(&str, &str), String> {
    let mut segments = name.split('/');
    let org = segments
        .next()
        .ok_or_else(|| format!("invalid module name '{name}'"))?;
    let repo = segments
        .next()
        .ok_or_else(|| format!("invalid module name '{name}'"))?;
    if segments.next().is_some() || !valid_module_component(org) || !valid_module_component(repo) {
        return Err(format!(
            "invalid module name '{name}', expected canonical org/repo"
        ));
    }
    Ok((org, repo))
}

fn valid_module_component(component: &str) -> bool {
    !component.is_empty()
        && component != "."
        && component != ".."
        && component
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn write_deps_file(deps_file: &str, deps: &PackageDeps) -> Result<(), String> {
    let mut updated_edn = if Path::new(deps_file).exists() {
        let content = fs::read_to_string(deps_file).map_err(|e| e.to_string())?;
        let parsed =
            cirru_edn::parse(&content).map_err(|e| format!("failed to parse {deps_file}: {e}"))?;
        match parsed {
            Edn::Map(_) => parsed,
            _ => return Err(format!("expected map in {deps_file}")),
        }
    } else {
        Edn::Map(cirru_edn::EdnMapView::default())
    };

    if let Edn::Map(ref mut map) = updated_edn {
        if let Some(ref version) = deps.version {
            map.insert(Edn::tag("version"), Edn::str(version.as_str()));
        }
        if let Some(ref version) = deps.calcit_version {
            map.insert(Edn::tag("calcit-version"), Edn::str(version.as_str()));
        }

        let mut deps_map = cirru_edn::EdnMapView::default();
        for (k, v) in &deps.dependencies {
            deps_map.insert(Edn::str(&**k), Edn::str(&**v));
        }
        map.insert(Edn::tag("dependencies"), Edn::Map(deps_map));

        if !deps.dev_dependencies.is_empty() {
            let mut dev_deps_map = cirru_edn::EdnMapView::default();
            for (k, v) in &deps.dev_dependencies {
                dev_deps_map.insert(Edn::str(&**k), Edn::str(&**v));
            }
            map.insert(Edn::tag("dev-dependencies"), Edn::Map(dev_deps_map));
        } else {
            map.0.remove(&Edn::tag("dev-dependencies"));
        }
    }

    let updated_content = cirru_edn::format(&updated_edn, false)?;
    fs::write(deps_file, updated_content).map_err(|e| e.to_string())?;
    Ok(())
}

/// calcit dynamic libs uses a `build.sh` script to build Rust `.so` files
fn call_build_script(folder_path: &Path) -> Result<String, String> {
    let output = std::process::Command::new("sh")
        .arg("build.sh")
        .current_dir(folder_path)
        .output()
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        let msg = std::str::from_utf8(&output.stdout).unwrap_or("");
        Ok(indent4(msg))
    } else {
        let msg = std::str::from_utf8(&output.stderr).unwrap_or("");
        err_println(indent4(msg));
        Err(format!("failed to build module {}", folder_path.display()))
    }
}

/// read packages from deps, find tag(or sha) and committed date,
/// also git fetch to read latest tag from remote,
/// then we can compare, get outdated version printed
/// Returns true if deps.cirru was updated
fn outdated_tags(
    deps: PackageDeps,
    deps_file: &str,
    auto_yes: bool,
    calcit_version: &str,
) -> Result<bool, String> {
    print_column(
        "package".dimmed(),
        "expected".dimmed(),
        "latest".dimmed(),
        "hint".dimmed(),
    );
    println!();

    let mut outdated_packages = Vec::new();
    let mut children = vec![];

    for (org_and_folder, version) in deps.root_dependencies()? {
        let org_and_folder_clone = org_and_folder.clone();
        let version_clone = version.clone();
        let ret = thread::spawn(move || {
            let ret = show_package_versions(org_and_folder_clone, version_clone);
            if let Err(e) = ret {
                err_println(format!("{e}\n"));
                return None;
            }
            ret.ok()
        });
        children.push((org_and_folder, version, ret));
    }

    for (org_and_folder, version, child) in children {
        if let Ok(Some(Some(latest_tag))) = child.join()
            && latest_tag != *version
        {
            outdated_packages.push((org_and_folder.to_owned(), version.to_owned(), latest_tag));
        }
    }

    // Check if calcit-version needs to be added (missing) or upgraded (outdated).
    // old_calcit_version is None when the field is absent from deps.cirru.
    let old_calcit_version = deps.calcit_version.as_deref();
    let calcit_version_needs_update = match old_calcit_version {
        None => true,
        Some(version) => match (
            Version::parse(version).ok(),
            Version::parse(calcit_version).ok(),
        ) {
            (Some(expected), Some(current)) => expected < current,
            _ => false,
        },
    };

    if !outdated_packages.is_empty() || calcit_version_needs_update {
        if auto_yes {
            update_deps_file(
                &outdated_packages,
                calcit_version_needs_update,
                deps_file,
                calcit_version,
            )?;
            println!("deps.cirru updated successfully!");
            return Ok(true);
        }

        println!();
        let mut changes = Vec::new();
        if !outdated_packages.is_empty() {
            changes.push(format!("{} outdated package(s)", outdated_packages.len()));
        }
        if calcit_version_needs_update {
            match old_calcit_version {
                None => changes.push(format!(
                    "calcit-version missing, will set to {calcit_version}"
                )),
                Some(v) => changes.push(format!("calcit-version {v} -> {calcit_version}")),
            }
        }
        print!("Found {}. Update deps.cirru? (y/N): ", changes.join(", "));
        std::io::stdout().flush().map_err(|e| e.to_string())?;

        let mut input = String::new();
        std::io::stdin()
            .read_line(&mut input)
            .map_err(|e| e.to_string())?;
        let input = input.trim();

        if input.eq_ignore_ascii_case("y") || input.eq_ignore_ascii_case("yes") {
            update_deps_file(
                &outdated_packages,
                calcit_version_needs_update,
                deps_file,
                calcit_version,
            )?;
            println!("deps.cirru updated successfully!");
            return Ok(true);
        }
    }

    Ok(false)
}

fn show_package_versions(
    org_and_folder: Arc<str>,
    version: Arc<str>,
) -> Result<Option<String>, String> {
    let https_url = format!("https://github.com/{org_and_folder}.git");
    let output = match list_remote_tags(&https_url) {
        Ok(output) => output,
        Err(https_error) => {
            let ssh_url = format!("git@github.com:{org_and_folder}.git");
            list_remote_tags(&ssh_url).map_err(|ssh_error| {
        format!("failed to inspect tags for {org_and_folder} over HTTPS and SSH:\n  HTTPS: {https_error}\n  SSH: {ssh_error}")
      })?
        }
    };
    let latest = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_once("refs/tags/").map(|(_, tag)| tag))
        .filter_map(|tag| {
            Version::parse(tag.strip_prefix('v').unwrap_or(tag))
                .ok()
                .map(|parsed| (tag.to_string(), parsed))
        })
        .max_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0)));
    if let Some((latest_tag, latest_version)) = latest {
        let current = Version::parse(version.strip_prefix('v').unwrap_or(&version));
        if current
            .as_ref()
            .is_ok_and(|current| current < &latest_version)
        {
            print_column(
                org_and_folder.yellow(),
                version.yellow(),
                latest_tag.yellow(),
                "Outdated".yellow(),
            );
            Ok(Some(latest_tag))
        } else {
            print_column(
                org_and_folder.dimmed(),
                version.dimmed(),
                latest_tag.dimmed(),
                "√".dimmed(),
            );
            Ok(None)
        }
    } else {
        print_column(
            org_and_folder.yellow(),
            version.yellow(),
            "no SemVer tags".yellow(),
            "-".yellow(),
        );
        Ok(None)
    }
}

fn list_remote_tags(url: &str) -> Result<std::process::Output, String> {
    let output = Command::new("git")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes")
        .args(["ls-remote", "--tags", "--refs", url])
        .output()
        .map_err(|e| format!("failed to inspect {url}: {e}"))?;
    if output.status.success() {
        Ok(output)
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolchainOutputFormat {
    Human,
    Edn,
    Json,
}

impl ToolchainOutputFormat {
    fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw {
            None | Some("human") => Ok(Self::Human),
            Some("edn") => Ok(Self::Edn),
            Some("json") => Ok(Self::Json),
            Some(other) => Err(format!(
                "invalid --format '{other}' for `caps outdated --toolchain`; expected human, edn, or json"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolchainUpdateStatus {
    UpToDate,
    Outdated,
    Ahead,
    NotInstalled,
    Unknown,
}

impl ToolchainUpdateStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::UpToDate => "up-to-date",
            Self::Outdated => "outdated",
            Self::Ahead => "ahead",
            Self::NotInstalled => "not-installed",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ToolchainToolCheck {
    tool: &'static str,
    repo: &'static str,
    installed: Option<String>,
    latest: Option<String>,
    status: ToolchainUpdateStatus,
    hint: String,
}

fn latest_semver_tag_from_ls_remote(
    stdout: &str,
    include_prerelease: bool,
) -> Option<(String, Version)> {
    stdout
        .lines()
        .filter_map(|line| line.split_once("refs/tags/").map(|(_, tag)| tag.trim()))
        .filter_map(|tag| {
            let parsed = Version::parse(tag.strip_prefix('v').unwrap_or(tag)).ok()?;
            if !include_prerelease && !parsed.pre.is_empty() {
                return None;
            }
            Some((tag.to_string(), parsed))
        })
        .max_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0)))
}

fn fetch_latest_remote_semver_tag(
    repo: &str,
    include_prerelease: bool,
) -> Result<Option<(String, Version)>, String> {
    let https_url = format!("https://github.com/{repo}.git");
    let output = match list_remote_tags(&https_url) {
        Ok(output) => output,
        Err(https_error) => {
            let ssh_url = format!("git@github.com:{repo}.git");
            list_remote_tags(&ssh_url).map_err(|ssh_error| {
                format!(
                    "failed to inspect tags for {repo} over HTTPS and SSH:\n  HTTPS: {https_error}\n  SSH: {ssh_error}"
                )
            })?
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(latest_semver_tag_from_ls_remote(
        &stdout,
        include_prerelease,
    ))
}

fn evaluate_toolchain_tool(
    tool: &'static str,
    repo: &'static str,
    installed: Option<String>,
    remote: Result<Option<(String, Version)>, String>,
) -> ToolchainToolCheck {
    match remote {
        Err(error) => ToolchainToolCheck {
            tool,
            repo,
            installed,
            latest: None,
            status: ToolchainUpdateStatus::Unknown,
            hint: error,
        },
        Ok(None) => ToolchainToolCheck {
            tool,
            repo,
            installed,
            latest: None,
            status: ToolchainUpdateStatus::Unknown,
            hint: "no matching SemVer release tags found".to_owned(),
        },
        Ok(Some((latest_tag, latest_version))) => match installed {
            None => ToolchainToolCheck {
                tool,
                repo,
                installed: None,
                latest: Some(latest_tag.clone()),
                status: ToolchainUpdateStatus::NotInstalled,
                hint: format!("install from https://github.com/{repo}/releases/tag/{latest_tag}"),
            },
            Some(installed_raw) => {
                let parsed =
                    Version::parse(installed_raw.strip_prefix('v').unwrap_or(&installed_raw));
                let (status, hint) = match parsed {
                    Ok(current) if current < latest_version => (
                        ToolchainUpdateStatus::Outdated,
                        format!("upgrade: https://github.com/{repo}/releases/tag/{latest_tag}"),
                    ),
                    Ok(current) if current > latest_version => (
                        ToolchainUpdateStatus::Ahead,
                        "ahead of latest release tag".to_owned(),
                    ),
                    Ok(_) => (ToolchainUpdateStatus::UpToDate, "up to date".to_owned()),
                    Err(_) => (
                        ToolchainUpdateStatus::Unknown,
                        format!("installed version '{installed_raw}' is not valid SemVer"),
                    ),
                };
                ToolchainToolCheck {
                    tool,
                    repo,
                    installed: Some(installed_raw),
                    latest: Some(latest_tag),
                    status,
                    hint,
                }
            }
        },
    }
}

fn format_toolchain_checks_json(checks: &[ToolchainToolCheck]) -> String {
    let tools: Vec<serde_json::Value> = checks
        .iter()
        .map(|item| {
            serde_json::json!({
                "tool": item.tool,
                "repo": item.repo,
                "installed": item.installed,
                "latest": item.latest,
                "status": item.status.as_str(),
                "hint": item.hint,
            })
        })
        .collect();
    let any_outdated = checks.iter().any(|item| {
        matches!(
            item.status,
            ToolchainUpdateStatus::Outdated | ToolchainUpdateStatus::NotInstalled
        )
    });
    serde_json::json!({
        "ok": !checks.iter().any(|item| item.status == ToolchainUpdateStatus::Unknown),
        "outdated": any_outdated,
        "tools": tools,
    })
    .to_string()
}

fn format_toolchain_checks_edn(checks: &[ToolchainToolCheck]) -> String {
    let any_outdated = checks.iter().any(|item| {
        matches!(
            item.status,
            ToolchainUpdateStatus::Outdated | ToolchainUpdateStatus::NotInstalled
        )
    });
    let ok = !checks
        .iter()
        .any(|item| item.status == ToolchainUpdateStatus::Unknown);
    let mut tool_entries: Vec<Edn> = Vec::with_capacity(checks.len());
    for item in checks {
        let mut entry = cirru_edn::EdnMapView::default();
        entry.insert_key("tool", Edn::str(item.tool));
        entry.insert_key("repo", Edn::str(item.repo));
        entry.insert_key(
            "installed",
            item.installed.as_deref().map(Edn::str).unwrap_or(Edn::Nil),
        );
        entry.insert_key(
            "latest",
            item.latest.as_deref().map(Edn::str).unwrap_or(Edn::Nil),
        );
        entry.insert_key("status", Edn::tag(item.status.as_str()));
        entry.insert_key("hint", Edn::str(item.hint.as_str()));
        tool_entries.push(entry.into());
    }
    let mut root = cirru_edn::EdnMapView::default();
    root.insert_key("ok", Edn::Bool(ok));
    root.insert_key("outdated", Edn::Bool(any_outdated));
    root.insert_key("tools", Edn::from(tool_entries));
    cirru_edn::format(&root.into(), true).unwrap_or_else(|_| "{}".to_owned())
}

fn check_toolchain_outdated(
    options: &TopLevelCaps,
    include_prerelease: bool,
    format_raw: Option<&str>,
) -> Result<(), String> {
    let format = ToolchainOutputFormat::parse(format_raw)?;
    let calcit_installed = detected_calcit_version(options).ok().map(|d| d.version);
    let caps_installed = Some(env!("CARGO_PKG_VERSION").to_owned());

    let calcit_handle = thread::spawn(move || {
        fetch_latest_remote_semver_tag("calcit-lang/calcit", include_prerelease)
    });
    let caps_handle = thread::spawn(move || {
        fetch_latest_remote_semver_tag("calcit-lang/caps", include_prerelease)
    });

    let calcit_remote = calcit_handle
        .join()
        .map_err(|_| "toolchain check worker panicked for calcit-lang/calcit".to_owned())?;
    let caps_remote = caps_handle
        .join()
        .map_err(|_| "toolchain check worker panicked for calcit-lang/caps".to_owned())?;

    let checks = vec![
        evaluate_toolchain_tool(
            "calcit",
            "calcit-lang/calcit",
            calcit_installed,
            calcit_remote,
        ),
        evaluate_toolchain_tool("caps", "calcit-lang/caps", caps_installed, caps_remote),
    ];

    match format {
        ToolchainOutputFormat::Json => {
            println!("{}", format_toolchain_checks_json(&checks));
        }
        ToolchainOutputFormat::Edn => {
            print!("{}", format_toolchain_checks_edn(&checks));
        }
        ToolchainOutputFormat::Human => {
            print_column(
                "tool".dimmed(),
                "installed".dimmed(),
                "latest".dimmed(),
                "status".dimmed(),
            );
            println!();
            for item in &checks {
                let installed_text = item.installed.as_deref().unwrap_or("not installed");
                let latest_text = item.latest.as_deref().unwrap_or("-");
                match item.status {
                    ToolchainUpdateStatus::UpToDate => print_column(
                        item.tool.dimmed(),
                        installed_text.dimmed(),
                        latest_text.dimmed(),
                        "√ up to date".dimmed(),
                    ),
                    ToolchainUpdateStatus::Outdated => print_column(
                        item.tool.yellow(),
                        installed_text.yellow(),
                        latest_text.yellow(),
                        format!("Outdated ({})", item.hint).yellow(),
                    ),
                    ToolchainUpdateStatus::Ahead => print_column(
                        item.tool.cyan(),
                        installed_text.cyan(),
                        latest_text.cyan(),
                        item.hint.cyan(),
                    ),
                    ToolchainUpdateStatus::NotInstalled => print_column(
                        item.tool.yellow(),
                        installed_text.yellow(),
                        latest_text.yellow(),
                        item.hint.yellow(),
                    ),
                    ToolchainUpdateStatus::Unknown => print_column(
                        item.tool.red(),
                        installed_text.red(),
                        latest_text.red(),
                        item.hint.red(),
                    ),
                }
            }
        }
    }
    Ok(())
}

fn update_deps_file(
    outdated_packages: &[(Arc<str>, Arc<str>, String)],
    update_calcit_version: bool,
    deps_file: &str,
    calcit_version: &str,
) -> Result<(), String> {
    if !Path::new(deps_file).exists() {
        return Err("deps.cirru file not found".to_string());
    }

    let content = fs::read_to_string(deps_file).map_err(|e| e.to_string())?;
    let parsed = cirru_edn::parse(&content).map_err(|e| {
        eprintln!("\nFailed to parse '{deps_file}':");
        eprintln!("{e}");
        format!("Failed to parse '{deps_file}'")
    })?;
    let mut deps: PackageDeps = parsed.try_into()?;

    if update_calcit_version {
        deps.calcit_version = Some(calcit_version.to_string());
    }

    // Update the dependencies in the parsed structure
    for (org_and_folder, _old_version, new_version) in outdated_packages {
        if let Some(version) = deps.dependencies.get_mut(org_and_folder) {
            *version = new_version.clone().into();
        }
        if let Some(version) = deps.dev_dependencies.get_mut(org_and_folder) {
            *version = new_version.clone().into();
        }
    }

    write_deps_file(deps_file, &deps)
}

fn parse_upgrade_package_spec(raw: &str) -> Result<(String, Option<String>), String> {
    let trimmed = raw.trim();
    let prefix_len = if trimmed.starts_with("git@github.com:") {
        "git@github.com:".len()
    } else if trimmed.starts_with("https://github.com/") {
        "https://github.com/".len()
    } else if trimmed.starts_with("http://github.com/") {
        "http://github.com/".len()
    } else {
        0
    };

    let (package_part, explicit_ref) = match trimmed[prefix_len..].find('@') {
        Some(rel_idx) => {
            let split_at = prefix_len + rel_idx;
            let (package, rest) = trimmed.split_at(split_at);
            let reference = rest.strip_prefix('@').unwrap_or("").trim();
            if reference.is_empty() {
                return Err(format!(
                    "missing version/ref after '@' in '{raw}', expected org/repo@<ref>"
                ));
            }
            if reference.chars().any(char::is_whitespace) {
                return Err(format!(
                    "invalid version/ref '{reference}' in '{raw}': ref must not contain whitespace"
                ));
            }
            (package, Some(reference.to_owned()))
        }
        None => (trimmed, None),
    };

    let normalized = normalize_package_name(package_part)?;
    Ok((normalized, explicit_ref))
}

struct UpgradePlan {
    outdated_packages: Vec<(Arc<str>, Arc<str>, String)>,
    calcit_version_needs_update: bool,
    effective_calcit_version: String,
    procs_needs_sync: bool,
    refresh_mode: LockRefreshMode,
}

fn plan_upgrade_packages(
    deps: &PackageDeps,
    deps_file: &str,
    opts: &UpgradeCaps,
    calcit_version: &str,
) -> Result<UpgradePlan, String> {
    let mut outdated_packages = Vec::new();
    let mut children = vec![];

    let targets: Vec<(Arc<str>, Option<String>)> = if opts.all {
        deps.root_dependencies()?
            .keys()
            .cloned()
            .map(|pkg| (pkg, None))
            .collect()
    } else {
        let mut seen = BTreeSet::new();
        let mut parsed = Vec::with_capacity(opts.packages.len());
        for raw in &opts.packages {
            let (pkg, explicit_ref) = parse_upgrade_package_spec(raw)?;
            if !seen.insert(pkg.clone()) {
                return Err(format!(
                    "duplicate package '{pkg}' in upgrade arguments; specify each package at most once"
                ));
            }
            parsed.push((Arc::from(pkg), explicit_ref));
        }
        parsed
    };

    if targets.is_empty() && !opts.all {
        return Err("no packages to upgrade; pass package names, --all, or --lock".to_string());
    }

    for (org_and_folder, explicit_ref) in &targets {
        if let Some(version) = deps
            .dependencies
            .get(org_and_folder)
            .or_else(|| deps.dev_dependencies.get(org_and_folder))
        {
            if let Some(target_ref) = explicit_ref {
                if target_ref != version.as_ref() {
                    print_column(
                        org_and_folder.yellow(),
                        version.yellow(),
                        target_ref.yellow(),
                        "Target".yellow(),
                    );
                    outdated_packages.push((
                        org_and_folder.clone(),
                        version.clone(),
                        target_ref.clone(),
                    ));
                } else {
                    print_column(
                        org_and_folder.dimmed(),
                        version.dimmed(),
                        target_ref.dimmed(),
                        "√".dimmed(),
                    );
                }
            } else {
                let org_and_folder_clone = org_and_folder.clone();
                let version_clone = version.clone();
                let ret = thread::spawn(move || {
                    let ret = show_package_versions(org_and_folder_clone, version_clone);
                    if let Err(e) = ret {
                        err_println(format!("{e}\n"));
                        return None;
                    }
                    ret.ok()
                });
                children.push((org_and_folder.clone(), version.clone(), ret));
            }
        } else {
            return Err(format!(
                "package {org_and_folder} not found in {deps_file}; use `caps add` to add a new dependency"
            ));
        }
    }

    for (org_and_folder, version, child) in children {
        if let Ok(Some(Some(latest_tag))) = child.join()
            && latest_tag != *version
        {
            outdated_packages.push((org_and_folder.to_owned(), version.to_owned(), latest_tag));
        }
    }

    let calcit_version_needs_update = if opts.all {
        let old_calcit_version = deps.calcit_version.as_deref();
        match old_calcit_version {
            None => true,
            Some(version) => match (
                Version::parse(version).ok(),
                Version::parse(calcit_version).ok(),
            ) {
                (Some(expected), Some(current)) => expected < current,
                _ => false,
            },
        }
    } else {
        false
    };

    let project_root = project_root_from_input(deps_file)?;
    let effective_calcit_version = if calcit_version_needs_update {
        calcit_version.to_owned()
    } else {
        deps.calcit_version
            .as_deref()
            .filter(|version| Version::parse(version).is_ok())
            .unwrap_or(calcit_version)
            .to_owned()
    };
    let procs_needs_sync = if opts.all {
        let package_json = project_root.join("package.json");
        if package_json.exists() {
            read_procs_manifest_spec(&package_json)?
                .is_some_and(|spec| calcit_version_needs_update || spec != effective_calcit_version)
        } else {
            false
        }
    } else {
        false
    };

    let refresh_mode = if opts.all {
        LockRefreshMode::RefreshAll
    } else {
        LockRefreshMode::RefreshPackages(targets.iter().map(|(t, _)| t.to_string()).collect())
    };

    Ok(UpgradePlan {
        outdated_packages,
        calcit_version_needs_update,
        effective_calcit_version,
        procs_needs_sync,
        refresh_mode,
    })
}

fn sync_calcit_procs_package(project_root: &Path, calcit_version: &str) -> Result<(), String> {
    let package_json = project_root.join("package.json");
    if !package_json.exists() {
        println!(
            "skipping {} sync: no package.json found in {}",
            "@calcit/procs".yellow(),
            project_root.display()
        );
        return Ok(());
    }
    if read_procs_manifest_spec(&package_json)?.is_none() {
        println!(
            "skipping {} sync: {} does not declare @calcit/procs",
            "@calcit/procs".yellow(),
            package_json.display()
        );
        return Ok(());
    }

    if sync_yarnrc_preapproved_procs(project_root, calcit_version)? {
        println!(
            "updated .yarnrc.yml npmPreapprovedPackages for {}",
            format!("@calcit/procs@{calcit_version}").green()
        );
    }

    println!("syncing npm package {}...", "@calcit/procs".green());
    let package_spec = format!("@calcit/procs@{calcit_version}");
    let status = Command::new("yarn")
        .args(["up", &package_spec])
        .current_dir(project_root)
        .status()
        .map_err(|e| format!("failed to run `yarn up {package_spec}`: {e}"))?;

    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "`yarn up {package_spec}` exited with status {}",
            status
                .code()
                .map(|code| code.to_string())
                .unwrap_or_else(|| "signal".to_string())
        ))
    }
}

/// Keeps Yarn 4 `.yarnrc.yml` `npmPreapprovedPackages` aligned with the target `@calcit/procs`
/// version when `npmMinimalAgeGate` is configured, so fresh Calcit releases are not quarantined
/// during `caps upgrade --all`.
fn sync_yarnrc_preapproved_procs(
    project_root: &Path,
    calcit_version: &str,
) -> Result<bool, String> {
    let yarnrc_path = project_root.join(".yarnrc.yml");
    if !yarnrc_path.exists() {
        return Ok(false);
    }
    let content = fs::read_to_string(&yarnrc_path)
        .map_err(|e| format!("failed to read {}: {e}", yarnrc_path.display()))?;
    let Some(updated) = rewrite_yarnrc_preapproved_procs(&content, calcit_version) else {
        return Ok(false);
    };
    fs::write(&yarnrc_path, updated)
        .map_err(|e| format!("failed to write {}: {e}", yarnrc_path.display()))?;
    Ok(true)
}

fn rewrite_yarnrc_preapproved_procs(content: &str, calcit_version: &str) -> Option<String> {
    let target_spec = format!("@calcit/procs@{calcit_version}");
    let mut lines: Vec<String> = content.lines().map(ToOwned::to_owned).collect();
    let has_trailing_newline = content.ends_with('\n');

    let mut header_idx = None;
    let mut header_indent = 0usize;
    let mut has_age_gate = false;
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') || trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("npmMinimalAgeGate:") {
            has_age_gate = true;
        }
        if trimmed == "npmPreapprovedPackages:" || trimmed.starts_with("npmPreapprovedPackages: ") {
            header_idx = Some(idx);
            header_indent = line.len() - trimmed.len();
        }
    }

    let header_idx = header_idx?;
    // Only manage standard block YAML lists (e.g. `npmPreapprovedPackages:\n  - ...`).
    if lines[header_idx].trim() != "npmPreapprovedPackages:" {
        return None;
    }

    let mut block_end = header_idx + 1;
    let mut item_indent: Option<usize> = None;
    let mut found_unversioned_or_target = false;
    let mut replaced_pinned = false;

    while block_end < lines.len() {
        let line = &lines[block_end];
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            block_end += 1;
            continue;
        }
        let indent = line.len() - trimmed.len();
        if indent <= header_indent || !trimmed.starts_with("- ") {
            break;
        }
        item_indent.get_or_insert(indent);
        let raw_item = trimmed[2..].trim();
        let (quote, unquoted) = if raw_item.len() >= 2
            && ((raw_item.starts_with('"') && raw_item.ends_with('"'))
                || (raw_item.starts_with('\'') && raw_item.ends_with('\'')))
        {
            (
                Some(raw_item.as_bytes()[0] as char),
                &raw_item[1..raw_item.len() - 1],
            )
        } else {
            (None, raw_item)
        };

        if unquoted == "@calcit/procs" || unquoted == target_spec {
            found_unversioned_or_target = true;
        } else if unquoted.starts_with("@calcit/procs@") {
            let formatted = match quote {
                Some(q) => format!("{q}{target_spec}{q}"),
                None => target_spec.clone(),
            };
            lines[block_end] = format!("{}- {formatted}", " ".repeat(indent));
            replaced_pinned = true;
            found_unversioned_or_target = true;
        }
        block_end += 1;
    }

    if !replaced_pinned {
        if found_unversioned_or_target || !has_age_gate {
            return None;
        }
        let indent = item_indent.unwrap_or(header_indent + 2);
        lines.insert(
            header_idx + 1,
            format!("{}- \"{target_spec}\"", " ".repeat(indent)),
        );
    }

    let mut out = lines.join("\n");
    if has_trailing_newline {
        out.push('\n');
    }
    if out == content { None } else { Some(out) }
}

/// Builds the copyable command that initializes `:version` in `deps_file`.
///
/// The deps file is a top-level positional argument, so it must precede the
/// `version set` subcommand; placing it after `<version>` is rejected by the
/// parser. Paths that a POSIX shell would split or expand are single-quoted, and
/// relative paths starting with `-` get a `./` prefix so they are not parsed as
/// flags.
fn version_init_hint(deps_file: &str) -> String {
    format!("caps {} version set <version>", shell_quote_path(deps_file))
}

fn shell_quote_path(path: &str) -> String {
    let path = if path.starts_with('-') {
        format!("./{path}")
    } else {
        path.to_owned()
    };
    let is_plain = !path.is_empty()
        && path.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '/' | '.' | '_' | '-' | '+' | ',' | ':' | '@' | '%')
        });
    if is_plain {
        path
    } else {
        format!("'{}'", path.replace('\'', "'\\''"))
    }
}

fn handle_version_command(
    mut deps: PackageDeps,
    deps_file: &str,
    opts: &VersionCaps,
) -> Result<(), String> {
    match &opts.command {
        VersionSubcommand::Get(_) => {
            let version = deps.version.as_deref().ok_or_else(|| {
                format!(
                    "no :version declared in {deps_file}; initialize it with `{}`",
                    version_init_hint(deps_file)
                )
            })?;
            println!("{version}");
        }
        VersionSubcommand::Set(opts) => {
            Version::parse(&opts.version)
                .map_err(|e| format!("invalid SemVer version '{}': {e}", opts.version))?;
            deps.version = Some(opts.version.clone());
            write_package_version(deps_file, &opts.version)?;
            println!("updated {deps_file} to {}", opts.version);
        }
        VersionSubcommand::Bump(opts) => {
            let current = deps.version.as_deref().ok_or_else(|| {
                format!(
                    "no :version declared in {deps_file}; initialize it with `{}`",
                    version_init_hint(deps_file)
                )
            })?;
            let mut version = Version::parse(current)
                .map_err(|e| format!("invalid existing SemVer version '{current}': {e}"))?;
            match opts.level.as_str() {
                "major" => {
                    version.major += 1;
                    version.minor = 0;
                    version.patch = 0;
                }
                "minor" => {
                    version.minor += 1;
                    version.patch = 0;
                }
                "patch" => version.patch += 1,
                other => {
                    return Err(format!(
                        "invalid bump level '{other}', expected major, minor, or patch"
                    ));
                }
            }
            version.pre = semver::Prerelease::EMPTY;
            version.build = semver::BuildMetadata::EMPTY;
            deps.version = Some(version.to_string());
            write_package_version(deps_file, &version.to_string())?;
            println!("updated {deps_file} to {version}");
        }
    }
    Ok(())
}

fn write_package_version(deps_file: &str, version: &str) -> Result<(), String> {
    let content = fs::read_to_string(deps_file).map_err(|e| e.to_string())?;
    let mut parsed =
        cirru_edn::parse(&content).map_err(|e| format!("failed to parse {deps_file}: {e}"))?;
    let Edn::Map(ref mut map) = parsed else {
        return Err(format!("expected map in {deps_file}"));
    };
    map.insert(Edn::tag("version"), Edn::str(version));
    fs::write(deps_file, cirru_edn::format(&parsed, false)?).map_err(|e| e.to_string())
}

fn print_column(
    pkg: ColoredString,
    expected: ColoredString,
    latest: ColoredString,
    hint: ColoredString,
) {
    println!("{pkg:<32} {expected:<12} {latest:<12} {hint:<12}");
}

#[cfg(test)]
mod tests {
    use super::{
        PackageDeps, SubCommand, TopLevelCaps, VersionBumpCaps, VersionCaps, VersionGetCaps,
        VersionSetCaps, VersionSubcommand, handle_version_command, install_graph_options,
        module_folder, normalize_package_name, parse_calcit_version_output,
        project_root_from_input, verify_installed_procs_version, verify_procs_manifest_spec,
        version_init_hint,
    };
    use argh::FromArgs;
    use cirru_edn::Edn;
    use std::collections::HashMap;
    use std::sync::Arc;

    #[test]
    fn module_names_are_canonical_before_path_use() {
        assert_eq!(
            module_folder("calcit-lang/respo.calcit"),
            Ok("respo.calcit")
        );
        for invalid in [
            "../outside",
            "org/../outside",
            "org//repo",
            "org/repo/extra",
            "/tmp/repo",
        ] {
            assert!(
                module_folder(invalid).is_err(),
                "{invalid} should be rejected"
            );
        }
    }

    #[test]
    fn normalized_package_names_reject_extra_path_segments() {
        assert_eq!(
            normalize_package_name("https://github.com/calcit-lang/respo.calcit.git"),
            Ok("calcit-lang/respo.calcit".to_owned())
        );
        assert!(normalize_package_name("calcit-lang/respo.calcit/extra").is_err());
    }

    #[test]
    fn parses_plain_and_labelled_calcit_versions() {
        assert_eq!(
            parse_calcit_version_output("0.13.70\n"),
            Some("0.13.70".to_string())
        );
        assert_eq!(
            parse_calcit_version_output("calcit version: 0.13.70\n"),
            Some("0.13.70".to_string())
        );
        assert_eq!(
            parse_calcit_version_output("calcit development build"),
            None
        );
    }

    #[test]
    fn ci_transport_keeps_native_realization_enabled() {
        let options = TopLevelCaps {
            verbose: false,
            version: false,
            calcit_version: Some("0.13.72".to_owned()),
            subcommand: None,
            pull_branch: false,
            ci: true,
            no_build: false,
            local_debug: false,
            strict: false,
            strict_exact: false,
            locked: false,
            overrides: vec![],
            input: "deps.cirru".to_owned(),
        };
        let deps = PackageDeps {
            version: None,
            calcit_version: Some("0.13.72".to_owned()),
            dependencies: HashMap::new(),
            dev_dependencies: HashMap::new(),
            npm_dependencies: Default::default(),
            wasi_components: Default::default(),
        };

        let graph = install_graph_options(&deps, &options).unwrap();
        assert!(graph.ci, "CI transport should stay enabled");
        assert!(
            graph.build_native,
            "CI installs must realize native modules"
        );
        assert!(!graph.no_build);
    }

    #[test]
    fn no_build_flag_disables_native_realization_while_preserving_ci_transport() {
        let options = TopLevelCaps {
            verbose: false,
            version: false,
            calcit_version: Some("0.79.0".to_owned()),
            subcommand: None,
            pull_branch: false,
            ci: true,
            no_build: true,
            local_debug: false,
            strict: false,
            strict_exact: false,
            locked: false,
            overrides: vec![],
            input: "deps.cirru".to_owned(),
        };
        let deps = PackageDeps {
            version: None,
            calcit_version: Some("0.79.0".to_owned()),
            dependencies: HashMap::new(),
            dev_dependencies: HashMap::new(),
            npm_dependencies: Default::default(),
            wasi_components: Default::default(),
        };

        let graph = install_graph_options(&deps, &options).unwrap();
        assert!(graph.ci, "CI transport should stay enabled");
        assert!(
            !graph.build_native,
            "--no-build must skip native realization"
        );
        assert!(graph.no_build);
    }

    #[test]
    fn missing_dependencies_field_is_an_empty_graph() {
        let deps: PackageDeps = Edn::Map(cirru_edn::EdnMapView::default())
            .try_into()
            .unwrap();
        assert!(deps.version.is_none());
        assert!(deps.dependencies.is_empty());
        assert!(deps.dev_dependencies.is_empty());
    }

    #[test]
    fn empty_package_version_is_treated_as_missing() {
        let parsed = cirru_edn::parse("{} (:version ||)").unwrap();
        let deps: PackageDeps = parsed.try_into().unwrap();
        assert!(deps.version.is_none());
    }

    #[test]
    fn reads_procs_spec_from_runtime_or_development_dependencies() {
        let root =
            std::env::temp_dir().join(format!("calcit-caps-toolchain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let package_json = root.join("package.json");

        std::fs::write(
            &package_json,
            r#"{"dependencies":{"@calcit/procs":"^0.13.38"}}"#,
        )
        .unwrap();
        assert_eq!(
            super::read_procs_manifest_spec(&package_json),
            Ok(Some("^0.13.38".to_owned()))
        );

        std::fs::write(
            &package_json,
            r#"{"devDependencies":{"@calcit/procs":"0.13.38"}}"#,
        )
        .unwrap();
        assert_eq!(
            super::read_procs_manifest_spec(&package_json),
            Ok(Some("0.13.38".to_owned()))
        );

        std::fs::write(
      &package_json,
      r#"{"dependencies":{"@calcit/procs":"^0.13.37"},"devDependencies":{"@calcit/procs":"^0.13.38"}}"#,
    )
    .unwrap();
        assert!(
            super::read_procs_manifest_spec(&package_json)
                .unwrap_err()
                .contains("conflicting")
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn toolchain_manifest_and_installed_versions_require_exact_matches() {
        let root = std::env::temp_dir().join(format!(
            "calcit-caps-toolchain-enforcement-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("nested")).unwrap();
        let package_json = root.join("package.json");

        std::fs::write(&package_json, "{}").unwrap();
        assert_eq!(
            verify_procs_manifest_spec(&package_json, "0.13.38"),
            Ok(false)
        );

        std::fs::write(&package_json, r#"{"dependencies":{"marked":"^15.0.0"}}"#).unwrap();
        assert_eq!(
            verify_procs_manifest_spec(&package_json, "0.13.38"),
            Ok(false)
        );

        std::fs::write(
            &package_json,
            r#"{"dependencies":{"@calcit/procs":"0.13.38"}}"#,
        )
        .unwrap();
        assert_eq!(
            verify_procs_manifest_spec(&package_json, "0.13.38"),
            Ok(true)
        );
        assert!(verify_installed_procs_version("0.13.38", "0.13.38").is_ok());

        std::fs::write(
            &package_json,
            r#"{"peerDependencies":{"@calcit/procs":"0.13.38"}}"#,
        )
        .unwrap();
        assert_eq!(
            verify_procs_manifest_spec(&package_json, "0.13.38"),
            Ok(true)
        );

        std::fs::write(
            &package_json,
            r#"{"optionalDependencies":{"@calcit/procs":"0.13.37"}}"#,
        )
        .unwrap();
        assert!(
            verify_procs_manifest_spec(&package_json, "0.13.38")
                .unwrap_err()
                .contains("expected 0.13.38")
        );

        std::fs::write(
            &package_json,
            r#"{"dependencies":{"@calcit/procs":"^0.13.38"}}"#,
        )
        .unwrap();
        assert!(
            verify_procs_manifest_spec(&package_json, "0.13.38")
                .unwrap_err()
                .contains("expected 0.13.38")
        );
        assert!(
            verify_installed_procs_version("0.13.39", "0.13.38")
                .unwrap_err()
                .contains("installed @calcit/procs is 0.13.39")
        );

        assert_eq!(
            project_root_from_input(root.join("nested/deps.cirru").to_str().unwrap()),
            Ok(root.join("nested"))
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn calcit_version_matching_supports_exact_and_semver_requirements() {
        assert_eq!(super::calcit_version_matches("0.79.0", "0.79.0"), Ok(true));
        assert_eq!(super::calcit_version_matches("0.79.0", "0.79.1"), Ok(false));
        assert_eq!(
            super::calcit_version_matches(">=0.79.0", "0.79.0"),
            Ok(true)
        );
        assert_eq!(
            super::calcit_version_matches(">=0.79.0", "0.80.1"),
            Ok(true)
        );
        assert_eq!(
            super::calcit_version_matches(">=0.79.0", "0.78.9"),
            Ok(false)
        );
        assert_eq!(super::calcit_version_matches("^0.79.0", "0.79.3"), Ok(true));
        assert_eq!(
            super::calcit_version_matches("^0.79.0", "0.80.0"),
            Ok(false)
        );
        assert_eq!(super::calcit_version_matches("~0.79.0", "0.79.5"), Ok(true));
        assert_eq!(
            super::calcit_version_matches("~0.79.0", "0.80.0"),
            Ok(false)
        );
        assert_eq!(
            super::calcit_version_matches(">=0.78.0, <0.81.0", "0.80.0"),
            Ok(true)
        );
        assert_eq!(
            super::calcit_version_matches(">=0.78.0, <0.81.0", "0.81.0"),
            Ok(false)
        );
        assert_eq!(super::calcit_version_matches("=0.79.0", "0.79.0"), Ok(true));
        assert_eq!(
            super::calcit_version_matches("=0.79.0", "0.79.1"),
            Ok(false)
        );
        assert!(super::calcit_version_matches("not-a-version", "0.79.0").is_err());
        assert!(super::calcit_version_matches("0.79", "0.79.0").is_err());
    }

    #[test]
    fn parses_optional_npm_dependencies_and_rejects_invalid_entries() {
        let legacy = cirru_edn::parse("{} (:calcit-version |0.79.0) (:dependencies $ {})").unwrap();
        let legacy_deps: PackageDeps = legacy.try_into().unwrap();
        assert!(legacy_deps.npm_dependencies.is_empty());

        let with_npm = cirru_edn::parse(
            "{} (:calcit-version |>=0.79.0) (:dependencies $ {}) (:npm-dependencies $ {} (|marked |^15.0.0) (|@scope/pkg \"|>=1.2.0, <2.0.0\"))",
        )
        .unwrap();
        let deps: PackageDeps = with_npm.try_into().unwrap();
        assert_eq!(
            deps.npm_dependencies.get("marked").map(String::as_str),
            Some("^15.0.0")
        );
        assert_eq!(
            deps.npm_dependencies.get("@scope/pkg").map(String::as_str),
            Some(">=1.2.0, <2.0.0")
        );

        let bad_req = cirru_edn::parse(
            "{} (:dependencies $ {}) (:npm-dependencies $ {} (|marked |not-semver))",
        )
        .unwrap();
        assert!(PackageDeps::try_from(bad_req).is_err());

        let bad_name = cirru_edn::parse(
            "{} (:dependencies $ {}) (:npm-dependencies $ {} (|../escape |^1.0.0))",
        )
        .unwrap();
        assert!(PackageDeps::try_from(bad_name).is_err());
    }

    #[test]
    fn parses_optional_wasi_components_and_rejects_invalid_entries() {
        use std::collections::BTreeSet;
        let legacy = cirru_edn::parse("{} (:calcit-version |0.79.0) (:dependencies $ {})").unwrap();
        let legacy_deps: PackageDeps = legacy.try_into().unwrap();
        assert!(legacy_deps.wasi_components.is_empty());

        let valid_full = cirru_edn::parse(
            r#"{} (:calcit-version |>=0.79.0)
  :version |0.1.0
  :dependencies $ {}
  :wasi-components $ {}
    |calcit:markdown/render@0.1.0 $ {}
      :wit |wit/
      :component |components/calcit-markdown.wasm
      :sha256 |E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855
      :capabilities $ #{} :pure
    |calcit:text/format $ {}
      :component |components/format.wasm
"#,
        )
        .unwrap();
        let deps: PackageDeps = valid_full.try_into().unwrap();
        assert_eq!(deps.wasi_components.len(), 2);
        let md = deps
            .wasi_components
            .get("calcit:markdown/render@0.1.0")
            .unwrap();
        assert_eq!(md.wit.as_deref(), Some("wit/"));
        assert_eq!(md.component, "components/calcit-markdown.wasm");
        assert_eq!(
            md.sha256.as_deref(),
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        );
        assert_eq!(md.capabilities, BTreeSet::from(["pure".to_string()]));

        let fmt_spec = deps.wasi_components.get("calcit:text/format").unwrap();
        assert_eq!(fmt_spec.wit, None);
        assert_eq!(fmt_spec.sha256, None);
        assert!(fmt_spec.capabilities.is_empty());

        for invalid_case in [
            // Missing required :component
            "{} (:dependencies $ {}) (:wasi-components $ {} (|calcit:markdown/render@0.1.0 $ {} (:wit |wit/)))",
            // Invalid WIT interface IDs
            "{} (:dependencies $ {}) (:wasi-components $ {} (|invalid-id $ {} (:component |a.wasm)))",
            "{} (:dependencies $ {}) (:wasi-components $ {} (|calcit:markdown/render@not-semver $ {} (:component |a.wasm)))",
            // Path traversal and absolute paths in :component
            "{} (:dependencies $ {}) (:wasi-components $ {} (|calcit:markdown/render@0.1.0 $ {} (:component |../escape.wasm)))",
            "{} (:dependencies $ {}) (:wasi-components $ {} (|calcit:markdown/render@0.1.0 $ {} (:component |components/../escape.wasm)))",
            "{} (:dependencies $ {}) (:wasi-components $ {} (|calcit:markdown/render@0.1.0 $ {} (:component |/abs/path.wasm)))",
            // Path traversal and absolute paths in :wit
            "{} (:dependencies $ {}) (:wasi-components $ {} (|calcit:markdown/render@0.1.0 $ {} (:component |a.wasm) (:wit |../wit)))",
            "{} (:dependencies $ {}) (:wasi-components $ {} (|calcit:markdown/render@0.1.0 $ {} (:component |a.wasm) (:wit |/etc/wit)))",
            // Invalid :sha256
            "{} (:dependencies $ {}) (:wasi-components $ {} (|calcit:markdown/render@0.1.0 $ {} (:component |a.wasm) (:sha256 |abcd)))",
            "{} (:dependencies $ {}) (:wasi-components $ {} (|calcit:markdown/render@0.1.0 $ {} (:component |a.wasm) (:sha256 |zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz)))",
            // Invalid :capabilities
            "{} (:dependencies $ {}) (:wasi-components $ {} (|calcit:markdown/render@0.1.0 $ {} (:component |a.wasm) (:capabilities $ [] :pure)))",
            "{} (:dependencies $ {}) (:wasi-components $ {} (|calcit:markdown/render@0.1.0 $ {} (:component |a.wasm) (:capabilities $ #{} |pure)))",
        ] {
            let parsed = cirru_edn::parse(invalid_case).unwrap();
            assert!(
                PackageDeps::try_from(parsed).is_err(),
                "expected invalid :wasi-components to fail: {invalid_case}"
            );
        }
    }

    #[test]
    fn sync_calcit_procs_skips_when_package_json_omits_procs() {
        let root = std::env::temp_dir().join(format!(
            "calcit-caps-skip-procs-sync-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"dependencies":{"marked":"^15.0.0"}}"#,
        )
        .unwrap();
        let original_yarnrc =
            "npmMinimalAgeGate: 60\nnpmPreapprovedPackages:\n  - \"other-pkg@1.0.0\"\n";
        std::fs::write(root.join(".yarnrc.yml"), original_yarnrc).unwrap();

        super::sync_calcit_procs_package(&root, "0.79.0").unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join(".yarnrc.yml")).unwrap(),
            original_yarnrc,
            ".yarnrc.yml must not be modified when @calcit/procs is absent"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Splits a POSIX shell word list that only uses plain words, single quotes and
    /// backslash escapes outside quotes,
    /// which is everything `shell_quote_path` produces.
    fn split_shell_words(command: &str) -> Vec<String> {
        let mut words = Vec::new();
        let mut current = String::new();
        let mut in_word = false;
        let mut in_quote = false;
        let mut chars = command.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' if !in_quote => {
                    current.push(chars.next().expect("dangling escape"));
                    in_word = true;
                }
                '\'' => {
                    in_quote = !in_quote;
                    in_word = true;
                }
                ' ' if !in_quote => {
                    if in_word {
                        words.push(std::mem::take(&mut current));
                        in_word = false;
                    }
                }
                _ => {
                    current.push(c);
                    in_word = true;
                }
            }
        }
        assert!(!in_quote, "unterminated quote in {command}");
        if in_word {
            words.push(current);
        }
        words
    }

    fn parse_version_init_hint(deps_file: &str) -> TopLevelCaps {
        let command = version_init_hint(deps_file).replace("<version>", "1.2.3");
        let words = split_shell_words(&command);
        assert_eq!(words.first().map(String::as_str), Some("caps"));
        let args: Vec<&str> = words[1..].iter().map(String::as_str).collect();
        TopLevelCaps::from_args(&["caps"], &args)
            .unwrap_or_else(|exit| panic!("hint `{command}` is not parseable: {}", exit.output))
    }

    #[test]
    fn version_init_hint_parses_with_the_real_cli_grammar() {
        for deps_file in [
            "deps.cirru",
            "sub/my-deps.cirru",
            "/abs/path/deps.cirru",
            "dir with space/deps.cirru",
            "it's/deps.cirru",
            "-dash.cirru",
        ] {
            let parsed = parse_version_init_hint(deps_file);
            let expected_input = if deps_file.starts_with('-') {
                format!("./{deps_file}")
            } else {
                deps_file.to_owned()
            };
            assert_eq!(parsed.input, expected_input, "hint for {deps_file}");
            assert_eq!(
                parsed.subcommand,
                Some(SubCommand::Version(VersionCaps {
                    command: VersionSubcommand::Set(VersionSetCaps {
                        version: "1.2.3".to_owned(),
                    }),
                })),
                "hint for {deps_file}"
            );
        }
        assert_eq!(
            version_init_hint("deps.cirru"),
            "caps deps.cirru version set <version>"
        );
    }

    #[test]
    fn old_version_init_hint_order_is_rejected_by_the_cli_grammar() {
        // Regression guard for calcit-lang/caps#12: the 0.1.1 hint placed the deps
        // file after `version set <version>`, which the parser rejects.
        let exit = TopLevelCaps::from_args(&["caps"], &["version", "set", "1.2.3", "deps.cirru"])
            .expect_err("old hint order must not parse");
        assert!(
            exit.output.contains("Unrecognized argument"),
            "unexpected parser output: {}",
            exit.output
        );
    }

    #[test]
    fn version_commands_do_not_read_snapshot_version() {
        let root = std::env::temp_dir().join(format!(
            "calcit-caps-version-migration-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let deps_path = root.join("deps.cirru");
        std::fs::write(&deps_path, "{} (:dependencies $ {})").unwrap();
        // A legacy snapshot version must not be used as a fallback anymore.
        std::fs::write(root.join("calcit.cirru"), "{} (:version |1.2.3)").unwrap();

        let deps: PackageDeps = cirru_edn::parse("{} (:dependencies $ {})")
            .unwrap()
            .try_into()
            .unwrap();
        let deps_file = deps_path.to_str().unwrap();
        let get_error = handle_version_command(
            deps.clone(),
            deps_file,
            &VersionCaps {
                command: VersionSubcommand::Get(VersionGetCaps {}),
            },
        )
        .expect_err("missing deps.cirru version should reject version get");
        assert!(
            get_error.contains("no :version declared in"),
            "unexpected error: {get_error}"
        );
        assert!(
            get_error.contains("deps.cirru"),
            "unexpected error: {get_error}"
        );
        assert!(
            get_error.contains(&version_init_hint(deps_file)),
            "unexpected migration hint: {get_error}"
        );

        let bump_error = handle_version_command(
            deps,
            deps_file,
            &VersionCaps {
                command: VersionSubcommand::Bump(VersionBumpCaps {
                    level: "patch".to_owned(),
                }),
            },
        )
        .expect_err("missing deps.cirru version should reject version bump");
        assert!(
            bump_error.contains("no :version declared in"),
            "unexpected error: {bump_error}"
        );
        assert!(
            bump_error.contains("deps.cirru"),
            "unexpected error: {bump_error}"
        );
        assert!(
            bump_error.contains(&version_init_hint(deps_file)),
            "unexpected migration hint: {bump_error}"
        );

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn parses_development_dependencies_separately() {
        let parsed = cirru_edn::parse("{} (:dependencies $ {} (|org/runtime |1.0.0)) (:dev-dependencies $ {} (|org/test |main))").unwrap();
        let deps: PackageDeps = parsed.try_into().unwrap();
        assert_eq!(
            deps.dependencies.get("org/runtime").map(AsRef::as_ref),
            Some("1.0.0")
        );
        assert_eq!(
            deps.dev_dependencies.get("org/test").map(AsRef::as_ref),
            Some("main")
        );
    }

    #[test]
    fn write_deps_preserves_package_version() {
        let path =
            std::env::temp_dir().join(format!("calcit-caps-version-{}.cirru", std::process::id()));
        let deps = PackageDeps {
            version: Some("1.2.3".to_string()),
            calcit_version: Some("0.13.12".to_string()),
            dependencies: Default::default(),
            dev_dependencies: HashMap::from([(Arc::from("calcit-lang/test"), Arc::from("main"))]),
            npm_dependencies: Default::default(),
            wasi_components: Default::default(),
        };
        super::write_deps_file(path.to_str().unwrap(), &deps).unwrap();
        let parsed = cirru_edn::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let restored: PackageDeps = parsed.try_into().unwrap();
        assert_eq!(restored.version.as_deref(), Some("1.2.3"));
        assert_eq!(
            restored
                .dev_dependencies
                .get("calcit-lang/test")
                .map(AsRef::as_ref),
            Some("main")
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn update_deps_preserves_package_and_extra_top_level_fields() {
        let path = std::env::temp_dir().join(format!(
            "calcit-caps-preserve-metadata-{}.cirru",
            std::process::id()
        ));
        std::fs::write(
            &path,
            "{} (:package |reel) (:version |0.6.10) (:calcit-version |0.13.75) (:targets $ [] :browser :node)\n  :dependencies $ {} (|Respo/respo-ui.calcit |0.7.13)\n    |Respo/respo.calcit |0.16.89\n",
        )
        .unwrap();

        let outdated = vec![(
            Arc::from("Respo/respo.calcit"),
            Arc::from("0.16.89"),
            "0.16.90".to_string(),
        )];
        super::update_deps_file(&outdated, true, path.to_str().unwrap(), "0.14.0").unwrap();

        let parsed = cirru_edn::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let map = parsed.view_map().unwrap();
        assert_eq!(map.get_or_nil("package"), cirru_edn::Edn::str("reel"));
        assert_eq!(map.get_or_nil("version"), cirru_edn::Edn::str("0.6.10"));
        assert_eq!(
            map.get_or_nil("calcit-version"),
            cirru_edn::Edn::str("0.14.0")
        );
        assert_eq!(
            map.get_or_nil("targets"),
            cirru_edn::Edn::from(vec![
                cirru_edn::Edn::tag("browser"),
                cirru_edn::Edn::tag("node"),
            ])
        );
        let restored: PackageDeps = parsed.try_into().unwrap();
        assert_eq!(
            restored
                .dependencies
                .get("Respo/respo.calcit")
                .map(AsRef::as_ref),
            Some("0.16.90")
        );
        assert_eq!(
            restored
                .dependencies
                .get("Respo/respo-ui.calcit")
                .map(AsRef::as_ref),
            Some("0.7.13")
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn write_deps_removes_empty_dev_dependencies_and_rejects_malformed_existing_file() {
        let path = std::env::temp_dir().join(format!(
            "calcit-caps-dev-and-malformed-{}.cirru",
            std::process::id()
        ));
        std::fs::write(
            &path,
            "{} (:package |reel) (:version |1.0.0) (:dependencies $ {}) (:dev-dependencies $ {} (|org/dev |0.1.0))\n",
        )
        .unwrap();

        let deps = PackageDeps {
            version: Some("1.0.0".to_string()),
            calcit_version: None,
            dependencies: Default::default(),
            dev_dependencies: Default::default(),
            npm_dependencies: Default::default(),
            wasi_components: Default::default(),
        };
        super::write_deps_file(path.to_str().unwrap(), &deps).unwrap();

        let parsed = cirru_edn::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let map = parsed.view_map().unwrap();
        assert_eq!(map.get_or_nil("package"), cirru_edn::Edn::str("reel"));
        assert_eq!(map.get_or_nil("dev-dependencies"), cirru_edn::Edn::Nil);

        let malformed = "[] |not-a-map\n";
        std::fs::write(&path, malformed).unwrap();
        let err = super::write_deps_file(path.to_str().unwrap(), &deps).unwrap_err();
        assert!(err.contains("expected map"), "unexpected error: {err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), malformed);

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn parse_local_overrides_validates_syntax_paths_duplicates_and_store_boundary() {
        let root = std::env::temp_dir().join(format!(
            "calcit-caps-parse-overrides-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let modules_dir = root.join("modules");
        let cache_dir = root.join("module-caches/git/org/demo/abc/source");
        let candidate_dir = root.join("candidate");
        let regular_file = root.join("not-a-dir.txt");
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::create_dir_all(&candidate_dir).unwrap();
        std::fs::write(&regular_file, "hello").unwrap();

        let parsed = super::parse_local_overrides(
            &[format!(
                "https://github.com/Respo/respo-ui.calcit.git={}",
                candidate_dir.display()
            )],
            &modules_dir,
        )
        .unwrap();
        assert_eq!(
            parsed.get("Respo/respo-ui.calcit"),
            Some(&std::fs::canonicalize(&candidate_dir).unwrap())
        );

        assert!(
            super::parse_local_overrides(&["missing-equals".to_owned()], &modules_dir)
                .unwrap_err()
                .contains("expected <owner/repo>=<local-path>")
        );
        assert!(
            super::parse_local_overrides(&["=some/path".to_owned()], &modules_dir)
                .unwrap_err()
                .contains("expected <owner/repo>=<local-path>")
        );
        assert!(
            super::parse_local_overrides(
                &[format!("org/demo={}", root.join("missing").display())],
                &modules_dir
            )
            .unwrap_err()
            .contains("cannot be resolved")
        );
        assert!(
            super::parse_local_overrides(
                &[format!("org/demo={}", regular_file.display())],
                &modules_dir
            )
            .unwrap_err()
            .contains("is not a directory")
        );
        assert!(
            super::parse_local_overrides(
                &[format!("org/demo={}", cache_dir.display())],
                &modules_dir
            )
            .unwrap_err()
            .contains("immutable module cache")
        );
        assert!(
            super::parse_local_overrides(
                &[
                    format!("org/demo={}", candidate_dir.display()),
                    format!(
                        "https://github.com/org/demo.git={}",
                        candidate_dir.display()
                    ),
                ],
                &modules_dir
            )
            .unwrap_err()
            .contains("duplicate --override")
        );

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn override_command_scope_allows_view_commands_and_rejects_mutating_commands() {
        for args in [
            vec!["--override", "org/demo=/tmp"],
            vec!["--override", "org/demo=/tmp", "tree"],
            vec!["--override", "org/demo=/tmp", "why", "org/demo"],
            vec!["--override", "org/demo=/tmp", "status"],
            vec!["--override", "org/demo=/tmp", "verify"],
            vec!["--override", "org/demo=/tmp", "reset"],
        ] {
            let parsed = TopLevelCaps::from_args(&["caps"], &args).unwrap();
            assert!(
                super::validate_override_command_scope(&parsed).is_ok(),
                "expected {args:?} to be allowed"
            );
        }
        for args in [
            vec!["--override", "org/demo=/tmp", "add", "org/demo"],
            vec!["--override", "org/demo=/tmp", "remove", "org/demo"],
            vec!["--override", "org/demo=/tmp", "outdated"],
            vec!["--override", "org/demo=/tmp", "upgrade", "--all"],
            vec!["--override", "org/demo=/tmp", "version", "get"],
            vec!["--override", "org/demo=/tmp", "download", "org/demo@main"],
            vec!["--override", "org/demo=/tmp", "clean"],
        ] {
            let parsed = TopLevelCaps::from_args(&["caps"], &args).unwrap();
            assert!(
                super::validate_override_command_scope(&parsed).is_err(),
                "expected {args:?} to be rejected"
            );
        }
    }

    #[test]
    fn locked_command_scope_allows_read_and_install_and_rejects_mutating_or_override() {
        for args in [
            vec!["--locked"],
            vec!["--locked", "--strict"],
            vec!["--locked", "--strict-exact"],
            vec!["--locked", "tree"],
            vec!["--locked", "why", "org/demo"],
            vec!["--locked", "status"],
            vec!["--locked", "verify"],
            vec!["--locked", "reset"],
        ] {
            let parsed = TopLevelCaps::from_args(&["caps"], &args).unwrap();
            assert!(
                super::validate_locked_command_scope(&parsed).is_ok(),
                "expected {args:?} to be allowed"
            );
        }
        for args in [
            vec!["--locked", "--override", "org/demo=/tmp"],
            vec!["--locked", "add", "org/demo"],
            vec!["--locked", "remove", "org/demo"],
            vec!["--locked", "outdated"],
            vec!["--locked", "upgrade", "--all"],
            vec!["--locked", "upgrade", "--lock"],
            vec!["--locked", "version", "get"],
            vec!["--locked", "download", "org/demo@main"],
            vec!["--locked", "clean"],
        ] {
            let parsed = TopLevelCaps::from_args(&["caps"], &args).unwrap();
            assert!(
                super::validate_locked_command_scope(&parsed).is_err(),
                "expected {args:?} to be rejected"
            );
        }
    }

    #[test]
    fn rewrite_yarnrc_preapproved_procs_updates_pinned_versions_and_preserves_quotes() {
        let double_quoted =
            "npmMinimalAgeGate: 60\nnpmPreapprovedPackages:\n  - \"@calcit/procs@0.75.0\"\n";
        assert_eq!(
            super::rewrite_yarnrc_preapproved_procs(double_quoted, "0.76.0").as_deref(),
            Some("npmMinimalAgeGate: 60\nnpmPreapprovedPackages:\n  - \"@calcit/procs@0.76.0\"\n")
        );

        let single_quoted =
            "npmMinimalAgeGate: 60\nnpmPreapprovedPackages:\n  - '@calcit/procs@0.75.0'\n";
        assert_eq!(
            super::rewrite_yarnrc_preapproved_procs(single_quoted, "0.76.0").as_deref(),
            Some("npmMinimalAgeGate: 60\nnpmPreapprovedPackages:\n  - '@calcit/procs@0.76.0'\n")
        );

        let unquoted = "npmPreapprovedPackages:\n  - @calcit/procs@0.75.0\n";
        assert_eq!(
            super::rewrite_yarnrc_preapproved_procs(unquoted, "0.76.0").as_deref(),
            Some("npmPreapprovedPackages:\n  - @calcit/procs@0.76.0\n")
        );
    }

    #[test]
    fn rewrite_yarnrc_preapproved_procs_handles_unversioned_insertion_and_noop() {
        // Package-level preapproval or already-matching version is left untouched.
        let unversioned = "npmMinimalAgeGate: 60\nnpmPreapprovedPackages:\n  - \"@calcit/procs\"\n";
        assert_eq!(
            super::rewrite_yarnrc_preapproved_procs(unversioned, "0.76.0"),
            None
        );

        let already_current =
            "npmMinimalAgeGate: 60\nnpmPreapprovedPackages:\n  - \"@calcit/procs@0.76.0\"\n";
        assert_eq!(
            super::rewrite_yarnrc_preapproved_procs(already_current, "0.76.0"),
            None
        );

        // Inserts when npmMinimalAgeGate and npmPreapprovedPackages exist without @calcit/procs.
        let missing_procs =
            "npmMinimalAgeGate: 60\nnpmPreapprovedPackages:\n  - \"other-pkg@1.0.0\"\n";
        assert_eq!(
            super::rewrite_yarnrc_preapproved_procs(missing_procs, "0.76.0").as_deref(),
            Some(
                "npmMinimalAgeGate: 60\nnpmPreapprovedPackages:\n  - \"@calcit/procs@0.76.0\"\n  - \"other-pkg@1.0.0\"\n"
            )
        );

        // Does not insert when npmMinimalAgeGate is absent and no pinned @calcit/procs exists.
        let no_age_gate = "npmPreapprovedPackages:\n  - \"other-pkg@1.0.0\"\n";
        assert_eq!(
            super::rewrite_yarnrc_preapproved_procs(no_age_gate, "0.76.0"),
            None
        );
    }

    #[test]
    fn parse_upgrade_package_spec_handles_explicit_refs_urls_and_errors() {
        assert_eq!(
            super::parse_upgrade_package_spec("calcit-lang/calcit.web@0.5.2").unwrap(),
            (
                "calcit-lang/calcit.web".to_string(),
                Some("0.5.2".to_string())
            )
        );
        assert_eq!(
            super::parse_upgrade_package_spec("calcit-lang/calcit.web").unwrap(),
            ("calcit-lang/calcit.web".to_string(), None)
        );
        assert_eq!(
            super::parse_upgrade_package_spec("calcit-lang/calcit.web@feature/new-api").unwrap(),
            (
                "calcit-lang/calcit.web".to_string(),
                Some("feature/new-api".to_string())
            )
        );
        assert_eq!(
            super::parse_upgrade_package_spec(
                "https://github.com/calcit-lang/calcit.web.git@0.5.2"
            )
            .unwrap(),
            (
                "calcit-lang/calcit.web".to_string(),
                Some("0.5.2".to_string())
            )
        );
        assert_eq!(
            super::parse_upgrade_package_spec("git@github.com:calcit-lang/calcit.web.git").unwrap(),
            ("calcit-lang/calcit.web".to_string(), None)
        );
        assert_eq!(
            super::parse_upgrade_package_spec("git@github.com:calcit-lang/calcit.web.git@0.5.2")
                .unwrap(),
            (
                "calcit-lang/calcit.web".to_string(),
                Some("0.5.2".to_string())
            )
        );

        assert!(
            super::parse_upgrade_package_spec("calcit-lang/calcit.web@")
                .unwrap_err()
                .contains("missing version/ref")
        );
        assert!(
            super::parse_upgrade_package_spec("calcit-lang/calcit.web@0.5.2 extra")
                .unwrap_err()
                .contains("whitespace")
        );
    }

    #[test]
    fn upgrade_subcommand_parses_explicit_ref_and_dry_run_flag() {
        let parsed = TopLevelCaps::from_args(
            &["caps"],
            &["upgrade", "--dry-run", "calcit-lang/calcit.web@0.5.2"],
        )
        .unwrap();
        assert_eq!(
            parsed.subcommand,
            Some(SubCommand::Upgrade(super::UpgradeCaps {
                packages: vec!["calcit-lang/calcit.web@0.5.2".to_string()],
                all: false,
                lock: false,
                dry_run: true,
            }))
        );
    }

    #[test]
    fn outdated_toolchain_flags_parse() {
        let parsed = TopLevelCaps::from_args(
            &["caps"],
            &["outdated", "--toolchain", "--pre", "--format", "edn"],
        )
        .unwrap();
        assert_eq!(
            parsed.subcommand,
            Some(SubCommand::Outdated(super::OutdatedCaps {
                yes: false,
                toolchain: true,
                pre: true,
                format: Some("edn".to_string()),
            }))
        );
    }

    #[test]
    fn latest_semver_tag_filters_prereleases_by_default() {
        let ls_remote = "\
1111111111111111111111111111111111111111\trefs/tags/0.80.7\n\
2222222222222222222222222222222222222222\trefs/tags/0.80.10\n\
3333333333333333333333333333333333333333\trefs/tags/0.81.0-alpha.1\n\
4444444444444444444444444444444444444444\trefs/tags/not-semver\n";
        let stable = super::latest_semver_tag_from_ls_remote(ls_remote, false).unwrap();
        assert_eq!(stable.0, "0.80.10");
        let with_pre = super::latest_semver_tag_from_ls_remote(ls_remote, true).unwrap();
        assert_eq!(with_pre.0, "0.81.0-alpha.1");
    }

    #[test]
    fn evaluate_toolchain_tool_classifies_all_states() {
        use semver::Version;
        let up_to_date = super::evaluate_toolchain_tool(
            "calcit",
            "calcit-lang/calcit",
            Some("0.80.7".to_string()),
            Ok(Some((
                "0.80.7".to_string(),
                Version::parse("0.80.7").unwrap(),
            ))),
        );
        assert_eq!(up_to_date.status, super::ToolchainUpdateStatus::UpToDate);

        let outdated = super::evaluate_toolchain_tool(
            "caps",
            "calcit-lang/caps",
            Some("0.3.1".to_string()),
            Ok(Some((
                "0.3.2".to_string(),
                Version::parse("0.3.2").unwrap(),
            ))),
        );
        assert_eq!(outdated.status, super::ToolchainUpdateStatus::Outdated);
        assert!(
            outdated
                .hint
                .contains("calcit-lang/caps/releases/tag/0.3.2")
        );

        let ahead = super::evaluate_toolchain_tool(
            "caps",
            "calcit-lang/caps",
            Some("0.3.3".to_string()),
            Ok(Some((
                "0.3.2".to_string(),
                Version::parse("0.3.2").unwrap(),
            ))),
        );
        assert_eq!(ahead.status, super::ToolchainUpdateStatus::Ahead);

        let missing = super::evaluate_toolchain_tool(
            "calcit",
            "calcit-lang/calcit",
            None,
            Ok(Some((
                "0.80.7".to_string(),
                Version::parse("0.80.7").unwrap(),
            ))),
        );
        assert_eq!(missing.status, super::ToolchainUpdateStatus::NotInstalled);

        let json_out = super::format_toolchain_checks_json(&[up_to_date.clone(), outdated.clone()]);
        let parsed: serde_json::Value = serde_json::from_str(&json_out).unwrap();
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["outdated"], true);
        assert_eq!(parsed["tools"][0]["status"], "up-to-date");
        assert_eq!(parsed["tools"][1]["status"], "outdated");

        let edn_out = super::format_toolchain_checks_edn(&[up_to_date, outdated]);
        assert!(cirru_edn::parse(&edn_out).is_ok());
    }
}
