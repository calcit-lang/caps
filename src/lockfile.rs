use crate::caps_graph::{RefKind, ResolvedGraph, ResolvedModule, is_full_commit_hash};
use crate::validated_module_parts;
use cirru_edn::{Edn, EdnMapView};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

pub const LOCKFILE_NAME: &str = "caps.lock.cirru";
pub const LOCKFILE_SCHEMA_VERSION: &str = "1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockedModule {
    pub repository: String,
    pub reference: String,
    pub ref_kind: RefKind,
    pub commit: String,
    pub dependencies: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lockfile {
    pub schema_version: String,
    pub modules: BTreeMap<String, LockedModule>,
}

impl Lockfile {
    pub fn from_graph(graph: &ResolvedGraph) -> Result<Self, String> {
        Self::from_modules(&graph.modules)
    }

    pub fn from_modules(resolved: &BTreeMap<String, ResolvedModule>) -> Result<Self, String> {
        let mut modules = BTreeMap::new();
        for (repository, module) in resolved {
            if module.kind == RefKind::LocalCandidate || module.local_candidate.is_some() {
                return Err(format!(
                    "cannot record local candidate override for {repository} in {LOCKFILE_NAME}"
                ));
            }
            if !is_full_commit_hash(&module.commit) {
                return Err(format!(
                    "cannot record {repository}@{} in {LOCKFILE_NAME}: invalid commit SHA '{}'",
                    module.reference, module.commit
                ));
            }
            modules.insert(
                repository.clone(),
                LockedModule {
                    repository: module.repository.clone(),
                    reference: module.reference.clone(),
                    ref_kind: module.kind.clone(),
                    commit: module.commit.to_ascii_lowercase(),
                    dependencies: module.dependencies.clone(),
                },
            );
        }
        Ok(Self {
            schema_version: LOCKFILE_SCHEMA_VERSION.to_owned(),
            modules,
        })
    }

    pub fn read(path: &Path) -> Result<Option<Self>, String> {
        if !path.exists() {
            return Ok(None);
        }
        let content = fs::read_to_string(path)
            .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
        Self::parse(&content, path).map(Some)
    }

    pub fn parse(content: &str, path: &Path) -> Result<Self, String> {
        let parsed = cirru_edn::parse(content)
            .map_err(|error| format!("failed to parse {}: {error}", path.display()))?;
        let root = parsed
            .view_map()
            .map_err(|error| format!("{} must contain a top-level map: {error}", path.display()))?;

        let schema_version = match root.get_or_nil("schema-version") {
            Edn::Str(value) => value.to_string(),
            Edn::Nil => {
                return Err(format!("{} is missing :schema-version", path.display()));
            }
            other => {
                return Err(format!(
                    "{} :schema-version must be a string, got {other}",
                    path.display()
                ));
            }
        };
        if schema_version != LOCKFILE_SCHEMA_VERSION {
            return Err(format!(
                "unsupported {} :schema-version '{schema_version}'; expected '{LOCKFILE_SCHEMA_VERSION}'",
                path.display()
            ));
        }

        let modules_map = root
            .get_or_nil("modules")
            .view_map()
            .map_err(|error| format!("{} :modules must be a map: {error}", path.display()))?;

        let mut modules = BTreeMap::new();
        for (raw_key, raw_value) in &modules_map.0 {
            let Edn::Str(repo_key) = raw_key else {
                return Err(format!(
                    "{} :modules keys must be repository strings, got {raw_key}",
                    path.display()
                ));
            };
            let repo_key = repo_key.to_string();
            validated_module_parts(&repo_key).map_err(|error| {
                format!(
                    "invalid module key '{repo_key}' in {}: {error}",
                    path.display()
                )
            })?;

            let entry = raw_value.view_map().map_err(|error| {
                format!(
                    "{} module '{repo_key}' must be a map: {error}",
                    path.display()
                )
            })?;

            let repository = match entry.get_or_nil("repository") {
                Edn::Str(value) => value.to_string(),
                Edn::Nil => repo_key.clone(),
                other => {
                    return Err(format!(
                        "{} module '{repo_key}' :repository must be a string, got {other}",
                        path.display()
                    ));
                }
            };
            if repository != repo_key {
                return Err(format!(
                    "{} module '{repo_key}' has mismatched :repository '{repository}'",
                    path.display()
                ));
            }

            let reference = match entry.get_or_nil("reference") {
                Edn::Str(value) if !value.trim().is_empty() => value.to_string(),
                Edn::Nil => {
                    return Err(format!(
                        "{} module '{repo_key}' is missing :reference",
                        path.display()
                    ));
                }
                other => {
                    return Err(format!(
                        "{} module '{repo_key}' :reference must be a non-empty string, got {other}",
                        path.display()
                    ));
                }
            };

            let ref_kind = parse_ref_kind(entry.get_or_nil("ref-kind"), &repo_key, path)?;

            let commit = match entry.get_or_nil("commit") {
                Edn::Str(value) if is_full_commit_hash(value.as_ref()) => {
                    value.to_ascii_lowercase()
                }
                Edn::Nil => {
                    return Err(format!(
                        "{} module '{repo_key}' is missing :commit",
                        path.display()
                    ));
                }
                other => {
                    return Err(format!(
                        "{} module '{repo_key}' :commit must be a 40-char (or 64-char) hex commit SHA, got {other}",
                        path.display()
                    ));
                }
            };

            let dependencies = match entry.get_or_nil("dependencies") {
                Edn::Nil => BTreeMap::new(),
                value => {
                    let dep_map = value.view_map().map_err(|error| {
                        format!(
                            "{} module '{repo_key}' :dependencies must be a map: {error}",
                            path.display()
                        )
                    })?;
                    let mut deps = BTreeMap::new();
                    for (dep_key, dep_ref) in &dep_map.0 {
                        match (dep_key, dep_ref) {
                            (Edn::Str(dep_repo), Edn::Str(dep_version)) => {
                                validated_module_parts(dep_repo).map_err(|error| {
                                    format!(
                                        "{} module '{repo_key}' has invalid dependency '{dep_repo}': {error}",
                                        path.display()
                                    )
                                })?;
                                deps.insert(dep_repo.to_string(), dep_version.to_string());
                            }
                            _ => {
                                return Err(format!(
                                    "{} module '{repo_key}' has invalid :dependencies entry: {dep_key} {dep_ref}",
                                    path.display()
                                ));
                            }
                        }
                    }
                    deps
                }
            };

            modules.insert(
                repo_key,
                LockedModule {
                    repository,
                    reference,
                    ref_kind,
                    commit,
                    dependencies,
                },
            );
        }

        Ok(Self {
            schema_version,
            modules,
        })
    }

    pub fn format_cirru(&self) -> Result<String, String> {
        let mut root = EdnMapView::default();
        root.insert(
            Edn::tag("schema-version"),
            Edn::str(self.schema_version.as_str()),
        );

        let mut modules_map = EdnMapView::default();
        for (repository, module) in &self.modules {
            let mut info = EdnMapView::default();
            info.insert(Edn::tag("repository"), Edn::str(module.repository.as_str()));
            info.insert(Edn::tag("reference"), Edn::str(module.reference.as_str()));
            info.insert(
                Edn::tag("ref-kind"),
                Edn::tag(ref_kind_as_str(&module.ref_kind)?),
            );
            info.insert(Edn::tag("commit"), Edn::str(module.commit.as_str()));

            let mut deps_map = EdnMapView::default();
            for (dep_repo, dep_ref) in &module.dependencies {
                deps_map.insert(Edn::str(dep_repo.as_str()), Edn::str(dep_ref.as_str()));
            }
            info.insert(Edn::tag("dependencies"), Edn::Map(deps_map));

            modules_map.insert(Edn::str(repository.as_str()), Edn::Map(info));
        }
        root.insert(Edn::tag("modules"), Edn::Map(modules_map));
        cirru_edn::format(&Edn::Map(root), false)
    }

    pub fn write_if_changed(&self, path: &Path) -> Result<bool, String> {
        let content = self.format_cirru()?;
        if path.exists()
            && fs::read_to_string(path)
                .ok()
                .is_some_and(|existing| existing == content)
        {
            return Ok(false);
        }
        let temp = path.with_extension(format!("cirru.{}.tmp", std::process::id()));
        fs::write(&temp, &content)
            .map_err(|error| format!("failed to write {}: {error}", temp.display()))?;
        fs::rename(&temp, path)
            .map_err(|error| format!("failed to activate {}: {error}", path.display()))?;
        Ok(true)
    }

    pub fn diff_summary(&self, expected: &Lockfile) -> Vec<String> {
        let mut diffs = Vec::new();
        for (repo, expected_mod) in &expected.modules {
            match self.modules.get(repo) {
                None => diffs.push(format!(
                    "  + {repo}@{} ({}) is missing from {LOCKFILE_NAME}",
                    expected_mod.reference, expected_mod.commit
                )),
                Some(existing_mod) if existing_mod != expected_mod => {
                    let mut parts = Vec::new();
                    if existing_mod.reference != expected_mod.reference {
                        parts.push(format!(
                            "reference {} -> {}",
                            existing_mod.reference, expected_mod.reference
                        ));
                    }
                    if existing_mod.ref_kind != expected_mod.ref_kind {
                        parts.push(format!(
                            "ref-kind {:?} -> {:?}",
                            existing_mod.ref_kind, expected_mod.ref_kind
                        ));
                    }
                    if existing_mod.commit != expected_mod.commit {
                        parts.push(format!(
                            "commit {} -> {}",
                            existing_mod.commit, expected_mod.commit
                        ));
                    }
                    if existing_mod.dependencies != expected_mod.dependencies {
                        parts.push("dependencies changed".to_owned());
                    }
                    diffs.push(format!("  ~ {repo}: {}", parts.join(", ")));
                }
                Some(_) => {}
            }
        }
        for (repo, existing_mod) in &self.modules {
            if !expected.modules.contains_key(repo) {
                diffs.push(format!(
                    "  - {repo}@{} ({}) is no longer in the dependency graph",
                    existing_mod.reference, existing_mod.commit
                ));
            }
        }
        diffs
    }
}

fn ref_kind_as_str(kind: &RefKind) -> Result<&'static str, String> {
    match kind {
        RefKind::Tag => Ok("tag"),
        RefKind::Branch => Ok("branch"),
        RefKind::Commit => Ok("commit"),
        RefKind::LocalCandidate => Err(format!(
            "local candidate cannot be serialized into {LOCKFILE_NAME}"
        )),
    }
}

fn parse_ref_kind(value: Edn, repository: &str, path: &Path) -> Result<RefKind, String> {
    let raw = match value {
        Edn::Tag(tag) => tag.ref_str().to_owned(),
        Edn::Str(text) => text.to_string(),
        Edn::Nil => {
            return Err(format!(
                "{} module '{repository}' is missing :ref-kind",
                path.display()
            ));
        }
        other => {
            return Err(format!(
                "{} module '{repository}' :ref-kind must be a tag or string, got {other}",
                path.display()
            ));
        }
    };
    match raw.as_str() {
        "tag" => Ok(RefKind::Tag),
        "branch" => Ok(RefKind::Branch),
        "commit" => Ok(RefKind::Commit),
        other => Err(format!(
            "{} module '{repository}' has unsupported :ref-kind '{other}'; expected :tag, :branch, or :commit",
            path.display()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::{LOCKFILE_SCHEMA_VERSION, LockedModule, Lockfile};
    use crate::caps_graph::RefKind;
    use std::collections::BTreeMap;
    use std::path::Path;

    fn sample_lockfile() -> Lockfile {
        let mut modules = BTreeMap::new();
        modules.insert(
            "calcit-lang/calcit.std".to_owned(),
            LockedModule {
                repository: "calcit-lang/calcit.std".to_owned(),
                reference: "0.2.48".to_owned(),
                ref_kind: RefKind::Tag,
                commit: "0123456789abcdef0123456789abcdef01234567".to_owned(),
                dependencies: BTreeMap::new(),
            },
        );
        modules.insert(
            "Respo/respo.calcit".to_owned(),
            LockedModule {
                repository: "Respo/respo.calcit".to_owned(),
                reference: "0.16.90".to_owned(),
                ref_kind: RefKind::Tag,
                commit: "abcdef0123456789abcdef0123456789abcdef01".to_owned(),
                dependencies: BTreeMap::from([(
                    "calcit-lang/calcit.std".to_owned(),
                    "0.2.47".to_owned(),
                )]),
            },
        );
        Lockfile {
            schema_version: LOCKFILE_SCHEMA_VERSION.to_owned(),
            modules,
        }
    }

    #[test]
    fn lockfile_round_trips_deterministically() {
        let lockfile = sample_lockfile();
        let formatted_a = lockfile.format_cirru().unwrap();
        let formatted_b = lockfile.format_cirru().unwrap();
        assert_eq!(formatted_a, formatted_b);

        let parsed = Lockfile::parse(&formatted_a, Path::new("caps.lock.cirru")).unwrap();
        assert_eq!(parsed, lockfile);

        // Verify deterministic ordering: Respo/respo.calcit sorts before calcit-lang/calcit.std
        let respo_pos = formatted_a.find("Respo/respo.calcit").unwrap();
        let std_pos = formatted_a.find("calcit-lang/calcit.std").unwrap();
        assert!(respo_pos < std_pos);
    }

    #[test]
    fn lockfile_rejects_invalid_schema_and_commit() {
        let bad_schema = "{} (:schema-version |99) (:modules $ {})\n";
        assert!(
            Lockfile::parse(bad_schema, Path::new("caps.lock.cirru"))
                .unwrap_err()
                .contains("unsupported")
        );

        let bad_commit = r#"{}
  :schema-version |1
  :modules $ {}
    |org/demo $ {}
      :repository |org/demo
      :reference |0.1.0
      :ref-kind :tag
      :commit |not-a-sha
      :dependencies $ {}
"#;
        assert!(
            Lockfile::parse(bad_commit, Path::new("caps.lock.cirru"))
                .unwrap_err()
                .contains("commit SHA")
        );
    }

    #[test]
    fn lockfile_diff_reports_added_removed_and_changed_modules() {
        let existing = sample_lockfile();
        let mut next = sample_lockfile();
        next.modules.remove("Respo/respo.calcit");
        next.modules
            .get_mut("calcit-lang/calcit.std")
            .unwrap()
            .reference = "0.2.49".to_owned();
        next.modules.insert(
            "org/new".to_owned(),
            LockedModule {
                repository: "org/new".to_owned(),
                reference: "1.0.0".to_owned(),
                ref_kind: RefKind::Tag,
                commit: "1111111111111111111111111111111111111111".to_owned(),
                dependencies: BTreeMap::new(),
            },
        );
        let diffs = existing.diff_summary(&next);
        assert_eq!(diffs.len(), 3);
        assert!(diffs.iter().any(|d| d.contains("+ org/new@1.0.0")));
        assert!(
            diffs
                .iter()
                .any(|d| d.contains("- Respo/respo.calcit@0.16.90"))
        );
        assert!(
            diffs
                .iter()
                .any(|d| d.contains("~ calcit-lang/calcit.std: reference 0.2.48 -> 0.2.49"))
        );
    }
}
