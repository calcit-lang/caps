use crate::git::GitRepo;
use crate::lockfile::{LOCKFILE_NAME, LockedModule, Lockfile};
use crate::{PackageDeps, WasiComponentSpec, call_build_script, module_folder};
use cirru_edn::{Edn, EdnMapView};
use colored::Colorize;
use md5::{Digest, Md5};
use semver::{Comparator, Op, Version, VersionReq};
use sha2::Sha256;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_PARALLEL_RESOLVES: usize = 6;
const MODULE_CACHE_DIR: &str = "module-caches";
const PROJECT_VIEW_REGISTRY_DIR: &str = "projects";
const VERSION_STORE_METADATA: &str = "metadata.txt";
const WASM_COMPONENT_HEADER: [u8; 8] = [0x00, 0x61, 0x73, 0x6d, 0x0d, 0x00, 0x01, 0x00];
const WASM_CORE_MODULE_HEADER: [u8; 8] = [0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct DependencyRequest {
    pub reference: String,
    pub requested_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefKind {
    Tag,
    Branch,
    Commit,
    LocalCandidate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalCandidateInfo {
    pub path: PathBuf,
    pub declared_reference: String,
    pub commit: Option<String>,
    pub dirty: Option<bool>,
    pub dirty_entries: Vec<String>,
}

impl LocalCandidateInfo {
    pub fn commit_label(&self) -> &str {
        self.commit.as_deref().unwrap_or("none")
    }

    pub fn status_label(&self) -> String {
        match self.dirty {
            Some(false) => "clean".to_string(),
            Some(true) => format!("dirty ({} change(s))", self.dirty_entries.len()),
            None => "not a git repo".to_string(),
        }
    }

    pub fn summary(&self) -> String {
        format!(
            "replaces {}, path {}, commit {}, {}",
            self.declared_reference,
            self.path.display(),
            self.commit_label(),
            self.status_label()
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProjectModuleMode {
    Link,
    #[cfg(windows)]
    Copy,
}

impl ProjectModuleMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Link => "link",
            #[cfg(windows)]
            Self::Copy => "copy",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedModule {
    pub repository: String,
    pub reference: String,
    pub commit: String,
    pub kind: RefKind,
    pub source: PathBuf,
    pub link_target: PathBuf,
    pub dependencies: BTreeMap<String, String>,
    pub local_candidate: Option<LocalCandidateInfo>,
}

#[derive(Debug, Clone)]
pub struct ResolvedGraph {
    pub root: BTreeMap<String, String>,
    pub modules: BTreeMap<String, ResolvedModule>,
    pub requests: BTreeMap<String, BTreeSet<DependencyRequest>>,
    pub warnings: Vec<String>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StrictMode {
    #[default]
    Off,
    SemVer,
    Exact,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LockRefreshMode {
    #[default]
    Respect,
    RefreshAll,
    RefreshPackages(BTreeSet<String>),
}

impl LockRefreshMode {
    fn should_refresh(&self, repository: &str) -> bool {
        match self {
            Self::Respect => false,
            Self::RefreshAll => true,
            Self::RefreshPackages(packages) => packages.contains(repository),
        }
    }
}

#[derive(Debug, Clone)]
pub struct GraphOptions {
    pub project_root: PathBuf,
    pub modules_dir: PathBuf,
    pub ci: bool,
    pub strict_mode: StrictMode,
    pub locked: bool,
    pub refresh_lock: LockRefreshMode,
    pub build_native: bool,
    pub no_build: bool,
    pub local_overrides: BTreeMap<String, PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreCleanup {
    pub modules: usize,
    pub kept: usize,
    pub removed: usize,
}

/// Rewrites the cache-local instructions that explain how cached modules are maintained.
pub fn write_modules_agents(modules_dir: &Path) -> Result<(), String> {
    let cache_root = module_cache_root(modules_dir);
    fs::create_dir_all(&cache_root)
        .map_err(|e| format!("failed to create {}: {e}", cache_root.display()))?;
    let content = r#"# Calcit module cache

This directory is managed by `caps` as a shared, immutable cache of resolved module revisions.
Project snapshots load modules through their own
`<project>/.calcit/modules/` links, not by importing this cache directly.

Do not edit a cached module in place. To change a dependency, clone or open its source repository,
make the change through its normal Git workflow, commit it, publish a new SemVer tag, update the
consumer's `deps.cirru`, and run `caps` again. For local experiments, use an explicit relative
module path instead of modifying the cache.

`caps clean` is a global cache cleanup: it keeps the newest materialized revision of each module
and any revision still linked by a registered project view.
"#;
    fs::write(cache_root.join("AGENTS.md"), content)
        .map_err(|e| format!("failed to write {}/AGENTS.md: {e}", cache_root.display()))
}

/// Removes unreferenced, non-current revisions while preserving the newest revision per module.
pub fn clean_version_store(modules_dir: &Path) -> Result<StoreCleanup, String> {
    let cache_root = module_cache_root(modules_dir);
    let _lock = CacheMetadataLock::acquire(&cache_root)?;
    let git_root = cache_root.join("git");
    if !git_root.exists() {
        return Ok(StoreCleanup {
            modules: 0,
            kept: 0,
            removed: 0,
        });
    }

    let mut cleanup = StoreCleanup {
        modules: 0,
        kept: 0,
        removed: 0,
    };
    let active_targets = active_project_view_targets(modules_dir)?;
    for owner in read_directories(&git_root)? {
        for repository in read_directories(&owner)? {
            let revisions = read_directories(&repository)?
                .into_iter()
                .filter(|revision| is_store_revision(revision))
                .map(stored_revision)
                .collect::<Result<Vec<_>, _>>()?;
            if revisions.is_empty() {
                continue;
            }
            cleanup.modules += 1;
            let newest = revisions
                .iter()
                .max()
                .expect("non-empty revisions")
                .path
                .clone();
            cleanup.kept += 1;
            for revision in revisions {
                if revision.path == newest {
                    continue;
                }
                if revision_is_linked_by_project_view(&revision.path, &active_targets) {
                    cleanup.kept += 1;
                    continue;
                }
                fs::remove_dir_all(&revision.path).map_err(|e| {
                    format!(
                        "failed to remove old module revision {}: {e}",
                        revision.path.display()
                    )
                })?;
                cleanup.removed += 1;
            }
        }
    }
    Ok(cleanup)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredRevision {
    path: PathBuf,
    version: Option<Version>,
    modified: SystemTime,
}

impl Ord for StoredRevision {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.version
            .cmp(&other.version)
            .then_with(|| self.modified.cmp(&other.modified))
            .then_with(|| self.path.cmp(&other.path))
    }
}

impl PartialOrd for StoredRevision {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn module_cache_root(modules_dir: &Path) -> PathBuf {
    modules_dir
        .parent()
        .unwrap_or(modules_dir)
        .join(MODULE_CACHE_DIR)
}

struct CacheMetadataLock {
    file: fs::File,
}

impl CacheMetadataLock {
    fn acquire(cache_root: &Path) -> Result<Self, String> {
        Self::acquire_named(cache_root, ".metadata.lock")
    }

    fn acquire_named(lock_root: &Path, file_name: &str) -> Result<Self, String> {
        fs::create_dir_all(lock_root)
            .map_err(|e| format!("failed to create {}: {e}", lock_root.display()))?;
        let path = lock_root.join(file_name);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| format!("failed to open lock {}: {e}", path.display()))?;
        for _ in 0..500 {
            match fs4::FileExt::try_lock(&file) {
                Ok(()) => return Ok(Self { file }),
                Err(fs4::TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(10)),
                Err(fs4::TryLockError::Error(error)) => {
                    return Err(format!(
                        "failed to acquire lock {}: {error}",
                        path.display()
                    ));
                }
            }
        }
        Err(format!("timed out waiting for lock {}", path.display()))
    }
}

impl Drop for CacheMetadataLock {
    fn drop(&mut self) {
        let _ = fs4::FileExt::unlock(&self.file);
    }
}

#[cfg(test)]
fn metadata_cache_root(source: &Path) -> PathBuf {
    for ancestor in source.ancestors() {
        if ancestor.file_name().and_then(|name| name.to_str()) == Some("git")
            && ancestor
                .parent()
                .and_then(|parent| parent.file_name())
                .and_then(|name| name.to_str())
                == Some(MODULE_CACHE_DIR)
        {
            return ancestor
                .parent()
                .expect("git cache directory has a parent")
                .to_path_buf();
        }
    }
    source.parent().unwrap_or(source).to_path_buf()
}

fn project_view_lock(calcit_dir: &Path) -> Result<CacheMetadataLock, String> {
    CacheMetadataLock::acquire_named(calcit_dir, ".view.lock")
}

fn register_project_view(options: &GraphOptions) -> Result<(), String> {
    let project_root =
        fs::canonicalize(&options.project_root).unwrap_or_else(|_| options.project_root.clone());
    let registry = module_cache_root(&options.modules_dir).join(PROJECT_VIEW_REGISTRY_DIR);
    fs::create_dir_all(&registry)
        .map_err(|e| format!("failed to create {}: {e}", registry.display()))?;
    let identifier = hex::encode(Md5::digest(project_root.to_string_lossy().as_bytes()));
    let path = registry.join(format!("{identifier}.path"));
    fs::write(&path, format!("{}\n", project_root.display()))
        .map_err(|e| format!("failed to write {}: {e}", path.display()))
}

fn active_project_view_targets(modules_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let registry = module_cache_root(modules_dir).join(PROJECT_VIEW_REGISTRY_DIR);
    if !registry.exists() {
        return Ok(vec![]);
    }
    let mut targets = vec![];
    for entry in fs::read_dir(&registry)
        .map_err(|e| format!("failed to read {}: {e}", registry.display()))?
    {
        let entry = entry.map_err(|e| format!("failed to read project view entry: {e}"))?;
        if !entry
            .file_type()
            .map_err(|e| format!("failed to inspect {}: {e}", entry.path().display()))?
            .is_file()
        {
            continue;
        }
        let project_root = match fs::read_to_string(entry.path()) {
            Ok(value) if !value.trim().is_empty() => PathBuf::from(value.trim()),
            Ok(_) => continue,
            Err(error) => {
                return Err(format!(
                    "failed to read {}: {error}",
                    entry.path().display()
                ));
            }
        };
        let modules = project_root.join(".calcit/modules");
        if !modules.is_dir() {
            continue;
        }
        for module in fs::read_dir(&modules)
            .map_err(|e| format!("failed to read {}: {e}", modules.display()))?
        {
            let module = module.map_err(|e| format!("failed to read project module entry: {e}"))?;
            if let Ok(target) = fs::canonicalize(module.path()) {
                targets.push(target);
            }
        }
    }
    Ok(targets)
}

fn revision_is_linked_by_project_view(revision: &Path, active_targets: &[PathBuf]) -> bool {
    let revision = fs::canonicalize(revision).unwrap_or_else(|_| revision.to_path_buf());
    active_targets
        .iter()
        .any(|target| target.starts_with(&revision))
}

fn read_directories(path: &Path) -> Result<Vec<PathBuf>, String> {
    let mut items = fs::read_dir(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            entry
                .file_type()
                .ok()
                .filter(|kind| kind.is_dir())
                .map(|_| entry.path())
        })
        .collect::<Vec<_>>();
    items.sort();
    Ok(items)
}

fn is_store_revision(path: &Path) -> bool {
    fs::symlink_metadata(path.join("source"))
        .map(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
        .unwrap_or(false)
}

fn stored_revision(path: PathBuf) -> Result<StoredRevision, String> {
    let reference = fs::read_to_string(path.join(VERSION_STORE_METADATA))
        .ok()
        .and_then(|content| metadata_value(&content, "reference"));
    let modified = fs::metadata(&path)
        .and_then(|metadata| metadata.modified())
        .unwrap_or(UNIX_EPOCH);
    Ok(StoredRevision {
        path,
        version: reference.as_deref().and_then(parse_tag_version),
        modified,
    })
}

fn metadata_value(content: &str, name: &str) -> Option<String> {
    content.lines().find_map(|line| {
        line.split_once('=')
            .filter(|(key, _)| key.trim() == name)
            .map(|(_, value)| value.trim().to_string())
    })
}

pub fn resolve_graph(
    root_deps: &PackageDeps,
    options: &GraphOptions,
) -> Result<ResolvedGraph, String> {
    let lockfile_path = options.project_root.join(LOCKFILE_NAME);
    let existing_lockfile = Lockfile::read(&lockfile_path)?;
    if options.locked && existing_lockfile.is_none() {
        return Err(format!(
            "{LOCKFILE_NAME} is required with --locked (not found at {}); run `caps` locally and commit {LOCKFILE_NAME}",
            lockfile_path.display()
        ));
    }

    let root = sorted_root_dependencies(root_deps)?;
    validate_module_folders(root.keys())?;
    let mut selections = initial_locked_selections(&root, existing_lockfile.as_ref(), options);
    let mut stable_result = None;
    let mut cache = BTreeMap::<(String, String), ResolvedModule>::new();

    for _ in 0..256 {
        let pass = resolve_pass(
            &root,
            &selections,
            options,
            existing_lockfile.as_ref(),
            &mut cache,
        )?;
        if pass.selections == selections {
            let final_pass = resolve_pass(
                &root,
                &pass.selections,
                options,
                existing_lockfile.as_ref(),
                &mut cache,
            )?;
            stable_result = Some(final_pass);
            break;
        }
        selections = pass.selections;
    }

    let pass = stable_result
        .ok_or_else(|| "dependency resolution did not converge after 256 passes".to_string())?;
    let mut modules = pass.modules;
    for (repository, path) in &options.local_overrides {
        if !modules.contains_key(repository) {
            return Err(format!(
                "local candidate override for {repository} ({}) did not match any module in the resolved dependency graph",
                path.display()
            ));
        }
    }
    validate_module_folders(modules.keys())?;

    let (warnings, notes) = collect_diagnostics(
        &root,
        &pass.requests,
        &modules,
        options.strict_mode,
        existing_lockfile.as_ref(),
    );
    if options.strict_mode != StrictMode::Off && !warnings.is_empty() {
        return Err(format!(
            "strict dependency resolution rejected warnings:\n{}",
            warnings.join("\n")
        ));
    }

    if options.locked {
        let existing = existing_lockfile
            .as_ref()
            .expect("locked mode requires existing lockfile");
        let computed = Lockfile::from_modules(&modules)?;
        if *existing != computed {
            let diffs = existing.diff_summary(&computed);
            return Err(format!(
                "{LOCKFILE_NAME} is out of date with deps.cirru (--locked forbids implicit lockfile updates):\n{}\nRun `caps` or `caps upgrade --lock` locally and commit {LOCKFILE_NAME}",
                diffs.join("\n")
            ));
        }
    }

    if options.build_native {
        for module in modules.values_mut() {
            module.link_target = prepare_native_realization(module, options)?;
        }
    } else if options.no_build {
        for module in modules.values() {
            if module.source.join("build.sh").exists() {
                eprintln!(
                    "skipping native build for {}@{} (--no-build)",
                    module.repository, module.reference
                );
            }
        }
    }

    let graph = ResolvedGraph {
        root,
        modules,
        requests: pass.requests,
        warnings,
        notes,
    };
    check_npm_dependency_conflicts(root_deps, &graph)?;
    check_wasi_component_conflicts(root_deps, &graph)?;
    Ok(graph)
}

/// Seeds the initial resolution pass with reachable locked selections so that
/// SemVer-promoted transitive modules (where root requests a lower version than
/// the committed lockfile) hit the offline cache fast-path on pass 0 without
/// attempting a redundant `git ls-remote` for the unpromoted root ref.
fn initial_locked_selections(
    root: &BTreeMap<String, String>,
    existing_lockfile: Option<&Lockfile>,
    options: &GraphOptions,
) -> BTreeMap<String, String> {
    let Some(lockfile) = existing_lockfile else {
        return BTreeMap::new();
    };
    let mut seeded = BTreeMap::new();
    let mut queue = std::collections::VecDeque::new();
    let mut visited = BTreeSet::new();
    for repo in root.keys() {
        if visited.insert(repo.clone()) {
            queue.push_back(repo.clone());
        }
    }
    while let Some(repo) = queue.pop_front() {
        if options.local_overrides.contains_key(&repo) || options.refresh_lock.should_refresh(&repo)
        {
            continue;
        }
        let Some(locked) = lockfile.modules.get(&repo) else {
            continue;
        };
        let use_locked = match root.get(&repo) {
            None => true,
            Some(root_ref) if root_ref == &locked.reference => true,
            Some(root_ref) => match (
                parse_tag_version(root_ref),
                parse_tag_version(&locked.reference),
            ) {
                (Some(root_ver), Some(locked_ver)) => locked_ver >= root_ver,
                _ => false,
            },
        };
        if use_locked {
            seeded.insert(repo.clone(), locked.reference.clone());
            for dep in locked.dependencies.keys() {
                if visited.insert(dep.clone()) {
                    queue.push_back(dep.clone());
                }
            }
        }
    }
    seeded
}

struct ResolvePass {
    selections: BTreeMap<String, String>,
    modules: BTreeMap<String, ResolvedModule>,
    requests: BTreeMap<String, BTreeSet<DependencyRequest>>,
}

fn resolve_pass(
    root: &BTreeMap<String, String>,
    previous: &BTreeMap<String, String>,
    options: &GraphOptions,
    existing_lockfile: Option<&Lockfile>,
    cache: &mut BTreeMap<(String, String), ResolvedModule>,
) -> Result<ResolvePass, String> {
    let mut requests = BTreeMap::<String, BTreeSet<DependencyRequest>>::new();
    for (repository, reference) in root {
        requests
            .entry(repository.clone())
            .or_default()
            .insert(DependencyRequest {
                reference: reference.clone(),
                requested_by: None,
            });
    }

    let selected_items = previous
        .iter()
        .chain(
            root.iter()
                .filter(|(repository, _)| !previous.contains_key(*repository)),
        )
        .map(|(repository, selected)| (repository.clone(), selected.clone()))
        .collect::<Vec<_>>();
    let mut modules = BTreeMap::<String, ResolvedModule>::new();
    let mut missing = Vec::new();
    for (repository, selected) in selected_items {
        let cache_key = (repository.clone(), selected.clone());
        if let Some(module) = cache.get(&cache_key) {
            modules.insert(repository, module.clone());
        } else {
            missing.push((repository, selected));
        }
    }

    for batch in missing.chunks(MAX_PARALLEL_RESOLVES) {
        let handles = batch
            .iter()
            .map(|(repository, selected)| {
                let repository = repository.clone();
                let selected = selected.clone();
                let options = options.clone();
                let locked_module = existing_lockfile
                    .and_then(|lockfile| lockfile.modules.get(&repository))
                    .cloned();
                thread::spawn(move || {
                    let result = if let Some(candidate_path) =
                        options.local_overrides.get(&repository)
                    {
                        materialize_local_candidate(&repository, &selected, candidate_path)
                    } else {
                        materialize_module(&repository, &selected, &options, locked_module.as_ref())
                    };
                    (repository, selected, result)
                })
            })
            .collect::<Vec<_>>();
        for handle in handles {
            let (repository, selected, result) = handle.join().map_err(|_| {
                "dependency resolver worker panicked while inspecting a module".to_string()
            })?;
            let module = result?;
            cache.insert((repository.clone(), selected), module.clone());
            modules.insert(repository, module);
        }
    }

    for (repository, module) in &modules {
        for (dependency, reference) in &module.dependencies {
            requests
                .entry(dependency.clone())
                .or_default()
                .insert(DependencyRequest {
                    reference: reference.clone(),
                    requested_by: Some(format!("{}@{}", repository, module.reference)),
                });
        }
    }

    let mut selections = BTreeMap::new();
    for (repository, module_requests) in &requests {
        selections.insert(
            repository.clone(),
            select_reference(repository, module_requests, root.get(repository))?,
        );
    }

    Ok(ResolvePass {
        selections,
        modules,
        requests,
    })
}

fn select_reference(
    repository: &str,
    requests: &BTreeSet<DependencyRequest>,
    root_reference: Option<&String>,
) -> Result<String, String> {
    let refs = requests
        .iter()
        .map(|request| request.reference.as_str())
        .collect::<BTreeSet<_>>();
    if refs.len() == 1 {
        return Ok(refs.iter().next().expect("one dependency ref").to_string());
    }

    let versions = refs
        .iter()
        .map(|reference| {
            parse_tag_version(reference).map(|version| ((*reference).to_string(), version))
        })
        .collect::<Option<Vec<_>>>();
    if let Some(mut versions) = versions {
        versions.sort_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0)));
        return Ok(versions.last().expect("non-empty versions").0.clone());
    }

    let mut published_versions = refs
        .iter()
        .filter_map(|reference| {
            parse_tag_version(reference).map(|version| ((*reference).to_string(), version))
        })
        .collect::<Vec<_>>();
    if !published_versions.is_empty() {
        published_versions
            .sort_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0)));
        return Ok(published_versions
            .last()
            .expect("non-empty published versions")
            .0
            .clone());
    }

    if let Some(root_reference) = root_reference {
        return Ok(root_reference.clone());
    }

    let details = requests
        .iter()
        .map(|request| {
            format!(
                "  {} requested by {}",
                request.reference,
                request.requested_by.as_deref().unwrap_or("root")
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    Err(format!(
        "cannot choose between incomparable refs for {repository}; add a direct root dependency to decide:\n{details}"
    ))
}

fn parse_tag_version(reference: &str) -> Option<Version> {
    Version::parse(reference.strip_prefix('v').unwrap_or(reference)).ok()
}

fn materialize_local_candidate(
    repository: &str,
    declared_reference: &str,
    candidate_path: &Path,
) -> Result<ResolvedModule, String> {
    eprintln!(
        "using local candidate {repository} -> {} (replaces {declared_reference})",
        candidate_path.display()
    );
    let (commit, dirty, dirty_entries) = inspect_local_candidate_git(candidate_path);
    let dependencies = read_module_dependencies(candidate_path)?;
    let commit_value = commit.clone().unwrap_or_else(|| "none".to_string());
    Ok(ResolvedModule {
        repository: repository.to_string(),
        reference: "local".to_string(),
        commit: commit_value,
        kind: RefKind::LocalCandidate,
        source: candidate_path.to_path_buf(),
        link_target: candidate_path.to_path_buf(),
        dependencies,
        local_candidate: Some(LocalCandidateInfo {
            path: candidate_path.to_path_buf(),
            declared_reference: declared_reference.to_string(),
            commit,
            dirty,
            dirty_entries,
        }),
    })
}

fn inspect_local_candidate_git(path: &Path) -> (Option<String>, Option<bool>, Vec<String>) {
    let repo = GitRepo {
        dir: path.to_path_buf(),
    };
    let commit = repo.head_commit().ok();
    match repo.status_porcelain() {
        Ok(entries) => {
            let dirty = !entries.is_empty();
            (commit, Some(dirty), entries)
        }
        Err(_) => (commit, None, vec![]),
    }
}

fn materialize_module(
    repository: &str,
    reference: &str,
    options: &GraphOptions,
    locked_module: Option<&LockedModule>,
) -> Result<ResolvedModule, String> {
    let (owner, repo) = repository
        .split_once('/')
        .ok_or_else(|| format!("invalid repository {repository}"))?;
    let cache_root = module_cache_root(&options.modules_dir);

    let active_lock = locked_module.filter(|entry| {
        entry.reference == reference && !options.refresh_lock.should_refresh(repository)
    });

    // Offline cache fast-path: if caps.lock.cirru pins this reference to an immutable commit
    // that is already materialized in module-caches, reuse it without `git ls-remote`.
    if let Some(locked) = active_lock {
        let locked_source = cache_root
            .join("git")
            .join(owner)
            .join(repo)
            .join(&locked.commit)
            .join("source");
        let _lock = CacheMetadataLock::acquire(&cache_root)?;
        if locked_source.exists() {
            validate_store_source(repository, &locked_source, &locked.commit)?;
            ensure_store_metadata_unlocked(&locked_source, repository, reference, &locked.commit)?;
            let dependencies = read_module_dependencies(&locked_source)?;
            return Ok(ResolvedModule {
                repository: repository.to_string(),
                reference: reference.to_string(),
                commit: locked.commit.clone(),
                kind: locked.ref_kind.clone(),
                link_target: locked_source.clone(),
                source: locked_source,
                dependencies,
                local_candidate: None,
            });
        }
    }

    let temp_root = cache_root.join("tmp");
    fs::create_dir_all(&temp_root)
        .map_err(|e| format!("failed to create {}: {e}", temp_root.display()))?;
    let identity = hex::encode(Md5::digest(format!("{repository}\n{reference}").as_bytes()));
    let temp_path = temp_root.join(format!(
        "clone-{}-{}-{}-{identity}",
        std::process::id(),
        sanitize(repository),
        sanitize(reference)
    ));
    if temp_path.exists() {
        fs::remove_dir_all(&temp_path)
            .map_err(|e| format!("failed to clean {}: {e}", temp_path.display()))?;
    }

    eprintln!("resolving {repository}@{reference}");
    let remote = resolve_remote_ref(repository, reference, options.ci)?;
    let remote_commit = remote.commit.to_ascii_lowercase();

    // Anti-tampering integrity check: reject if remote ref points to a different commit
    // than pinned in caps.lock.cirru.
    if let Some(locked) = active_lock
        && (remote_commit != locked.commit || remote.kind != locked.ref_kind)
    {
        return Err(format!(
            "lockfile integrity mismatch for {repository}@{reference}: {LOCKFILE_NAME} pins commit {} ({:?}), but remote resolved commit {remote_commit} ({:?}); remote ref may have been re-tagged or moved. To intentionally refresh, run `caps upgrade {repository}` or `caps upgrade --lock`",
            locked.commit, locked.ref_kind, remote.kind
        ));
    }

    let source = cache_root
        .join("git")
        .join(owner)
        .join(repo)
        .join(&remote_commit)
        .join("source");
    {
        let _lock = CacheMetadataLock::acquire(&cache_root)?;
        if source.exists() {
            validate_store_source(repository, &source, &remote_commit)?;
            ensure_store_metadata_unlocked(&source, repository, reference, &remote_commit)?;
            let dependencies = read_module_dependencies(&source)?;
            return Ok(ResolvedModule {
                repository: repository.to_string(),
                reference: reference.to_string(),
                commit: remote_commit,
                kind: remote.kind,
                link_target: source.clone(),
                source,
                dependencies,
                local_candidate: None,
            });
        }
    }

    // Network cloning is intentionally outside the global metadata lock. Each
    // process clones into a unique temporary path, then competes only for the
    // short store installation/metadata critical section below.
    GitRepo::clone_to_path(&temp_path, &remote.url, reference, &remote.kind, true)
        .map_err(|e| format!("failed to clone {repository}@{reference}: {e}"))?;
    let temp_repo = GitRepo {
        dir: temp_path.clone(),
    };
    let commit = temp_repo.head_commit()?.to_ascii_lowercase();
    if commit != remote_commit {
        return Err(format!(
            "remote ref changed while cloning {repository}@{reference}: resolved {remote_commit} but cloned {commit}; retry the command"
        ));
    }
    {
        let _lock = CacheMetadataLock::acquire(&cache_root)?;
        if source.exists() {
            fs::remove_dir_all(&temp_path)
                .map_err(|e| format!("failed to clean {}: {e}", temp_path.display()))?;
            validate_store_source(repository, &source, &commit)?;
        } else {
            let parent = source
                .parent()
                .ok_or_else(|| format!("invalid store path {}", source.display()))?;
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
            if let Err(error) = fs::rename(&temp_path, &source) {
                if source.exists() {
                    fs::remove_dir_all(&temp_path).map_err(|e| {
                        format!(
                            "failed to clean {} after concurrent install: {e}",
                            temp_path.display()
                        )
                    })?;
                    validate_store_source(repository, &source, &commit)?;
                } else {
                    return Err(format!(
                        "failed to move {} into store {}: {error}",
                        temp_path.display(),
                        source.display()
                    ));
                }
            }
        }
        ensure_store_metadata_unlocked(&source, repository, reference, &commit)?;
    }

    let dependencies = read_module_dependencies(&source)?;
    Ok(ResolvedModule {
        repository: repository.to_string(),
        reference: reference.to_string(),
        commit,
        kind: remote.kind,
        link_target: source.clone(),
        source,
        dependencies,
        local_candidate: None,
    })
}

#[cfg(test)]
fn ensure_store_metadata(
    source: &Path,
    repository: &str,
    reference: &str,
    commit: &str,
) -> Result<(), String> {
    let _lock = CacheMetadataLock::acquire(&metadata_cache_root(source))?;
    ensure_store_metadata_unlocked(source, repository, reference, commit)
}

fn ensure_store_metadata_unlocked(
    source: &Path,
    repository: &str,
    reference: &str,
    commit: &str,
) -> Result<(), String> {
    let root = source
        .parent()
        .ok_or_else(|| format!("invalid store path {}", source.display()))?;
    let metadata = root.join(VERSION_STORE_METADATA);
    let retained_reference = fs::read_to_string(&metadata)
        .ok()
        .and_then(|content| metadata_value(&content, "reference"))
        .map_or_else(
            || reference.to_string(),
            |existing| preferred_store_reference(&existing, reference),
        );
    fs::write(
        &metadata,
        format!("repository = {repository}\nreference = {retained_reference}\ncommit = {commit}\n"),
    )
    .map_err(|e| format!("failed to write {}: {e}", metadata.display()))
}

fn preferred_store_reference(existing: &str, observed: &str) -> String {
    match (parse_tag_version(existing), parse_tag_version(observed)) {
        (None, Some(_)) => observed.to_string(),
        (Some(current), Some(candidate)) if candidate > current => observed.to_string(),
        _ => existing.to_string(),
    }
}

fn validate_store_source(
    repository: &str,
    source: &Path,
    expected_commit: &str,
) -> Result<(), String> {
    let repo = GitRepo {
        dir: source.to_path_buf(),
    };
    let actual_commit = repo.head_commit().map_err(|e| {
        format!(
            "failed to inspect immutable store entry for {repository} at {}: {e}",
            source.display()
        )
    })?;
    if actual_commit != expected_commit {
        return Err(format!(
            "immutable store entry for {repository} at {} has commit {actual_commit}, expected {expected_commit}; move the damaged entry aside and reinstall",
            source.display()
        ));
    }
    let changes = repo.status_porcelain().map_err(|e| {
        format!(
            "failed to inspect immutable store entry for {repository} at {}: {e}",
            source.display()
        )
    })?;
    if !changes.is_empty() {
        return Err(format!(
            "immutable store entry for {repository} at {} has local changes ({}); move the damaged entry aside and reinstall",
            source.display(),
            changes.join(", ")
        ));
    }
    Ok(())
}

struct RemoteRef {
    kind: RefKind,
    commit: String,
    url: String,
}

fn resolve_remote_ref(repository: &str, reference: &str, ci: bool) -> Result<RemoteRef, String> {
    if is_full_commit_hash(reference) {
        return Ok(RemoteRef {
            kind: RefKind::Commit,
            commit: reference.to_ascii_lowercase(),
            url: format!("https://github.com/{repository}.git"),
        });
    }
    let https_url = format!("https://github.com/{repository}.git");
    match inspect_remote_ref(&https_url, reference) {
        Ok(remote) => Ok(remote),
        Err(https_error) if !ci => {
            let ssh_url = format!("git@github.com:{repository}.git");
            inspect_remote_ref(&ssh_url, reference).map_err(|ssh_error| {
        format!("failed to resolve {repository}@{reference} over HTTPS and SSH:\n  HTTPS: {https_error}\n  SSH: {ssh_error}")
      })
        }
        Err(error) => Err(error),
    }
}

pub(crate) fn is_full_commit_hash(reference: &str) -> bool {
    matches!(reference.len(), 40 | 64) && reference.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn inspect_remote_ref(url: &str, reference: &str) -> Result<RemoteRef, String> {
    let tag_ref = format!("refs/tags/{reference}");
    let peeled_tag_ref = format!("refs/tags/{reference}^{{}}");
    let branch_ref = format!("refs/heads/{reference}");
    let output = Command::new("git")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "ls-remote",
            url,
            tag_ref.as_str(),
            peeled_tag_ref.as_str(),
            branch_ref.as_str(),
        ])
        .output()
        .map_err(|e| format!("failed to inspect remote ref {url}@{reference}: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "failed to inspect remote ref {url}@{reference}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let refs = stdout
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(commit, name)| (name, commit))
        .collect::<BTreeMap<_, _>>();
    let tag_commit = refs
        .get(peeled_tag_ref.as_str())
        .or_else(|| refs.get(tag_ref.as_str()));
    let branch_commit = refs.get(branch_ref.as_str());
    match (tag_commit, branch_commit) {
        (Some(commit), None) => Ok(RemoteRef {
            kind: RefKind::Tag,
            commit: (*commit).to_string(),
            url: url.to_string(),
        }),
        (None, Some(commit)) => Ok(RemoteRef {
            kind: RefKind::Branch,
            commit: (*commit).to_string(),
            url: url.to_string(),
        }),
        (Some(_), Some(_)) => Err(format!(
            "ambiguous Git ref {reference} exists as both a tag and branch in {url}; rename one ref"
        )),
        (None, None) => Err(format!("Git ref {reference} was not found in {url}")),
    }
}

fn read_module_dependencies(source: &Path) -> Result<BTreeMap<String, String>, String> {
    let deps_path = source.join("deps.cirru");
    if !deps_path.exists() {
        return Ok(BTreeMap::new());
    }
    let content = fs::read_to_string(&deps_path)
        .map_err(|e| format!("failed to read {}: {e}", deps_path.display()))?;
    let parsed = cirru_edn::parse(&content)
        .map_err(|e| format!("failed to parse {}: {e}", deps_path.display()))?;
    let deps: PackageDeps = parsed
        .try_into()
        .map_err(|e| format!("invalid {}: {e}", deps_path.display()))?;
    Ok(sorted_dependencies(&deps.dependencies))
}

fn read_module_npm_dependencies(source: &Path) -> Result<BTreeMap<String, String>, String> {
    let deps_path = source.join("deps.cirru");
    if !deps_path.exists() {
        return Ok(BTreeMap::new());
    }
    let content = fs::read_to_string(&deps_path)
        .map_err(|e| format!("failed to read {}: {e}", deps_path.display()))?;
    let parsed = cirru_edn::parse(&content)
        .map_err(|e| format!("failed to parse {}: {e}", deps_path.display()))?;
    let deps: PackageDeps = parsed
        .try_into()
        .map_err(|e| format!("invalid {}: {e}", deps_path.display()))?;
    Ok(deps.npm_dependencies)
}

fn read_module_wasi_components(
    source: &Path,
) -> Result<BTreeMap<String, WasiComponentSpec>, String> {
    let deps_path = source.join("deps.cirru");
    if !deps_path.exists() {
        return Ok(BTreeMap::new());
    }
    let content = fs::read_to_string(&deps_path)
        .map_err(|e| format!("failed to read {}: {e}", deps_path.display()))?;
    let parsed = cirru_edn::parse(&content)
        .map_err(|e| format!("failed to parse {}: {e}", deps_path.display()))?;
    let deps: PackageDeps = parsed
        .try_into()
        .map_err(|e| format!("invalid {}: {e}", deps_path.display()))?;
    Ok(deps.wasi_components)
}

pub fn check_wasi_component_conflicts(
    root_deps: &PackageDeps,
    graph: &ResolvedGraph,
) -> Result<(), String> {
    let mut providers = BTreeMap::<String, Vec<String>>::new();
    for iface in root_deps.wasi_components.keys() {
        providers
            .entry(iface.clone())
            .or_default()
            .push("root".to_string());
    }
    for module in graph.modules.values() {
        let components = read_module_wasi_components(&module.source)?;
        for iface in components.keys() {
            providers
                .entry(iface.clone())
                .or_default()
                .push(module.repository.clone());
        }
    }
    let mut conflicts = Vec::new();
    for (iface, sources) in providers {
        if sources.len() > 1 {
            conflicts.push(format!(
                "conflicting :wasi-components provider for '{iface}': declared by {}",
                sources.join(" and ")
            ));
        }
    }
    if conflicts.is_empty() {
        Ok(())
    } else {
        Err(conflicts.join("\n"))
    }
}

fn verify_wasi_component_entry(
    provider: &str,
    base_dir: &Path,
    iface: &str,
    spec: &WasiComponentSpec,
) -> Result<(), String> {
    if let Some(wit) = &spec.wit {
        let wit_path = base_dir.join(wit);
        if !wit_path.exists() {
            return Err(format!(
                "{provider} :wasi-components '{iface}' :wit path does not exist: {}",
                wit_path.display()
            ));
        }
    }

    let component_path = base_dir.join(&spec.component);
    if !component_path.exists() {
        return Err(format!(
            "{provider} :wasi-components '{iface}' :component file does not exist: {}",
            component_path.display()
        ));
    }
    if !component_path.is_file() {
        return Err(format!(
            "{provider} :wasi-components '{iface}' :component path is not a file: {}",
            component_path.display()
        ));
    }

    let mut file = fs::File::open(&component_path).map_err(|error| {
        format!(
            "failed to open {provider} :wasi-components '{iface}' component {}: {error}",
            component_path.display()
        )
    })?;
    let mut header = [0u8; 8];
    let mut header_len = 0usize;
    let mut hasher = spec.sha256.as_ref().map(|_| Sha256::new());
    let mut buf = [0u8; 8192];
    loop {
        let read = file.read(&mut buf).map_err(|error| {
            format!(
                "failed to read {provider} :wasi-components '{iface}' component {}: {error}",
                component_path.display()
            )
        })?;
        if read == 0 {
            break;
        }
        if header_len < 8 {
            let take = (8 - header_len).min(read);
            header[header_len..header_len + take].copy_from_slice(&buf[..take]);
            header_len += take;
        }
        if let Some(hasher) = hasher.as_mut() {
            hasher.update(&buf[..read]);
        }
    }

    if header_len < 8 {
        return Err(format!(
            "{provider} :wasi-components '{iface}' component {} is too short ({header_len} byte(s)) to be a valid WebAssembly Component",
            component_path.display()
        ));
    }
    if header == WASM_CORE_MODULE_HEADER {
        return Err(format!(
            "{provider} :wasi-components '{iface}' component {} starts with a WebAssembly core module header; raw core .wasm modules are not valid WASI Components",
            component_path.display()
        ));
    }
    if header != WASM_COMPONENT_HEADER {
        return Err(format!(
            "{provider} :wasi-components '{iface}' component {} does not start with a valid WebAssembly Component header (expected {}, got {})",
            component_path.display(),
            hex::encode(WASM_COMPONENT_HEADER),
            hex::encode(header)
        ));
    }

    if let (Some(expected_sha), Some(hasher)) = (&spec.sha256, hasher) {
        let actual_sha = hex::encode(hasher.finalize());
        let expected_lower = expected_sha.to_ascii_lowercase();
        if actual_sha != expected_lower {
            return Err(format!(
                "{provider} :wasi-components '{iface}' component {} SHA-256 mismatch: expected {expected_lower}, got {actual_sha}",
                component_path.display()
            ));
        }
    }

    Ok(())
}

/// Strictly read-only verification that every `:wasi-components` entry across the root
/// `deps.cirru` and resolved modules has no cross-module interface provider conflict,
/// exists on disk, carries the WebAssembly Component binary header, and matches any
/// declared `:sha256` digest.
pub fn verify_wasi_components(
    root_deps: &PackageDeps,
    graph: &ResolvedGraph,
    project_root: &Path,
) -> Result<(), String> {
    check_wasi_component_conflicts(root_deps, graph)?;
    let mut errors = Vec::new();
    for (iface, spec) in &root_deps.wasi_components {
        if let Err(error) = verify_wasi_component_entry("root", project_root, iface, spec) {
            errors.push(error);
        }
    }
    for module in graph.modules.values() {
        let components = read_module_wasi_components(&module.source)?;
        for (iface, spec) in &components {
            if let Err(error) =
                verify_wasi_component_entry(&module.repository, &module.source, iface, spec)
            {
                errors.push(error);
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}

type NpmRequirementMap = BTreeMap<String, Vec<(String, String)>>;

fn collect_npm_dependencies(
    root_deps: &PackageDeps,
    graph: &ResolvedGraph,
) -> Result<NpmRequirementMap, String> {
    let mut collected = NpmRequirementMap::new();
    for (pkg, req) in &root_deps.npm_dependencies {
        collected
            .entry(pkg.clone())
            .or_default()
            .push(("root".to_string(), req.clone()));
    }
    for module in graph.modules.values() {
        let npm_deps = read_module_npm_dependencies(&module.source)?;
        for (pkg, req) in npm_deps {
            collected
                .entry(pkg)
                .or_default()
                .push((module.repository.clone(), req));
        }
    }
    Ok(collected)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LowerBound {
    Unbounded,
    Included((u64, u64, u64)),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpperBound {
    Unbounded,
    Included((u64, u64, u64)),
    Excluded((u64, u64, u64)),
}

fn comparator_bounds(comp: &Comparator) -> (LowerBound, UpperBound) {
    let major = comp.major;
    match comp.op {
        Op::Wildcard => match (comp.minor, comp.patch) {
            (None, _) => (
                LowerBound::Included((major, 0, 0)),
                UpperBound::Excluded((major.saturating_add(1), 0, 0)),
            ),
            (Some(minor), None) => (
                LowerBound::Included((major, minor, 0)),
                UpperBound::Excluded((major, minor.saturating_add(1), 0)),
            ),
            (Some(minor), Some(patch)) => (
                LowerBound::Included((major, minor, patch)),
                UpperBound::Included((major, minor, patch)),
            ),
        },
        Op::Exact => match (comp.minor, comp.patch) {
            (Some(minor), Some(patch)) => (
                LowerBound::Included((major, minor, patch)),
                UpperBound::Included((major, minor, patch)),
            ),
            (Some(minor), None) => (
                LowerBound::Included((major, minor, 0)),
                UpperBound::Excluded((major, minor.saturating_add(1), 0)),
            ),
            (None, _) => (
                LowerBound::Included((major, 0, 0)),
                UpperBound::Excluded((major.saturating_add(1), 0, 0)),
            ),
        },
        Op::Greater => match (comp.minor, comp.patch) {
            (Some(minor), Some(patch)) => (
                LowerBound::Included((major, minor, patch.saturating_add(1))),
                UpperBound::Unbounded,
            ),
            (Some(minor), None) => (
                LowerBound::Included((major, minor.saturating_add(1), 0)),
                UpperBound::Unbounded,
            ),
            (None, _) => (
                LowerBound::Included((major.saturating_add(1), 0, 0)),
                UpperBound::Unbounded,
            ),
        },
        Op::GreaterEq => (
            LowerBound::Included((major, comp.minor.unwrap_or(0), comp.patch.unwrap_or(0))),
            UpperBound::Unbounded,
        ),
        Op::Less => (
            LowerBound::Unbounded,
            UpperBound::Excluded((major, comp.minor.unwrap_or(0), comp.patch.unwrap_or(0))),
        ),
        Op::LessEq => match (comp.minor, comp.patch) {
            (Some(minor), Some(patch)) => (
                LowerBound::Unbounded,
                UpperBound::Included((major, minor, patch)),
            ),
            (Some(minor), None) => (
                LowerBound::Unbounded,
                UpperBound::Excluded((major, minor.saturating_add(1), 0)),
            ),
            (None, _) => (
                LowerBound::Unbounded,
                UpperBound::Excluded((major.saturating_add(1), 0, 0)),
            ),
        },
        Op::Tilde => match (comp.minor, comp.patch) {
            (Some(minor), Some(patch)) => (
                LowerBound::Included((major, minor, patch)),
                UpperBound::Excluded((major, minor.saturating_add(1), 0)),
            ),
            (Some(minor), None) => (
                LowerBound::Included((major, minor, 0)),
                UpperBound::Excluded((major, minor.saturating_add(1), 0)),
            ),
            (None, _) => (
                LowerBound::Included((major, 0, 0)),
                UpperBound::Excluded((major.saturating_add(1), 0, 0)),
            ),
        },
        Op::Caret => {
            let lower =
                LowerBound::Included((major, comp.minor.unwrap_or(0), comp.patch.unwrap_or(0)));
            let upper = if major > 0 {
                UpperBound::Excluded((major.saturating_add(1), 0, 0))
            } else if let Some(minor) = comp.minor {
                if minor > 0 {
                    UpperBound::Excluded((0, minor.saturating_add(1), 0))
                } else if let Some(patch) = comp.patch {
                    UpperBound::Excluded((0, 0, patch.saturating_add(1)))
                } else {
                    UpperBound::Excluded((0, 1, 0))
                }
            } else {
                UpperBound::Excluded((1, 0, 0))
            };
            (lower, upper)
        }
        _ => (LowerBound::Unbounded, UpperBound::Unbounded),
    }
}

fn npm_version_reqs_compatible(reqs: &[VersionReq]) -> bool {
    let mut lower = LowerBound::Unbounded;
    let mut upper = UpperBound::Unbounded;
    for req in reqs {
        for comp in &req.comparators {
            let (comp_lower, comp_upper) = comparator_bounds(comp);
            lower = match (lower, comp_lower) {
                (LowerBound::Unbounded, b) | (b, LowerBound::Unbounded) => b,
                (LowerBound::Included(a), LowerBound::Included(b)) => {
                    LowerBound::Included(a.max(b))
                }
            };
            upper = match (upper, comp_upper) {
                (UpperBound::Unbounded, b) | (b, UpperBound::Unbounded) => b,
                (UpperBound::Included(a), UpperBound::Included(b)) => {
                    UpperBound::Included(a.min(b))
                }
                (UpperBound::Excluded(a), UpperBound::Excluded(b)) => {
                    UpperBound::Excluded(a.min(b))
                }
                (UpperBound::Included(a), UpperBound::Excluded(b))
                | (UpperBound::Excluded(b), UpperBound::Included(a)) => {
                    if a < b {
                        UpperBound::Included(a)
                    } else {
                        UpperBound::Excluded(b)
                    }
                }
            };
        }
    }
    match (lower, upper) {
        (LowerBound::Included(l), UpperBound::Included(u)) => l <= u,
        (LowerBound::Included(l), UpperBound::Excluded(u)) => l < u,
        _ => true,
    }
}

pub fn check_npm_dependency_conflicts(
    root_deps: &PackageDeps,
    graph: &ResolvedGraph,
) -> Result<(), String> {
    let collected = collect_npm_dependencies(root_deps, graph)?;
    let mut conflicts = Vec::new();
    for (pkg, declarations) in &collected {
        if declarations.len() < 2 {
            continue;
        }
        let parsed = declarations
            .iter()
            .map(|(source, req_str)| {
                VersionReq::parse(req_str).map_err(|error| {
                    format!(
                        "invalid :npm-dependencies requirement for '{pkg}' ('{req_str}') in {source}: {error}"
                    )
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        if !npm_version_reqs_compatible(&parsed) {
            let details = declarations
                .iter()
                .map(|(source, req)| format!("{source} requires {req}"))
                .collect::<Vec<_>>()
                .join(", ");
            conflicts.push(format!(
                "incompatible :npm-dependencies for '{pkg}': {details}"
            ));
        }
    }
    if conflicts.is_empty() {
        Ok(())
    } else {
        Err(conflicts.join("\n"))
    }
}

/// Strictly read-only verification that every `:npm-dependencies` entry across the root
/// `deps.cirru` and resolved modules is mutually compatible and satisfied by the local
/// `node_modules/<pkg>/package.json` installation.
pub fn verify_npm_dependencies(
    root_deps: &PackageDeps,
    graph: &ResolvedGraph,
    project_root: &Path,
) -> Result<usize, String> {
    check_npm_dependency_conflicts(root_deps, graph)?;
    let collected = collect_npm_dependencies(root_deps, graph)?;
    if collected.is_empty() {
        return Ok(0);
    }

    let mut issues = 0;
    let node_modules = project_root.join("node_modules");
    for (pkg, declarations) in &collected {
        let pkg_json_path = node_modules.join(pkg).join("package.json");
        if !pkg_json_path.exists() {
            let details = declarations
                .iter()
                .map(|(source, req)| format!("{source} ({req})"))
                .collect::<Vec<_>>()
                .join(", ");
            println!(
                "{}",
                format!(
                    "! npm dependency '{pkg}' (required by {details}) is missing from {}",
                    pkg_json_path.display()
                )
                .red()
            );
            issues += 1;
            continue;
        }
        let content = fs::read_to_string(&pkg_json_path).map_err(|error| {
            format!(
                "failed to read npm package manifest {}: {error}",
                pkg_json_path.display()
            )
        })?;
        let manifest: serde_json::Value = serde_json::from_str(&content).map_err(|error| {
            format!(
                "invalid npm package manifest {}: {error}",
                pkg_json_path.display()
            )
        })?;
        let Some(version_str) = manifest.get("version").and_then(serde_json::Value::as_str) else {
            println!(
                "{}",
                format!(
                    "! npm dependency '{pkg}' manifest {} is missing a string \"version\" field",
                    pkg_json_path.display()
                )
                .red()
            );
            issues += 1;
            continue;
        };
        let Ok(installed_version) = Version::parse(version_str) else {
            println!(
                "{}",
                format!(
                    "! npm dependency '{pkg}' in {} has non-SemVer version '{version_str}'",
                    pkg_json_path.display()
                )
                .red()
            );
            issues += 1;
            continue;
        };
        for (source, req_str) in declarations {
            let req = VersionReq::parse(req_str).map_err(|error| {
                format!(
                    "invalid :npm-dependencies requirement for '{pkg}' ('{req_str}') in {source}: {error}"
                )
            })?;
            if !req.matches(&installed_version) {
                println!(
                    "{}",
                    format!(
                        "! npm dependency '{pkg}@{installed_version}' does not satisfy '{req_str}' required by {source}"
                    )
                    .red()
                );
                issues += 1;
            }
        }
    }
    Ok(issues)
}

fn sorted_dependencies(
    deps: &std::collections::HashMap<Arc<str>, Arc<str>>,
) -> BTreeMap<String, String> {
    deps.iter()
        .map(|(repository, reference)| (repository.to_string(), reference.to_string()))
        .collect()
}

fn sorted_root_dependencies(deps: &PackageDeps) -> Result<BTreeMap<String, String>, String> {
    Ok(sorted_dependencies(&deps.root_dependencies()?))
}

fn validate_module_folders<'a>(
    repositories: impl Iterator<Item = &'a String>,
) -> Result<(), String> {
    let mut folders = BTreeMap::<String, String>::new();
    for repository in repositories {
        let folder = module_folder(repository)?.to_string();
        if let Some(existing) = folders.insert(folder.clone(), repository.clone())
            && existing != *repository
        {
            return Err(format!(
                "module folder collision: {existing} and {repository} both map to .calcit/modules/{folder}"
            ));
        }
    }
    Ok(())
}

/// Standard SemVer compatibility check:
/// - `>= 1.0.0`: compatible within the same major version (`selected >= requested`)
/// - `0.y.z` (`y > 0`): compatible within the same `0.y` minor series (`selected >= requested`)
/// - `0.0.z`: exact match required by default
pub(crate) fn is_semver_compatible(requested: &Version, selected: &Version) -> bool {
    if selected < requested {
        return false;
    }
    if selected == requested {
        return true;
    }
    // Do not treat a prerelease of a newer version as compatible with a stable request.
    if requested.pre.is_empty() && !selected.pre.is_empty() {
        return false;
    }
    if requested.major >= 1 {
        selected.major == requested.major
    } else if requested.minor > 0 {
        selected.major == 0 && selected.minor == requested.minor
    } else {
        false
    }
}

fn collect_diagnostics(
    root: &BTreeMap<String, String>,
    requests: &BTreeMap<String, BTreeSet<DependencyRequest>>,
    modules: &BTreeMap<String, ResolvedModule>,
    strict_mode: StrictMode,
    existing_lockfile: Option<&Lockfile>,
) -> (Vec<String>, Vec<String>) {
    let mut warnings = vec![];
    let mut notes = vec![];
    for (repository, module) in modules {
        match module.kind {
            RefKind::Branch => warnings.push(format!(
                "warning: {repository}@{} is a branch and currently resolves to {}",
                module.reference, module.commit
            )),
            RefKind::Tag if parse_tag_version(&module.reference).is_none() => {
                warnings.push(format!(
                    "warning: {repository}@{} is a reproducible tag but not a SemVer version",
                    module.reference
                ))
            }
            RefKind::Commit => warnings.push(format!(
                "warning: {repository}@{} is a pinned commit without SemVer release metadata",
                module.reference
            )),
            RefKind::LocalCandidate => {
                if let Some(candidate) = &module.local_candidate {
                    warnings.push(format!(
                        "warning: local candidate override for {repository} ({}); not an immutable store revision",
                        candidate.summary()
                    ));
                }
            }
            RefKind::Tag => {}
        }
        if let Some(module_requests) = requests.get(repository) {
            let distinct = module_requests
                .iter()
                .map(|request| &request.reference)
                .collect::<BTreeSet<_>>();
            if distinct.len() > 1 {
                let selected_ref = module
                    .local_candidate
                    .as_ref()
                    .map(|candidate| candidate.declared_reference.as_str())
                    .unwrap_or(module.reference.as_str());
                let sources = module_requests
                    .iter()
                    .map(|request| {
                        format!(
                            "{} by {}",
                            request.reference,
                            request.requested_by.as_deref().unwrap_or("root")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");

                let parsed_selected = parse_tag_version(selected_ref);
                let parsed_all = distinct
                    .iter()
                    .map(|value| parse_tag_version(value))
                    .collect::<Option<Vec<_>>>();

                if strict_mode != StrictMode::Exact
                    && module.kind == RefKind::Tag
                    && let (Some(selected_ver), Some(requested_vers)) =
                        (parsed_selected, parsed_all)
                {
                    if requested_vers
                        .iter()
                        .all(|requested| is_semver_compatible(requested, &selected_ver))
                    {
                        notes.push(format!(
                            "note: resolved {repository}@{selected_ref} (SemVer-compatible promotion); requested {sources}"
                        ));
                        continue;
                    }
                    let all_zero_zero = selected_ver.major == 0
                        && selected_ver.minor == 0
                        && requested_vers
                            .iter()
                            .all(|requested| requested.major == 0 && requested.minor == 0);
                    if all_zero_zero {
                        let approved_by_root =
                            root.get(repository).map(String::as_str) == Some(selected_ref);
                        let approved_by_lockfile = existing_lockfile
                            .and_then(|lf| lf.modules.get(repository))
                            .is_some_and(|entry| entry.reference == selected_ref);
                        if approved_by_root || approved_by_lockfile {
                            let authority = match (approved_by_root, approved_by_lockfile) {
                                (true, true) => "root deps.cirru and caps.lock.cirru",
                                (true, false) => "root deps.cirru",
                                (false, true) => "caps.lock.cirru",
                                (false, false) => unreachable!(),
                            };
                            notes.push(format!(
                                "note: resolved {repository}@{selected_ref} (0.0.z promotion approved by {authority}); requested {sources}"
                            ));
                            continue;
                        }
                    }
                }

                let reason = if root.get(repository).map(String::as_str) == Some(selected_ref)
                    && distinct
                        .iter()
                        .any(|value| parse_tag_version(value).is_none())
                {
                    "root override"
                } else if distinct
                    .iter()
                    .any(|value| parse_tag_version(value).is_none())
                {
                    "published SemVer preferred over mutable ref"
                } else if strict_mode == StrictMode::Exact {
                    "exact version mismatch"
                } else {
                    "incompatible SemVer split"
                };
                warnings.push(format!(
                    "warning: selected {repository}@{selected_ref} ({reason}); requested {sources}"
                ));
            }
        }
    }
    (warnings, notes)
}

pub fn install_project_view(graph: &ResolvedGraph, options: &GraphOptions) -> Result<(), String> {
    let uses_store = graph.modules.is_empty()
        || graph
            .modules
            .values()
            .any(|module| module.local_candidate.is_none());
    install_project_view_with(graph, options, |opts| {
        if uses_store {
            register_project_view(opts)
        } else {
            Ok(())
        }
    })
}

fn install_project_view_with<F>(
    graph: &ResolvedGraph,
    options: &GraphOptions,
    register: F,
) -> Result<(), String>
where
    F: Fn(&GraphOptions) -> Result<(), String>,
{
    let calcit_dir = options.project_root.join(".calcit");
    let _project_lock = project_view_lock(&calcit_dir)?;
    let temp_root = calcit_dir.join("tmp");
    fs::create_dir_all(&temp_root)
        .map_err(|e| format!("failed to create {}: {e}", temp_root.display()))?;
    let local_ignore = calcit_dir.join(".gitignore");
    if !local_ignore.exists() {
        fs::write(&local_ignore, "*\n")
            .map_err(|e| format!("failed to write {}: {e}", local_ignore.display()))?;
    }
    let next_modules = temp_root.join(format!("modules-{}", std::process::id()));
    if next_modules.exists() {
        fs::remove_dir_all(&next_modules)
            .map_err(|e| format!("failed to clean {}: {e}", next_modules.display()))?;
    }
    fs::create_dir_all(&next_modules)
        .map_err(|e| format!("failed to create {}: {e}", next_modules.display()))?;
    let mut view_modes = BTreeMap::new();
    for module in graph.modules.values() {
        let folder = module_folder(&module.repository)?;
        let mode = create_dir_link(&module.link_target, &next_modules.join(folder))?;
        view_modes.insert(module.repository.clone(), mode);
    }

    let modules_path = calcit_dir.join("modules");
    let backup = temp_root.join(format!("modules-backup-{}", std::process::id()));
    if backup.exists() {
        fs::remove_dir_all(&backup)
            .map_err(|e| format!("failed to clean {}: {e}", backup.display()))?;
    }
    if fs::symlink_metadata(&modules_path).is_ok() {
        fs::rename(&modules_path, &backup)
            .map_err(|e| format!("failed to stage old module view: {e}"))?;
    }
    if let Err(error) = fs::rename(&next_modules, &modules_path) {
        if backup.exists() {
            let _ = fs::rename(&backup, &modules_path);
        }
        return Err(format!("failed to activate project module view: {error}"));
    }
    let state_path = calcit_dir.join("caps-state.cirru");
    let state_backup = temp_root.join(format!("caps-state-backup-{}", std::process::id()));
    if state_backup.exists() {
        fs::remove_file(&state_backup)
            .map_err(|e| format!("failed to clean {}: {e}", state_backup.display()))?;
    }
    if fs::symlink_metadata(&state_path).is_ok() {
        fs::rename(&state_path, &state_backup).map_err(|e| {
            let _ = fs::remove_dir_all(&modules_path);
            if backup.exists() {
                let _ = fs::rename(&backup, &modules_path);
            }
            format!("failed to stage old caps state: {e}")
        })?;
    }
    if let Err(error) = write_state(graph, &view_modes, &state_path) {
        fs::remove_dir_all(&modules_path)
            .map_err(|e| format!("{error}; also failed to remove new module view: {e}"))?;
        if backup.exists() {
            fs::rename(&backup, &modules_path)
                .map_err(|e| format!("{error}; also failed to restore old module view: {e}"))?;
        }
        if state_backup.exists() {
            fs::rename(&state_backup, &state_path)
                .map_err(|e| format!("{error}; also failed to restore old caps state: {e}"))?;
        }
        return Err(error);
    }
    if let Err(error) = register(options) {
        fs::remove_dir_all(&modules_path)
            .map_err(|e| format!("{error}; also failed to remove new module view: {e}"))?;
        if backup.exists() {
            fs::rename(&backup, &modules_path)
                .map_err(|e| format!("{error}; also failed to restore old module view: {e}"))?;
        }
        if fs::symlink_metadata(&state_path).is_ok() {
            fs::remove_file(&state_path)
                .map_err(|e| format!("{error}; also failed to remove new caps state: {e}"))?;
        }
        if state_backup.exists() {
            fs::rename(&state_backup, &state_path)
                .map_err(|e| format!("{error}; also failed to restore old caps state: {e}"))?;
        }
        return Err(error);
    }
    if backup.exists() {
        fs::remove_dir_all(&backup).map_err(|e| format!("failed to clean old module view: {e}"))?;
    }
    if state_backup.exists() {
        fs::remove_file(&state_backup)
            .map_err(|e| format!("failed to clean old caps state: {e}"))?;
    }
    Ok(())
}

fn caps_state_has_local_candidates(project_root: &Path) -> bool {
    let state_path = project_root.join(".calcit/caps-state.cirru");
    let Ok(content) = fs::read_to_string(&state_path) else {
        return false;
    };
    let Ok(parsed) = cirru_edn::parse(&content) else {
        return false;
    };
    let Ok(map) = parsed.view_map() else {
        return false;
    };
    map.contains_key("local-candidates")
}

pub fn check_project_view(graph: &ResolvedGraph, options: &GraphOptions) -> Result<usize, String> {
    let modules_path = options.project_root.join(".calcit/modules");
    let mut issues = 0;
    for module in graph.modules.values() {
        let folder = module_folder(&module.repository)?;
        let link = modules_path.join(folder);
        if fs::symlink_metadata(&link).is_err() {
            println!("{}", format!("- {} is not linked", module.repository).red());
            issues += 1;
            continue;
        }
        let actual = fs::canonicalize(&link)
            .map_err(|e| format!("failed to resolve {}: {e}", link.display()))?;
        let expected_target = if options.no_build {
            module.source.clone()
        } else {
            expected_link_target(module, &options.project_root)?
        };
        if !expected_target.exists() {
            println!(
        "{}",
        format!(
          "! {} has no native realization for the current ABI/toolchain; run caps to build it",
          module.repository
        )
        .yellow()
      );
            issues += 1;
            continue;
        }
        let expected = fs::canonicalize(&expected_target)
            .map_err(|e| format!("failed to resolve {}: {e}", expected_target.display()))?;
        if actual != expected {
            let mode = if fs::symlink_metadata(&link)
                .map(|metadata| metadata.file_type().is_symlink())
                .unwrap_or(false)
            {
                "link"
            } else {
                "copy"
            };
            println!(
                "{}",
                format!(
                    "! {} uses a non-shared {mode} at {}, expected {}",
                    module.repository,
                    actual.display(),
                    expected.display()
                )
                .yellow()
            );
            issues += 1;
        } else if let Some(candidate) = &module.local_candidate {
            println!(
                "{}",
                format!(
                    "√ {} at local candidate ({})",
                    module.repository,
                    candidate.summary()
                )
                .yellow()
            );
        } else {
            println!(
                "{}",
                format!("√ {} at {}", module.repository, module.reference).dimmed()
            );
        }
    }
    if issues > 0
        && options.local_overrides.is_empty()
        && caps_state_has_local_candidates(&options.project_root)
    {
        eprintln!(
            "note: .calcit/caps-state.cirru records active local candidate override(s); pass the same --override flag(s) to inspect the candidate view or run `caps reset` to restore the published view"
        );
    }
    Ok(issues)
}

pub fn resolve_verify_target_requirement(
    target: Option<&str>,
    world: Option<&str>,
) -> Result<Option<String>, String> {
    match (target, world) {
        (Some(_), Some(_)) => {
            Err("caps verify: pass either `--target` or `--world`, not both".to_owned())
        }
        (Some(raw), None) => match raw {
            "browser" | "node" | "native" | "wasm" => Ok(Some(raw.to_owned())),
            other => Err(format!(
                "caps verify: unsupported `--target` `{other}`; expected browser, node, native, or wasm"
            )),
        },
        (None, Some(raw)) => match raw {
            "command" | "http" | "realtime" => Ok(Some(format!("wasi/{raw}"))),
            other => Err(format!(
                "caps verify: unsupported `--world` `{other}`; expected command, http, or realtime"
            )),
        },
        (None, None) => Ok(None),
    }
}

const VALID_MODULE_TARGETS: &[&str] = &[
    "browser",
    "node",
    "native",
    "wasm",
    "wasi/command",
    "wasi/http",
    "wasi/realtime",
];

pub fn module_targets_support(declared: Option<&[String]>, required: &str) -> bool {
    let Some(declared) = declared else {
        return true;
    };
    declared.iter().any(|item| item == required)
        || (required.starts_with("wasi/") && declared.iter().any(|item| item == "wasm"))
}

fn parse_module_declared_targets(snapshot_path: &Path) -> Result<Option<Vec<String>>, String> {
    if !snapshot_path.exists() {
        return Ok(None);
    }
    let content = fs::read_to_string(snapshot_path)
        .map_err(|e| format!("failed to read {}: {e}", snapshot_path.display()))?;
    let parsed = cirru_edn::parse(&content)
        .map_err(|e| format!("failed to parse {}: {e}", snapshot_path.display()))?;
    let map = parsed
        .view_map()
        .map_err(|e| format!("invalid snapshot root in {}: {e}", snapshot_path.display()))?;
    if !map.contains_key("targets") {
        return Ok(None);
    }
    let raw = map.get_or_nil("targets");
    let list = raw.view_list().map_err(|e| {
        format!(
            "invalid `:targets` in {}: expected list of target tags ({e})",
            snapshot_path.display()
        )
    })?;
    if list.is_empty() {
        return Err(format!(
            "invalid `:targets` in {}: list cannot be empty; omit `:targets` for unrestricted modules",
            snapshot_path.display()
        ));
    }
    let mut targets = Vec::with_capacity(list.len());
    for item in list.iter() {
        match item {
            Edn::Tag(tag) => {
                let name = tag.ref_str();
                if !VALID_MODULE_TARGETS.contains(&name) {
                    return Err(format!(
                        "invalid `:targets` entry in {}: unsupported target `:{name}`; expected one of {}",
                        snapshot_path.display(),
                        VALID_MODULE_TARGETS.join(", ")
                    ));
                }
                if targets.iter().any(|existing: &String| existing == name) {
                    return Err(format!(
                        "invalid `:targets` entry in {}: duplicate target `:{name}`",
                        snapshot_path.display()
                    ));
                }
                targets.push(name.to_owned());
            }
            other => {
                return Err(format!(
                    "invalid `:targets` entry in {}: expected tag, got {other}",
                    snapshot_path.display()
                ));
            }
        }
    }
    Ok(Some(targets))
}

/// Verify that every resolved module declaring `:targets` in its `calcit.cirru`
/// supports the requested execution target or WASI world.
pub fn verify_module_targets(graph: &ResolvedGraph, required: &str) -> Result<usize, String> {
    let mut issues = 0;
    for module in graph.modules.values() {
        let snapshot_path = module.source.join("calcit.cirru");
        let declared = parse_module_declared_targets(&snapshot_path)?;
        if !module_targets_support(declared.as_deref(), required) {
            let rendered = declared
                .unwrap_or_default()
                .iter()
                .map(|target| format!(":{target}"))
                .collect::<Vec<_>>()
                .join(", ");
            println!(
                "{}",
                format!(
                    "! {} declares `:targets` [{}], which does not support `:{required}`",
                    module.repository, rendered
                )
                .red()
            );
            issues += 1;
        }
    }
    Ok(issues)
}

pub fn verify_project_view(graph: &ResolvedGraph, options: &GraphOptions) -> Result<usize, String> {
    let modules_path = options.project_root.join(".calcit/modules");
    let mut issues = 0;
    let mut local_candidate_count = 0;
    for module in graph.modules.values() {
        if let Some(candidate) = &module.local_candidate {
            local_candidate_count += 1;
            println!(
                "{}",
                format!(
                    "candidate: {} ({}; local candidate, not an immutable store revision)",
                    module.repository,
                    candidate.summary()
                )
                .yellow()
            );
        } else {
            let repo = GitRepo {
                dir: module.source.clone(),
            };
            let commit = repo
                .head_commit()
                .map_err(|e| format!("failed to inspect {}: {e}", module.source.display()))?;
            if commit != module.commit {
                println!(
                    "{}",
                    format!(
                        "! {} store commit is {commit}, expected {}",
                        module.repository, module.commit
                    )
                    .red()
                );
                issues += 1;
            }
            let changes = repo
                .status_porcelain()
                .map_err(|e| format!("failed to inspect {}: {e}", module.source.display()))?;
            if !changes.is_empty() {
                println!(
                    "{}",
                    format!(
                        "! {} immutable source has local changes: {}",
                        module.repository,
                        changes.join(", ")
                    )
                    .red()
                );
                issues += 1;
            }
        }
        let expected_target = if options.no_build {
            module.source.clone()
        } else {
            expected_link_target(module, &options.project_root)?
        };
        let link = modules_path.join(module_folder(&module.repository)?);
        if fs::symlink_metadata(&link).is_err() {
            println!("{}", format!("- {} is not linked", module.repository).red());
            issues += 1;
            continue;
        }
        let actual = fs::canonicalize(&link)
            .map_err(|e| format!("failed to resolve {}: {e}", link.display()))?;
        if !expected_target.exists() {
            println!(
        "{}",
        format!(
          "! {} has no native realization for the current ABI/toolchain; run caps to build it",
          module.repository
        )
        .red()
      );
            issues += 1;
            continue;
        }
        let expected = fs::canonicalize(&expected_target)
            .map_err(|e| format!("failed to resolve {}: {e}", expected_target.display()))?;
        if actual != expected {
            println!(
                "{}",
                format!(
                    "! {} points to {}, expected {}",
                    module.repository,
                    actual.display(),
                    expected.display()
                )
                .red()
            );
            issues += 1;
        }
        if expected_target != module.source {
            let native_libraries = if module.local_candidate.is_some() {
                collect_native_artifacts(&expected_target).map(|artifacts| {
                    artifacts
                        .keys()
                        .map(|relative_path| expected_target.join(relative_path))
                        .collect::<Vec<_>>()
                })
            } else {
                verify_native_receipt(module, &expected_target)
            };
            match native_libraries {
                Err(error) => {
                    println!(
                        "{}",
                        format!("! {} native receipt is invalid: {error}", module.repository).red()
                    );
                    issues += 1;
                }
                Ok(libraries) => {
                    let extension = match std::env::consts::OS {
                        "macos" => "dylib",
                        "windows" => "dll",
                        _ => "so",
                    };
                    let libraries = libraries
                        .into_iter()
                        .filter(|path| path.extension().is_some_and(|value| value == extension))
                        .collect::<Vec<_>>();
                    if libraries.is_empty() {
                        println!(
                            "{}",
                            format!(
                                "! {} has no .{extension} library under dylibs/",
                                module.repository
                            )
                            .red()
                        );
                        issues += 1;
                    }
                    for library in libraries {
                        let output =
                            Command::new(std::env::current_exe().map_err(|e| e.to_string())?)
                                .arg("__verify-native")
                                .arg(&library)
                                .output()
                                .map_err(|e| {
                                    format!(
                                        "failed to start native verifier for {}: {e}",
                                        library.display()
                                    )
                                })?;
                        if !output.status.success() {
                            println!(
                                "{}",
                                format!(
                                    "! {} failed native verification for {}: {}",
                                    module.repository,
                                    library.display(),
                                    String::from_utf8_lossy(&output.stderr).trim()
                                )
                                .red()
                            );
                            issues += 1;
                        }
                    }
                }
            }
        }
    }
    if issues > 0
        && options.local_overrides.is_empty()
        && caps_state_has_local_candidates(&options.project_root)
    {
        eprintln!(
            "note: .calcit/caps-state.cirru records active local candidate override(s); pass the same --override flag(s) to verify the candidate view or run `caps reset` to restore the published view"
        );
    }
    if issues == 0 {
        if local_candidate_count > 0 {
            println!(
                "verified {} module(s) (including {} local candidate override(s); not a release-grade immutable store verification)",
                graph.modules.len(),
                local_candidate_count
            );
        } else {
            println!("verified {} module(s)", graph.modules.len());
        }
    }
    Ok(issues)
}

pub fn verify_native_library(path: &Path) -> Result<(), String> {
    type VersionFn = unsafe extern "C" fn() -> u32;
    let library = unsafe { libloading::Library::new(path) }
        .map_err(|e| format!("failed to load {}: {e}", path.display()))?;
    let mut advertised = vec![];
    for (name, symbol, expected) in [
        (
            "buffer",
            calcit_native_ffi::BUFFER_PROTOCOL_VERSION_SYMBOL,
            calcit_native_ffi::BUFFER_PROTOCOL_VERSION,
        ),
        (
            "async",
            calcit_native_ffi::ASYNC_PROTOCOL_VERSION_SYMBOL,
            calcit_native_ffi::ASYNC_PROTOCOL_VERSION,
        ),
        (
            "resource",
            calcit_native_ffi::RESOURCE_PROTOCOL_VERSION_SYMBOL,
            calcit_native_ffi::RESOURCE_PROTOCOL_VERSION,
        ),
    ] {
        let Ok(version) = (unsafe { library.get::<VersionFn>(symbol) }) else {
            continue;
        };
        let actual = unsafe { version() };
        if actual != expected {
            return Err(format!(
                "FFI {name} protocol mismatch in {}: found {actual}, expected {expected}",
                path.display()
            ));
        }
        advertised.push(name);
    }
    if advertised.is_empty() {
        return Err(format!(
            "{} does not advertise a supported C-safe FFI protocol; expected `calcit_ffi_buffer_version` or `calcit_ffi_async_version`",
            path.display()
        ));
    }
    if advertised.contains(&"buffer")
        && unsafe {
            library.get::<calcit_native_ffi::BufferFreeFn>(calcit_native_ffi::BUFFER_FREE_SYMBOL)
        }
        .is_err()
    {
        return Err(format!(
            "{} advertises C-safe buffer protocol but is missing `calcit_ffi_buffer_free`",
            path.display(),
        ));
    }
    if advertised.contains(&"resource")
        && unsafe {
            library.get::<calcit_native_ffi::ResourceReleaseV1>(
                calcit_native_ffi::RESOURCE_RELEASE_SYMBOL,
            )
        }
        .is_err()
    {
        return Err(format!(
            "{} advertises C-safe resource protocol but is missing `calcit_ffi_resource_release_v1`",
            path.display(),
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn create_dir_link(target: &Path, link: &Path) -> Result<ProjectModuleMode, String> {
    std::os::unix::fs::symlink(target, link)
        .map(|_| ProjectModuleMode::Link)
        .map_err(|e| {
            format!(
                "failed to link {} -> {}: {e}",
                link.display(),
                target.display()
            )
        })
}

#[cfg(windows)]
fn create_dir_link(target: &Path, link: &Path) -> Result<ProjectModuleMode, String> {
    let junction = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output();
    if let Ok(output) = junction
        && output.status.success()
    {
        return Ok(ProjectModuleMode::Link);
    }

    match std::os::windows::fs::symlink_dir(target, link) {
    Ok(()) => Ok(ProjectModuleMode::Link),
    Err(link_error) => copy_tree(target, link).map(|_| ProjectModuleMode::Copy).map_err(|copy_error| {
      format!(
        "failed to create junction or directory symlink {} -> {} ({link_error}); copy fallback also failed: {copy_error}",
        link.display(),
        target.display()
      )
    }),
  }
}

fn write_state(
    graph: &ResolvedGraph,
    view_modes: &BTreeMap<String, ProjectModuleMode>,
    state_path: &Path,
) -> Result<(), String> {
    let mut root = EdnMapView::default();
    let mut modules = EdnMapView::default();
    let mut local_candidates = EdnMapView::default();
    for (repository, module) in &graph.modules {
        let mut info = EdnMapView::default();
        info.insert(Edn::tag("ref"), Edn::str(module.reference.as_str()));
        info.insert(Edn::tag("commit"), Edn::str(module.commit.as_str()));
        info.insert(
            Edn::tag("path"),
            Edn::str(module.link_target.to_string_lossy().as_ref()),
        );
        if let Some(candidate) = &module.local_candidate {
            info.insert(Edn::tag("source-kind"), Edn::tag("local-candidate"));
            info.insert(
                Edn::tag("declared-ref"),
                Edn::str(candidate.declared_reference.as_str()),
            );
            if let Some(dirty) = candidate.dirty {
                info.insert(Edn::tag("dirty"), Edn::Bool(dirty));
            }
            local_candidates.insert(
                Edn::str(repository.as_str()),
                Edn::str(candidate.path.to_string_lossy().as_ref()),
            );
        }
        if let Some(mode) = view_modes.get(repository) {
            info.insert(Edn::tag("view-mode"), Edn::str(mode.as_str()));
        }
        modules.insert(Edn::str(repository.as_str()), Edn::Map(info));
    }
    root.insert(Edn::tag("modules"), Edn::Map(modules));
    if !local_candidates.is_empty() {
        root.insert(Edn::tag("local-candidates"), Edn::Map(local_candidates));
    }
    root.insert(
        Edn::tag("warnings"),
        Edn::List(
            graph
                .warnings
                .iter()
                .map(|warning| Edn::str(warning.as_str()))
                .collect::<Vec<_>>()
                .into(),
        ),
    );
    let content = cirru_edn::format(&Edn::Map(root), false)?;
    let temp = state_path.with_extension(format!("cirru.{}.tmp", std::process::id()));
    fs::write(&temp, content).map_err(|e| format!("failed to write {}: {e}", temp.display()))?;
    fs::rename(&temp, state_path)
        .map_err(|e| format!("failed to activate {}: {e}", state_path.display()))
}

fn prepare_native_realization(
    module: &ResolvedModule,
    options: &GraphOptions,
) -> Result<PathBuf, String> {
    if !module.source.join("build.sh").exists() {
        return Ok(module.source.clone());
    }
    let realization = expected_link_target(module, &options.project_root)?;
    let build_key = realization
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("unknown");
    let is_local = module.local_candidate.is_some();
    let receipt = realization.join(".calcit-native.cirru");
    if !is_local && receipt.exists() {
        verify_native_receipt(module, &realization)?;
        return Ok(realization);
    }
    let realization_parent = realization
        .parent()
        .ok_or_else(|| format!("invalid native realization path {}", realization.display()))?;
    fs::create_dir_all(realization_parent)
        .map_err(|e| format!("failed to create {}: {e}", realization_parent.display()))?;
    let temp = realization_parent.join(format!(
        ".tmp-native-{}-{}",
        std::process::id(),
        module_folder(&module.repository)?
    ));
    if temp.exists() {
        fs::remove_dir_all(&temp)
            .map_err(|e| format!("failed to clean {}: {e}", temp.display()))?;
    }
    copy_tree(&module.source, &temp)?;
    eprintln!(
        "building native module {}@{} ({}) with {}",
        module.repository,
        module.reference,
        module.commit,
        temp.join("build.sh").display()
    );
    call_build_script(&temp)?;
    let dylibs = temp.join("dylibs");
    if !dylibs.exists()
        || fs::read_dir(&dylibs)
            .map_err(|e| e.to_string())?
            .next()
            .is_none()
    {
        return Err(format!(
            "native module {} did not produce files under dylibs/",
            module.repository
        ));
    }
    if is_local {
        if realization.exists() {
            fs::remove_dir_all(&realization)
                .map_err(|e| format!("failed to clean {}: {e}", realization.display()))?;
        }
        fs::rename(&temp, &realization)
            .map_err(|e| format!("failed to store local native realization: {e}"))?;
        return Ok(realization);
    }
    write_native_receipt(module, &temp, build_key)?;
    if realization.exists() {
        fs::remove_dir_all(&temp)
            .map_err(|e| format!("failed to clean {}: {e}", temp.display()))?;
    } else if let Err(error) = fs::rename(&temp, &realization) {
        if realization.exists() {
            fs::remove_dir_all(&temp).map_err(|e| {
                format!(
                    "failed to clean {} after concurrent native build: {e}",
                    temp.display()
                )
            })?;
        } else {
            return Err(format!("failed to store native realization: {error}"));
        }
    }
    Ok(realization)
}

fn expected_link_target(module: &ResolvedModule, project_root: &Path) -> Result<PathBuf, String> {
    if !module.source.join("build.sh").exists() {
        return Ok(module.source.clone());
    }
    let target = rust_target_identity();
    let build_input = format!(
        "{target}\nffi-buffer={}\nffi-async={}\nffi-resource={}\ncommit={}",
        calcit_native_ffi::BUFFER_PROTOCOL_VERSION,
        calcit_native_ffi::ASYNC_PROTOCOL_VERSION,
        calcit_native_ffi::RESOURCE_PROTOCOL_VERSION,
        module.commit
    );
    let build_key = hex::encode(Md5::digest(build_input.as_bytes()));
    if module.local_candidate.is_some() {
        let folder = module_folder(&module.repository)?;
        return Ok(project_root
            .join(".calcit/local-realizations")
            .join(format!("{folder}-{build_key}")));
    }
    let commit_root = module
        .source
        .parent()
        .ok_or_else(|| format!("invalid source path {}", module.source.display()))?;
    Ok(commit_root.join("realizations").join(build_key))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NativeArtifact {
    relative_path: String,
    size: u64,
    md5: String,
}

fn write_native_receipt(
    module: &ResolvedModule,
    realization: &Path,
    build_key: &str,
) -> Result<(), String> {
    let artifacts = collect_native_artifacts(realization)?;
    let mut receipt = EdnMapView::default();
    receipt.insert(Edn::tag("module"), Edn::str(module.repository.as_str()));
    receipt.insert(Edn::tag("commit"), Edn::str(module.commit.as_str()));
    receipt.insert(
        Edn::tag("ffi-buffer"),
        Edn::str(calcit_native_ffi::BUFFER_PROTOCOL_VERSION.to_string()),
    );
    receipt.insert(
        Edn::tag("ffi-async"),
        Edn::str(calcit_native_ffi::ASYNC_PROTOCOL_VERSION.to_string()),
    );
    receipt.insert(
        Edn::tag("ffi-resource"),
        Edn::str(calcit_native_ffi::RESOURCE_PROTOCOL_VERSION.to_string()),
    );
    receipt.insert(Edn::tag("build-key"), Edn::str(build_key));
    receipt.insert(
        Edn::tag("artifacts"),
        Edn::List(
            artifacts
                .values()
                .map(|artifact| {
                    Edn::map_from_iter([
                        (Edn::tag("path"), Edn::str(artifact.relative_path.as_str())),
                        (Edn::tag("size"), Edn::Number(artifact.size as f64)),
                        (Edn::tag("md5"), Edn::str(artifact.md5.as_str())),
                    ])
                })
                .collect::<Vec<_>>()
                .into(),
        ),
    );
    let content = cirru_edn::format(&Edn::Map(receipt), false)?;
    fs::write(realization.join(".calcit-native.cirru"), content)
        .map_err(|e| format!("failed to write native receipt: {e}"))
}

fn verify_native_receipt(
    module: &ResolvedModule,
    realization: &Path,
) -> Result<Vec<PathBuf>, String> {
    let receipt_path = realization.join(".calcit-native.cirru");
    let content = fs::read_to_string(&receipt_path)
        .map_err(|e| format!("failed to read {}: {e}", receipt_path.display()))?;
    let receipt = cirru_edn::parse(&content)
        .map_err(|e| format!("failed to parse {}: {e}", receipt_path.display()))?
        .view_map()?;
    let expected_build_key = realization
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("unknown");
    let buffer_version = calcit_native_ffi::BUFFER_PROTOCOL_VERSION.to_string();
    let async_version = calcit_native_ffi::ASYNC_PROTOCOL_VERSION.to_string();
    let resource_version = calcit_native_ffi::RESOURCE_PROTOCOL_VERSION.to_string();
    for (key, expected) in [
        ("module", module.repository.as_str()),
        ("commit", module.commit.as_str()),
        ("ffi-buffer", buffer_version.as_str()),
        ("ffi-async", async_version.as_str()),
        ("ffi-resource", resource_version.as_str()),
        ("build-key", expected_build_key),
    ] {
        let actual = receipt
            .tag_get(key)
            .ok_or_else(|| format!("receipt is missing :{key}"))?
            .read_string()?;
        if actual != expected {
            return Err(format!(
                "receipt :{key} is {actual:?}, expected {expected:?}"
            ));
        }
    }

    let declared = receipt
        .tag_get("artifacts")
        .ok_or_else(|| "receipt is missing :artifacts".to_string())?
        .view_list()?
        .0
        .iter()
        .map(native_artifact_from_edn)
        .collect::<Result<Vec<_>, _>>()?;
    let declared = declared
        .into_iter()
        .map(|artifact| {
            if !is_safe_artifact_path(&artifact.relative_path) {
                return Err(format!(
                    "receipt artifact path {:?} is not a safe relative dylibs path",
                    artifact.relative_path
                ));
            }
            Ok((artifact.relative_path.clone(), artifact))
        })
        .collect::<Result<BTreeMap<_, _>, String>>()?;
    if declared.len()
        != receipt
            .tag_get("artifacts")
            .expect("artifacts was read above")
            .view_list()?
            .0
            .len()
    {
        return Err("receipt has duplicate artifact paths".to_string());
    }
    let actual = collect_native_artifacts(realization)?;
    if actual != declared {
        return Err("receipt artifacts do not match the current dylibs contents".to_string());
    }
    Ok(actual
        .keys()
        .map(|relative_path| realization.join(relative_path))
        .collect())
}

fn native_artifact_from_edn(value: &Edn) -> Result<NativeArtifact, String> {
    let map = value.view_map()?;
    let relative_path = map
        .tag_get("path")
        .ok_or_else(|| "receipt artifact is missing :path".to_string())?
        .read_string()?;
    let size = map
        .tag_get("size")
        .ok_or_else(|| "receipt artifact is missing :size".to_string())?
        .read_number()?;
    if size < 0.0 || size.fract().abs() > f64::EPSILON || size > u64::MAX as f64 {
        return Err(format!(
            "receipt artifact size must be a non-negative integer, got {size}"
        ));
    }
    let md5 = map
        .tag_get("md5")
        .ok_or_else(|| "receipt artifact is missing :md5".to_string())?
        .read_string()?;
    if md5.len() != 32 || !md5.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!("receipt artifact md5 is invalid: {md5:?}"));
    }
    Ok(NativeArtifact {
        relative_path,
        size: size as u64,
        md5: md5.to_ascii_lowercase(),
    })
}

fn is_safe_artifact_path(value: &str) -> bool {
    let path = Path::new(value);
    !path.is_absolute()
        && path.starts_with("dylibs")
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn collect_native_artifacts(
    realization: &Path,
) -> Result<BTreeMap<String, NativeArtifact>, String> {
    let root = fs::canonicalize(realization)
        .map_err(|e| format!("failed to resolve {}: {e}", realization.display()))?;
    let dylibs = realization.join("dylibs");
    let dylibs_metadata = fs::symlink_metadata(&dylibs)
        .map_err(|e| format!("native realization is missing {}: {e}", dylibs.display()))?;
    if !dylibs_metadata.is_dir() || dylibs_metadata.file_type().is_symlink() {
        return Err(format!(
            "{} must be a real directory, not a symlink",
            dylibs.display()
        ));
    }
    let mut artifacts = BTreeMap::new();
    collect_native_artifact_dir(realization, &root, &dylibs, &mut artifacts)?;
    if artifacts.is_empty() {
        return Err(format!(
            "native realization has no artifacts under {}",
            dylibs.display()
        ));
    }
    Ok(artifacts)
}

fn collect_native_artifact_dir(
    realization: &Path,
    canonical_root: &Path,
    directory: &Path,
    artifacts: &mut BTreeMap<String, NativeArtifact>,
) -> Result<(), String> {
    for entry in fs::read_dir(directory)
        .map_err(|e| format!("failed to read {}: {e}", directory.display()))?
    {
        let entry = entry.map_err(|e| format!("failed to read native artifact entry: {e}"))?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .map_err(|e| format!("failed to inspect {}: {e}", path.display()))?;
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "native artifact {} must not be a symlink",
                path.display()
            ));
        }
        if metadata.is_dir() {
            collect_native_artifact_dir(realization, canonical_root, &path, artifacts)?;
        } else if metadata.is_file() {
            let canonical_path = fs::canonicalize(&path)
                .map_err(|e| format!("failed to resolve {}: {e}", path.display()))?;
            if !canonical_path.starts_with(canonical_root) {
                return Err(format!(
                    "native artifact {} escapes {}",
                    path.display(),
                    realization.display()
                ));
            }
            let relative_path = path
                .strip_prefix(realization)
                .map_err(|e| {
                    format!(
                        "failed to make artifact path relative for {}: {e}",
                        path.display()
                    )
                })?
                .to_string_lossy()
                .replace('\\', "/");
            let content =
                fs::read(&path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
            artifacts.insert(
                relative_path.clone(),
                NativeArtifact {
                    relative_path,
                    size: metadata.len(),
                    md5: hex::encode(Md5::digest(&content)),
                },
            );
        } else {
            return Err(format!(
                "native artifact {} has an unsupported file type",
                path.display()
            ));
        }
    }
    Ok(())
}

fn rust_target_identity() -> String {
    Command::new("rustc")
        .arg("-vV")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).replace('\n', "-"))
        .unwrap_or_else(|| format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH))
}

fn copy_tree(source: &Path, target: &Path) -> Result<(), String> {
    fs::create_dir_all(target)
        .map_err(|e| format!("failed to create {}: {e}", target.display()))?;
    for entry in
        fs::read_dir(source).map_err(|e| format!("failed to read {}: {e}", source.display()))?
    {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry.file_name() == ".git" || entry.file_name() == "target" {
            continue;
        }
        let source_path = entry.path();
        let target_path = target.join(entry.file_name());
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        if kind.is_dir() {
            copy_tree(&source_path, &target_path)?;
        } else if kind.is_file() {
            fs::copy(&source_path, &target_path).map_err(|e| {
                format!(
                    "failed to copy {} to {}: {e}",
                    source_path.display(),
                    target_path.display()
                )
            })?;
        } else if kind.is_symlink() {
            return Err(format!(
                "native module source contains unsupported symlink {}; replace it with a regular file or directory",
                source_path.display()
            ));
        } else {
            return Err(format!(
                "native module source contains unsupported file type at {}",
                source_path.display()
            ));
        }
    }
    Ok(())
}

pub fn print_warnings(graph: &ResolvedGraph) {
    for note in &graph.notes {
        eprintln!("{}", note.dimmed());
    }
    for warning in &graph.warnings {
        eprintln!("{}", warning.yellow());
    }
}

pub fn print_tree(graph: &ResolvedGraph) {
    println!("root");
    let mut seen = BTreeSet::new();
    for (index, repository) in graph.root.keys().enumerate() {
        let last = index + 1 == graph.root.len();
        print_tree_module(graph, repository, "", last, &mut seen);
    }
}

fn print_tree_module(
    graph: &ResolvedGraph,
    repository: &str,
    prefix: &str,
    last: bool,
    seen: &mut BTreeSet<String>,
) {
    let branch = if last { "└─" } else { "├─" };
    let Some(module) = graph.modules.get(repository) else {
        println!("{prefix}{branch} {repository} (missing)");
        return;
    };
    let repeated = !seen.insert(repository.to_string());
    if let Some(candidate) = &module.local_candidate {
        println!(
            "{prefix}{branch} {}@local [{}]{}",
            repository,
            candidate.summary(),
            if repeated { " (*)" } else { "" }
        );
    } else {
        println!(
            "{prefix}{branch} {}@{}{}",
            repository,
            module.reference,
            if repeated { " (*)" } else { "" }
        );
    }
    if repeated {
        return;
    }
    let next_prefix = format!("{prefix}{}", if last { "   " } else { "│  " });
    for (index, dependency) in module.dependencies.keys().enumerate() {
        print_tree_module(
            graph,
            dependency,
            &next_prefix,
            index + 1 == module.dependencies.len(),
            seen,
        );
    }
}

pub fn print_why(graph: &ResolvedGraph, target: &str) -> Result<(), String> {
    let Some(module) = graph.modules.get(target) else {
        return Err(format!(
            "module {target} is not in the resolved dependency graph"
        ));
    };
    for root in graph.root.keys() {
        if let Some(path) = shortest_path(graph, root, target) {
            println!("{}", path.join(" -> "));
        }
    }
    if let Some(candidate) = &module.local_candidate {
        println!("candidate:");
        println!("  source: local ({})", candidate.path.display());
        println!("  replaces: {}", candidate.declared_reference);
        println!("  commit: {}", candidate.commit_label());
        println!("  status: {}", candidate.status_label());
    }
    if let Some(requests) = graph.requests.get(target) {
        println!("requests:");
        for request in requests {
            println!(
                "  {} by {}",
                request.reference,
                request.requested_by.as_deref().unwrap_or("root")
            );
        }
    }
    Ok(())
}

fn shortest_path(graph: &ResolvedGraph, root: &str, target: &str) -> Option<Vec<String>> {
    let mut queue = std::collections::VecDeque::from([vec![root.to_string()]]);
    let mut seen = BTreeSet::new();
    while let Some(path) = queue.pop_front() {
        let current = path.last()?;
        if current == target {
            return Some(path);
        }
        if !seen.insert(current.clone()) {
            continue;
        }
        if let Some(module) = graph.modules.get(current) {
            for child in module.dependencies.keys() {
                let mut next = path.clone();
                next.push(child.clone());
                queue.push_back(next);
            }
        }
    }
    None
}

fn sanitize(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '-'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        DependencyRequest, GraphOptions, RefKind, ResolvedGraph, ResolvedModule,
        clean_version_store, ensure_store_metadata, install_project_view_with, is_full_commit_hash,
        parse_tag_version, read_module_dependencies, select_reference, sorted_root_dependencies,
        verify_native_receipt, write_modules_agents, write_native_receipt,
    };
    use crate::PackageDeps;
    use std::collections::{BTreeSet, HashMap};
    use std::fs;
    use std::sync::{Arc, Barrier};

    fn request(reference: &str, requested_by: Option<&str>) -> DependencyRequest {
        DependencyRequest {
            reference: reference.to_string(),
            requested_by: requested_by.map(str::to_string),
        }
    }

    #[test]
    fn selects_highest_requested_semver() {
        let requests = BTreeSet::from([request("0.9.2", Some("a@1.0.0")), request("0.10.0", None)]);
        assert_eq!(
            select_reference("org/repo", &requests, Some(&"0.10.0".to_string())),
            Ok("0.10.0".to_string())
        );
        assert!(parse_tag_version("v1.2.3").is_some());
    }

    #[test]
    fn incomparable_refs_need_root_decision() {
        let requests = BTreeSet::from([
            request("main", Some("a@1.0.0")),
            request("next", Some("b@1.0.0")),
        ]);
        assert!(select_reference("org/repo", &requests, None).is_err());
        assert_eq!(
            select_reference("org/repo", &requests, Some(&"main".to_string())),
            Ok("main".to_string())
        );
    }

    #[test]
    fn published_tag_wins_over_transitive_branch() {
        let requests = BTreeSet::from([
            request("0.0.6", Some("stable@1.0.0")),
            request("main", Some("legacy@1.0.0")),
        ]);
        assert_eq!(
            select_reference("org/repo", &requests, None),
            Ok("0.0.6".to_string())
        );
    }

    #[test]
    fn root_includes_development_dependencies() {
        let deps = PackageDeps {
            version: None,
            calcit_version: None,
            dependencies: HashMap::from([(Arc::from("org/runtime"), Arc::from("1.0.0"))]),
            dev_dependencies: HashMap::from([(Arc::from("org/test"), Arc::from("main"))]),
            npm_dependencies: Default::default(),
            wasi_components: Default::default(),
        };
        let root = sorted_root_dependencies(&deps).unwrap();
        assert_eq!(root.get("org/runtime").map(String::as_str), Some("1.0.0"));
        assert_eq!(root.get("org/test").map(String::as_str), Some("main"));
    }

    #[test]
    fn transitive_module_excludes_development_dependencies() {
        let root =
            std::env::temp_dir().join(format!("calcit-caps-transitive-dev-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(
      root.join("deps.cirru"),
      "{} (:dependencies $ {} (|org/runtime |1.0.0)) (:dev-dependencies $ {} (|org/test |main))",
    )
    .unwrap();
        let dependencies = read_module_dependencies(&root).unwrap();
        assert_eq!(
            dependencies.get("org/runtime").map(String::as_str),
            Some("1.0.0")
        );
        assert!(!dependencies.contains_key("org/test"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn conflicting_root_dependency_groups_are_rejected() {
        let deps = PackageDeps {
            version: None,
            calcit_version: None,
            dependencies: HashMap::from([(Arc::from("org/shared"), Arc::from("1.0.0"))]),
            dev_dependencies: HashMap::from([(Arc::from("org/shared"), Arc::from("main"))]),
            npm_dependencies: Default::default(),
            wasi_components: Default::default(),
        };
        assert!(sorted_root_dependencies(&deps).is_err());
    }

    #[test]
    fn highest_published_tag_wins_over_lower_root_tag() {
        let requests = BTreeSet::from([
            request("0.16.32", None),
            request("0.16.67", Some("newer@1.0.0")),
            request("main", Some("legacy@1.0.0")),
        ]);
        assert_eq!(
            select_reference("org/repo", &requests, Some(&"0.16.32".to_string())),
            Ok("0.16.67".to_string())
        );
    }

    #[test]
    fn accepts_only_full_commit_hashes() {
        assert!(is_full_commit_hash(
            "0123456789abcdef0123456789abcdef01234567"
        ));
        assert!(!is_full_commit_hash("0123456789abcdef"));
        assert!(!is_full_commit_hash(
            "g123456789abcdef0123456789abcdef01234567"
        ));
    }

    #[test]
    fn native_receipt_rejects_changed_artifacts() {
        let root = std::env::temp_dir().join(format!("calcit-caps-receipt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let realization = root.join("build-key");
        let dylibs = realization.join("dylibs");
        fs::create_dir_all(&dylibs).unwrap();
        let library = dylibs.join("libdemo.so");
        fs::write(&library, b"first build").unwrap();
        let module = ResolvedModule {
            repository: "calcit-lang/demo".to_string(),
            reference: "0.1.0".to_string(),
            commit: "0123456789abcdef0123456789abcdef01234567".to_string(),
            kind: RefKind::Tag,
            source: root.join("source"),
            link_target: realization.clone(),
            dependencies: Default::default(),
            local_candidate: None,
        };
        write_native_receipt(&module, &realization, "build-key").unwrap();
        let receipt_content = fs::read_to_string(realization.join(".calcit-native.cirru")).unwrap();
        assert!(
            !receipt_content.contains("calcit-version"),
            "native receipt must not depend on calcit-version"
        );
        assert_eq!(
            verify_native_receipt(&module, &realization).unwrap(),
            vec![library.clone()]
        );
        fs::write(&library, b"modified build").unwrap();
        assert!(verify_native_receipt(&module, &realization).is_err());

        // Verify expected_link_target keys native realization on (target, ffi versions, commit) only.
        use md5::Digest;
        fs::create_dir_all(&module.source).unwrap();
        fs::write(module.source.join("build.sh"), "#!/bin/sh\n").unwrap();
        let expected_input = format!(
            "{}\nffi-buffer={}\nffi-async={}\nffi-resource={}\ncommit={}",
            super::rust_target_identity(),
            calcit_native_ffi::BUFFER_PROTOCOL_VERSION,
            calcit_native_ffi::ASYNC_PROTOCOL_VERSION,
            calcit_native_ffi::RESOURCE_PROTOCOL_VERSION,
            module.commit
        );
        let expected_key = hex::encode(md5::Md5::digest(expected_input.as_bytes()));
        let target_path = super::expected_link_target(&module, &root).unwrap();
        assert_eq!(
            target_path,
            root.join("realizations").join(&expected_key),
            "native realization cache key must exclude calcit_version"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn npm_dependency_conflicts_and_readonly_node_modules_verification() {
        use super::{
            check_npm_dependency_conflicts, npm_version_reqs_compatible, verify_npm_dependencies,
        };
        use semver::VersionReq;
        use std::collections::BTreeMap;
        use std::path::PathBuf;

        let compat = |a: &str, b: &str| {
            npm_version_reqs_compatible(&[
                VersionReq::parse(a).unwrap(),
                VersionReq::parse(b).unwrap(),
            ])
        };
        assert!(compat("^15.0.0", "^15.2.0"));
        assert!(compat(">=1.0.0, <2.0.0", ">=1.5.0, <3.0.0"));
        assert!(compat("^15.0.0", "*"));
        assert!(!compat("^15.0.0", "^16.0.0"));
        assert!(!compat("~1.2.0", "~1.3.0"));
        assert!(!compat("=1.2.3", "=1.2.4"));
        assert!(!compat("^0.2.0", "^0.3.0"));
        assert!(!compat(">1.0.0", "<1.0.1"));

        let root =
            std::env::temp_dir().join(format!("calcit-caps-npm-deps-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let project_root = root.join("project");
        let mod_a = root.join("mod-a");
        let mod_b = root.join("mod-b");
        fs::create_dir_all(&project_root).unwrap();
        fs::create_dir_all(&mod_a).unwrap();
        fs::create_dir_all(&mod_b).unwrap();

        fs::write(
            mod_a.join("deps.cirru"),
            "{} (:dependencies $ {}) (:npm-dependencies $ {} (|marked |^15.0.0) (|@scope/ui |^2.0.0))\n",
        )
        .unwrap();
        fs::write(
            mod_b.join("deps.cirru"),
            "{} (:dependencies $ {}) (:npm-dependencies $ {} (|marked |^15.2.0))\n",
        )
        .unwrap();

        let make_mod = |repo: &str, dir: PathBuf| ResolvedModule {
            repository: repo.to_string(),
            reference: "0.1.0".to_string(),
            commit: "0123456789abcdef0123456789abcdef01234567".to_string(),
            kind: RefKind::Tag,
            source: dir.clone(),
            link_target: dir,
            dependencies: BTreeMap::new(),
            local_candidate: None,
        };
        let graph = ResolvedGraph {
            root: BTreeMap::new(),
            modules: BTreeMap::from([
                (
                    "org/mod-a".to_string(),
                    make_mod("org/mod-a", mod_a.clone()),
                ),
                (
                    "org/mod-b".to_string(),
                    make_mod("org/mod-b", mod_b.clone()),
                ),
            ]),
            requests: BTreeMap::new(),
            warnings: vec![],
            notes: vec![],
        };
        let root_deps = PackageDeps {
            version: None,
            calcit_version: None,
            dependencies: Default::default(),
            dev_dependencies: Default::default(),
            npm_dependencies: BTreeMap::new(),
            wasi_components: BTreeMap::new(),
        };

        // Compatible requirements across modules pass conflict check
        assert!(check_npm_dependency_conflicts(&root_deps, &graph).is_ok());

        // Missing node_modules packages are reported as issues (2 missing packages)
        assert_eq!(
            verify_npm_dependencies(&root_deps, &graph, &project_root).unwrap(),
            2
        );

        // Install satisfying local node_modules manifests (read-only verification)
        fs::create_dir_all(project_root.join("node_modules/marked")).unwrap();
        fs::write(
            project_root.join("node_modules/marked/package.json"),
            r#"{"name":"marked","version":"15.4.0"}"#,
        )
        .unwrap();
        fs::create_dir_all(project_root.join("node_modules/@scope/ui")).unwrap();
        fs::write(
            project_root.join("node_modules/@scope/ui/package.json"),
            r#"{"name":"@scope/ui","version":"2.1.0"}"#,
        )
        .unwrap();
        assert_eq!(
            verify_npm_dependencies(&root_deps, &graph, &project_root).unwrap(),
            0
        );

        // Downgrading marked below mod-b's ^15.2.0 reports 1 issue
        fs::write(
            project_root.join("node_modules/marked/package.json"),
            r#"{"name":"marked","version":"15.1.0"}"#,
        )
        .unwrap();
        assert_eq!(
            verify_npm_dependencies(&root_deps, &graph, &project_root).unwrap(),
            1
        );

        // Incompatible requirement in mod-b (^16.0.0 vs mod-a's ^15.0.0) fails conflict check
        fs::write(
            mod_b.join("deps.cirru"),
            "{} (:dependencies $ {}) (:npm-dependencies $ {} (|marked |^16.0.0))\n",
        )
        .unwrap();
        let err = check_npm_dependency_conflicts(&root_deps, &graph).unwrap_err();
        assert!(err.contains("marked"), "unexpected error: {err}");
        assert!(err.contains("org/mod-a"), "unexpected error: {err}");
        assert!(err.contains("org/mod-b"), "unexpected error: {err}");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn wasi_components_verification_and_conflict_detection() {
        use super::{
            WASM_COMPONENT_HEADER, WASM_CORE_MODULE_HEADER, check_wasi_component_conflicts,
            verify_wasi_components,
        };
        use crate::WasiComponentSpec;
        use sha2::{Digest as _, Sha256};
        use std::collections::BTreeMap;
        use std::path::PathBuf;

        let root = std::env::temp_dir().join(format!(
            "calcit-caps-wasi-components-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let project_root = root.join("project");
        let mod_a = root.join("mod-a");
        let mod_b = root.join("mod-b");
        fs::create_dir_all(project_root.join("components")).unwrap();
        fs::create_dir_all(project_root.join("wit")).unwrap();
        fs::create_dir_all(mod_a.join("components")).unwrap();
        fs::create_dir_all(mod_a.join("wit")).unwrap();
        fs::create_dir_all(mod_b.join("components")).unwrap();

        let mut valid_component_bytes = WASM_COMPONENT_HEADER.to_vec();
        valid_component_bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        let valid_sha256 = hex::encode(Sha256::digest(&valid_component_bytes));

        let root_wasm = project_root.join("components/root-helper.wasm");
        fs::write(&root_wasm, &valid_component_bytes).unwrap();
        let mod_a_wasm = mod_a.join("components/calcit-markdown.wasm");
        fs::write(&mod_a_wasm, &valid_component_bytes).unwrap();

        fs::write(
            mod_a.join("deps.cirru"),
            format!(
                r#"{{}} (:dependencies $ {{}})
  :wasi-components $ {{}}
    |calcit:markdown/render@0.1.0 $ {{}}
      :wit |wit/
      :component |components/calcit-markdown.wasm
      :sha256 |{}
      :capabilities $ #{{}} :pure
"#,
                valid_sha256.to_ascii_uppercase()
            ),
        )
        .unwrap();
        fs::write(mod_b.join("deps.cirru"), "{} (:dependencies $ {})\n").unwrap();

        let make_mod = |repo: &str, dir: PathBuf| ResolvedModule {
            repository: repo.to_string(),
            reference: "0.1.0".to_string(),
            commit: "0123456789abcdef0123456789abcdef01234567".to_string(),
            kind: RefKind::Tag,
            source: dir.clone(),
            link_target: dir,
            dependencies: BTreeMap::new(),
            local_candidate: None,
        };
        let graph = ResolvedGraph {
            root: BTreeMap::new(),
            modules: BTreeMap::from([
                (
                    "org/mod-a".to_string(),
                    make_mod("org/mod-a", mod_a.clone()),
                ),
                (
                    "org/mod-b".to_string(),
                    make_mod("org/mod-b", mod_b.clone()),
                ),
            ]),
            requests: BTreeMap::new(),
            warnings: vec![],
            notes: vec![],
        };
        let root_deps = PackageDeps {
            version: None,
            calcit_version: None,
            dependencies: Default::default(),
            dev_dependencies: Default::default(),
            npm_dependencies: BTreeMap::new(),
            wasi_components: BTreeMap::from([(
                "calcit:root/helper@0.1.0".to_string(),
                WasiComponentSpec {
                    component: "components/root-helper.wasm".to_string(),
                    wit: Some("wit/".to_string()),
                    sha256: Some(valid_sha256.clone()),
                    capabilities: BTreeSet::from(["pure".to_string()]),
                },
            )]),
        };

        // Valid root + module components pass conflict check and verification
        assert!(check_wasi_component_conflicts(&root_deps, &graph).is_ok());
        assert!(verify_wasi_components(&root_deps, &graph, &project_root).is_ok());

        // Core WebAssembly module header is explicitly rejected
        let mut core_module_bytes = WASM_CORE_MODULE_HEADER.to_vec();
        core_module_bytes.extend_from_slice(&[0x00, 0x00]);
        fs::write(&root_wasm, &core_module_bytes).unwrap();
        let err = verify_wasi_components(&root_deps, &graph, &project_root).unwrap_err();
        assert!(
            err.contains("raw core .wasm modules are not valid WASI Components"),
            "unexpected core module error: {err}"
        );

        // Non-wasm garbage header is rejected
        fs::write(&root_wasm, b"not-a-wasm-binary").unwrap();
        let err = verify_wasi_components(&root_deps, &graph, &project_root).unwrap_err();
        assert!(
            err.contains("does not start with a valid WebAssembly Component header"),
            "unexpected bad header error: {err}"
        );

        // SHA-256 mismatch reports expected and actual digests
        let mut altered_component = WASM_COMPONENT_HEADER.to_vec();
        altered_component.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        let actual_sha = hex::encode(Sha256::digest(&altered_component));
        fs::write(&root_wasm, &altered_component).unwrap();
        let err = verify_wasi_components(&root_deps, &graph, &project_root).unwrap_err();
        assert!(err.contains("SHA-256 mismatch"), "unexpected error: {err}");
        assert!(err.contains(&valid_sha256), "missing expected sha: {err}");
        assert!(err.contains(&actual_sha), "missing actual sha: {err}");

        // Restore valid component bytes and test missing :wit path
        fs::write(&root_wasm, &valid_component_bytes).unwrap();
        fs::remove_dir_all(project_root.join("wit")).unwrap();
        let err = verify_wasi_components(&root_deps, &graph, &project_root).unwrap_err();
        assert!(
            err.contains(":wit path does not exist"),
            "unexpected missing wit error: {err}"
        );
        fs::create_dir_all(project_root.join("wit")).unwrap();

        // Cross-module interface provider conflict fails naming both modules and interface
        fs::write(
            mod_b.join("deps.cirru"),
            r#"{} (:dependencies $ {})
  :wasi-components $ {}
    |calcit:markdown/render@0.1.0 $ {}
      :component |components/alt-markdown.wasm
"#,
        )
        .unwrap();
        let err = check_wasi_component_conflicts(&root_deps, &graph).unwrap_err();
        assert!(
            err.contains("calcit:markdown/render@0.1.0"),
            "missing interface in conflict error: {err}"
        );
        assert!(err.contains("org/mod-a"), "missing mod-a: {err}");
        assert!(err.contains("org/mod-b"), "missing mod-b: {err}");

        let verify_err = verify_wasi_components(&root_deps, &graph, &project_root).unwrap_err();
        assert!(verify_err.contains("org/mod-a") && verify_err.contains("org/mod-b"));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn clean_keeps_the_latest_semver_revision_for_each_module() {
        let root = std::env::temp_dir().join(format!("calcit-caps-clean-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let modules_dir = root.join("modules");
        for (commit, version) in [("old", "1.2.0"), ("new", "1.10.0")] {
            let revision = root.join("module-caches/git/org/demo").join(commit);
            fs::create_dir_all(revision.join("source")).unwrap();
            fs::write(
                revision.join("metadata.txt"),
                format!("repository = org/demo\nreference = {version}\ncommit = {commit}\n"),
            )
            .unwrap();
        }

        let cleanup = clean_version_store(&modules_dir).unwrap();
        assert_eq!(cleanup.modules, 1);
        assert_eq!(cleanup.kept, 1);
        assert_eq!(cleanup.removed, 1);
        assert!(!root.join("module-caches/git/org/demo/old").exists());
        assert!(root.join("module-caches/git/org/demo/new/source").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn clean_keeps_revisions_linked_by_registered_project_views() {
        let root =
            std::env::temp_dir().join(format!("calcit-caps-clean-linked-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let modules_dir = root.join("modules");
        let cache = root.join("module-caches/git/org/demo");
        for (commit, version) in [("old", "1.2.0"), ("new", "1.10.0")] {
            let revision = cache.join(commit);
            fs::create_dir_all(revision.join("source")).unwrap();
            fs::write(
                revision.join("metadata.txt"),
                format!("repository = org/demo\nreference = {version}\ncommit = {commit}\n"),
            )
            .unwrap();
        }
        let project = root.join("project");
        let project_modules = project.join(".calcit/modules");
        fs::create_dir_all(&project_modules).unwrap();
        std::os::unix::fs::symlink(cache.join("old/source"), project_modules.join("demo")).unwrap();
        let registry = root.join("module-caches/projects");
        fs::create_dir_all(&registry).unwrap();
        fs::write(
            registry.join("project.path"),
            format!("{}\n", project.display()),
        )
        .unwrap();

        let cleanup = clean_version_store(&modules_dir).unwrap();
        assert_eq!(cleanup.modules, 1);
        assert_eq!(cleanup.kept, 2);
        assert_eq!(cleanup.removed, 0);
        assert!(cache.join("old/source").exists());
        assert!(cache.join("new/source").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn store_metadata_retains_the_highest_observed_semver_reference() {
        let root =
            std::env::temp_dir().join(format!("calcit-caps-metadata-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let source = root.join("revision/source");
        fs::create_dir_all(&source).unwrap();

        ensure_store_metadata(&source, "org/demo", "main", "same-commit").unwrap();
        ensure_store_metadata(&source, "org/demo", "1.10.0", "same-commit").unwrap();
        ensure_store_metadata(&source, "org/demo", "1.2.0", "same-commit").unwrap();

        let metadata = fs::read_to_string(root.join("revision/metadata.txt")).unwrap();
        assert!(metadata.contains("reference = 1.10.0"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn concurrent_store_metadata_updates_retain_the_highest_semver_reference() {
        let root = std::env::temp_dir().join(format!(
            "calcit-caps-metadata-concurrent-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let source = root.join("revision/source");
        fs::create_dir_all(&source).unwrap();
        let barrier = Arc::new(Barrier::new(3));
        let first_barrier = barrier.clone();
        let first_source = source.clone();
        let first = std::thread::spawn(move || {
            first_barrier.wait();
            ensure_store_metadata(&first_source, "org/demo", "1.10.0", "same-commit")
        });
        let second_barrier = barrier.clone();
        let second_source = source.clone();
        let second = std::thread::spawn(move || {
            second_barrier.wait();
            ensure_store_metadata(&second_source, "org/demo", "1.2.0", "same-commit")
        });
        barrier.wait();
        first.join().unwrap().unwrap();
        second.join().unwrap().unwrap();

        let metadata = fs::read_to_string(root.join("revision/metadata.txt")).unwrap();
        assert!(metadata.contains("reference = 1.10.0"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn project_view_registration_failure_restores_previous_view_and_state() {
        let root =
            std::env::temp_dir().join(format!("calcit-caps-view-rollback-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let project_root = root.join("project");
        let calcit_dir = project_root.join(".calcit");
        let modules_path = calcit_dir.join("modules");
        fs::create_dir_all(&modules_path).unwrap();
        fs::write(modules_path.join("old.txt"), "old view").unwrap();
        fs::write(calcit_dir.join("caps-state.cirru"), "old state").unwrap();

        let graph = ResolvedGraph {
            root: Default::default(),
            modules: Default::default(),
            requests: Default::default(),
            warnings: vec![],
            notes: vec![],
        };
        let options = GraphOptions {
            project_root: project_root.clone(),
            modules_dir: root.join("modules"),
            ci: false,
            strict_mode: super::StrictMode::Off,
            locked: false,
            refresh_lock: super::LockRefreshMode::Respect,
            build_native: false,
            no_build: false,
            local_overrides: Default::default(),
        };
        let result =
            install_project_view_with(&graph, &options, |_| Err("registration failed".to_string()));
        assert_eq!(result.unwrap_err(), "registration failed");
        assert_eq!(
            fs::read_to_string(modules_path.join("old.txt")).unwrap(),
            "old view"
        );
        assert_eq!(
            fs::read_to_string(calcit_dir.join("caps-state.cirru")).unwrap(),
            "old state"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn module_cache_agents_file_is_overwritten_with_release_workflow() {
        let root = std::env::temp_dir().join(format!("calcit-caps-agents-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let modules_dir = root.join("modules");
        fs::create_dir_all(root.join("module-caches")).unwrap();
        fs::write(root.join("module-caches/AGENTS.md"), "stale").unwrap();

        write_modules_agents(&modules_dir).unwrap();
        let content = fs::read_to_string(root.join("module-caches/AGENTS.md")).unwrap();
        assert!(content.contains("Do not edit a cached module in place."));
        assert!(content.contains("publish a new SemVer tag"));
        assert!(!content.contains("stale"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn verify_module_targets_checks_declared_targets_and_worlds() {
        use super::{resolve_verify_target_requirement, verify_module_targets};
        use std::collections::BTreeMap;
        use std::path::PathBuf;

        assert_eq!(
            resolve_verify_target_requirement(Some("wasm"), None)
                .unwrap()
                .as_deref(),
            Some("wasm")
        );
        assert_eq!(
            resolve_verify_target_requirement(None, Some("realtime"))
                .unwrap()
                .as_deref(),
            Some("wasi/realtime")
        );
        assert!(resolve_verify_target_requirement(Some("wasm"), Some("http")).is_err());
        assert!(resolve_verify_target_requirement(Some("invalid"), None).is_err());
        assert!(resolve_verify_target_requirement(None, Some("invalid")).is_err());

        let root = std::env::temp_dir().join(format!("calcit-caps-targets-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mod_js = root.join("mod-js");
        let mod_wasm = root.join("mod-wasm");
        let mod_legacy = root.join("mod-legacy");
        fs::create_dir_all(&mod_js).unwrap();
        fs::create_dir_all(&mod_wasm).unwrap();
        fs::create_dir_all(&mod_legacy).unwrap();

        fs::write(
            mod_js.join("calcit.cirru"),
            "{} (:package |mod-js) (:targets $ [] :browser :node)\n",
        )
        .unwrap();
        fs::write(
            mod_wasm.join("calcit.cirru"),
            "{} (:package |mod-wasm) (:targets $ [] :wasm :native)\n",
        )
        .unwrap();
        fs::write(
            mod_legacy.join("calcit.cirru"),
            "{} (:package |mod-legacy)\n",
        )
        .unwrap();

        let make_mod = |repo: &str, dir: PathBuf| ResolvedModule {
            repository: repo.to_owned(),
            reference: "0.1.0".to_owned(),
            commit: "0000000".to_owned(),
            kind: RefKind::Tag,
            source: dir.clone(),
            link_target: dir,
            dependencies: BTreeMap::new(),
            local_candidate: None,
        };
        let graph = ResolvedGraph {
            root: BTreeMap::new(),
            modules: BTreeMap::from([
                ("org/mod-js".to_owned(), make_mod("org/mod-js", mod_js)),
                (
                    "org/mod-wasm".to_owned(),
                    make_mod("org/mod-wasm", mod_wasm),
                ),
                (
                    "org/mod-legacy".to_owned(),
                    make_mod("org/mod-legacy", mod_legacy),
                ),
            ]),
            requests: BTreeMap::new(),
            warnings: Vec::new(),
            notes: Vec::new(),
        };

        // `mod-js` is incompatible with `wasm` and `wasi/realtime`, while `mod-wasm` and legacy pass.
        assert_eq!(verify_module_targets(&graph, "wasm").unwrap(), 1);
        assert_eq!(verify_module_targets(&graph, "wasi/realtime").unwrap(), 1);
        // `mod-wasm` does not declare `:browser`, so it fails for `browser`.
        assert_eq!(verify_module_targets(&graph, "browser").unwrap(), 1);

        // Explicit empty `:targets` list must be rejected instead of treated as unrestricted.
        let mod_empty = root.join("mod-empty");
        fs::create_dir_all(&mod_empty).unwrap();
        fs::write(
            mod_empty.join("calcit.cirru"),
            "{} (:package |mod-empty) (:targets $ [])\n",
        )
        .unwrap();
        let empty_graph = ResolvedGraph {
            root: BTreeMap::new(),
            modules: BTreeMap::from([(
                "org/mod-empty".to_owned(),
                make_mod("org/mod-empty", mod_empty),
            )]),
            requests: BTreeMap::new(),
            warnings: Vec::new(),
            notes: Vec::new(),
        };
        let err = verify_module_targets(&empty_graph, "wasm").unwrap_err();
        assert!(err.contains("cannot be empty"), "unexpected error: {err}");

        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn local_candidate_view_fails_published_verify_and_resets_cleanly() {
        use super::{
            LocalCandidateInfo, caps_state_has_local_candidates, check_project_view,
            install_project_view, verify_project_view,
        };
        use std::collections::BTreeMap;
        use std::process::Command;

        let root =
            std::env::temp_dir().join(format!("calcit-caps-local-reset-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let project_root = root.join("project");
        let modules_dir = root.join("modules");
        let store_source = root.join("module-caches/git/org/demo/commit1/source");
        let candidate_dir = root.join("candidate-demo");
        fs::create_dir_all(&project_root).unwrap();
        fs::create_dir_all(&store_source).unwrap();
        fs::create_dir_all(&candidate_dir).unwrap();
        fs::write(store_source.join("deps.cirru"), "{} (:dependencies $ {})\n").unwrap();
        fs::write(
            candidate_dir.join("deps.cirru"),
            "{} (:dependencies $ {})\n",
        )
        .unwrap();

        for args in [
            vec!["init", "-b", "main"],
            vec!["config", "user.name", "Caps Tests"],
            vec!["config", "user.email", "caps-tests@example.invalid"],
            vec!["add", "deps.cirru"],
            vec!["commit", "-m", "store fixture"],
        ] {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(&store_source)
                    .args(&args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let store_commit = String::from_utf8(
            Command::new("git")
                .arg("-C")
                .arg(&store_source)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();

        let candidate_path = fs::canonicalize(&candidate_dir).unwrap();
        let candidate_graph = ResolvedGraph {
            root: BTreeMap::from([("org/demo".to_owned(), "0.7.41".to_owned())]),
            modules: BTreeMap::from([(
                "org/demo".to_owned(),
                ResolvedModule {
                    repository: "org/demo".to_owned(),
                    reference: "local".to_owned(),
                    commit: "none".to_owned(),
                    kind: RefKind::LocalCandidate,
                    source: candidate_path.clone(),
                    link_target: candidate_path.clone(),
                    dependencies: BTreeMap::new(),
                    local_candidate: Some(LocalCandidateInfo {
                        path: candidate_path.clone(),
                        declared_reference: "0.7.41".to_owned(),
                        commit: None,
                        dirty: None,
                        dirty_entries: vec![],
                    }),
                },
            )]),
            requests: BTreeMap::new(),
            warnings: vec!["warning: local candidate override for org/demo".to_owned()],
            notes: vec![],
        };
        let candidate_options = GraphOptions {
            project_root: project_root.clone(),
            modules_dir: modules_dir.clone(),
            ci: false,
            strict_mode: super::StrictMode::Off,
            locked: false,
            refresh_lock: super::LockRefreshMode::Respect,
            build_native: false,
            no_build: false,
            local_overrides: BTreeMap::from([("org/demo".to_owned(), candidate_path.clone())]),
        };

        install_project_view(&candidate_graph, &candidate_options).unwrap();
        assert!(caps_state_has_local_candidates(&project_root));
        assert_eq!(
            check_project_view(&candidate_graph, &candidate_options).unwrap(),
            0
        );
        assert_eq!(
            verify_project_view(&candidate_graph, &candidate_options).unwrap(),
            0
        );

        let published_graph = ResolvedGraph {
            root: BTreeMap::from([("org/demo".to_owned(), "0.7.41".to_owned())]),
            modules: BTreeMap::from([(
                "org/demo".to_owned(),
                ResolvedModule {
                    repository: "org/demo".to_owned(),
                    reference: "0.7.41".to_owned(),
                    commit: store_commit,
                    kind: RefKind::Tag,
                    source: store_source.clone(),
                    link_target: store_source.clone(),
                    dependencies: BTreeMap::new(),
                    local_candidate: None,
                },
            )]),
            requests: BTreeMap::new(),
            warnings: vec![],
            notes: vec![],
        };
        let published_options = GraphOptions {
            project_root: project_root.clone(),
            modules_dir,
            ci: false,
            strict_mode: super::StrictMode::Off,
            locked: false,
            refresh_lock: super::LockRefreshMode::Respect,
            build_native: false,
            no_build: false,
            local_overrides: BTreeMap::new(),
        };
        assert_eq!(
            check_project_view(&published_graph, &published_options).unwrap(),
            1
        );
        assert_eq!(
            verify_project_view(&published_graph, &published_options).unwrap(),
            1
        );

        install_project_view(&published_graph, &published_options).unwrap();
        assert!(!caps_state_has_local_candidates(&project_root));
        assert_eq!(
            check_project_view(&published_graph, &published_options).unwrap(),
            0
        );
        assert_eq!(
            verify_project_view(&published_graph, &published_options).unwrap(),
            0
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn semver_compatibility_rules_match_standard_semver() {
        use super::is_semver_compatible;
        use semver::Version;

        let v = |s: &str| Version::parse(s).unwrap();

        // >= 1.0.0: same major compatible when selected >= requested
        assert!(is_semver_compatible(&v("1.0.0"), &v("1.0.0")));
        assert!(is_semver_compatible(&v("1.2.3"), &v("1.5.0")));
        assert!(!is_semver_compatible(&v("1.5.0"), &v("1.2.3")));
        assert!(!is_semver_compatible(&v("1.2.3"), &v("2.0.0")));
        assert!(!is_semver_compatible(&v("1.2.0"), &v("1.3.0-alpha.1")));

        // 0.y.z (y > 0): same 0.y compatible when selected >= requested
        assert!(is_semver_compatible(&v("0.2.1"), &v("0.2.2")));
        assert!(is_semver_compatible(&v("0.2.47"), &v("0.2.48")));
        assert!(!is_semver_compatible(&v("0.2.2"), &v("0.2.1")));
        assert!(!is_semver_compatible(&v("0.2.1"), &v("0.3.0")));
        assert!(!is_semver_compatible(&v("0.2.1"), &v("1.0.0")));

        // 0.0.z: exact match required by default
        assert!(is_semver_compatible(&v("0.0.5"), &v("0.0.5")));
        assert!(!is_semver_compatible(&v("0.0.1"), &v("0.0.2")));
    }

    #[test]
    fn collect_diagnostics_handles_semver_strict_vs_strict_exact_and_zero_zero_approval() {
        use super::{StrictMode, collect_diagnostics};
        use crate::lockfile::{LOCKFILE_SCHEMA_VERSION, LockedModule, Lockfile};
        use std::collections::BTreeMap;
        use std::path::PathBuf;

        let make_mod = |repo: &str, reference: &str| ResolvedModule {
            repository: repo.to_owned(),
            reference: reference.to_owned(),
            commit: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            kind: RefKind::Tag,
            source: PathBuf::from("/tmp/source"),
            link_target: PathBuf::from("/tmp/source"),
            dependencies: BTreeMap::new(),
            local_candidate: None,
        };

        // 1. Compatible 0.2.x patch promotion: allowed in SemVer strict, rejected in Exact strict.
        let root = BTreeMap::from([("org/b".to_owned(), "0.2.2".to_owned())]);
        let modules = BTreeMap::from([("org/b".to_owned(), make_mod("org/b", "0.2.2"))]);
        let requests = BTreeMap::from([(
            "org/b".to_owned(),
            BTreeSet::from([
                request("0.2.1", Some("org/a@0.3.0")),
                request("0.2.2", None),
            ]),
        )]);
        let (warnings, notes) =
            collect_diagnostics(&root, &requests, &modules, StrictMode::SemVer, None);
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("SemVer-compatible promotion"));

        let (exact_warnings, exact_notes) =
            collect_diagnostics(&root, &requests, &modules, StrictMode::Exact, None);
        assert_eq!(exact_warnings.len(), 1);
        assert!(exact_warnings[0].contains("exact version mismatch"));
        assert!(exact_notes.is_empty());

        // 2. Breaking 0.2.1 vs 0.3.0 split: rejected even in SemVer strict.
        let root_breaking = BTreeMap::from([("org/b".to_owned(), "0.3.0".to_owned())]);
        let modules_breaking = BTreeMap::from([("org/b".to_owned(), make_mod("org/b", "0.3.0"))]);
        let requests_breaking = BTreeMap::from([(
            "org/b".to_owned(),
            BTreeSet::from([
                request("0.2.1", Some("org/a@0.3.0")),
                request("0.3.0", None),
            ]),
        )]);
        let (breaking_warnings, _) = collect_diagnostics(
            &root_breaking,
            &requests_breaking,
            &modules_breaking,
            StrictMode::SemVer,
            None,
        );
        assert_eq!(breaking_warnings.len(), 1);
        assert!(breaking_warnings[0].contains("incompatible SemVer split"));

        // 3. 0.0.z split: rejected without approval, allowed with root or lockfile approval.
        let empty_root = BTreeMap::new();
        let modules_zz = BTreeMap::from([("org/c".to_owned(), make_mod("org/c", "0.0.2"))]);
        let requests_zz = BTreeMap::from([(
            "org/c".to_owned(),
            BTreeSet::from([
                request("0.0.1", Some("org/a@0.1.0")),
                request("0.0.2", Some("org/b@0.1.0")),
            ]),
        )]);
        let (unapproved_warnings, _) = collect_diagnostics(
            &empty_root,
            &requests_zz,
            &modules_zz,
            StrictMode::SemVer,
            None,
        );
        assert_eq!(unapproved_warnings.len(), 1);

        let lockfile = Lockfile {
            schema_version: LOCKFILE_SCHEMA_VERSION.to_owned(),
            modules: BTreeMap::from([(
                "org/c".to_owned(),
                LockedModule {
                    repository: "org/c".to_owned(),
                    reference: "0.0.2".to_owned(),
                    ref_kind: RefKind::Tag,
                    commit: "0123456789abcdef0123456789abcdef01234567".to_owned(),
                    dependencies: BTreeMap::new(),
                },
            )]),
        };
        let (approved_warnings, approved_notes) = collect_diagnostics(
            &empty_root,
            &requests_zz,
            &modules_zz,
            StrictMode::SemVer,
            Some(&lockfile),
        );
        assert!(
            approved_warnings.is_empty(),
            "unexpected warnings: {approved_warnings:?}"
        );
        assert_eq!(approved_notes.len(), 1);
        assert!(approved_notes[0].contains("0.0.z promotion approved by caps.lock.cirru"));
    }
}
