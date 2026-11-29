//! Workspace status (compat mode), mirroring scopes/component/status/status.main.runtime.ts.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use rayon::prelude::*;

use crate::fs_version::{from_filesystem, Comparable, FsIssues, WorkspaceContext};
use crate::heads::{diverge, Heads, Lane, LaneId, RemoteRefs, VersionGraph};
use crate::models::{ComponentId, ModelComponent, Version};
use crate::repo::Repository;
use crate::workspace::files::{component_files, WorkspaceIgnore};
use crate::workspace::stat_cache::StatCache;
use crate::workspace::{BitMapEntry, Workspace};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileChange {
    Added(String),
    Removed(String),
    Modified(String),
}

/// Per workspace component (one per .bitmap entry).
#[derive(Debug, Clone, Default)]
pub struct ComponentStatus {
    pub id: ComponentId,
    /// version in .bitmap ("" for new)
    pub version: String,
    pub is_new: bool,
    pub file_changes: Vec<FileChange>,
    /// non-file differences from the stored version (dependencies, config, env, main file)
    pub modified_reasons: Vec<String>,
    pub issues: FsIssues,
    /// non-empty pending aspect config in .bitmap
    pub pending_config: bool,
    /// the model has a newer head than the workspace version
    pub outdated_to: Option<String>,
    /// .bitmap points at a version whose objects aren't in the local scope
    pub import_pending: bool,
    pub missing_dir: bool,
    /// the other members of a dependency cycle it's in (legacy's CircularDependencies issue)
    pub circular_with: Vec<String>,
    /// dependencies deleted in this workspace (legacy's RemovedDependencies issue)
    pub removed_deps: Vec<String>,
    /// deleted (`bitx delete`: removed in .bitmap, its files gone) and not yet recorded: the next snap/tag records
    /// the deletion (legacy: a soft-removed component is snapped with `teambit.component/remove`)
    pub pending_delete: bool,
    pub soft_tagged: bool,
    pub local_only: bool,
    /// head version (tag or hash) when outdated, and the latest tag
    pub outdated_latest_tag: Option<String>,
    /// diverged: (local-only snaps, remote-only snaps)
    pub merge_pending: Option<(usize, usize)>,
    /// on main, the head is a snap (tag pending)
    pub snapped_head: Option<String>,
    pub unavailable_on_main: bool,
    pub locally_removed: bool,
    pub remotely_removed: bool,
    pub during_merge: bool,
    /// bitmap mainFile isn't among the component's files
    pub main_file_missing: bool,
    /// all files ignored
    pub ignored_dir: bool,
    /// its directory is there but holds no file at all (legacy ComponentNotFoundInPath, like a deleted directory)
    pub no_files: bool,
    /// workspace-detected component deps (runtime, dev, peer, extensions), without versions
    pub fs_component_deps: Vec<ComponentId>,
    pub auto_tag_pending: bool,
    /// env not resolvable (not a workspace component, not core, not installed)
    pub env_not_loaded: Option<String>,
    /// the workspace policy (workspace.jsonc) also lists the component's own package: legacy's
    /// DuplicateComponentAndPackage, a tag/snap blocker
    pub duplicate_package: Option<String>,
    /// non-blocking issues
    pub warnings: Vec<&'static str>,
    /// when the workspace version was created (epoch ms) and by whom
    pub version_date: Option<i64>,
    pub version_author: Option<String>,
    /// the env recorded in the workspace version (the current one is in `issues.env`)
    pub stored_env: Option<String>,
    pub deprecated: bool,
}

impl ComponentStatus {
    pub fn files_modified(&self) -> bool {
        !self.file_changes.is_empty()
    }
    pub fn is_modified(&self) -> bool {
        self.files_modified() || !self.modified_reasons.is_empty()
    }
    /// Modified by the user's own edits: files, main file, extension config, or a different env/aspect.
    pub fn has_own_changes(&self) -> bool {
        if self.files_modified() {
            return true;
        }
        let mut ext_added = std::collections::BTreeSet::new();
        let mut ext_removed = std::collections::BTreeSet::new();
        for r in &self.modified_reasons {
            if r.starts_with("main file") || r.starts_with("config:") {
                return true;
            }
            if let Some(x) = r.strip_prefix("extensionDependencies: + ") {
                ext_added.insert(ComponentId::parse(x).0);
            } else if let Some(x) = r.strip_prefix("extensionDependencies: - ") {
                ext_removed.insert(ComponentId::parse(x).0);
            }
        }
        // the same aspect at another version is a dependency update; a different aspect is a change
        ext_added != ext_removed
    }
    /// Modified only because resolved dependencies/policies differ from the stored version.
    pub fn is_dependency_update_only(&self) -> bool {
        self.is_modified() && !self.has_own_changes()
    }
    pub fn is_invalid(&self) -> bool {
        self.missing_dir || self.main_file_missing || self.ignored_dir || self.import_pending
    }
    /// The class name of legacy's error for an invalid component (`invalidComponents[].error.name`).
    pub fn invalid_error_name(&self) -> &'static str {
        if self.missing_dir || self.no_files {
            "ComponentNotFoundInPath"
        } else if self.import_pending {
            "ComponentsPendingImport"
        } else if self.ignored_dir {
            "IgnoredDirectory"
        } else {
            "MainFileRemoved"
        }
    }
    /// Blocking issues, as (type, details).
    pub fn issue_list(&self) -> Vec<(&'static str, Vec<String>)> {
        let mut out = Vec::new();
        if !self.issues.missing_packages.is_empty() {
            out.push(("MissingPackagesDependenciesOnFs", self.issues.missing_packages.iter().cloned().collect()));
        }
        if !self.issues.relative_to_components.is_empty() {
            // `file -> "import" (component)`, as legacy prints them
            let detailed: Vec<String> =
                self.issues.relative_imports.iter().flat_map(|(f, list)| list.iter().map(move |(spec, c)| format!("{f} -> \"{spec}\" ({c})"))).collect();
            out.push(("RelativeComponentsAuthored", if detailed.is_empty() { self.issues.relative_to_components.iter().cloned().collect() } else { detailed }));
        }
        if self.issues.self_reference {
            out.push(("SelfReference", vec![]));
        }
        if self.issues.merge_config_conflict {
            out.push(("MergeConfigHasConflict", vec![]));
        }
        if let Some(env) = &self.env_not_loaded {
            out.push(("NonLoadedEnv", vec![env.clone()]));
        }
        if !self.issues.import_non_main.is_empty() {
            out.push(("ImportNonMainFiles", self.issues.import_non_main.iter().map(|(f, v)| format!("{f} -> {}", v.join(", "))).collect()));
        }
        if let Some(pkg) = &self.duplicate_package {
            out.push(("DuplicateComponentAndPackage", vec![pkg.clone()]));
        }
        if !self.issues.missing_files.is_empty() {
            out.push(("MissingDependenciesOnFs", self.issues.missing_files.iter().map(|(f, v)| format!("{f} -> {}", v.join(", "))).collect()));
        }
        if let Some(main) = &self.issues.main_file_removed {
            out.push(("MainFileRemoved", vec![main.clone()]));
        }
        if !self.circular_with.is_empty() {
            out.push(("CircularDependencies", self.circular_with.clone()));
        }
        if !self.removed_deps.is_empty() {
            out.push(("RemovedDependencies", self.removed_deps.clone()));
        }
        if !self.issues.untracked.is_empty() {
            out.push(("UntrackedDependencies", self.issues.untracked.iter().map(|(f, v)| format!("{f} -> {}", v.join(", "))).collect()));
        }
        out
    }
}

#[derive(Debug, Clone)]
pub struct Staged {
    pub id: ComponentId,
    /// tags or hashes, oldest first
    pub versions: Vec<String>,
}

pub struct StatusReport {
    pub components: Vec<ComponentStatus>,
    /// unmerged.json entries
    pub during_merge: Vec<ComponentId>,
    /// a lane merge can be undone (`<scope>/last-merged`, kept until export)
    pub lane_merge: bool,
    /// dependency cycles among workspace components
    pub circular: Vec<Vec<ComponentId>>,
    /// local versions not exported yet (workspace-tracked or on the lane)
    pub staged: Vec<Staged>,
    /// hidden lane updateDependents pending export
    pub pending_update_dependents: Vec<ComponentId>,
    pub lane: Option<LaneId>,
    /// `--updates`: main's snaps the lane doesn't have (None: not asked, it fetches main)
    pub updates_from_main: Option<Vec<crate::lane_merge::PendingUpdate>>,
    /// the API changes of the components with changes of their own, by id (None: not asked)
    pub api: Option<std::collections::BTreeMap<ComponentId, Vec<crate::api::ApiChange>>>,
}

impl StatusReport {
    /// The API changes of each component with changes of its own (new ones have no API to compare): what
    /// `bitx status` shows on each changed row. Syntax only, from the cache for the version side: cheap.
    pub fn with_api(mut self, ws: &Workspace) -> Self {
        let ids: Vec<ComponentId> = self.components.iter().filter(|c| c.has_own_changes() && !c.is_new).map(|c| c.id.clone()).collect();
        if ids.is_empty() {
            self.api = Some(Default::default());
            return self;
        }
        self.api = crate::api::workspace_changes(ws, &ids).ok().map(|v| v.into_iter().filter_map(|(id, c)| c.map(|c| (id, c))).collect());
        self
    }

    /// `with_api`, with the changes syntax left to review judged by the workspace's TypeScript as `bitx api --diff`
    /// judges them - so `bitx status` shows the verdict `api --diff` gives. Only the components with a change to
    /// review go to TypeScript, and an unchanged workspace's verdicts come from the cache.
    pub fn with_judged_api(self, ws: &Workspace) -> Self {
        let mut me = self.with_api(ws);
        if let Some(api) = me.api.take() {
            let mut list: Vec<(ComponentId, Option<Vec<crate::api::ApiChange>>)> = api.into_iter().map(|(id, c)| (id, Some(c))).collect();
            crate::api::refine_reviews_with_typescript(ws, &mut list);
            me.api = Some(list.into_iter().filter_map(|(id, c)| c.map(|c| (id, c))).collect());
        }
        me
    }
}

pub fn status(ws: &Workspace) -> Result<StatusReport> {
    status_with(ws, false, false)
}

/// Status as install plans from it: package versions come from bit.lock first, node_modules only for what
/// it doesn't record, so the plan depends on the sources and the lock, not on what a previous install left.
pub fn status_for_install(ws: &Workspace) -> Result<StatusReport> {
    status_with(ws, true, false)
}

/// Manifest mode: the components' dependencies as their imports and envs say, their package.json dependency fields
/// left out (see `WorkspaceContext::derive_manifest_deps`) - what `bitx deps fix` compares them with
pub fn status_derived_deps(ws: &Workspace) -> Result<StatusReport> {
    status_with(ws, true, true)
}

/// `.bitmap` out of sync with the scope (legacy syncs it): an entry without a version whose component the scope
/// already has versions of (re-added after export, an edited .bitmap) is at the scope's latest - else the next tag
/// would write a second history from 0.0.1 - and an exported component's entry carries its scope. Writes .bitmap
/// when it changed; returns whether it did. Not on a lane.
pub fn sync_bitmap_with_scope(ws: &Workspace, bitmap: &mut crate::workspace::BitMap, r: &Repository) -> Result<bool> {
    if bitmap.lane_id().is_some() {
        return Ok(false);
    }
    {
        let mut synced = false;
        for e in bitmap.entries.iter_mut().filter(|e| e.is_new() || e.scope().is_empty()) {
            let id = e.id();
            let Some(model) = ModelComponent::load(r, &id).ok().flatten() else { continue };
            let Some(head) = model.head().or_else(|| model.latest_tag().map(|(_, h)| h)) else { continue };
            let exported = model.value["remotes"].as_array().is_some_and(|a| !a.is_empty());
            let new = e.is_new();
            if let Some(o) = e.value.as_object_mut() {
                if new {
                    o.insert("version".into(), model.display_version(&head).into());
                    synced = true;
                }
                // exported: the entry carries its scope (export writes it; an older .bitmap may not)
                if exported && o.get("scope").and_then(|s| s.as_str()).is_none_or(str::is_empty) {
                    o.insert("scope".into(), id.scope.clone().into());
                    synced = true;
                }
            }
        }
        // a version the scope doesn't have (a reset dropped it, .bitmap kept): back to the scope's head (legacy)
        for e in bitmap.entries.iter_mut().filter(|e| !e.is_new() && !e.version().is_empty()) {
            let Some(model) = ModelComponent::load(r, &e.id()).ok().flatten() else {
                // tagged here, never exported, and the scope lost it (re-initialized): new again (legacy)
                if e.scope().is_empty() {
                    if let Some(o) = e.value.as_object_mut() {
                        o.insert("version".into(), "".into());
                        synced = true;
                    }
                }
                continue;
            };
            if model.resolve(e.version()).is_some() {
                continue;
            }
            // the remote has that version: the objects are outdated, not .bitmap (legacy ComponentsPendingImport)
            if !e.scope().is_empty() {
                ensure_not_pending_import(&e.id(), e.version())?;
            }
            let Some(head) = model.head().or_else(|| model.latest_tag().map(|(_, h)| h)) else { continue };
            if let Some(o) = e.value.as_object_mut() {
                o.insert("version".into(), model.display_version(&head).into());
                synced = true;
            }
        }
        if synced {
            ws.write_bitmap(bitmap)?;
        }
        Ok(synced)
    }
}

/// Whether a directory holds any file, ignored or not (none: the component's files were deleted).
fn dir_has_any_file(dir: &std::path::Path) -> bool {
    std::fs::read_dir(dir).into_iter().flatten().flatten().any(|e| e.file_type().is_ok_and(|t| if t.is_dir() { dir_has_any_file(&e.path()) } else { true }))
}

/// A .bitmap version the local scope lacks that the component's remote has: the objects are outdated (legacy
/// ComponentsPendingImport, which asks the remote too). Unreachable, or the remote lacks it too: fine.
pub(crate) fn ensure_not_pending_import(id: &ComponentId, version: &str) -> Result<()> {
    if remote_has_tag(id, version) {
        anyhow::bail!("your workspace has outdated objects. please use \"bitx import\" to pull the latest objects from the remote scope\n(specifically: {id}@{version})");
    }
    Ok(())
}

/// Whether the component's remote scope has the tag `version`. Unreachable: false.
fn remote_has_tag(id: &ComponentId, version: &str) -> bool {
    let opts = serde_json::json!({ "type": "object", "withoutDependencies": true, "includeArtifacts": false, "allowExternal": true });
    let Ok(fetched) = crate::remote::Remote::new().fetch(&id.scope, &[id.object_hash()], opts) else { return false };
    fetched.iter().filter(|f| f.object.kind == crate::object::ObjectType::Component).filter_map(|f| f.object.json_value().ok()).any(|c| c["versions"][version].is_string())
}

fn status_with(ws: &Workspace, lock_first: bool, derive_manifest_deps: bool) -> Result<StatusReport> {
    // external package manager mode leaves the root component to the other package manager (legacy refuses both)
    if let Some(cfg) = ws.config()? {
        let dr = &cfg["teambit.dependencies/dependency-resolver"];
        if dr["externalPackageManager"] == true && dr["rootComponent"] == true {
            anyhow::bail!("workspace.jsonc: \"rootComponent\" can't be true with \"externalPackageManager\" - the external package manager owns the root. set rootComponent to false, or remove externalPackageManager to install with Bit");
        }
    }
    let t0 = std::time::Instant::now();
    let lap = |what: &str| crate::progress::log(&format!("status: {what} at {} ms", t0.elapsed().as_millis()));
    let mut bitmap = ws.bitmap()?;
    let repo = Repository::open(&ws.scope_path).ok();
    if let Some(r) = &repo {
        if sync_bitmap_with_scope(ws, &mut bitmap, r)? {
            bitmap = ws.bitmap()?;
        }
    }
    let ignore = WorkspaceIgnore::new(&ws.root, false)?;
    let lane_id = bitmap.lane_id().and_then(|l| LaneId::parse(&l));
    let lane = match (&repo, &lane_id) {
        (Some(r), Some(id)) => Lane::load(r, id)?,
        _ => None,
    };

    // (the derived run's results aren't status's: not from, nor into, its cache)
    let cache = if ws.scope_path.is_dir() && !derive_manifest_deps {
        StatCache::load(ws.scope_path.join("cache").join("nbit").join("stat-cache"))
    } else {
        StatCache::disabled()
    };
    let refs = repo.as_ref().map(RemoteRefs::new);
    let root_dirs: Vec<String> = bitmap.entries.iter().map(|e| e.root_dir().to_string()).collect();
    let mut ctx = WorkspaceContext::new(&ws.root, &bitmap.entries, ws.config()?.as_ref());
    ctx.lock_first = lock_first;
    ctx.derive_manifest_deps = derive_manifest_deps;
    let unmerged: HashSet<ComponentId> = repo.as_ref().map(read_unmerged).transpose()?.unwrap_or_default();
    lap("setup");

    // on a lane, an entry not available on it (main's component, kept in the bitmap by lane switch) isn't a
    // workspace component (legacy's bitmap.getAllIdsAvailableOnLane); on main it's reported as unavailable
    let mut components: Vec<ComponentStatus> = bitmap
        .entries
        .par_iter()
        .filter(|e| lane_id.is_none() || e.is_available_on_current_lane())
        .map(|entry| component_status(ws, &ctx, repo.as_ref(), refs.as_ref(), lane.as_ref(), &unmerged, &ignore, &cache, entry, &root_dirs))
        .collect::<Result<_>>()?;
    components.sort_by(|a, b| a.id.cmp(&b.id));
    lap(&format!("{} components", components.len()));
    // a tracked component whose package the workspace policy also lists (install.main.runtime's
    // addDuplicateComponentAndPackageIssue); removed components and the workspace root don't count
    let policy: std::collections::BTreeSet<String> = {
        let cfg = ws.config()?.unwrap_or(serde_json::Value::Null);
        let p = &cfg["teambit.dependencies/dependency-resolver"]["policy"];
        ["dependencies", "peerDependencies"].iter().flat_map(|k| p[*k].as_object().into_iter().flat_map(|o| o.keys().cloned())).collect()
    };
    if !policy.is_empty() {
        let root = bitmap.entries.iter().find(|e| e.is_workspace_root()).map(|e| e.id());
        for c in components.iter_mut().filter(|c| !c.locally_removed && !c.unavailable_on_main && root.as_ref() != Some(&c.id)) {
            let pkg = crate::deps::detect::component_package_name(&c.id);
            if policy.contains(&pkg) {
                c.duplicate_package = Some(pkg);
            }
        }
    }
    // the cache is an optimization; failing to persist it must not fail status
    let _ = cache.save();
    lap("stat cache saved");

    // auto-tag pending: components (not modified themselves) with a modified transitive dependency
    // (workspace.ts listAutoTagPendingComponentIds); new and local-only are excluded from the output
    let graph: HashMap<ComponentId, Vec<ComponentId>> =
        components.iter().map(|c| (c.id.clone(), c.fs_component_deps.clone())).collect();
    let seeds: HashSet<ComponentId> = components.iter().filter(|c| c.is_modified()).map(|c| c.id.clone()).collect();
    if !seeds.is_empty() {
        for c in components.iter_mut() {
            if seeds.contains(&c.id) || c.is_new || c.local_only {
                continue;
            }
            let mut stack = c.fs_component_deps.clone();
            let mut seen = HashSet::new();
            while let Some(d) = stack.pop() {
                if !seen.insert(d.clone()) {
                    continue;
                }
                if seeds.contains(&d) {
                    c.auto_tag_pending = true;
                    break;
                }
                if let Some(next) = graph.get(&d) {
                    stack.extend(next.iter().cloned());
                }
            }
        }
    }
    let circular = find_cycles(&graph);
    // a dependency deleted in this workspace (bitx delete): its dependents have the RemovedDependencies issue
    let deleted: HashSet<ComponentId> = components.iter().filter(|c| c.locally_removed).map(|c| c.id.clone()).collect();
    if !deleted.is_empty() {
        // (a deleted dependency installed as its package - from its scope, not the workspace's link - is that package)
        let installed_as_package = |d: &ComponentId| {
            let pj = ws.root.join("node_modules").join(crate::deps::detect::component_package_name(d)).join("package.json");
            std::fs::read(&pj).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()).is_some_and(|v| v["_bit_local"] != true)
        };
        for c in components.iter_mut().filter(|c| !c.locally_removed) {
            c.removed_deps = c.fs_component_deps.iter().filter(|d| deleted.contains(*d) && !installed_as_package(d)).map(|d| d.to_string()).collect();
            // its package left node_modules with it: missing on the filesystem too (legacy reports both)
            for d in c.fs_component_deps.iter().filter(|d| deleted.contains(*d)) {
                let pkg = crate::deps::detect::component_package_name(d);
                if !ws.root.join("node_modules").join(&pkg).exists() {
                    c.issues.missing_packages.insert(pkg);
                }
            }
        }
    }
    // a component in a cycle has the CircularDependencies issue (legacy: a tag blocker, --ignore-issues lifts it)
    for cycle in &circular {
        for c in components.iter_mut().filter(|c| cycle.contains(&c.id)) {
            c.circular_with = cycle.iter().filter(|m| **m != c.id).map(|m| m.to_string()).collect();
        }
    }

    let (mut staged, mut pending_update_dependents) = (Vec::new(), Vec::new());
    if let (Some(repo), Some(refs)) = (&repo, &refs) {
        let ws_versions: HashMap<ComponentId, String> = bitmap
            .entries
            .iter()
            .filter(|e| e.is_available_on_current_lane())
            .map(|e| (e.id(), e.version().to_string()))
            .collect();
        let index = repo.read_index()?;
        lap(&format!("index read ({} components)", index.components.len()));
        let found: Vec<Option<Staged>> = index
            .components
            .par_iter()
            .filter(|c| !c.is_symlink)
            .map(|item| -> Result<Option<Staged>> {
                let Some(obj) = repo.load(&item.hash)? else { return Ok(None) };
                let model = ModelComponent::from_raw(&obj)?;
                export_pending(repo, refs, lane.as_ref(), &model, ws_versions.get(&model.id()).map(|s| s.as_str()))
            })
            .collect::<Result<_>>()?;
        for s in found.into_iter().flatten() {
            if lane.as_ref().is_some_and(|l| l.update_dependents.contains_key(&s.id)) {
                pending_update_dependents.push(s.id);
            } else {
                staged.push(s);
            }
        }
        // a hidden updateDependent cascaded here and not exported yet is pending too
        if let Some(l) = lane.as_ref() {
            for (id, h) in &l.update_dependents {
                if crate::cascade::is_local(repo, h) && !pending_update_dependents.contains(id) {
                    pending_update_dependents.push(id.clone());
                }
            }
        }
        staged.sort_by(|a, b| a.id.to_string().cmp(&b.id.to_string()));
        pending_update_dependents.sort();
    }

    // components using a deprecated component (legacy's non-blocking DeprecatedDependencies), unless deprecated
    // themselves: a workspace component by its .bitmap config or its version, another by its model
    {
        let configured = |id: &ComponentId| {
            bitmap.entries.iter().find(|e| e.id() == *id).and_then(|e| e.config()).and_then(|c| c.get("teambit.component/deprecation").cloned()).map(|d| d["deprecate"] == true || d["range"].is_string())
        };
        let deprecated: HashSet<ComponentId> = components.iter().filter(|c| configured(&c.id).unwrap_or(c.deprecated)).map(|c| c.id.clone()).collect();
        let in_ws: HashSet<ComponentId> = components.iter().map(|c| c.id.clone()).collect();
        // a component outside the workspace, at the version depended on (legacy's ModelComponent.isDeprecated): its head's
        // deprecation config (`deprecate`, or a `range` that version's tag falls in), else the model's old flag
        let mut outside: HashSet<(ComponentId, String)> = HashSet::new();
        if let Some(r) = &repo {
            let wanted: HashSet<(ComponentId, String)> =
                components.iter().flat_map(|c| c.issues.ordered.components.iter().map(|d| (d.id.clone(), d.version.clone()))).filter(|(d, _)| !in_ws.contains(d)).collect();
            for (d, version) in wanted {
                if ModelComponent::load(r, &d).ok().flatten().is_some_and(|m| deprecated_at(r, &m, &version)) {
                    outside.insert((d, version));
                }
            }
        }
        if !deprecated.is_empty() || !outside.is_empty() {
            for c in components.iter_mut().filter(|c| !deprecated.contains(&c.id)) {
                if c.issues.ordered.components.iter().any(|d| deprecated.contains(&d.id) || outside.contains(&(d.id.clone(), d.version.clone()))) {
                    c.warnings.push("DeprecatedDependencies");
                }
            }
        }
    }
    lap("staged");
    let mut during_merge: Vec<ComponentId> = unmerged.into_iter().collect();
    during_merge.sort();
    let lane_merge = ws.scope_path.join("last-merged").is_dir();
    Ok(StatusReport { components, during_merge, lane_merge, circular, staged, pending_update_dependents, lane: lane_id, updates_from_main: None, api: None })
}

/// Whether `version` of a component is deprecated, as legacy's ModelComponent.isDeprecated decides it: the model's old
/// `deprecated` flag, else its head's teambit.component/deprecation config - `deprecate`, or a `range` the version's tag
/// satisfies (a range never covers a snap).
fn deprecated_at(repo: &Repository, model: &ModelComponent, version: &str) -> bool {
    if model.deprecated() {
        return true;
    }
    let Some(head) = model.head() else { return false };
    let Some(v) = Version::load(repo, &head).ok().flatten() else { return false };
    let Some(cfg) = v.value["extensions"].as_array().into_iter().flatten().find(|e| crate::models::ext_id(e).as_deref() == Some("teambit.component/deprecation")).map(|e| e["config"].clone()) else {
        return false;
    };
    if cfg["deprecate"] == true {
        return true;
    }
    let (Some(range), Some(tag)) = (cfg["range"].as_str(), crate::semver::Semver::parse(version)) else { return false };
    model.tags().iter().any(|(t, _)| t == version) && crate::install::range::Range::parse(range).is_some_and(|r| r.satisfies(&tag))
}

/// NonLoadedEnv approximation: the component's current env isn't a workspace component, isn't core,
/// and isn't installed in node_modules.
fn env_not_loaded(ctx: &WorkspaceContext, env: &str, comp_dir: &std::path::Path) -> Option<String> {
    let bare = env.split('@').next().unwrap_or(env);
    let cid = ctx.parse_id(bare).0;
    if ctx.components.contains_key(&cid) || crate::env_policy::is_core_env(bare) || crate::fs_version::is_core_aspect_id(bare) {
        return None;
    }
    let pkg = crate::deps::detect::component_package_name(&cid);
    if ctx.package_dir(comp_dir, &pkg).is_some() {
        return None;
    }
    Some(env.to_string())
}

/// The component's package name: the recorded `packageName`, else the default.
fn package_name_of(version: &Version, id: &ComponentId) -> String {
    version.value["extensions"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|e| crate::models::ext_id(e).as_deref() == Some(crate::fs_version::DEP_RESOLVER_ASPECT))
        .and_then(|e| e["data"]["packageName"].as_str().map(String::from))
        .unwrap_or_else(|| crate::deps::detect::component_package_name(id))
}

/// `<scope>/unmerged.json` ids.
fn read_unmerged(repo: &Repository) -> Result<HashSet<ComponentId>> {
    let v = crate::repo::read_json_opt(&repo.path.join("unmerged.json"))?;
    Ok(v.and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .map(|e| ComponentId::new(e["id"]["scope"].as_str().unwrap_or_default(), e["id"]["name"].as_str().unwrap_or_default()))
        .collect())
}

/// Strongly connected components with more than one node (Tarjan), each sorted.
fn find_cycles(graph: &HashMap<ComponentId, Vec<ComponentId>>) -> Vec<Vec<ComponentId>> {
    struct T<'a> {
        g: &'a HashMap<ComponentId, Vec<ComponentId>>,
        index: HashMap<&'a ComponentId, usize>,
        low: HashMap<&'a ComponentId, usize>,
        on: HashSet<&'a ComponentId>,
        stack: Vec<&'a ComponentId>,
        next: usize,
        out: Vec<Vec<ComponentId>>,
    }
    fn visit<'a>(t: &mut T<'a>, v: &'a ComponentId) {
        t.index.insert(v, t.next);
        t.low.insert(v, t.next);
        t.next += 1;
        t.stack.push(v);
        t.on.insert(v);
        for w in t.g.get(v).into_iter().flatten() {
            let Some((w, _)) = t.g.get_key_value(w) else { continue };
            if !t.index.contains_key(w) {
                visit(t, w);
                let lw = t.low[w];
                let lv = t.low.get_mut(v).unwrap();
                *lv = (*lv).min(lw);
            } else if t.on.contains(w) {
                let iw = t.index[w];
                let lv = t.low.get_mut(v).unwrap();
                *lv = (*lv).min(iw);
            }
        }
        if t.low[v] == t.index[v] {
            let mut scc = Vec::new();
            while let Some(w) = t.stack.pop() {
                t.on.remove(w);
                scc.push(w.clone());
                if w == v {
                    break;
                }
            }
            if scc.len() > 1 {
                scc.sort();
                t.out.push(scc);
            }
        }
    }
    let mut t = T { g: graph, index: HashMap::new(), low: HashMap::new(), on: HashSet::new(), stack: vec![], next: 0, out: vec![] };
    let mut keys: Vec<&ComponentId> = graph.keys().collect();
    keys.sort();
    for k in keys {
        if !t.index.contains_key(k) {
            visit(&mut t, k);
        }
    }
    t.out
}

/// `listExportPendingComponentsIds` for one model component, plus `getLocalTagsOrHashes`.
fn export_pending(
    repo: &Repository,
    refs: &RemoteRefs,
    lane: Option<&Lane>,
    model: &ModelComponent,
    workspace_version: Option<&str>,
) -> Result<Option<Staged>> {
    let id = model.id();
    let Some(ws_version) = workspace_version else {
        // not in .bitmap: lane-aware check only when the component is on the lane
        if lane.is_some_and(|l| l.contains(&id)) {
            return staged_from_divergence(repo, refs, lane, model, None);
        }
        let local = local_state_versions(model);
        return Ok((!local.is_empty()).then(|| Staged { id, versions: local }));
    };
    staged_from_divergence(repo, refs, lane, model, Some(ws_version))
}

fn staged_from_divergence(
    repo: &Repository,
    refs: &RemoteRefs,
    lane: Option<&Lane>,
    model: &ModelComponent,
    workspace_version: Option<&str>,
) -> Result<Option<Staged>> {
    let id = model.id();
    let heads = Heads::populate(model, lane, refs)?;
    let graph = VersionGraph::load(repo, &id)?;
    // detached-head: on main, compare from the .bitmap version rather than the head
    let source = match workspace_version.filter(|v| !v.is_empty() && !heads.on_lane) {
        Some(v) => model.resolve(v),
        None => heads.local().map(String::from),
    };
    let d = diverge(&graph, source.as_deref(), heads.target())?;
    if !d.is_source_ahead() {
        return Ok(None);
    }
    let mut hashes = d.source_only;
    if let Some(lane) = lane {
        // lean-lane filter: main-origin versions merged into the lane aren't re-exported
        let lane_head = lane.head_of(&id).cloned();
        let mut kept = Vec::new();
        for h in hashes {
            if lane_head.as_deref() == Some(h.as_str()) {
                kept.push(h);
                continue;
            }
            let Some(v) = Version::load(repo, &h)? else { continue };
            let lane_origin = !v.value["origin"]["lane"].is_null();
            let mutated = !v.value["squashed"].is_null() || !v.value["unrelated"].is_null();
            if lane_origin || mutated {
                kept.push(h);
            }
        }
        hashes = kept;
    }
    // the component is staged regardless of the filter; versions show what export would push
    let versions: Vec<String> = hashes.iter().rev().map(|h| model.display_version(h)).collect();
    Ok(Some(Staged { id, versions }))
}

/// `isLocallyChangedRegardlessOfLanes`: versions marked local in the model's `state`.
fn local_state_versions(model: &ModelComponent) -> Vec<String> {
    model.value["state"]["versions"]
        .as_object()
        .map(|m| m.iter().filter(|(_, s)| s["local"].as_bool().unwrap_or(false)).map(|(v, _)| v.clone()).collect())
        .unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
fn component_status(
    ws: &Workspace,
    ctx: &WorkspaceContext,
    repo: Option<&Repository>,
    refs: Option<&RemoteRefs>,
    lane: Option<&Lane>,
    unmerged: &HashSet<ComponentId>,
    ignore: &WorkspaceIgnore,
    cache: &StatCache,
    entry: &BitMapEntry,
    root_dirs: &[String],
) -> Result<ComponentStatus> {
    let mut st = ComponentStatus {
        id: entry.id(),
        version: entry.version().to_string(),
        is_new: entry.is_new(),
        pending_config: entry.config().is_some(),
        soft_tagged: entry.next_version().is_some(),
        local_only: entry.local_only(),
        locally_removed: entry.is_soft_removed(),
        during_merge: unmerged.contains(&entry.id()),
        ..Default::default()
    };
    let on_main = lane.is_none();
    // unavailable on main: an entry that only exists on lanes, whose model has a main head
    if on_main && !entry.is_available_on_current_lane() {
        if let Some(repo) = repo {
            st.unavailable_on_main = ModelComponent::load(repo, &st.id)?.is_some_and(|m| m.head().is_some());
        }
        return Ok(st);
    }
    let dir = ws.root.join(entry.root_dir());
    // marked deleted with its files still there (lane merge --no-snap of the other side's deletion): pending as
    // well - the snap records it and removes the files
    if dir.is_dir() && st.locally_removed && !st.is_new {
        let recorded = repo
            .and_then(|r| ModelComponent::load(r, &st.id).ok().flatten().and_then(|m| m.resolve(entry.version())).and_then(|h| crate::models::Version::load(r, &h).ok().flatten()))
            .is_some_and(|v| v.value["extensions"].as_array().into_iter().flatten().any(|e| crate::models::ext_id(e).as_deref() == Some("teambit.component/remove") && e["config"]["removed"] == true));
        if !recorded {
            st.pending_delete = true;
            return Ok(st);
        }
    }
    if !dir.is_dir() {
        if st.locally_removed && !st.is_new {
            // recorded already when the version it's on carries the removal
            let recorded = repo
                .and_then(|r| ModelComponent::load(r, &st.id).ok().flatten().and_then(|m| m.resolve(entry.version())).and_then(|h| crate::models::Version::load(r, &h).ok().flatten()))
                .is_some_and(|v| {
                    v.value["extensions"].as_array().into_iter().flatten().any(|e| crate::models::ext_id(e).as_deref() == Some("teambit.component/remove") && e["config"]["removed"] == true)
                });
            st.pending_delete = !recorded;
            // deleted here and diverged from the remote: merge-pending all the same (legacy lists it in both)
            if let (Some(r), Some(refs), false) = (repo, refs, st.during_merge) {
                if let Some(model) = ModelComponent::load(r, &st.id)? {
                    let heads = Heads::populate(&model, lane, refs)?;
                    let target = if heads.on_lane { heads.lane_head_remote.as_deref() } else { heads.remote_head.as_deref() };
                    let d = diverge(&VersionGraph::load(r, &st.id)?, heads.local(), target)?;
                    if d.is_diverged() {
                        st.merge_pending = Some((d.source_only.len(), d.target_only.len()));
                    }
                }
            }
            return Ok(st);
        }
        st.missing_dir = true;
        return Ok(st);
    }
    if st.is_new {
        // never snapped: dependencies are still detected (missing packages are issues, as in legacy, and
        // install resolves them), against an empty Version
        let prefix = format!("{}/", entry.root_dir());
        let nested: Vec<String> = root_dirs.iter().filter(|d| d.starts_with(&prefix) && d.len() > prefix.len()).cloned().collect();
        let files = component_files(ignore, entry.root_dir(), &nested)?;
        // its directory has no files left: not a component to snap (legacy: invalid)
        if files.is_empty() {
            st.main_file_missing = true;
            st.no_files = !dir_has_any_file(&dir);
            st.ignored_dir = !st.no_files;
            return Ok(st);
        }
        let hashes: std::collections::BTreeMap<String, String> = files.iter().map(|f| (f.relative_path.clone(), String::new())).collect();
        let empty = Version { hash: String::new(), value: serde_json::json!({ "extensions": [], "files": [] }) };
        if let Ok((fs_c, issues)) = from_filesystem(ctx, entry, &files, &hashes, &empty) {
            st.issues = issues;
            st.fs_component_deps = fs_c.dependencies.iter().chain(fs_c.dev_dependencies.iter()).map(|d| ctx.parse_id(d).0).collect();
        }
        // the same link/dist warnings as a snapped component (legacy reports them for new ones too); never for
        // the workspace root, it isn't linked or compiled
        if !dir.join("Cargo.toml").is_file() && entry.root_dir() != crate::workspace::files::WORKSPACE_ROOT_DIR {
            // manifest mode: the repo's package manager links the workspace packages, and not into the root
            // node_modules - pnpm links each one only into the node_modules of the packages depending on it (an
            // app nothing depends on is linked nowhere, nor needs to be). A dependent that can't resolve one has
            // the missing-packages issue; a root link Bit's layout would make isn't one.
            let linked_by_package_manager = ws.is_manifest_mode();
            let pkg_dir = ws.root.join("node_modules").join(crate::deps::detect::component_package_name(&st.id));
            let pkg = crate::deps::detect::component_package_name(&st.id);
            // compiled before (bitx's compile record has it): its dist went missing; never compiled isn't an issue yet
            let compiled_before = std::fs::read_to_string(ws.root.join("node_modules").join(".bitx-compile.json"))
                .ok()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                .is_some_and(|v| v.get(&pkg).is_some());
            if !pkg_dir.exists() {
                if !linked_by_package_manager {
                    st.warnings.push("MissingLinksFromNodeModulesToSrc");
                }
            } else if compiled_before && !pkg_dir.join("dist").exists() {
                st.warnings.push("MissingDists");
            }
        }
        if !st.issues.import_from_directory.is_empty() {
            st.warnings.push("ImportFromDirectory");
        }
        return Ok(st);
    }
    let (Some(repo), Some(refs)) = (repo, refs) else {
        st.import_pending = true;
        return Ok(st);
    };
    let Some(model) = ModelComponent::load(repo, &st.id)? else {
        st.import_pending = true;
        return Ok(st);
    };
    let Some(version_hash) = model.resolve(entry.version()) else {
        st.import_pending = true;
        return Ok(st);
    };
    let Some(version) = Version::load(repo, &version_hash)? else {
        st.import_pending = true;
        return Ok(st);
    };

    st.version_date = version.date_ms();
    st.version_author = version.value["log"]["username"].as_str().map(String::from);
    st.stored_env = version.env();
    // deprecation is recorded on the version (teambit.component/deprecation); older components on the model
    st.deprecated = model.deprecated()
        || version.value["extensions"].as_array().into_iter().flatten().any(|e| crate::models::ext_id(e).as_deref() == Some("teambit.component/deprecation") && e["config"]["deprecate"] == true);

    // files: relativePath → sha1(content) against the Version's file refs
    let prefix = format!("{}/", entry.root_dir());
    let nested: Vec<String> =
        root_dirs.iter().filter(|d| d.starts_with(&prefix) && d.len() > prefix.len()).cloned().collect();
    let on_disk = component_files(ignore, entry.root_dir(), &nested)?;
    if on_disk.is_empty() {
        st.ignored_dir = true;
        st.no_files = !dir_has_any_file(&ws.root.join(entry.root_dir()));
    }
    if !entry.main_file().is_empty() && !on_disk.iter().any(|f| f.relative_path == entry.main_file()) {
        st.main_file_missing = true;
    }
    let mut hashes = std::collections::BTreeMap::new();
    for f in &on_disk {
        // (the workspace-root component's .bitmap: compared as versioned, never from the stat cache)
        let h = if entry.root_dir() == crate::workspace::files::WORKSPACE_ROOT_DIR && f.relative_path == ".bitmap" {
            crate::object::RawObject::source(crate::workspace::files::contents_for_versioning(".", ".bitmap", crate::workspace::files::normalize_eol(std::fs::read(&f.abs)?))).hash
        } else {
            cache.hash(&format!("{prefix}{}", f.relative_path), &f.abs)?
        };
        hashes.insert(f.relative_path.clone(), h);
    }
    let mut stored: HashMap<String, String> =
        version.files().into_iter().map(|f| (f.relative_path, f.hash)).collect();
    // an emptied file object (a corrupted scope; one stat each - its content isn't read) fails like legacy's inflate
    if let Some(h) = stored.values().find(|h| std::fs::metadata(repo.object_path(h)).is_ok_and(|m| m.len() == 0)) {
        anyhow::bail!("fatal: zlib.inflate of \"{}\" has failed with an error: \"unexpected end of file\"\ntry running bitx import --all-history to fix the corrupted objects", repo.object_path(h).display());
    }
    // a workspace-root component written into a directory of its own: its versioned .bitmap is never written there
    // (a nested map makes a broken nested workspace), so its absence isn't a change
    if entry.root_dir() != crate::workspace::files::WORKSPACE_ROOT_DIR && !hashes.contains_key(".bitmap") {
        stored.remove(".bitmap");
    }
    for (path, hash) in &hashes {
        match stored.remove(path) {
            None => st.file_changes.push(FileChange::Added(path.clone())),
            Some(h) if &h != hash => st.file_changes.push(FileChange::Modified(path.clone())),
            Some(_) => {}
        }
    }
    let mut removed: Vec<String> = stored.into_keys().collect();
    removed.sort();
    st.file_changes.extend(removed.into_iter().map(FileChange::Removed));

    // everything else Version.id() hashes: deps, packages, env/extensions, main file (components that
    // exist only on a lane have no main head, and need it as much)
    {
        let (fs_c, issues) = from_filesystem(ctx, entry, &on_disk, &hashes, &version)?;
        st.modified_reasons = Comparable::from_version(&version).diff(&fs_c).into_iter().filter(|r| r != "files").collect();
        st.issues = issues;
        st.fs_component_deps = fs_c
            .dependencies
            .iter()
            .chain(fs_c.dev_dependencies.iter())
            .chain(fs_c.extension_dependencies.iter())
            .map(|d| ctx.parse_id(d).0)
            .collect();
        st.env_not_loaded = st.issues.env.clone().and_then(|env| env_not_loaded(ctx, &env, &dir));
    }
    // warnings: the component's package link in node_modules, and its compiled dist (JS components only:
    // a Cargo crate is never linked into node_modules)
    let pkg_dir = ws.root.join("node_modules").join(package_name_of(&version, &st.id));
    let is_crate = dir.join("Cargo.toml").is_file();
    if is_crate || entry.root_dir() == crate::workspace::files::WORKSPACE_ROOT_DIR {
    } else if !pkg_dir.exists() {
        // (manifest mode: see the new component's case)
        if !ws.is_manifest_mode() {
            st.warnings.push("MissingLinksFromNodeModulesToSrc");
        }
    } else if !pkg_dir.join("dist").exists() && compiled_before(ws, &package_name_of(&version, &st.id)) {
        // (like a new component: a dist that went missing; never compiled - a clone or import -x - isn't an issue yet)
        st.warnings.push("MissingDists");
    }
    if !st.issues.import_from_directory.is_empty() {
        st.warnings.push("ImportFromDirectory");
    }
    // a workspace component it depends on at a version its config sets (deps set, variants, env): not the
    // workspace's version - legacy's PinnedDependencies (not a blocker)
    // (legacy filters by workspace.hasId: an external component pinned by the config isn't one)
    let workspace_deps: Vec<ComponentId> = st.fs_component_deps.iter().filter(|d| ctx.components.contains_key(d)).cloned().collect();
    if has_pinned_dependency(entry, &version, &workspace_deps) {
        st.warnings.push("PinnedDependencies");
    }
    // remotely soft-removed: the stored version carries `teambit.component/remove` config removed:true
    st.remotely_removed = !st.during_merge
        && version.value["extensions"].as_array().into_iter().flatten().any(|e| {
            crate::models::ext_id(e).as_deref() == Some("teambit.component/remove") && e["config"]["removed"].as_bool() == Some(true)
        })
        // (recovered here: `removed: false`, or the aspect unset with "-")
        && entry.config().and_then(|c| c.get("teambit.component/remove")).map_or(true, |v| v.as_str() != Some("-") && v["removed"] != false);
    // snapped on main (tag pending): main head is a snap
    if on_main && !st.during_merge && !st.local_only {
        if let Some(head) = model.head() {
            if model.tag_of(&head).is_none() {
                st.snapped_head = Some(head);
            }
        }
    }

    let heads = Heads::populate(&model, lane, refs)?;
    let graph = VersionGraph::load(repo, &st.id)?;
    if !heads.on_lane {
        crate::heads::ensure_local_head(repo, &graph, &model, &st.id)?;
    }

    // merge pending (getDivergeDataForMergePending): local vs remote heads, no detached-head handling
    if !st.during_merge {
        let target = if heads.on_lane { heads.lane_head_remote.as_deref() } else { heads.remote_head.as_deref() };
        let d = diverge(&graph, heads.local(), target)?;
        if d.is_diverged() {
            st.merge_pending = Some((d.source_only.len(), d.target_only.len()));
        }
    }

    // outdated (components-list.ts listOutdatedComponents)
    let on_lane_but_missing = lane.is_some_and(|l| !l.components.contains_key(&st.id));
    if st.merge_pending.is_none() && !st.during_merge && !on_lane_but_missing {
        let latest_locally = heads.head_regardless_of_lane().map(|h| model.display_version(h));
        let remote = heads.lane_head_remote.as_deref().or(heads.remote_head.as_deref());
        let head_include_remote = match (remote, heads.head_regardless_of_lane()) {
            (None, _) => latest_locally.clone(),
            (Some(r), None) => Some(r.to_string()),
            (Some(_), Some(_)) if heads.on_lane && heads.lane_head_remote.is_none() => latest_locally.clone(),
            (Some(r), Some(_)) => {
                let source = if heads.on_lane { heads.local().map(String::from) } else { Some(version_hash.clone()) };
                let d = diverge(&graph, source.as_deref(), heads.target())?;
                if d.is_target_ahead() { Some(model.display_version(r)) } else { latest_locally.clone() }
            }
        };
        let latest_greater = match &latest_locally {
            None => false,
            Some(latest) => {
                match (crate::semver::Semver::parse(latest), crate::semver::Semver::parse(entry.version())) {
                    (Some(a), Some(b)) => a > b,
                    _ if latest == entry.version() => false,
                    _ => model.resolve(latest) != Some(version_hash.clone()),
                }
            }
        };
        if head_include_remote != latest_locally || latest_greater {
            st.outdated_to = head_include_remote;
            st.outdated_latest_tag = model.latest_tag().map(|(t, _)| t);
        }
    }
    Ok(st)
}

/// Whether bitx's compile record has the package: compiled before, so a missing dist went missing.
fn compiled_before(ws: &Workspace, pkg: &str) -> bool {
    // (read per call: a long-running server's status sees compiles as they happen)
    std::fs::read_to_string(ws.root.join("node_modules").join(".bitx-compile.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .is_some_and(|v| v.get(pkg).is_some())
}

/// Whether one of `deps` (workspace components) has its version set in the component's dependency-resolver config
/// (.bitmap, else what its version recorded).
fn has_pinned_dependency(entry: &crate::workspace::BitMapEntry, version: &Version, deps: &[ComponentId]) -> bool {
    if deps.is_empty() {
        return false;
    }
    let from_bitmap = entry.config().and_then(|c| c.get(crate::fs_version::DEP_RESOLVER_ASPECT)).cloned();
    let from_version = || {
        version.value["extensions"].as_array().and_then(|a| a.iter().find(|e| crate::models::ext_id(e).as_deref() == Some(crate::fs_version::DEP_RESOLVER_ASPECT)).map(|e| e["config"].clone()))
    };
    let Some(cfg) = from_bitmap.or_else(from_version) else { return false };
    deps.iter().any(|d| {
        let pkg = crate::deps::detect::component_package_name(d);
        ["dependencies", "devDependencies", "peerDependencies"].iter().any(|f| {
            let v = &cfg["policy"][*f][&pkg];
            v.as_str().or(v["version"].as_str()).is_some_and(|v| v != "-" && v != "+")
        })
    })
}
