//! Build the fields legacy Bit hashes in `Version.id()` (version.ts:323-372) for both sides:
//! the stored Version and the component on the filesystem. Comparing them field by field gives the
//! same "modified" answer as `Consumer.isComponentModified`, plus the reason.
//! See docs/research/status.md ("Modified").

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::Result;
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde_json::{Map, Value};

use crate::deps::core_aspects::is_core_aspect_package;
use crate::env_policy::{component_policy, core_env_policy, env_jsonc_policy, self_policy, PolicyEntry};
use crate::deps::detect::component_package_name;
use crate::deps::{is_builtin, is_relative, package_name, scan_file};
use crate::models::{ext_id, ComponentId, Version};
use crate::workspace::files::ComponentFile;
use crate::workspace::BitMapEntry;

pub const ENVS_ASPECT: &str = "teambit.envs/envs";
pub const DEP_RESOLVER_ASPECT: &str = "teambit.dependencies/dependency-resolver";
pub const DEV_FILES_ASPECT: &str = "teambit.component/dev-files";

/// The hashed fields, in comparable form.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Comparable {
    pub main_file: String,
    pub files: BTreeMap<String, String>,
    pub dependencies: BTreeSet<String>,
    pub dev_dependencies: BTreeSet<String>,
    pub extension_dependencies: BTreeSet<String>,
    pub packages: BTreeMap<String, String>,
    pub dev_packages: BTreeMap<String, String>,
    pub peer_packages: BTreeMap<String, String>,
    /// extension id (no version) → config (without `__specific`); empty configs dropped
    pub extensions: BTreeMap<String, Value>,
    /// force:true policy entries: lifecycle key → {package: version}
    pub overrides: BTreeMap<String, BTreeMap<String, String>>,
}

impl Comparable {
    pub fn from_version(v: &Version) -> Self {
        let mut c = Comparable {
            main_file: v.main_file().unwrap_or_default().to_string(),
            files: v.files().into_iter().map(|f| (f.relative_path, f.hash)).collect(),
            ..Default::default()
        };
        c.dependencies = dep_ids(&v.value["dependencies"]);
        c.dev_dependencies = dep_ids(&v.value["devDependencies"]);
        c.packages = str_map(&v.value["packageDependencies"]);
        c.dev_packages = str_map(&v.value["devPackageDependencies"]);
        c.peer_packages = str_map(&v.value["peerPackageDependencies"]);
        if let Some(o) = v.value["overrides"].as_object() {
            for (k, m) in o {
                let m = str_map(m);
                if !m.is_empty() {
                    c.overrides.insert(k.clone(), m);
                }
            }
        }
        for ext in v.value["extensions"].as_array().into_iter().flatten() {
            let Some(id) = ext_id(ext) else { continue };
            if let Some(eid) = ext.get("extensionId").filter(|e| e.is_object()) {
                let ver = eid["version"].as_str().unwrap_or_default();
                c.extension_dependencies.insert(if ver.is_empty() { id.clone() } else { format!("{id}@{ver}") });
            }
            if let Some(cfg) = clean_config(&ext["config"]) {
                c.extensions.insert(id, cfg);
            }
        }
        c
    }

    /// Human-readable differences (empty = not modified).
    pub fn diff(&self, fs: &Comparable) -> Vec<String> {
        let mut out = Vec::new();
        if self.main_file != fs.main_file {
            out.push(format!("main file: {} → {}", self.main_file, fs.main_file));
        }
        if self.files != fs.files {
            out.push("files".into());
        }
        set_diff(&mut out, "dependencies", &self.dependencies, &fs.dependencies);
        set_diff(&mut out, "devDependencies", &self.dev_dependencies, &fs.dev_dependencies);
        set_diff(&mut out, "extensionDependencies", &self.extension_dependencies, &fs.extension_dependencies);
        map_diff(&mut out, "packageDependencies", &self.packages, &fs.packages);
        map_diff(&mut out, "devPackageDependencies", &self.dev_packages, &fs.dev_packages);
        map_diff(&mut out, "peerPackageDependencies", &self.peer_packages, &fs.peer_packages);
        if self.overrides != fs.overrides {
            out.push("overrides".into());
        }
        for (id, cfg) in &fs.extensions {
            match self.extensions.get(id) {
                None => out.push(format!("config: + {id}")),
                Some(old) if old != cfg => out.push(format!("config: ~ {id}")),
                _ => {}
            }
        }
        for id in self.extensions.keys() {
            if !fs.extensions.contains_key(id) {
                out.push(format!("config: - {id}"));
            }
        }
        out
    }
}

fn set_diff(out: &mut Vec<String>, label: &str, a: &BTreeSet<String>, b: &BTreeSet<String>) {
    for x in b.difference(a) {
        out.push(format!("{label}: + {x}"));
    }
    for x in a.difference(b) {
        out.push(format!("{label}: - {x}"));
    }
}

fn map_diff(out: &mut Vec<String>, label: &str, a: &BTreeMap<String, String>, b: &BTreeMap<String, String>) {
    for (k, v) in b {
        match a.get(k) {
            None => out.push(format!("{label}: + {k}@{v}")),
            Some(old) if old != v => out.push(format!("{label}: ~ {k} {old} → {v}")),
            _ => {}
        }
    }
    for k in a.keys() {
        if !b.contains_key(k) {
            out.push(format!("{label}: - {k}"));
        }
    }
}

/// `config` without `__specific`; `"-"` → `{}`; empty → None (dropped by `toConfigArray`).
fn clean_config(cfg: &Value) -> Option<Value> {
    match cfg {
        Value::Object(m) => {
            let mut m = m.clone();
            m.shift_remove("__specific");
            (!m.is_empty()).then_some(Value::Object(m))
        }
        Value::String(s) if s == "-" => None,
        Value::Null => None,
        other => Some(other.clone()),
    }
}

fn dep_ids(v: &Value) -> BTreeSet<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .map(|d| {
            let id = &d["id"];
            let base = match id["scope"].as_str() {
                Some(s) if !s.is_empty() => format!("{s}/{}", id["name"].as_str().unwrap_or_default()),
                _ => id["name"].as_str().unwrap_or_default().to_string(),
            };
            match id["version"].as_str() {
                Some(ver) => format!("{base}@{ver}"),
                None => base,
            }
        })
        .collect()
}

fn str_map(v: &Value) -> BTreeMap<String, String> {
    v.as_object()
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())).collect())
        .unwrap_or_default()
}

/// Workspace-wide inputs shared by every component.
pub struct WorkspaceContext {
    pub root: PathBuf,
    /// id → (version in .bitmap, rootDir); during a snap, the versions it's making
    pub components: HashMap<ComponentId, (String, String)>,
    /// id → version in .bitmap as read (before a snap's new versions)
    pub bitmap_versions: HashMap<ComponentId, String>,
    /// package name → workspace component
    pub packages: HashMap<String, ComponentId>,
    /// components soft-deleted in .bitmap (`delete --lane`: their entry stays until the deletion is snapped)
    pub soft_removed: HashSet<ComponentId>,
    /// the package root (a single-package repo's own package, tracked at "."): owns every path no other component does
    pub package_root: Option<ComponentId>,
    pub policy_dependencies: BTreeMap<String, String>,
    pub policy_peers: BTreeMap<String, String>,
    pub variants: Vec<(String, Map<String, Value>)>,
    pkg_json_cache: Mutex<HashMap<(PathBuf, String), Option<std::sync::Arc<Value>>>>,
    /// (directory, package) → the nearest node_modules/<package>: every file of every component asks
    pkg_dir_cache: Mutex<HashMap<(PathBuf, String), Option<PathBuf>>>,
    /// (package dir, import subpath) → the non-main file it reaches, if any
    non_main_cache: Mutex<HashMap<(PathBuf, String), Option<String>>>,
    /// (package, version) → its copy in the package store (node_modules/.pnpm, .bit_roots)
    store_cache: Mutex<HashMap<(String, String), Option<PathBuf>>>,
    /// node_modules/.pnpm's entries, listed once
    pnpm_entries: std::sync::OnceLock<Vec<String>>,
    /// an env package dir → its env.jsonc policy (components share envs)
    env_policy_cache: Mutex<HashMap<PathBuf, Option<Vec<PolicyEntry>>>>,
    /// bit.lock's roots: package name → (version, recorded integrity), read on first use
    lock_roots: std::sync::OnceLock<HashMap<String, (String, Option<String>)>>,
    /// installed versions from bit.lock before node_modules (install's status)
    pub lock_first: bool,
    /// leave the workspace variants out of components' config (legacy's excludeOrigins WorkspaceVariants: the
    /// config `eject-conf` writes)
    pub exclude_variants: bool,
    /// leave components' component.json out of their config (the config their versions recorded, for rewriting it)
    pub exclude_component_json: bool,
    /// workspace.jsonc's aspect configs (top-level keys)
    aspect_configs: Map<String, Value>,
    /// components during a merge: their merged config (unmerged.json + the resolved merge-conflict file),
    /// or why it can't be used (conflict markers left)
    pub merge_configs: HashMap<ComponentId, std::result::Result<Map<String, Value>, String>>,
    /// manifest mode: a component's dependencies as its imports and its env say, the package.json's dependency fields
    /// left out (its `bit` field's exceptions kept) - what `bitx deps fix` compares the package.json with
    pub derive_manifest_deps: bool,
}

impl WorkspaceContext {
    /// Whether an aspect id names an env: a core env, or a workspace component that is one (its env file or
    /// env.jsonc in its root dir).
    pub fn is_env_id(&self, id: &str) -> bool {
        if crate::env_policy::is_core_env(id) {
            return true;
        }
        let cid = self.parse_id(id).0;
        let Some((_, root_dir)) = self.components.get(&cid) else {
            // an exported env (installed as a package): the scope's version of it uses the env env
            return self.scope_says_env(&cid);
        };
        // its own env is `teambit.envs/env` (a variant configuring it so)
        let env_by_config = self.matching_variants(&cid, root_dir).iter().any(|v| {
            v.contains_key("teambit.envs/env") || v.get(ENVS_ASPECT).and_then(|c| c["env"].as_str()).is_some_and(|e| e.split('@').next() == Some("teambit.envs/env"))
        });
        let dir = self.root.join(root_dir);
        env_by_config
            || dir.join("env.jsonc").is_file()
            || std::fs::read_dir(&dir).into_iter().flatten().flatten().any(|e| e.file_name().to_string_lossy().contains(".bit-env."))
            // an older aspect-based env: an aspect whose provider registers an env (`envs.registerEnv(...)`)
            || std::fs::read_dir(&dir).into_iter().flatten().flatten().any(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                (n.ends_with(".ts") || n.ends_with(".tsx") || n.ends_with(".js")) && !n.ends_with(".d.ts") && std::fs::read_to_string(e.path()).is_ok_and(|s| s.contains("registerEnv("))
            })
    }

    /// The local scope has `id` and its latest version's env is `teambit.envs/env` (legacy isUsingEnvEnv).
    fn scope_says_env(&self, id: &ComponentId) -> bool {
        if id.scope.is_empty() {
            return false;
        }
        let Ok(repo) = crate::repo::Repository::open(crate::workspace::scope_path_for(&self.root)) else { return false };
        let Some(model) = crate::models::ModelComponent::load(&repo, id).ok().flatten() else { return false };
        let Some(head) = model.head().or_else(|| model.latest_tag().map(|(_, h)| h)) else { return false };
        crate::models::Version::load(&repo, &head).ok().flatten().and_then(|v| v.env()).is_some_and(|e| e.split('@').next() == Some("teambit.envs/env"))
    }

    /// A `scope/name@version` string as an id: a scope without a dot (a local scope like `my-scope`) can't be told from
    /// the name by its form, so an unscoped parse that names a workspace component is that component.
    pub fn parse_id(&self, s: &str) -> (ComponentId, Option<String>) {
        let (cid, ver) = ComponentId::parse(s);
        if cid.scope.is_empty() {
            if let Some(known) = self.components.keys().find(|k| !k.scope.is_empty() && k.to_string() == cid.name) {
                return (known.clone(), ver);
            }
            // not a workspace component (an exported env, an aspect from a remote): `scope/name`, as legacy reads
            // it - unless a workspace component has that very name (a namespaced name like `utils/is-type`)
            if !self.components.keys().any(|k| k.name == cid.name) {
                if let Some((scope, name)) = cid.name.split_once('/') {
                    return (ComponentId::new(scope, name), ver);
                }
            }
        }
        (cid, ver)
    }

    pub fn new(root: &Path, entries: &[BitMapEntry], workspace_config: Option<&Value>) -> Self {
        let mut components = HashMap::new();
        let mut packages = HashMap::new();
        let mut soft_removed = HashSet::new();
        for e in entries {
            let id = e.id();
            if e.is_soft_removed() {
                soft_removed.insert(id.clone());
            }
            packages.insert(component_package_name(&id), id.clone());
            components.insert(id, (e.version().to_string(), e.root_dir().to_string()));
        }
        let policy = workspace_config.map(|c| &c[DEP_RESOLVER_ASPECT]["policy"]);
        let variants = workspace_config
            .and_then(|c| c["teambit.workspace/variants"].as_object())
            .map(|m| m.iter().filter_map(|(k, v)| v.as_object().map(|o| (k.clone(), o.clone()))).collect())
            .unwrap_or_default();
        let bitmap_versions = components.iter().map(|(id, (v, _))| (id.clone(), v.clone())).collect();
        let package_root = entries.iter().find(|e| e.is_package_root()).map(|e| e.id());
        Self {
            root: root.to_path_buf(),
            components,
            bitmap_versions,
            packages,
            soft_removed,
            package_root,
            policy_dependencies: policy.map(|p| str_map(&p["dependencies"])).unwrap_or_default(),
            policy_peers: policy.map(|p| str_map(&p["peerDependencies"])).unwrap_or_default(),
            variants,
            pkg_json_cache: Mutex::new(HashMap::new()),
            pkg_dir_cache: Mutex::new(HashMap::new()),
            non_main_cache: Mutex::new(HashMap::new()),
            store_cache: Mutex::new(HashMap::new()),
            pnpm_entries: std::sync::OnceLock::new(),
            env_policy_cache: Mutex::new(HashMap::new()),
            lock_roots: std::sync::OnceLock::new(),
            lock_first: false,
            exclude_variants: false,
            exclude_component_json: false,
            aspect_configs: workspace_config.and_then(|c| c.as_object().cloned()).unwrap_or_default(),
            merge_configs: load_merge_configs(root),
            derive_manifest_deps: false,
        }
    }

    /// An aspect's config in workspace.jsonc (Null when it isn't configured).
    pub fn workspace_config_aspect(&self, id: &str) -> Value {
        self.aspect_configs.get(id).cloned().unwrap_or(Value::Null)
    }

    /// Register custom package names from stored dependency data (`packageName`).
    pub fn add_package_name(&mut self, name: String, id: ComponentId) {
        self.packages.entry(name).or_insert(id);
    }

    fn component_at(&self, ws_rel_path: &str) -> Option<ComponentId> {
        self.components
            .iter()
            .filter(|(_, (_, dir))| ws_rel_path == dir || ws_rel_path.starts_with(&format!("{dir}/")))
            .max_by_key(|(_, (_, dir))| dir.len())
            .map(|(id, _)| id.clone())
            // a package root owns whatever no other component does (its nested components carve theirs out); the
            // legacy workspace-root doesn't (a member's relative import of a root file stays UntrackedDependencies)
            .or_else(|| self.package_root.clone())
    }

    /// `node_modules/<pkg>` directory, looked up from `dir` upwards to the workspace root.
    pub fn package_dir(&self, dir: &Path, pkg: &str) -> Option<PathBuf> {
        let key = (dir.to_path_buf(), pkg.to_string());
        if let Some(v) = self.pkg_dir_cache.lock().unwrap().get(&key) {
            return v.clone();
        }
        let mut d = Some(dir);
        let mut found = None;
        while let Some(cur) = d {
            let p = cur.join("node_modules").join(pkg);
            if p.join("package.json").is_file() {
                found = Some(p);
                break;
            }
            if cur == self.root {
                break;
            }
            d = cur.parent();
        }
        self.pkg_dir_cache.lock().unwrap().insert(key, found.clone());
        found
    }

    /// An installed copy of `pkg` at exactly `version` (snaps as `0.0.0-<hash>`): the regular lookup,
    /// else any copy under node_modules/.pnpm or node_modules/.bit_roots.
    pub fn installed_package_at(&self, dir: &Path, pkg: &str, version: &str) -> Option<PathBuf> {
        let wanted = |p: &Path| -> bool {
            std::fs::read(p.join("package.json")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).is_some_and(|pj| {
                let v = pj["version"].as_str().unwrap_or_default();
                v == version || v == format!("0.0.0-{version}") || pj["componentId"]["version"].as_str() == Some(version)
            })
        };
        if let Some(d) = self.package_dir(dir, pkg) {
            if wanted(&d) {
                return Some(d);
            }
        }
        // the store copy doesn't depend on `dir`: looked up once per package version
        let key = (pkg.to_string(), version.to_string());
        if let Some(v) = self.store_cache.lock().unwrap().get(&key) {
            return v.clone();
        }
        let found = self.store_copy(pkg, version, &wanted);
        self.store_cache.lock().unwrap().insert(key, found.clone());
        found
    }

    fn store_copy(&self, pkg: &str, version: &str, wanted: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
        let nm = self.root.join("node_modules");
        let flat = pkg.replace('/', "+");
        let entries = self.pnpm_entries.get_or_init(|| {
            std::fs::read_dir(nm.join(".pnpm")).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect()
        });
        for prefix in [format!("{flat}@{version}"), format!("{flat}@0.0.0-{version}")] {
            for name in entries {
                if name == &prefix || name.starts_with(&format!("{prefix}_")) || name.starts_with(&format!("{prefix}(")) {
                    let d = nm.join(".pnpm").join(name).join("node_modules").join(pkg);
                    if wanted(&d) {
                        return Some(d);
                    }
                }
            }
        }
        if let Ok(entries) = std::fs::read_dir(nm.join(".bit_roots")) {
            for e in entries.flatten() {
                let d = e.path().join("node_modules").join(pkg);
                if wanted(&d) {
                    return Some(d);
                }
            }
        }
        None
    }

    /// `node_modules/<pkg>/package.json`, looked up from `dir` upwards to the workspace root.
    pub fn package_json(&self, dir: &Path, pkg: &str) -> Option<std::sync::Arc<Value>> {
        let key = (dir.to_path_buf(), pkg.to_string());
        if let Some(v) = self.pkg_json_cache.lock().unwrap().get(&key) {
            return v.clone();
        }
        let mut d = Some(dir).filter(|_| !self.lock_first || self.locked_package_json(pkg).is_none());
        let mut found = if self.lock_first { self.locked_package_json(pkg).map(std::sync::Arc::new) } else { None };
        while let Some(cur) = d {
            let p = cur.join("node_modules").join(pkg).join("package.json");
            if let Ok(s) = std::fs::read(&p) {
                found = serde_json::from_slice(&s).ok().map(std::sync::Arc::new);
                break;
            }
            if cur == self.root {
                break;
            }
            d = cur.parent();
        }
        self.pkg_json_cache.lock().unwrap().insert(key, found.clone());
        found
    }

    /// `pkg`'s package.json as bit.lock installs it: from the package store (content-addressed by the
    /// recorded integrity, so the same every run), else its name and version.
    fn locked_package_json(&self, pkg: &str) -> Option<Value> {
        let roots = self.lock_roots.get_or_init(|| {
            let packages = crate::workspace::manifest::read_packages(&self.root).unwrap_or(Value::Null);
            packages["roots"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(name, id)| {
                    let id = id.as_str()?;
                    let base = id.split('(').next()?;
                    let version = base.strip_prefix(&format!("{name}@"))?;
                    let integrity = [id, base].iter().find_map(|k| packages["resolved"][*k]["integrity"].as_str()).map(String::from);
                    Some((name.clone(), (version.to_string(), integrity)))
                })
                .collect()
        });
        let (version, integrity) = roots.get(pkg)?;
        let stored = integrity.as_deref().and_then(|i| {
            let dir = crate::install::registry::Store::open().ok()?.path_for(i).ok()?;
            dir.join(".complete").exists().then(|| std::fs::read(dir.join("package.json")).ok()).flatten()
        });
        stored
            .and_then(|b| serde_json::from_slice(&b).ok())
            .or_else(|| Some(serde_json::json!({ "name": pkg, "version": version })))
    }

    /// Variants matching a component, least specific first (so later entries win).
    /// The env the workspace variants matching a component set (legacy hasEnvConfigured from the variants): the
    /// most specific variant's `teambit.envs/envs.env`, or an env aspect it lists (`"teambit.react/react": {}`).
    pub fn variant_env(&self, id: &ComponentId, root_dir: &str) -> Option<String> {
        self.matching_variants(id, root_dir).into_iter().rev().find_map(|v| {
            v.get(ENVS_ASPECT)
                .and_then(|c| c["env"].as_str())
                .map(|e| e.split('@').next().unwrap_or(e).to_string())
                .or_else(|| v.keys().find(|k| !k.starts_with('$') && self.is_env_id(k.split('@').next().unwrap_or(k))).map(|k| k.split('@').next().unwrap_or(k).to_string()))
        })
    }

    pub(crate) fn matching_variants(&self, id: &ComponentId, root_dir: &str) -> Vec<&Map<String, Value>> {
        let mut matched: Vec<(usize, &Map<String, Value>)> = Vec::new();
        for (pattern, cfg) in &self.variants {
            if let Some(spec) = variant_specificity(pattern, id, root_dir) {
                matched.push((spec, cfg));
            }
        }
        matched.sort_by_key(|(s, _)| *s);
        matched.into_iter().map(|(_, c)| c).collect()
    }
}

/// An aspect's config from the workspace variants matching a component: the most specific variant that
/// configures it (legacy merges variants most-specific-first).
/// Each component's merge config (legacy AspectsMerger: the merge-conflict file's entry, once resolved, combined
/// with unmerged.json's mergedConfig - arrays concatenated).
fn load_merge_configs(root: &Path) -> HashMap<ComponentId, std::result::Result<Map<String, Value>, String>> {
    let mut out = HashMap::new();
    let scope = [root.join(".bit"), root.join(".git").join("bit")].into_iter().find(|p| p.join("unmerged.json").exists());
    let mut merged: HashMap<ComponentId, Map<String, Value>> = HashMap::new();
    if let Some(entries) = scope.and_then(|s| std::fs::read(s.join("unmerged.json")).ok()).and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
        for e in entries.as_array().into_iter().flatten() {
            if let Some(m) = e["mergedConfig"].as_object() {
                merged.insert(ComponentId::new(e["id"]["scope"].as_str().unwrap_or_default(), e["id"]["name"].as_str().unwrap_or_default()), m.clone());
            }
        }
    }
    let mut conflicts: HashMap<ComponentId, std::result::Result<Map<String, Value>, String>> = HashMap::new();
    if let Ok(src) = std::fs::read_to_string(root.join("merge-conflict")) {
        let divider = "-".repeat(80);
        let kept: Vec<&str> = src.split('\n').filter(|l| *l != divider && !l.starts_with('#')).collect();
        for item in kept.join("\n").split("[*]") {
            let mut lines = item.split('\n');
            let id = lines.next().unwrap_or_default().trim();
            if id.is_empty() {
                continue;
            }
            let body: Vec<&str> = lines.collect();
            let body = body.join("\n");
            let parsed = match serde_json::from_str::<Value>(&body) {
                Ok(Value::Object(m)) => Ok(m),
                _ if body.contains("<<<<<<<") || body.contains(">>>>>>>") => {
                    Err(format!("{} has unresolved configuration conflicts for {id}: resolve them, then snap", root.join("merge-conflict").display()))
                }
                _ => Err(format!("unable to parse the merge-conflict entry for {id}: its JSON is invalid")),
            };
            // (the id always has its scope here, a dotless one - a scope directory - included)
            let cid = match ComponentId::parse(id).0 {
                c if c.scope.is_empty() => c.name.split_once('/').map(|(s, n)| ComponentId::new(s, n)).unwrap_or(c),
                c => c,
            };
            conflicts.insert(cid, parsed);
        }
    }
    for (id, c) in conflicts {
        // (unmerged.json's merged config is taken either way: an unresolved entry must not fall back to it)
        let from_unmerged = merged.remove(&id);
        let combined = match c {
            Err(e) => Err(e),
            Ok(mut conf) => {
                if let Some(m) = from_unmerged {
                    merge_with_concat(&mut conf, m);
                }
                Ok(conf)
            }
        };
        out.insert(id, combined);
    }
    for (id, m) in merged {
        out.insert(id, Ok(m));
    }
    out
}

/// lodash mergeWith(target, src) concatenating arrays
fn merge_with_concat(target: &mut Map<String, Value>, src: Map<String, Value>) {
    for (k, v) in src {
        match (target.get_mut(&k), v) {
            (Some(Value::Array(a)), Value::Array(b)) => a.extend(b),
            (Some(Value::Object(a)), Value::Object(b)) => merge_with_concat(a, b),
            (_, v) => {
                target.insert(k, v);
            }
        }
    }
}

pub fn variant_aspect_config(workspace_config: &Value, id: &ComponentId, root_dir: &str, aspect: &str) -> Option<Value> {
    let variants = workspace_config["teambit.workspace/variants"].as_object()?;
    let mut best: Option<(usize, &Value)> = None;
    for (pattern, cfg) in variants {
        let Some(c) = cfg.get(aspect) else { continue };
        if let Some(spec) = variant_specificity(pattern, id, root_dir) {
            // later patterns win ties, like legacy's reversed stable sort
            if best.is_none_or(|(b, _)| spec >= b) {
                best = Some((spec, c));
            }
        }
    }
    best.map(|(_, c)| c.clone())
}

/// Whether a variants pattern matches, as legacy's `isMatchPattern`: a specificity score (higher = more
/// specific), `None` when no item matches or a `!` item excludes the component. Items are comma separated:
/// `*` (everything, least specific), `{glob}` matched against the component name without its scope
/// (`*` within one namespace level, `**` across: `{*/**}` = names with a namespace), or a directory the
/// rootDir is inside of.
fn variant_specificity(pattern: &str, id: &ComponentId, root_dir: &str) -> Option<usize> {
    let mut best: Option<usize> = None;
    let mut excluded = false;
    for raw in pattern.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let (neg, p) = match raw.strip_prefix('!') {
            Some(p) => (true, p.trim()),
            None => (false, raw),
        };
        let spec = if p == "*" {
            Some(0)
        } else if p.starts_with('{') {
            name_pattern_specificity(&id.name, p)
        } else {
            // a directory: the component's rootDir is it or inside it; each level is one unit
            let dir = p.trim_end_matches('/');
            (root_dir == dir || root_dir.starts_with(&format!("{dir}/"))).then(|| dir.split('/').count() * 1000)
        };
        if let Some(spec) = spec {
            if neg {
                excluded = true;
            } else {
                best = best.max(Some(spec));
            }
        }
    }
    if excluded {
        None
    } else {
        best
    }
}

/// `{glob}` against a component name (minimatch: `*` stays within a level, `**` spans levels). Legacy's
/// specificity, scaled by 1000: an exact level counts 1, a `*` at level i i/10, a `**` at level i i/20.
fn name_pattern_specificity(name: &str, item: &str) -> Option<usize> {
    let p = item.replacen('{', "", 1).replacen('}', "", 1);
    let p = p.trim().trim_end_matches('/').trim();
    let glob = globset::GlobBuilder::new(p).literal_separator(true).build().ok()?;
    if !glob.compile_matcher().is_match(name) {
        return None;
    }
    Some(
        p.split('/')
            .enumerate()
            .map(|(i, part)| match part {
                "**" => i * 50,
                "*" => i * 100,
                _ => 1000,
            })
            .sum(),
    )
}

/// Expand Bit's micromatch-style extglobs (`+(a|b)`, `?(s)`, `@(a|b)`, `*(x)`) into plain globs.
/// globset ignores empty brace alternatives, so optional groups become separate patterns.
fn expand_extglob(p: &str) -> Vec<String> {
    let chars: Vec<char> = p.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if matches!(chars[i], '+' | '@' | '?' | '*' | '!') && chars.get(i + 1) == Some(&'(') {
            if let Some(close) = chars[i + 2..].iter().position(|c| *c == ')').map(|x| x + i + 2) {
                let prefix: String = chars[..i].iter().collect();
                let suffix: String = chars[close + 1..].iter().collect();
                let inner: String = chars[i + 2..close].iter().collect();
                let mut alts: Vec<String> = inner.split('|').map(String::from).collect();
                if matches!(chars[i], '?' | '*') {
                    alts.insert(0, String::new());
                }
                return alts
                    .into_iter()
                    .flat_map(|a| expand_extglob(&format!("{prefix}{a}{suffix}")))
                    .collect();
            }
        }
        i += 1;
    }
    vec![p.to_string()]
}

/// Dev-file patterns, by group (one per aspect: tester, compositions, docs…). Like legacy's
/// ComponentFS.byGlob per group: a file is dev when, in some group, it matches an include pattern and none
/// of that group's `!` excludes.
pub struct DevGlobs {
    groups: Vec<(GlobSet, GlobSet)>,
}

impl DevGlobs {
    pub fn is_match(&self, path: &str) -> bool {
        self.groups.iter().any(|(include, exclude)| include.is_match(path) && !exclude.is_match(path))
    }
}

fn globset_of<'a>(patterns: impl Iterator<Item = &'a str>) -> GlobSet {
    let mut b = GlobSetBuilder::new();
    for p in patterns {
        for e in expand_extglob(p) {
            if let Ok(g) = Glob::new(&e) {
                b.add(g);
            }
        }
    }
    b.build().unwrap_or_else(|_| GlobSetBuilder::new().build().unwrap())
}

/// One group of patterns.
pub fn dev_globset(patterns: &[String]) -> DevGlobs {
    dev_globs_groups(std::slice::from_ref(&patterns.to_vec()))
}

pub fn dev_globs_groups(groups: &[Vec<String>]) -> DevGlobs {
    DevGlobs {
        groups: groups
            .iter()
            .map(|g| {
                let include = globset_of(g.iter().filter(|p| !p.starts_with('!')).map(String::as_str));
                let exclude = globset_of(g.iter().filter_map(|p| p.strip_prefix('!')));
                (include, exclude)
            })
            .collect(),
    }
}

/// Dev patterns recorded in a Version (`teambit.component/dev-files` data.devPatterns), by group.
pub fn stored_dev_patterns(v: &Version) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for ext in v.value["extensions"].as_array().into_iter().flatten() {
        if ext_id(ext).as_deref() == Some(DEV_FILES_ASPECT) {
            for (_, pats) in ext["data"]["devPatterns"].as_object().into_iter().flatten() {
                out.push(pats.as_array().into_iter().flatten().filter_map(|p| p.as_str().map(String::from)).collect());
            }
        }
    }
    out
}

/// Policy entries recorded in the Version's dependency-resolver data, in stored order.
fn stored_policy(v: &Version) -> Vec<PolicyEntry> {
    let mut out = Vec::new();
    for ext in v.value["extensions"].as_array().into_iter().flatten() {
        if ext_id(ext).as_deref() != Some(DEP_RESOLVER_ASPECT) {
            continue;
        }
        for p in ext["data"]["policy"].as_array().into_iter().flatten() {
            let Some(id) = p["dependencyId"].as_str() else { continue };
            out.push(PolicyEntry {
                name: id.to_string(),
                version: p["value"]["version"].as_str().unwrap_or_default().to_string(),
                lifecycle: p["lifecycleType"].as_str().unwrap_or("runtime").to_string(),
                force: p["force"].as_bool().unwrap_or(false),
                source: p["source"].as_str().unwrap_or_default().to_string(),
                optional: p["optional"].as_bool(),
                value: Some(p["value"].clone()),
                hidden: p["hidden"].as_bool(),
                // (the recorded key order kept)
                force_first: p.as_object().and_then(|o| Some(o.keys().position(|k| k == "force")? < o.keys().position(|k| k == "hidden")?)).unwrap_or(false),
            });
        }
    }
    out
}

/// A workspace env component's env.jsonc dev `patterns` (all groups, flattened), if it has any.
pub fn workspace_env_jsonc_patterns(ctx: &WorkspaceContext, env_id: &str) -> Option<Vec<String>> {
    let bare = env_id.split('@').next().unwrap_or(env_id);
    let (_, root_dir) = ctx.components.get(&ctx.parse_id(bare).0)?;
    crate::env_policy::env_jsonc_patterns(&ctx.root.join(root_dir)).filter(|p| !p.is_empty())
}

/// A workspace env's env.jsonc `patterns` by name (with what it extends).
pub fn workspace_env_jsonc_named_patterns(ctx: &WorkspaceContext, env_id: &str) -> Option<Map<String, Value>> {
    let bare = env_id.split('@').next().unwrap_or(env_id);
    let (_, root_dir) = ctx.components.get(&ctx.parse_id(bare).0)?;
    crate::env_policy::env_jsonc_named_patterns(&ctx.root.join(root_dir))
}

/// The env's current policy for its users: workspace env.jsonc → the installed env package at the
/// component's env version → core env. None means "use the stored policy".
fn current_env_policy(ctx: &WorkspaceContext, env_id: &str, env_version: Option<&str>, comp_dir: &Path) -> Option<Vec<PolicyEntry>> {
    let cid = ctx.parse_id(env_id).0;
    if let Some((_, root_dir)) = ctx.components.get(&cid) {
        return env_jsonc_policy(&ctx.root.join(root_dir)).map(|p| component_policy(&p));
    }
    if let Some(p) = core_env_policy(env_id) {
        return Some(component_policy(&p));
    }
    let dir = ctx.installed_package_at(comp_dir, &component_package_name(&cid), env_version?)?;
    if let Some(p) = ctx.env_policy_cache.lock().unwrap().get(&dir) {
        return p.clone();
    }
    let p = env_jsonc_policy(&dir).map(|p| component_policy(&p));
    ctx.env_policy_cache.lock().unwrap().insert(dir, p.clone());
    p
}

/// A component dependency in the order and form legacy records it.
#[derive(Debug, Clone)]
pub struct OrderedComponentDep {
    pub id: ComponentId,
    pub version: String,
    pub package_name: String,
    pub dev: bool,
    /// a peer (its package is a workspace policy peer): the policy's range, recorded as `versionRange`
    pub peer_range: Option<String>,
}

/// A package dependency with its recorded source (`auto`, `env`, `env-own`, `config`…).
#[derive(Debug, Clone)]
pub struct OrderedPackageDep {
    pub name: String,
    pub version: String,
    pub lifecycle: &'static str,
    pub source: String,
    pub optional: Option<bool>,
    pub hidden: Option<bool>,
}

/// Dependencies in legacy's recorded order: components in detection order (files sorted by path, imports
/// in source order), packages in map insertion order (policy-applied entries move to the end).
#[derive(Debug, Clone, Default)]
pub struct OrderedDeps {
    pub components: Vec<OrderedComponentDep>,
    pub packages: Vec<OrderedPackageDep>,
    /// the merged dependency policy (config → env-own → env)
    pub policy: Vec<PolicyEntry>,
    /// the Version's `overrides` entries (lifecycle key, package) in the order the policy sets them
    /// (legacy toLegacyDepsOverrides: an object filled in policy order)
    pub overrides: Vec<(String, String)>,
    /// the packages the component's files import (runtime and dev files) - not ones only a policy adds
    pub imported: BTreeSet<String>,
    /// the packages its runtime (non-dev) files import
    pub imported_runtime: BTreeSet<String>,
}

/// Issues found while building the filesystem side.
#[derive(Debug, Clone, Default)]
pub struct FsIssues {
    /// dependencies in recorded order, for writing a Version
    pub ordered: OrderedDeps,
    /// final extension list (id → (config, version)), for writing a Version
    pub extensions: Vec<(String, Value, Option<String>)>,
    /// the component's current env (from the merged config), with version when known
    pub env: Option<String>,
    /// envs a lower-priority config source still carries after a higher one set another env (legacy's
    /// filterEnvsFromExtensionsIfNeeded): their extension entries leave the Version
    pub dropped_envs: BTreeSet<String>,
    /// (file, specifier, classification) for debugging
    pub trace: Vec<(String, String, String)>,
    pub missing_packages: BTreeSet<String>,
    /// env peers that are components (an env.jsonc peer whose package is a component): (id, version,
    /// the policy's range, package, optional) - recorded in the dependency-resolver data, not hashed
    pub env_peer_components: Vec<(ComponentId, String, String, String, Option<bool>)>,
    pub relative_to_components: BTreeSet<String>,
    /// those relative imports by file: (import source, component)
    pub relative_imports: BTreeMap<String, Vec<(String, String)>>,
    pub self_reference: bool,
    /// the merge-conflict file still has conflict markers for this component (legacy MergeConfigHasConflict)
    pub merge_config_conflict: bool,
    /// file → its relative imports of a directory of the component itself (`.`, `../..`): legacy's ImportFromDirectory
    pub import_from_directory: BTreeMap<String, Vec<String>>,
    /// an env component importing a component package's non-main file: file → `package/path` (legacy's
    /// ImportNonMainFiles, a snap blocker)
    pub import_non_main: BTreeMap<String, Vec<String>>,
    /// relative imports of the component's own files that don't exist: file → specifiers (legacy's
    /// MissingDependenciesOnFs, a snap blocker)
    pub missing_files: BTreeMap<String, Vec<String>>,
    /// .bitmap's main file is empty or not one of the component's files (legacy's MainFileRemoved)
    pub main_file_removed: Option<String>,
    /// relative imports of files no component tracks: file → specifiers (legacy's UntrackedDependencies)
    pub untracked: BTreeMap<String, Vec<String>>,
    /// detected packages the component's policy removed ("-"), by field (legacy manuallyRemovedDependencies)
    pub manually_removed: BTreeMap<String, Vec<String>>,
    /// packages the component's policy added, `name@version` by field (legacy manuallyAddedDependencies)
    pub manually_added: BTreeMap<String, Vec<String>>,
}

/// The filesystem side. `model` is the Version at the .bitmap version.
pub fn from_filesystem(
    ctx: &WorkspaceContext,
    entry: &BitMapEntry,
    files: &[ComponentFile],
    file_hashes: &BTreeMap<String, String>,
    model: &Version,
) -> Result<(Comparable, FsIssues)> {
    let id = entry.id();
    let root_dir = entry.root_dir();
    let comp_dir = ctx.root.join(root_dir);
    let model_c = Comparable::from_version(model);
    let mut issues = FsIssues::default();
    if !files.is_empty() && !files.iter().any(|f| f.relative_path == entry.main_file()) {
        issues.main_file_removed = Some(entry.main_file().to_string());
    }
    // custom package names of the model's component deps (`packageName` in dependency-resolver data)
    let mut known_packages: HashMap<String, ComponentId> = HashMap::new();
    for dep in model_c.dependencies.iter().chain(model_c.dev_dependencies.iter()) {
        let cid = ComponentId::parse(dep).0;
        known_packages.insert(component_package_name(&cid), cid);
    }
    for ext in model.value["extensions"].as_array().into_iter().flatten() {
        if ext_id(ext).as_deref() != Some(DEP_RESOLVER_ASPECT) {
            continue;
        }
        for d in ext["data"]["dependencies"].as_array().into_iter().flatten() {
            if let (Some(pkg), Some(cid)) = (d["packageName"].as_str(), d["componentId"].as_object()) {
                let cid = ComponentId::new(
                    cid.get("scope").and_then(|v| v.as_str()).unwrap_or_default(),
                    cid.get("name").and_then(|v| v.as_str()).unwrap_or_default(),
                );
                known_packages.insert(pkg.to_string(), cid);
            }
        }
    }
    let mut c = Comparable { main_file: entry.main_file().to_string(), files: file_hashes.clone(), ..Default::default() };

    // ---- extensions: bitmap config → model specific → variants → model non-specific
    let mut final_ext: BTreeMap<String, (Value, Option<String>)> = BTreeMap::new();
    let mut removed: BTreeSet<String> = BTreeSet::new();
    let mut env_seen: Option<String> = None;
    let mut add = |key: &str, cfg: &Value, version: Option<String>, final_ext: &mut BTreeMap<String, (Value, Option<String>)>| {
        let (bare, ver) = match key.rsplit_once('@') {
            Some((b, v)) if !b.is_empty() => (b.to_string(), Some(v.to_string())),
            _ => (key.to_string(), None),
        };
        if removed.contains(&bare) || final_ext.contains_key(&bare) {
            return;
        }
        if cfg.as_str() == Some("-") {
            removed.insert(bare);
            return;
        }
        final_ext.insert(bare, (cfg.clone(), ver.or(version)));
    };
    if let Some(cfg) = entry.config() {
        for (k, v) in cfg {
            add(k, v, None, &mut final_ext);
        }
    }
    // during a merge, the merged config (legacy ConfigMerge origin): the env as `{ env: id }` + its own entry
    // (adjustEnvsOnConfigObject); dependency-resolver's forced policy entries stay config, the auto-detected
    // ones (force: false) become versions for detected dependencies (removeAutoDepsFromConfig)
    let mut merge_auto: Vec<(&'static str, String, String)> = Vec::new();
    // an unresolved merge-conflict entry is an issue (blocking a snap), not a failure to load the component
    let merge_config = match ctx.merge_configs.get(&id) {
        Some(Err(e)) if e.contains("unresolved configuration conflicts") => {
            issues.merge_config_conflict = true;
            None
        }
        Some(mc) => Some(mc.clone().map_err(|e| anyhow::anyhow!(e))?),
        None => None,
    };
    if let Some(mut mc) = merge_config {
        if let Some(env) = mc.get(ENVS_ASPECT).and_then(|e| e["env"].as_str()).map(String::from) {
            let specific = mc[ENVS_ASPECT]["__specific"] == true;
            let extra = if specific { serde_json::json!({ "__specific": true }) } else { serde_json::json!({}) };
            let mut envs = serde_json::json!({ "env": env.split('@').next().unwrap_or(&env) });
            if specific {
                envs["__specific"] = true.into();
            }
            mc.insert(ENVS_ASPECT.into(), envs);
            mc.insert(env, extra);
        }
        if let Some(policy) = mc.get_mut(DEP_RESOLVER_ASPECT).and_then(|c| c.get_mut("policy")).and_then(|p| p.as_object_mut()) {
            for (field, lifecycle) in [("dependencies", "dependencies"), ("devDependencies", "devDependencies"), ("peerDependencies", "peerDependencies")] {
                let Some(list) = policy.get(field).and_then(|l| l.as_array()).cloned() else { continue };
                for d in list.iter().filter(|d| d["force"] != true) {
                    merge_auto.push((lifecycle, d["name"].as_str().unwrap_or_default().to_string(), d["version"].as_str().unwrap_or_default().to_string()));
                }
                let forced: Map<String, Value> = list.iter().filter(|d| d["force"] == true).map(|d| (d["name"].as_str().unwrap_or_default().to_string(), d["version"].clone())).collect();
                if forced.is_empty() {
                    policy.shift_remove(field);
                } else {
                    policy.insert(field.into(), Value::Object(forced));
                }
            }
        }
        for (k, v) in &mc {
            add(k, v, None, &mut final_ext);
        }
    }
    // the component's component.json (legacy ComponentJsonFile origin), after .bitmap and the merge config; its
    // `propagate` (false by default) decides whether the variants and the model's non-specific config apply too
    let config_file = if ctx.exclude_component_json { None } else { crate::component_json::ComponentJson::load(&comp_dir)? };
    if let Some(cj) = &config_file {
        for (k, v) in &cj.extensions {
            add(k, v, None, &mut final_ext);
        }
    }
    let mut propagate = config_file.as_ref().is_none_or(|c| c.propagate);
    let model_exts: Vec<&Value> = model.value["extensions"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
    let model_ext_version = |e: &Value| e["extensionId"]["version"].as_str().map(String::from);
    // legacy's filterEnvsFromExtensionsIfNeeded: once a source set the env, the env a later source carries (its own
    // extension entry) doesn't count - an env changed by .bitmap or a merge replaces the one the Version had
    let bare = |s: &str| s.split('@').next().unwrap_or(s).to_string();
    let env_set = |final_ext: &BTreeMap<String, (Value, Option<String>)>| final_ext.get(ENVS_ASPECT).and_then(|(c, _)| c["env"].as_str()).map(bare);
    let model_env = model_exts
        .iter()
        .find(|e| ext_id(e).as_deref() == Some(ENVS_ASPECT))
        .and_then(|e| e["config"]["env"].as_str().or(e["data"]["id"].as_str()))
        .map(bare);
    let mut dropped_envs: BTreeSet<String> = BTreeSet::new();
    // the env a source carries, when an earlier source set a different one: skipped
    let superseded = |source_env: &Option<String>, current: &Option<String>, eid: &str| -> bool {
        matches!((source_env, current), (Some(s), Some(c)) if s != c && bare(eid) == *s)
    };
    let current = env_set(&final_ext);
    for e in &model_exts {
        if e["config"]["__specific"].as_bool() == Some(true) {
            if let Some(eid) = ext_id(e) {
                if superseded(&model_env, &current, &eid) {
                    dropped_envs.insert(bare(&eid));
                    continue;
                }
                add(&eid, &e["config"], model_ext_version(e), &mut final_ext);
            }
        }
    }
    // the matching variants, most specific first; one with `propagate: false` stops the less specific ones and the
    // model's non-specific config (legacy variants byRootDirAndName)
    let mut variants: Vec<&Map<String, Value>> = Vec::new();
    let mut variants_propagate = true;
    for variant in ctx.matching_variants(&id, root_dir).into_iter().rev() {
        variants.push(variant);
        if variant.get("propagate") == Some(&Value::Bool(false)) {
            variants_propagate = false;
            break;
        }
    }
    if !propagate || ctx.exclude_variants {
        variants.clear();
    }
    propagate = propagate && variants_propagate;
    for variant in variants {
        let current = env_set(&final_ext);
        let variant_env = variant.get(ENVS_ASPECT).and_then(|c| c["env"].as_str()).map(bare);
        for (k, v) in variant {
            if k == "propagate" {
                continue;
            }
            if superseded(&variant_env, &current, k) {
                continue;
            }
            add(k, v, None, &mut final_ext);
        }
    }
    let current = env_set(&final_ext);
    for e in model_exts.iter().filter(|_| propagate) {
        if e["config"]["__specific"].as_bool() != Some(true) {
            if let Some(eid) = ext_id(e) {
                if superseded(&model_env, &current, &eid) {
                    dropped_envs.insert(bare(&eid));
                    continue;
                }
                add(&eid, &e["config"], model_ext_version(e), &mut final_ext);
            }
        }
    }
    // (an env dropped by one source and set by a later one stays)
    dropped_envs.retain(|e| !final_ext.contains_key(e));
    issues.dropped_envs = dropped_envs;
    // only the first env counts
    if let Some((cfg, _)) = final_ext.get(ENVS_ASPECT) {
        env_seen = cfg["env"].as_str().map(|s| s.split('@').next().unwrap_or(s).to_string());
    }
    // a core aspect configured by its own aspect (teambit.envs/envs's env, dependency-resolver's policy)
    // keeps that entry, like legacy
    for (eid, (cfg, ver)) in &final_ext {
        let is_core = match model_exts.iter().find(|e| ext_id(e).as_deref() == Some(eid.as_str())) {
            Some(e) => !e.get("extensionId").is_some_and(|x| x.is_object()),
            None => is_core_aspect_id(eid),
        };
        if !is_core {
            let ws_ver = ctx.components.get(&ctx.parse_id(eid).0).map(|(v, _)| v.clone()).filter(|v| !v.is_empty());
            let ver = ws_ver.or_else(|| ver.clone());
            c.extension_dependencies.insert(match ver {
                Some(v) => format!("{eid}@{v}"),
                None => eid.clone(),
            });
        }
        if let Some(clean) = clean_config(cfg) {
            c.extensions.insert(eid.clone(), clean);
        }
    }
    let _ = env_seen;
    // ---- dependencies from imports
    let mut dev_groups = stored_dev_patterns(model);
    // policy: config (merged dependency-resolver config) → env-own (when this is an env) → env's current policy
    let mut policy: Vec<PolicyEntry> = Vec::new();
    if let Some((cfg, _)) = final_ext.get(DEP_RESOLVER_ASPECT) {
        // legacy's merged policy (VariantPolicy.fromConfigObject: runtime, dev, peer - reversed by mergePolices) has a
        // package's peer entry first, then dev, then runtime; with duplicates the first one wins (a package both a
        // dependency and a peer stays a peer)
        for (key, lifecycle) in [("peerDependencies", "peer"), ("devDependencies", "dev"), ("dependencies", "runtime")] {
            for (name, ver) in cfg["policy"][key].as_object().into_iter().flatten() {
                let version = ver.as_str().map(String::from).or_else(|| ver["version"].as_str().map(String::from)).unwrap_or_default();
                policy.push(PolicyEntry {
                    name: name.clone(),
                    version,
                    lifecycle: lifecycle.into(),
                    force: true,
                    source: "config".into(),
                    // `deps set --optional`: `{ version, optional: true }`
                    optional: ver["optional"].as_bool(),
                    value: None,
                    hidden: None,
                    force_first: false,
                });
            }
        }
    }
    // the merge config's auto-detected versions are auto-detect overrides only, merged last (legacy
    // getAutoDetectOverrides / recalcDependenciesPolicy): they set detected dependencies' versions, while the
    // recorded policy is calculated without them
    let merge_overrides: Vec<PolicyEntry> = merge_auto
        .iter()
        .map(|(field, name, version)| PolicyEntry {
            name: name.clone(),
            version: version.clone(),
            lifecycle: match *field {
                "devDependencies" => "dev",
                "peerDependencies" => "peer",
                _ => "runtime",
            }
            .into(),
            force: false,
            source: "auto".into(),
            optional: None,
            value: None,
            hidden: None,
            force_first: false,
        })
        .collect();
    // manifest mode (no .bitmap): the component's own package.json declares its dependencies - the user's, as npm reads
    // them. (`derive_manifest_deps`: left out, so the imports and the env's policy - its peers, dev dependencies,
    // what's hidden - decide them as a .bitmap component's: what `bitx deps fix` brings the package.json to)
    if !ctx.root.join(crate::workspace::BITMAP).exists() {
        if let Some(pj) = std::fs::read(comp_dir.join("package.json")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
            // the exceptions (legacy's component policy, written by `bitx deps set/remove`): a version forces a
            // package in, "-" leaves a detected one out - first, so they win over the fields below
            for (key, lifecycle) in [("devDependencies", "dev"), ("dependencies", "runtime"), ("peerDependencies", "peer")] {
                for (name, ver) in pj["bit"][key].as_object().into_iter().flatten() {
                    let version = ver.as_str().map(String::from).or_else(|| ver["version"].as_str().map(String::from)).unwrap_or_default();
                    if version.is_empty() || policy.iter().any(|p| p.name == *name) {
                        continue;
                    }
                    policy.push(PolicyEntry::new(name, &version, lifecycle, true, "config"));
                }
            }
            for (key, lifecycle) in [("devDependencies", "dev"), ("dependencies", "runtime"), ("optionalDependencies", "runtime"), ("peerDependencies", "peer")] {
                for (name, ver) in pj[key].as_object().into_iter().flatten() {
                    if policy.iter().any(|p| p.name == *name) {
                        continue;
                    }
                    if ctx.derive_manifest_deps {
                        continue;
                    }
                    policy.push(PolicyEntry {
                        name: name.clone(),
                        // a pnpm catalog version (`catalog:`) is its range from pnpm-workspace.yaml
                        version: crate::workspace::manifest::resolve_catalog(&ctx.root, name, ver.as_str().unwrap_or_default()),
                        lifecycle: lifecycle.into(),
                        // one of the workspace's own packages is the workspace component, at its workspace version,
                        // whatever range names it (`workspace:*`, or `^5.49.2` - not a version to fetch from a scope)
                        force: !ctx.packages.contains_key(name),
                        source: "config".into(),
                        optional: (key == "optionalDependencies").then_some(true),
                        value: None,
                        hidden: None,
                        force_first: false,
                    });
                }
            }
        }
    }
    let env_id = final_ext
        .get(ENVS_ASPECT)
        .and_then(|(cfg, _)| cfg["env"].as_str())
        .map(|s| s.split('@').next().unwrap_or(s).to_string())
        .or_else(|| model.env())
        // legacy calculateEnvId → findFirstEnv: an env configured by its own id as an aspect key (`"*": {
        // "teambit.react/react": {} }`) is the env
        .or_else(|| final_ext.keys().find(|k| ctx.parse_id(k).0 != id && ctx.is_env_id(k)).cloned());
    // a workspace env is at its .bitmap version (as loaded before a snap makes its new one), else as configured
    let ws_env_version = |e: &str| ctx.bitmap_versions.get(&ctx.parse_id(e).0).cloned().filter(|v| !v.is_empty());
    issues.env = env_id.as_ref().map(|e| match ws_env_version(e).or_else(|| final_ext.get(e).and_then(|(_, v)| v.clone())) {
        Some(v) => format!("{e}@{v}"),
        None => e.clone(),
    });
    // a workspace env's env.jsonc `patterns` make dev files as they are now (legacy reads the env's current
    // manifest), on top of what the version recorded
    if let Some(p) = env_id.as_deref().and_then(|e| workspace_env_jsonc_patterns(ctx, e)) {
        dev_groups.push(p);
    }
    // manifest mode, a component never snapped (no recorded patterns): its env's - a core env's standard ones (tests,
    // compositions, docs), an installed env package's env.jsonc `patterns` - so a spec's imports are dev dependencies
    if dev_groups.is_empty() && !ctx.root.join(crate::workspace::BITMAP).exists() {
        if let Some(env) = env_id.as_deref() {
            let patterns = if crate::env_policy::is_core_env(env) {
                Some(["**/*.spec.*", "**/*.test.*", "**/*.composition.*", "**/*.compositions.*", "**/*.docs.*"].iter().map(|s| s.to_string()).collect())
            } else {
                let version = issues.env.as_deref().and_then(|e| e.rsplit_once('@')).map(|(_, v)| v.to_string()).unwrap_or_default();
                ctx.installed_package_at(&comp_dir, &component_package_name(&ctx.parse_id(env).0), &version).and_then(|d| crate::env_policy::env_jsonc_patterns(&d)).filter(|p| !p.is_empty())
            };
            if let Some(p) = patterns {
                dev_groups.push(p);
            }
        }
    }
    if !ctx.root.join(crate::workspace::BITMAP).exists() {
        // manifest mode (tagged or not): what an npm package doesn't ship - benchmarks, test and e2e dirs, scripts,
        // stories, build configs (vite.config.ts, tailwind.config.js): their imports are dev dependencies
        dev_groups.push(
            [
                "**/*.bench.*", "**/*.stories.*", "**/*.story.*", "**/*.config.*", "**/*.test-d.*", "**/*.spec-d.*",
                "**/test-setup.*", "**/setup-tests.*", "**/setupTests.*", "**/vitest.setup.*", "**/jest.setup.*",
                "**/__tests__/**", "**/__test__/**", "**/__mocks__/**", "**/__fixtures__/**", "**/__testfixtures__/**", "**/fixtures/**",
                "**/test/**", "**/tests/**", "**/e2e/**", "**/bench/**", "**/benchmarks/**", "**/scripts/**", "**/stories/**",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        );
    }
    let dev = dev_globs_groups(&dev_groups);
    let stored = stored_policy(model);
    // an env component (it carries the teambit.envs/env aspect) also applies its own env.jsonc peers
    // envs.isEnv: env data type "env", or an env plugin file (`*.bit-env.*`), or the env aspect itself
    let is_env = model_exts.iter().any(|e| ext_id(e).as_deref() == Some(ENVS_ASPECT) && e["data"]["type"] == "env")
        || files.iter().any(|f| f.relative_path.rsplit('/').next().is_some_and(|n| n.contains(".bit-env.")))
        || final_ext.contains_key("teambit.envs/env")
        || model_exts.iter().any(|e| ext_id(e).as_deref() == Some("teambit.envs/env"));
    // the env's own peers (its selfPolicy), in env.jsonc order: what legacy's applyAutoDetectedPeersFromEnvOnEnvItSelf
    // sets the env's packages from
    let mut env_self: Vec<PolicyEntry> = Vec::new();
    if is_env {
        match env_jsonc_policy(&comp_dir) {
            Some(p) => {
                env_self = self_policy(&p)
                    .into_iter()
                    .map(|mut e| {
                        // `+`, `+^`, `+~`: take the version installed in the workspace
                        if let Some(rest) = e.version.strip_prefix('+') {
                            if let Some(installed) = ctx.package_json(&comp_dir, &e.name).and_then(|pj| pj["version"].as_str().map(String::from)) {
                                e.version = format!("{rest}{installed}");
                            }
                        }
                        e
                    })
                    .collect();
                policy.extend(crate::env_policy::recorded_self_policy(&env_self));
            }
            None => policy.extend(stored.iter().filter(|p| p.source == "env-own").cloned()),
        }
    } else if crate::env_policy::is_core_env(&id.to_string()) {
        // a core env (teambit.harmony/aspect, teambit.mdx/readme…) is an env too: its legacy
        // peerDependencies are runtime dependencies of its own (includeLegacyPeersInSelfPolicy)
        let stored_own: Vec<PolicyEntry> = stored.iter().filter(|p| p.source == "env-own").cloned().collect();
        if !stored_own.is_empty() {
            policy.extend(stored_own);
        } else if let Some(core) = core_env_policy(&id.to_string()) {
            for (name, ver) in core["peerDependencies"].as_object().into_iter().flatten() {
                let mut e = PolicyEntry {
                    name: name.clone(),
                    version: ver.as_str().unwrap_or_default().to_string(),
                    lifecycle: "runtime".into(),
                    force: true,
                    source: "env-own".into(),
                    optional: None,
                    value: None,
                    hidden: Some(false),
                    force_first: false,
                };
                e.value = Some(serde_json::json!({ "version": e.version, "resolveFromEnv": false }));
                policy.push(e);
            }
            // (reversed by mergePolices, like an env.jsonc's peers)
            let n = policy.len() - core["peerDependencies"].as_object().map_or(0, |o| o.len());
            policy[n..].reverse();
        }
    }
    let env_version = env_id.as_ref().and_then(|e| final_ext.get(e).and_then(|(_, v)| v.clone()));
    match env_id.as_deref().and_then(|e| current_env_policy(ctx, e, env_version.as_deref(), &comp_dir)) {
        Some(entries) => policy.extend(entries),
        None => policy.extend(stored.iter().filter(|p| p.source == "env").cloned()),
    }
    // other recorded sources (slots, root policy…) are kept as stored
    policy.extend(stored.iter().filter(|p| !matches!(p.source.as_str(), "env" | "env-own" | "config")).cloned());
    // same package + lifecycle: the higher-priority source wins (config > env-own > env)
    let mut seen_pl: BTreeSet<(String, String)> = BTreeSet::new();
    policy.retain(|p| seen_pl.insert((p.name.clone(), p.lifecycle.clone())));
    // first-seen order, separately for runtime files and dev files (legacy orders each lifecycle by its own files)
    let mut comp_order_rt: Vec<ComponentId> = Vec::new();
    let mut comp_order_dev: Vec<ComponentId> = Vec::new();
    let mut pkg_order_rt: Vec<String> = Vec::new();
    let mut pkg_order_dev: Vec<String> = Vec::new();
    // packages placed by a policy, in application order (with the policy's source/optional)
    let mut touched: Touched = Vec::new();
    let mut comp_runtime: BTreeMap<ComponentId, String> = BTreeMap::new();
    let mut comp_dev: BTreeMap<ComponentId, String> = BTreeMap::new();
    let mut pkg_runtime: BTreeSet<String> = BTreeSet::new();
    let mut pkg_dev: BTreeSet<String> = BTreeSet::new();
    let mut types_wanted: BTreeSet<String> = BTreeSet::new();
    let mut comp_pkg: HashMap<ComponentId, String> = HashMap::new();

    // files in the order legacy's dependency loader walks them (its async glob of the component dir): a
    // directory's own files before its subdirectories' (which legacy visits as their reads finish)
    // the workspace-root component's files aren't parsed for dependencies (legacy): it isn't a package (a package
    // root - a single-package repo's own package - is, and is parsed like any component)
    let mut walk: Vec<_> = if entry.is_workspace_root() { Vec::new() } else { files.iter().collect() };
    walk.sort_by(|a, b| a.relative_path.matches('/').count().cmp(&b.relative_path.matches('/').count()).then_with(|| a.relative_path.cmp(&b.relative_path)));
    // manifest mode: a file in a folder with its own package.json (a project template create-vite ships, a test
    // fixture package) belongs to that package - its imports aren't this one's dependencies
    let manifest_mode = !ctx.root.join(crate::workspace::BITMAP).exists();
    let mut nested_dirs: HashMap<String, bool> = HashMap::new();
    let mut in_nested_package = |rel: &str| -> bool {
        let mut dir = rel.rsplit_once('/').map(|(d, _)| d.to_string());
        while let Some(d) = dir {
            let hit = *nested_dirs.entry(d.clone()).or_insert_with(|| comp_dir.join(&d).join("package.json").is_file());
            if hit {
                return true;
            }
            dir = d.rsplit_once('/').map(|(p, _)| p.to_string());
        }
        false
    };
    for f in walk {
        if manifest_mode && in_nested_package(&f.relative_path) {
            continue;
        }
        let Ok(src) = std::fs::read_to_string(&f.abs) else { continue };
        let Some(specs) = scan_file(&f.relative_path, &src) else { continue };
        let is_dev = dev.is_match(&f.relative_path);
        let is_ts = f.relative_path.ends_with(".ts") || f.relative_path.ends_with(".tsx");
        let file_dir = match f.relative_path.rsplit_once('/') {
            Some((d, _)) => format!("{root_dir}/{d}"),
            None => root_dir.to_string(),
        };
        // legacy records each file's dependencies sorted by id, files in path order
        let mut file_comps: Vec<ComponentId> = Vec::new();
        // reached by a relative path (into its source), not through its package
        let mut file_relative: BTreeSet<ComponentId> = BTreeSet::new();
        let mut file_pkgs: Vec<String> = Vec::new();
        for spec in specs {
            // manifest mode: `~x` is a bundler alias in a script (Node never resolves it) - only a stylesheet's `~pkg`
            // names a package; and Yarn PnP's virtual `pnpapi` is never installed
            let style = [".css", ".scss", ".sass", ".less", ".styl"].iter().any(|e| f.relative_path.ends_with(e));
            let class = if !ctx.root.join(crate::workspace::BITMAP).exists() && ((spec.starts_with('~') && !style) || spec == "pnpapi") {
                Import::Ignored
            } else {
                classify(ctx, &id, &comp_dir, &known_packages, &file_dir, &spec)
            };
            issues.trace.push((f.relative_path.clone(), spec.clone(), format!("{}{class:?}", if is_dev { "dev " } else { "" })));
            match class {
                // within the component, an import of a directory (`.`, `x/..`): resolved, but legacy flags it
                Import::Ignored if spec == "." || spec.ends_with("/..") => issues.import_from_directory.entry(f.relative_path.clone()).or_default().push(spec.clone()),
                Import::Ignored => {}
                // a missing file with an extension whose name without it is one of the component's files
                // (`require.resolve('./config/x.js')` with `config/x.cjs`): legacy takes it as fine, the file may be
                // what a build outputs (processMissing)
                Import::MissingFile if has_file_by_stem(&files, root_dir, &file_dir, &spec) => {}
                Import::MissingFile => issues.missing_files.entry(f.relative_path.clone()).or_default().push(spec.clone()),
                Import::Untracked => issues.untracked.entry(f.relative_path.clone()).or_default().push(spec.clone()),
                Import::SelfReference => issues.self_reference = true,
                Import::RelativeComponent(other, ver) => {
                    file_comps.push(other.clone());
                    file_relative.insert(other.clone());
                    issues.relative_to_components.insert(other.to_string());
                    issues.relative_imports.entry(f.relative_path.clone()).or_default().push((spec.clone(), other.to_string()));
                    let map = if is_dev { &mut comp_dev } else { &mut comp_runtime };
                    map.insert(other, ver);
                }
                Import::Component(other, ver, pkg) => {
                    // core aspects aren't component dependencies to legacy's check
                    let core = is_core_aspect_id(&other.to_string()) || crate::env_policy::is_core_env(&other.to_string()) || pkg == "@teambit/harmony";
                    if let Some(nm) = (!core).then(|| non_main_import(ctx, f.abs.parent().unwrap_or(&comp_dir), &pkg, &spec)).flatten() {
                        // manifest mode: a deep import (`@repo/test-utils/ref-stability`) is how npm workspaces share
                        // files - fine as long as Node resolves it: no `exports` map, or one that exposes the subpath
                        let manifest = !ctx.root.join(crate::workspace::BITMAP).exists();
                        let sub = spec.strip_prefix(pkg.as_str()).unwrap_or("").trim_start_matches('/');
                        let allowed = manifest
                            && ctx.package_dir(f.abs.parent().unwrap_or(&comp_dir), &pkg).is_some_and(|d| {
                                std::fs::read(d.join("package.json")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).is_some_and(|pj| exports_allow(&pj["exports"], sub))
                            });
                        if !allowed {
                            issues.import_non_main.entry(f.relative_path.clone()).or_default().push(nm);
                        }
                    }
                    // a component outside the workspace is used through its installed package: not installed, it's
                    // missing (legacy's "missing packages or links from node_modules to the source")
                    if !core && !ctx.packages.contains_key(&pkg) && ctx.package_json(&comp_dir, &pkg).is_none() {
                        issues.missing_packages.insert(pkg.clone());
                    }
                    file_comps.push(other.clone());
                    comp_pkg.insert(other.clone(), pkg);
                    let map = if is_dev { &mut comp_dev } else { &mut comp_runtime };
                    map.insert(other, ver);
                }
                Import::Package(name, installed) => {
                    if !installed && !model_has_package(&model_c, &name) {
                        issues.missing_packages.insert(name.clone());
                    }
                    if is_ts && !name.starts_with("@types/") {
                        types_wanted.insert(types_package(&name));
                    }
                    file_pkgs.push(name.clone());
                    if is_dev {
                        pkg_dev.insert(name);
                    } else {
                        pkg_runtime.insert(name);
                    }
                }
            }
        }
        // per file, legacy orders dependencies by their resolved path (madge sorts each file's list): a package
        // import resolves to the nearest node_modules/<package> up from the file, links not followed (a package
        // linked into the component's own node_modules sorts by that path; a workspace component's package too),
        // a relative import to the other component's source dir
        // (madge's paths are relative to the component's dir: its own node_modules sorts after ../ paths)
        file_comps.sort_by_cached_key(|c| {
            let target = match ctx.components.get(c).filter(|_| file_relative.contains(c)) {
                Some((_, dir)) => dir.clone(),
                None => {
                    let pkg = comp_pkg.get(c).cloned().unwrap_or_else(|| component_package_name(c));
                    let found = ctx.package_dir(&ctx.root.join(&file_dir), &pkg).and_then(|d| d.strip_prefix(&ctx.root).ok().map(|r| r.to_string_lossy().into_owned()));
                    found.or_else(|| ctx.components.get(c).map(|(_, dir)| dir.clone())).unwrap_or_else(|| format!("node_modules/{pkg}"))
                }
            };
            format!("{}/", relative_to(root_dir, &target))
        });
        let comp_order = if is_dev { &mut comp_order_dev } else { &mut comp_order_rt };
        for c in file_comps {
            if !comp_order.contains(&c) {
                comp_order.push(c);
            }
        }
        // (packages too: one installed in the component's own node_modules sorts after those found up the tree)
        file_pkgs.sort_by_cached_key(|p| {
            let found = ctx.package_dir(&ctx.root.join(&file_dir), p).and_then(|d| d.strip_prefix(&ctx.root).ok().map(|r| r.to_string_lossy().replace('\\', "/")));
            format!("{}/", relative_to(root_dir, &found.unwrap_or_else(|| format!("node_modules/{p}"))))
        });
        // a TS file's @types/X go in before the file's own packages, always among the dev packages
        // (_addTypesPackagesForTypeScript runs before processPackages assigns them); kept only when a version is known
        if is_ts {
            for p in file_pkgs.iter().filter(|p| !p.starts_with("@types/")) {
                let t = types_package(p);
                if !pkg_order_dev.contains(&t) {
                    pkg_order_dev.push(t);
                }
            }
        }
        let pkg_order = if is_dev { &mut pkg_order_dev } else { &mut pkg_order_rt };
        for p in file_pkgs {
            if !pkg_order.contains(&p) {
                pkg_order.push(p);
            }
        }
    }

    // component deps: runtime wins over dev; versions fall back to the model's
    for k in comp_runtime.keys() {
        comp_dev.remove(k);
    }
    // auto-detect overrides apply to component deps too, by package name: peer → component peer
    // (not hashed), "-" → dropped, dev/runtime → moved
    let mut pending_env_peers: Vec<(ComponentId, String, String, Option<bool>)> = Vec::new();
    for p in policy.iter().filter(|p| !p.force) {
        let Some(cid) = comp_pkg.iter().find(|(_, pkg)| **pkg == p.name).map(|(c, _)| c.clone()) else { continue };
        let ver = comp_runtime.remove(&cid).or_else(|| comp_dev.remove(&cid));
        let Some(ver) = ver else { continue };
        match (p.version.as_str(), p.lifecycle.as_str()) {
            ("-", _) => {}
            (_, "peer") => {
                // recorded in the dependency-resolver data (env peer component), in policy order
                let first = policy.iter().find(|x| x.name == p.name).unwrap_or(p);
                pending_env_peers.push((cid, p.version.clone(), p.name.clone(), first.optional));
            }
            (_, "dev") => {
                comp_dev.insert(cid, ver);
            }
            _ => {
                comp_runtime.insert(cid, ver);
            }
        }
    }
    // version resolution order (dependencies-versions-resolver.ts): forced exact version → .bitmap →
    // installed (pkg in workspace policy) → installed (pkg in auto-detect overrides) → model → installed
    let auto_detect_pkgs: BTreeSet<&str> = policy.iter().chain(merge_overrides.iter()).filter(|p| !p.force).map(|p| p.name.as_str()).collect();
    // the overrides strategy: forced entries with a valid component version (ranges coerced); env-own entries
    // of workspace components are skipped so their .bitmap version wins
    let forced_exact: HashMap<&str, String> = policy
        .iter()
        .filter(|p| p.force && p.version != "-")
        .filter(|p| !(p.source == "env-own" && ctx.packages.contains_key(&p.name)))
        .filter_map(|p| valid_component_version(&p.version).map(|v| (p.name.as_str(), v)))
        .collect();
    let resolve_comp_version = |cid: &ComponentId, pkg: Option<&String>| -> String {
        let installed = || pkg.and_then(|p| ctx.package_json(&comp_dir, p)).and_then(|pj| {
            pj["componentId"]["version"].as_str().or_else(|| pj["version"].as_str()).map(String::from)
        });
        let from_model = || {
            model_c.dependencies.iter().chain(model_c.dev_dependencies.iter())
                .find_map(|d| d.strip_prefix(&format!("{cid}@")).map(String::from))
        };
        if let Some(v) = pkg.and_then(|p| forced_exact.get(p.as_str())) {
            return v.clone();
        }
        // a component deleted on the lane whose package `delete --lane` pinned to its main tag: not a workspace
        // component any more (legacy leaves removed components out), so the installed main version - not its lane
        // snap, nor the deletion being snapped
        if ctx.soft_removed.contains(cid) && pkg.is_some_and(|p| ctx.policy_dependencies.contains_key(p)) {
            if let Some(v) = installed() {
                return v;
            }
        }
        // a workspace component: its workspace version (a new one has none: "latest", not the
        // `0.0.1-new` its linked package.json carries)
        if let Some((v, _)) = ctx.components.get(cid) {
            return v.clone();
        }
        if pkg.is_some_and(|p| ctx.policy_dependencies.contains_key(p)) {
            if let Some(v) = installed() {
                return v;
            }
        }
        // the merge config (the last dependency field that lists it), when a valid component version
        if let Some(v) = pkg.and_then(|p| merge_auto.iter().rev().find(|(_, n, _)| n == p)).and_then(|(_, _, v)| valid_component_version(v)) {
            return v;
        }
        if pkg.is_some_and(|p| auto_detect_pkgs.contains(p.as_str())) {
            if let Some(v) = installed() {
                return v;
            }
        }
        from_model().or_else(installed).unwrap_or_default()
    };
    for (cid, range, pkg, optional) in pending_env_peers {
        let version = resolve_comp_version(&cid, Some(&pkg));
        issues.env_peer_components.retain(|e| e.0 != cid);
        issues.env_peer_components.push((cid, version, range, pkg, optional));
    }
    // a component whose package the workspace policy lists as a peer is a peer dependency (legacy's
    // applyWorkspacePolicy): recorded with the policy's range, outside the hashed dependency fields
    let mut comp_peers: Vec<(ComponentId, String, String)> = Vec::new();
    // the component's own config removing that peer ("-"): legacy applies it after the workspace policy, so
    // the peer goes (and a forced runtime entry, below, may add it back as a dependency)
    let peer_removed = |name: &str| policy.iter().any(|x| x.force && x.version == "-" && x.lifecycle == "peer" && x.name == name);
    for (map, out) in [(&comp_runtime, &mut c.dependencies), (&comp_dev, &mut c.dev_dependencies)] {
        for cid in map.keys() {
            let ver = resolve_comp_version(cid, comp_pkg.get(cid));
            let pkg = comp_pkg.get(cid).cloned().unwrap_or_else(|| component_package_name(cid));
            if ctx.policy_peers.contains_key(&pkg) && peer_removed(&pkg) {
                continue;
            }
            if let Some(range) = ctx.policy_peers.get(&pkg) {
                if !comp_peers.iter().any(|(id, _, _)| id == cid) {
                    comp_peers.push((cid.clone(), ver, range.clone()));
                }
                continue;
            }
            // the dependency is a peer by its own config (`bitx set-peer`: `bit.peer` in its package.json)
            if let Some(pj) = ctx.package_json(&comp_dir, &pkg).filter(|pj| pj["bit"]["peer"] == true) {
                let concrete = pj["version"].as_str().filter(|v| !v.is_empty()).map(String::from).unwrap_or_else(|| if ver.is_empty() { "0.0.1-new".into() } else { ver.clone() });
                let range = match pj["bit"]["defaultPeerRange"].as_str() {
                    None => "*".to_string(),
                    Some(p @ ("~" | "^" | ">=")) if crate::semver::Semver::parse(&concrete).is_some() => format!("{p}{concrete}"),
                    Some(p @ ("~" | "^" | ">=")) => format!("{p}0.0.0-{concrete}"),
                    Some(r) => r.to_string(),
                };
                if !comp_peers.iter().any(|(id, _, _)| id == cid) {
                    comp_peers.push((cid.clone(), ver, range));
                }
                continue;
            }
            out.insert(if ver.is_empty() { cid.to_string() } else { format!("{cid}@{ver}") });
        }
    }

    // packages
    for p in &pkg_runtime {
        pkg_dev.remove(p);
    }
    let model_pkg_version = |name: &str| -> Option<String> {
        model_c
            .packages
            .get(name)
            .or_else(|| model_c.dev_packages.get(name))
            .or_else(|| model_c.peer_packages.get(name))
            .cloned()
    };
    let resolve_version = |name: &str| -> String {
        if let Some(v) = ctx.policy_dependencies.get(name) {
            return v.clone();
        }
        model_pkg_version(name)
            .or_else(|| ctx.package_json(&comp_dir, name).and_then(|p| p["version"].as_str().map(String::from)))
            .unwrap_or_default()
    };
    for p in &pkg_runtime {
        c.packages.insert(p.clone(), resolve_version(p));
    }
    for p in &pkg_dev {
        c.dev_packages.insert(p.clone(), resolve_version(p));
    }
    // @types/X for TS imports, when a version is known (_addTypesPackagesForTypeScript): the workspace
    // policy (dependencies, peerDependencies), else the merge config (the other side added it), else the model's dev
    // packages; a "-" in the policy stops the fallback to the model
    for t in types_wanted {
        if c.packages.contains_key(&t) || c.dev_packages.contains_key(&t) {
            continue;
        }
        let from_merge = merge_auto.iter().rev().find(|(_, n, _)| *n == t).map(|(_, _, v)| v);
        let v = ctx.policy_dependencies.get(&t).or_else(|| ctx.policy_peers.get(&t)).or(from_merge).or_else(|| model_c.dev_packages.get(&t));
        if let Some(v) = v.filter(|v| v.as_str() != "-") {
            c.dev_packages.insert(t, v.clone());
        }
    }
    // workspace policy: peers move to peer with the policy version
    for (name, ver) in &ctx.policy_peers {
        if c.packages.remove(name).is_some() || c.dev_packages.remove(name).is_some() {
            c.peer_packages.insert(name.clone(), ver.clone());
            touched.retain(|t| t.0 != *name);
            touched.push((name.clone(), "auto".into(), None, None));
        }
    }
    // sticky peers: a detected package the model had as a peer stays a peer (applyPeersFromComponentModel)
    for (name, ver) in &model_c.peer_packages {
        if c.packages.remove(name).is_some() || c.dev_packages.remove(name).is_some() {
            c.peer_packages.insert(name.clone(), ver.clone());
            touched.retain(|t| t.0 != *name);
            touched.push((name.clone(), "auto".into(), None, None));
        }
    }
    // a "-" policy for a package that is a workspace component removes the component dependency (legacy); a package
    // it removes isn't missing either
    for p in policy.iter().chain(merge_overrides.iter()).filter(|p| p.version == "-") {
        issues.missing_packages.remove(&p.name);
        if let Some(cid) = ctx.packages.get(&p.name).or_else(|| known_packages.get(&p.name)).cloned() {
            c.dependencies.retain(|d| ctx.parse_id(d).0 != cid);
            c.dev_dependencies.retain(|d| ctx.parse_id(d).0 != cid);
        }
    }
    // auto-detect overrides (env/variants policy, force:false, then the merge config's), only for detected packages
    for p in policy.iter().chain(merge_overrides.iter()).filter(|p| !p.force) {
        let name = &p.name;
        let detected = c.packages.contains_key(name) || c.dev_packages.contains_key(name) || c.peer_packages.contains_key(name);
        if !detected {
            continue;
        }
        c.packages.remove(name);
        c.dev_packages.remove(name);
        c.peer_packages.remove(name);
        if p.version == "-" {
            continue;
        }
        // an @types/* peer of the env comes with the env: components don't get it at all (legacy's
        // handlePeerDependencyOverride)
        if p.lifecycle == "peer" && name.starts_with("@types/") {
            touched.retain(|t| t.0 != *name);
            continue;
        }
        touched.retain(|t| t.0 != *name);
        // flags from the first policy entry of that name, whatever its lifecycle (legacy finds it by name)
        let first = policy.iter().find(|x| x.name == *name).unwrap_or(p);
        touched.push((name.clone(), p.source.clone(), first.optional, first.hidden));
        // "+": the version installed for the component (legacy); not installed, it's a missing package
        let version = if p.version == "+" {
            match ctx.package_json(&comp_dir, name).and_then(|pj| pj["version"].as_str().map(String::from)) {
                Some(v) => v,
                None => {
                    issues.missing_packages.insert(name.clone());
                    continue;
                }
            }
        } else {
            p.version.clone()
        };
        match p.lifecycle.as_str() {
            "peer" => c.peer_packages.insert(name.clone(), version),
            "dev" => c.dev_packages.insert(name.clone(), version),
            _ => c.packages.insert(name.clone(), version),
        };
    }
    apply_env_self_peers(&env_self, &mut c, &mut touched);
    // components the forced entries add (not detected), in the order they're added (legacy's manuallyAddDependencies)
    let mut manual_comps: Vec<ComponentId> = Vec::new();
    // force:true entries: per package the first versioned entry wins (env-own precede env); "-" entries
    // always apply. They are also the Version's `overrides`.
    let mut seen_versioned: BTreeSet<&str> = BTreeSet::new();
    // a forced package already detected in the same lifecycle keeps its place (legacy's manuallyAddDependencies:
    // Object.assign into the field's map), only its source and flags change: name -> (source, optional, hidden)
    let mut in_place_src: HashMap<String, (String, Option<bool>, Option<bool>)> = HashMap::new();
    // removals first, as legacy applies manuallyRemovedDependencies before the added ones: a "-" of one lifecycle
    // isn't lost to another lifecycle's entry for the package placed earlier (chai moved from dependencies to peers:
    // `dependencies: { chai: "-" }`, `peerDependencies: { chai: "+" }`)
    for p in policy.iter().filter(|p| p.force && p.version == "-").chain(policy.iter().filter(|p| p.force && p.version != "-")) {
        let key = match p.lifecycle.as_str() {
            "peer" => "peerDependencies",
            "dev" => "devDependencies",
            _ => "dependencies",
        };
        if p.version == "-" {
            let removed = match p.lifecycle.as_str() {
                "peer" => c.peer_packages.remove(&p.name),
                "dev" => c.dev_packages.remove(&p.name),
                _ => c.packages.remove(&p.name),
            };
            if removed.is_some() && p.source == "config" {
                issues.manually_removed.entry(key.into()).or_default().push(p.name.clone());
            }
            c.overrides.entry(key.into()).or_default().insert(p.name.clone(), p.version.clone());
            if !issues.ordered.overrides.iter().any(|(k, n)| k == key && *n == p.name) {
                issues.ordered.overrides.push((key.into(), p.name.clone()));
            }
            continue;
        }
        if !seen_versioned.insert(p.name.as_str()) {
            continue;
        }
        c.overrides.entry(key.into()).or_default().insert(p.name.clone(), p.version.clone());
        if !issues.ordered.overrides.iter().any(|(k, n)| k == key && *n == p.name) {
            issues.ordered.overrides.push((key.into(), p.name.clone()));
        }
        let in_place = match p.lifecycle.as_str() {
            "peer" => c.peer_packages.contains_key(&p.name),
            "dev" => c.dev_packages.contains_key(&p.name),
            _ => c.packages.contains_key(&p.name),
        };
        c.packages.remove(&p.name);
        c.dev_packages.remove(&p.name);
        c.peer_packages.remove(&p.name);
        // a forced package that is a component becomes a component dependency
        let as_component = ctx.packages.get(&p.name).or_else(|| known_packages.get(&p.name)).cloned().or_else(|| {
            ctx.package_json(&comp_dir, &p.name).and_then(|pj| {
                pj.get("componentId").filter(|x| x.is_object()).map(|cid| {
                    ComponentId::new(cid["scope"].as_str().unwrap_or_default(), cid["name"].as_str().unwrap_or_default())
                })
            })
        });
        if let Some(cid) = as_component {
            comp_pkg.entry(cid.clone()).or_insert_with(|| p.name.clone());
            let version = resolve_comp_version(&cid, Some(&p.name));
            let entry = format!("{cid}@{version}");
            c.dependencies.retain(|d| ctx.parse_id(d).0 != cid);
            c.dev_dependencies.retain(|d| ctx.parse_id(d).0 != cid);
            // the workspace policy lists its package as a peer: a peer wins (applyWorkspacePolicy), unless the
            // component's config removes the peer
            if let Some(range) = ctx.policy_peers.get(&p.name).filter(|_| !peer_removed(&p.name)) {
                if !comp_peers.iter().any(|(id, _, _)| *id == cid) {
                    comp_peers.push((cid.clone(), version.clone(), range.clone()));
                }
                continue;
            }
            if !manual_comps.contains(&cid) {
                manual_comps.push(cid.clone());
            }
            match p.lifecycle.as_str() {
                "dev" => {
                    c.dev_dependencies.insert(entry);
                }
                // component peers live in their own (unhashed) field: the dependency-resolver data
                "peer" => {
                    issues.env_peer_components.retain(|e| e.0 != cid);
                    issues.env_peer_components.push((cid.clone(), version.clone(), p.version.clone(), p.name.clone(), p.optional));
                }
                _ => {
                    c.dependencies.insert(entry);
                }
            }
            continue;
        }
        // the flags come from the first policy entry of that name, whatever its lifecycle (legacy finds
        // the policy entry by name: react's dev "-" entry gives the peer react its hidden: false)
        let first = policy.iter().find(|x| x.name == p.name).unwrap_or(p);
        let marks = (p.source.clone(), first.optional, first.hidden);
        if !in_place {
            in_place_src.remove(&p.name);
            touched.retain(|t| t.0 != p.name);
            touched.push((p.name.clone(), marks.0, marks.1, marks.2));
        } else if let Some(t) = touched.iter_mut().find(|t| t.0 == p.name) {
            (t.1, t.2, t.3) = marks;
        } else {
            in_place_src.insert(p.name.clone(), marks);
        }
        // "+": the version installed for the component (legacy); not installed, it's a missing package
        let version = if p.version == "+" {
            match ctx.package_json(&comp_dir, &p.name).and_then(|pj| pj["version"].as_str().map(String::from)) {
                Some(v) => v,
                None => {
                    issues.missing_packages.insert(p.name.clone());
                    continue;
                }
            }
        } else {
            p.version.clone()
        };
        if p.source == "config" {
            let added = issues.manually_added.entry(key.into()).or_default();
            let pkg = format!("{}@{version}", p.name);
            if !added.contains(&pkg) {
                added.push(pkg);
            }
        }
        match p.lifecycle.as_str() {
            "peer" => c.peer_packages.insert(p.name.clone(), version),
            "dev" => c.dev_packages.insert(p.name.clone(), version),
            _ => c.packages.insert(p.name.clone(), version),
        };
    }

    // ---- recorded order
    // a scope without a dot (a local scope like `my-scope`) can't be told from the name by the string's form: the ids
    // known here (detected dependencies, workspace components) resolve it
    let known: HashMap<String, ComponentId> =
        comp_runtime.keys().chain(comp_dev.keys()).chain(ctx.components.keys()).map(|id| (id.to_string(), id.clone())).collect();
    let parse_dep = |d: &str| -> (ComponentId, String) {
        let (cid, ver) = ComponentId::parse(d);
        (known.get(&cid.to_string()).cloned().unwrap_or(cid), ver.unwrap_or_default())
    };
    let runtime_ids: Vec<(ComponentId, String)> = c.dependencies.iter().map(|d| parse_dep(d)).collect();
    let dev_ids: Vec<(ComponentId, String)> = c.dev_dependencies.iter().map(|d| parse_dep(d)).collect();
    let pkg_name_of = |cid: &ComponentId| comp_pkg.get(cid).cloned().unwrap_or_else(|| component_package_name(cid));
    for (dev, list) in [(false, &runtime_ids), (true, &dev_ids)] {
        let comp_order = if dev { &comp_order_dev } else { &comp_order_rt };
        let mut ordered: Vec<&(ComponentId, String)> = Vec::new();
        for cid in comp_order.iter().chain(manual_comps.iter().filter(|m| !comp_order.contains(m))) {
            if let Some(x) = list.iter().find(|(id, _)| id == cid) {
                ordered.push(x);
            }
        }
        for x in list.iter() {
            if !comp_order.contains(&x.0) && !manual_comps.contains(&x.0) {
                ordered.push(x);
            }
        }
        for (cid, ver) in ordered {
            issues.ordered.components.push(OrderedComponentDep { id: cid.clone(), version: ver.clone(), package_name: pkg_name_of(cid), dev, peer_range: None });
        }
    }
    for (cid, ver, range) in &comp_peers {
        issues.ordered.components.push(OrderedComponentDep { id: cid.clone(), version: ver.clone(), package_name: pkg_name_of(cid), dev: false, peer_range: Some(range.clone()) });
    }
    let touched_names: Vec<&String> = touched.iter().map(|t| &t.0).collect();
    let pkg_order: Vec<String> = pkg_order_rt.iter().chain(pkg_order_dev.iter()).cloned().collect();
    issues.ordered.imported = pkg_order.iter().cloned().collect();
    issues.ordered.imported_runtime = pkg_order_rt.iter().cloned().collect();
    for (lifecycle, map) in [("runtime", &c.packages), ("dev", &c.dev_packages), ("peer", &c.peer_packages)] {
        let pkg_order: &Vec<String> = match lifecycle {
            "runtime" => &pkg_order_rt,
            "dev" => &pkg_order_dev,
            _ => &pkg_order,
        };
        // a detected package: "auto", unless a forced entry updated it in place
        let detected = |name: &String| {
            let (source, optional, hidden) = in_place_src.get(name).cloned().unwrap_or_else(|| ("auto".into(), None, None));
            OrderedPackageDep { name: name.clone(), version: map[name].clone(), lifecycle, source, optional, hidden }
        };
        for name in pkg_order {
            if map.contains_key(name) && !touched_names.contains(&name) {
                issues.ordered.packages.push(detected(name));
            }
        }
        for name in map.keys() {
            if !pkg_order.contains(name) && !touched_names.contains(&name) {
                issues.ordered.packages.push(detected(name));
            }
        }
        for (name, source, optional, hidden) in &touched {
            if let Some(v) = map.get(name) {
                issues.ordered.packages.push(OrderedPackageDep { name: name.clone(), version: v.clone(), lifecycle, source: source.clone(), optional: *optional, hidden: *hidden });
            }
        }
    }
    issues.ordered.policy = policy.clone();
    issues.extensions = final_ext.iter().map(|(k, (cfg, ver))| (k.clone(), cfg.clone(), ver.clone())).collect();
    Ok((c, issues))
}

/// A package placed by a policy: (name, source, optional, hidden), in the order the packages end up recorded.
type Touched = Vec<(String, String, Option<bool>, Option<bool>)>;

/// An env's own peers (legacy's applyAutoDetectedPeersFromEnvOnEnvItSelf, before the forced entries are added):
/// taken out of every package field, then runtime packages after the detected ones, in env.jsonc order (a forced
/// entry later updates one in place; a component's package among them becomes a component dependency).
fn apply_env_self_peers(env_self: &[PolicyEntry], c: &mut Comparable, touched: &mut Touched) {
    for e in env_self {
        c.packages.remove(&e.name);
        c.dev_packages.remove(&e.name);
        c.peer_packages.remove(&e.name);
    }
    for e in env_self {
        c.packages.insert(e.name.clone(), e.version.clone());
        touched.retain(|t| t.0 != e.name);
        touched.push((e.name.clone(), e.source.clone(), e.optional, e.hidden));
    }
}

/// `teambit.x/y` is core when `@teambit/y` (name segments joined with `.`) is a core aspect package.
/// A core aspect's id (exact: legacy's getCoreAspectIds).
pub fn is_core_aspect_id(id: &str) -> bool {
    crate::deps::core_aspects::is_core_aspect_id(id)
}

/// `package/path` when importing `spec` (of `pkg`) from `from_dir` reaches a file other than the package's main -
/// legacy's addImportNonMainIssueIfNeeded on what its resolver (Node's algorithm from the importing file's
/// directory, `main` first, else `index` with the code extensions) finds on disk: a code file (.ts/.tsx/.js/.jsx),
/// the package compiled (its `dist` exists), eslintrc configs excepted. A compiled package resolves to its main;

/// one whose main is missing (`dist` without its entry) falls back to its sources.
fn non_main_import(ctx: &WorkspaceContext, from_dir: &std::path::Path, pkg: &str, spec: &str) -> Option<String> {
    let dir = ctx.package_dir(from_dir, pkg)?;
    let sub = spec.strip_prefix(pkg).unwrap_or("").trim_start_matches('/').to_string();
    let key = (dir.clone(), sub);
    if let Some(v) = ctx.non_main_cache.lock().unwrap().get(&key) {
        return v.clone();
    }
    let found = non_main_file(&dir, pkg, &key.1);
    ctx.non_main_cache.lock().unwrap().insert(key, found.clone());
    found
}

/// Node resolves `<pkg>/<sub>` through the package's `exports`: no map at all (every file reachable), or one with
/// `./<sub>`, a pattern matching it (`./*`, `./utils/*`) or a folder mapping (`./utils/`)
fn exports_allow(exports: &Value, sub: &str) -> bool {
    let Value::Object(map) = exports else { return exports.is_null() };
    if !map.keys().any(|k| k.starts_with('.')) {
        return false;
    }
    let want = format!("./{sub}");
    let stems: Vec<String> = [".js", ".jsx", ".ts", ".tsx", ".mjs", ".cjs"].iter().filter_map(|e| want.strip_suffix(e).map(String::from)).collect();
    map.iter().filter(|(_, v)| !v.is_null()).any(|(k, _)| {
        let hit = |w: &str| match k.split_once('*') {
            Some((pre, suf)) => w.len() >= pre.len() + suf.len() && w.starts_with(pre) && w.ends_with(suf),
            None => k == w || (k.ends_with('/') && w.starts_with(k.as_str())),
        };
        hit(&want) || stems.iter().any(|s| hit(s))
    })
}

/// The file `<pkg>/<sub>` resolves to in the installed package at `dir`, when it isn't the package's main.
fn non_main_file(dir: &std::path::Path, pkg: &str, sub: &str) -> Option<String> {
    let pj: Value = serde_json::from_slice(&std::fs::read(dir.join("package.json")).ok()?).ok()?;
    let main = pj["main"].as_str()?.trim_start_matches("./").to_string();
    let exts = ["", ".js", ".jsx", ".ts", ".tsx", ".json"];
    let find = |base: &str| -> Option<String> {
        exts.iter().map(|e| format!("{base}{e}")).chain(exts[1..].iter().map(|e| format!("{base}/index{e}"))).find(|c| !c.is_empty() && dir.join(c).is_file())
    };
    let resolved = if !sub.is_empty() { find(sub)? } else { find(&main).or_else(|| find("index").map(|f| f.trim_start_matches('/').to_string()))? };
    let resolved = resolved.trim_start_matches('/').to_string();
    if resolved.ends_with(&main) {
        return None;
    }
    let ext = std::path::Path::new(&resolved).extension()?.to_str()?;
    if !matches!(ext, "ts" | "tsx" | "js" | "jsx") || !dir.join("dist").is_dir() || resolved.contains("eslintrc") {
        return None;
    }
    Some(format!("{pkg}/{resolved}"))
}

#[derive(Debug)]
enum Import {
    Ignored,
    /// a relative import of the component's own file that doesn't exist
    MissingFile,
    /// a relative import of a file no component tracks
    Untracked,
    SelfReference,
    /// a relative import that reaches into another component's directory
    RelativeComponent(ComponentId, String),
    /// component, version, package name
    Component(ComponentId, String, String),
    /// package name, whether it resolves in node_modules
    Package(String, bool),
}

/// Whether the relative import `spec` (from `file_dir`, workspace-relative) names a file with an extension and one of
/// the component's `files` (in `root_dir`) is that path with any extension (legacy's removeFileExtension compare).
fn has_file_by_stem(files: &[ComponentFile], root_dir: &str, file_dir: &str, spec: &str) -> bool {
    let strip = |p: &str| -> String {
        let name_at = p.rfind('/').map(|i| i + 1).unwrap_or(0);
        match p[name_at..].rfind('.') {
            Some(dot) if dot > 0 => p[..name_at + dot].to_string(),
            _ => p.to_string(),
        }
    };
    let target = normalize(&format!("{file_dir}/{spec}"));
    let in_comp = if root_dir == "." { target.as_str() } else { match target.strip_prefix(&format!("{root_dir}/")) { Some(r) => r, None => return false } };
    let name = in_comp.rsplit('/').next().unwrap_or(in_comp);
    if name.len() < 2 || !name[1..].contains('.') {
        return false;
    }
    let stem = strip(in_comp);
    files.iter().any(|f| strip(&f.relative_path) == stem)
}

/// Whether a relative import resolves to a file, the way Node and bundlers look: the path itself, with a source
/// extension, or a directory's index file.
/// A name npm could publish (`lodash`, `@scope/pkg`; legacy names may have capitals): what can't be one - a
/// framework's alias (`$app`, `$lib`, `@/x`) - is never a package to install
fn npm_name_valid(name: &str) -> bool {
    let part = |p: &str| !p.is_empty() && !p.starts_with(['.', '_']) && p.chars().all(|c| c.is_ascii_alphanumeric() || "-._~".contains(c));
    match name.strip_prefix('@') {
        Some(rest) => rest.split_once('/').is_some_and(|(scope, n)| part(scope) && part(n)),
        None => part(name),
    }
}

/// A component's tsconfig.json / jsconfig.json import aliases (`compilerOptions.baseUrl` and `paths`, through
/// relative `extends`), from the nearest config at or above the component's dir within the workspace
mod ts_alias {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    #[derive(Default, Clone)]
    struct Aliases {
        /// where bare imports resolve first (`baseUrl`)
        base_url: Option<PathBuf>,
        /// `paths` patterns (`@/*`) and their targets, made absolute
        paths: Vec<(String, Vec<PathBuf>)>,
    }

    static CACHE: Mutex<Option<HashMap<PathBuf, Aliases>>> = Mutex::new(None);

    /// One config's options merged over what it extends (a relative `extends` only: a package's config sets no
    /// workspace aliases); `baseUrl` and `paths` resolve against the config that sets them
    fn read(file: &Path, depth: usize) -> Aliases {
        let Some(v) = std::fs::read_to_string(file).ok().and_then(|s| crate::env_policy::parse_env_jsonc(&s)) else { return Aliases::default() };
        let dir = file.parent().unwrap_or(Path::new("."));
        let mut out = match v["extends"].as_str() {
            Some(e) if depth < 5 && e.starts_with('.') => {
                let p = dir.join(e);
                read(&if p.extension().is_some() { p } else { p.with_extension("json") }, depth + 1)
            }
            _ => Aliases::default(),
        };
        let opts = &v["compilerOptions"];
        if let Some(b) = opts["baseUrl"].as_str() {
            out.base_url = Some(dir.join(b));
        }
        if let Some(paths) = opts["paths"].as_object() {
            let base = out.base_url.clone().unwrap_or_else(|| dir.to_path_buf());
            out.paths = paths
                .iter()
                .map(|(k, t)| (k.clone(), t.as_array().into_iter().flatten().filter_map(|t| t.as_str()).map(|t| base.join(t)).collect()))
                .collect();
        }
        out
    }

    fn aliases(root: &Path, comp_dir: &Path) -> Aliases {
        let mut cache = CACHE.lock().unwrap();
        let cache = cache.get_or_insert_with(HashMap::new);
        if let Some(a) = cache.get(comp_dir) {
            return a.clone();
        }
        let mut dir = Some(comp_dir);
        let mut found = Aliases::default();
        while let Some(d) = dir {
            if let Some(f) = ["tsconfig.json", "jsconfig.json"].iter().map(|n| d.join(n)).find(|f| f.is_file()) {
                found = read(&f, 0);
                break;
            }
            if d == root {
                break;
            }
            dir = d.parent().filter(|p| p.starts_with(root));
        }
        cache.insert(comp_dir.to_path_buf(), found.clone());
        found
    }

    /// `spec` resolves to a file through the aliases
    pub fn resolves(root: &Path, comp_dir: &Path, spec: &str) -> bool {
        let a = aliases(root, comp_dir);
        let exists = |p: &Path| super::relative_target_exists(p) || p.is_dir();
        for (pattern, targets) in &a.paths {
            let hit = match pattern.split_once('*') {
                Some((pre, suf)) => spec.len() >= pre.len() + suf.len() && spec.starts_with(pre) && spec.ends_with(suf),
                None => spec == pattern,
            };
            if !hit {
                continue;
            }
            let star = pattern.split_once('*').map(|(pre, suf)| &spec[pre.len()..spec.len() - suf.len()]).unwrap_or("");
            if targets.iter().any(|t| exists(Path::new(&t.to_string_lossy().replacen('*', star, 1)))) {
                return true;
            }
        }
        a.base_url.is_some_and(|b| exists(&b.join(spec)))
    }
}

fn relative_target_exists(p: &Path) -> bool {
    const EXTS: &[&str] = &["js", "jsx", "ts", "tsx", "mjs", "cjs", "mts", "cts", "json", "d.ts", "css", "scss", "sass", "less", "mdx", "md", "node", "vue", "svelte", "astro"];
    if p.is_file() {
        return true;
    }
    // ESM TypeScript imports the emitted name: `./foo.js` is `foo.ts` / `foo.tsx` on disk
    let s = p.as_os_str().to_string_lossy();
    for (js, ts) in [(".js", &[".ts", ".tsx"][..]), (".jsx", &[".tsx"][..]), (".mjs", &[".mts"][..]), (".cjs", &[".cts"][..])] {
        if let Some(stem) = s.strip_suffix(js) {
            if ts.iter().any(|t| Path::new(&format!("{stem}{t}")).is_file()) {
                return true;
            }
        }
    }
    // Sass partials: `@use './theme'` is `_theme.scss`
    let partial = || {
        let (Some(dir), Some(name)) = (p.parent(), p.file_name()) else { return false };
        ["scss", "sass", "css"].iter().any(|e| dir.join(format!("_{}.{e}", name.to_string_lossy())).is_file() || dir.join(format!("_{}", name.to_string_lossy())).is_file())
    };
    EXTS.iter().any(|e| Path::new(&format!("{s}.{e}")).is_file()) || (p.is_dir() && EXTS.iter().any(|e| p.join(format!("index.{e}")).is_file())) || partial()
}

fn classify(
    ctx: &WorkspaceContext,
    id: &ComponentId,
    comp_dir: &Path,
    known_packages: &HashMap<String, ComponentId>,
    file_dir: &str,
    spec: &str,
) -> Import {
    // Node built-ins are never dependencies, even when a polyfill of the same name is installed (legacy's
    // dependency-tree: precinct with includeCore false)
    if is_builtin(spec) {
        return Import::Ignored;
    }
    if is_relative(spec) {
        let target = normalize(&format!("{file_dir}/{spec}"));
        return match ctx.component_at(&target) {
            Some(other) if other != *id => {
                let ver = ctx.components.get(&other).map(|(v, _)| v.clone()).unwrap_or_default();
                Import::RelativeComponent(other, ver)
            }
            _ if !relative_target_exists(&ctx.root.join(&target)) => Import::MissingFile,
            // a file outside every component: legacy's UntrackedDependencies (it should be part of a component)
            None => Import::Untracked,
            _ => Import::Ignored,
        };
    }
    if spec.contains(':') || spec.starts_with('/') || spec.starts_with('#') {
        return Import::Ignored;
    }
    // manifest mode: an import the component's tsconfig / jsconfig maps to its own files (`baseUrl: "src"` with
    // `components/nav`, `paths: { "@/*": ["./src/*"] }`) is a file of it, not a package - TypeScript and the bundlers
    // resolve it there before node_modules. (A .bitmap workspace keeps legacy's reading: a missing package.)
    if !ctx.root.join(crate::workspace::BITMAP).exists() && (ts_alias::resolves(&ctx.root, comp_dir, spec) || !npm_name_valid(package_name(spec.strip_prefix('~').unwrap_or(spec)))) {
        return Import::Ignored;
    }
    let spec = spec.strip_prefix('~').unwrap_or(spec);
    let name = package_name(spec).to_string();
    if name.is_empty() {
        return Import::Ignored;
    }
    // imports of Bit's core aspects aren't dependencies, except in core aspects themselves (Bit's own
    // repo: legacy's processCoreAspects)
    let core = is_core_aspect_package(&name) && !is_core_aspect_id(&id.to_string());
    if core {
        return Import::Ignored;
    }
    if let Some(other) = ctx.packages.get(&name).or_else(|| known_packages.get(&name)) {
        if other == id {
            return Import::SelfReference;
        }
        let ver = ctx.components.get(other).map(|(v, _)| v.clone()).unwrap_or_default();
        return Import::Component(other.clone(), ver, name);
    }
    // an installed package that is a bit component
    let pj = ctx.package_json(comp_dir, &name);
    if let Some(cid) = pj.as_ref().and_then(|p| p.get("componentId")).filter(|c| c.is_object()) {
        let other = ComponentId::new(cid["scope"].as_str().unwrap_or_default(), cid["name"].as_str().unwrap_or_default());
        if other == *id {
            return Import::SelfReference;
        }
        let ver = cid["version"].as_str().or_else(|| pj.as_ref().and_then(|p| p["version"].as_str())).unwrap_or_default();
        return Import::Component(other, ver.to_string(), name);
    }
    Import::Package(name, pj.is_some())
}

/// The stored version records the package with a version (an empty one was never resolved).
fn model_has_package(c: &Comparable, name: &str) -> bool {
    [&c.packages, &c.dev_packages, &c.peer_packages].iter().any(|m| m.get(name).is_some_and(|v| !v.is_empty()))
}

/// `getValidComponentVersion`: exact semver or snap as-is, `0.0.0-<snap>` → snap, a range → its coerced version.
fn valid_component_version(v: &str) -> Option<String> {
    if let Some(rest) = v.strip_prefix("0.0.0-") {
        if crate::hash::is_hash(rest) {
            return Some(rest.to_string());
        }
    }
    if crate::semver::Semver::parse(v).is_some() || crate::hash::is_hash(v) {
        return Some(v.to_string());
    }
    // semver.coerce: the first X[.Y[.Z]] in the string
    let start = v.find(|c: char| c.is_ascii_digit())?;
    let nums: Vec<&str> = v[start..]
        .split(|c: char| !c.is_ascii_digit() && c != '.')
        .next()?
        .split('.')
        .filter(|s| !s.is_empty())
        .take(3)
        .collect();
    let get = |i: usize| nums.get(i).copied().unwrap_or("0");
    Some(format!("{}.{}.{}", get(0), get(1), get(2)))
}

/// `@scope/name` → `@types/scope__name`, `name` → `@types/name`.
fn types_package(name: &str) -> String {
    match name.strip_prefix('@').and_then(|n| n.split_once('/')) {
        Some((scope, pkg)) => format!("@types/{scope}__{pkg}"),
        None => format!("@types/{name}"),
    }
}

fn normalize(p: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

/// `to` as a path relative to `from` (both workspace-relative dirs), e.g. `a/b` → `node_modules/x`: `../../node_modules/x`.
fn relative_to(from: &str, to: &str) -> String {
    let f: Vec<&str> = from.split('/').filter(|s| !s.is_empty() && *s != ".").collect();
    let t: Vec<&str> = to.split('/').filter(|s| !s.is_empty() && *s != ".").collect();
    let common = f.iter().zip(&t).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<&str> = vec![".."; f.len() - common];
    parts.extend(&t[common..]);
    parts.join("/")
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_deep_import_node_resolves_is_allowed() {
        use serde_json::json;
        // no exports map: every file reachable
        assert!(exports_allow(&Value::Null, "ref-stability.tsx"));
        // a map exposing it: exactly, by a pattern, by a folder, or by its extensionless name
        assert!(exports_allow(&json!({ ".": "./index.ts", "./ref-stability.tsx": "./ref-stability.tsx" }), "ref-stability.tsx"));
        assert!(exports_allow(&json!({ ".": "./index.ts", "./*": "./src/*" }), "ref-stability.tsx"));
        assert!(exports_allow(&json!({ "./utils/": "./utils/" }), "utils/x.js"));
        assert!(exports_allow(&json!({ "./ref-stability": "./ref-stability.tsx" }), "ref-stability.tsx"));
        // a map that doesn't: Node refuses it (ERR_PACKAGE_PATH_NOT_EXPORTED)
        assert!(!exports_allow(&json!({ ".": "./index.ts" }), "ref-stability.tsx"));
        assert!(!exports_allow(&json!({ "import": "./index.mjs" }), "x.js"));
        assert!(!exports_allow(&json!("./index.js"), "x.js"));
    }

    #[test]
    fn npm_names() {
        assert!(npm_name_valid("lodash") && npm_name_valid("@scope/pkg") && npm_name_valid("JSONStream"));
        assert!(!npm_name_valid("$app") && !npm_name_valid("@/components") && !npm_name_valid("_private") && !npm_name_valid("@scope"));
    }

    #[test]
    fn relative_to_component_dir() {
        assert_eq!(super::relative_to("review/ui/x", "node_modules/@a/b"), "../../../node_modules/@a/b");
        assert_eq!(super::relative_to("review/ui/x", "review/ui/x/node_modules/@a/b"), "node_modules/@a/b");
        assert_eq!(super::relative_to("review/ui/x", "review/hooks/y"), "../../hooks/y");
    }

    use super::*;

    #[test]
    fn extglob_conversion() {
        assert_eq!(expand_extglob("**/*.composition?(s).*"), vec!["**/*.composition.*", "**/*.compositions.*"]);
        let g = dev_globset(&["**/*.spec.+(js|ts)".into(), "**/*.composition?(s).*".into()]);
        let preview = dev_globs_groups(&[vec!["**/*.preview.*".into(), "!**/*.preview.runtime.*".into()], vec!["**/*.docs.*".into()]]);
        assert!(preview.is_match("x.preview.tsx"));
        assert!(!preview.is_match("compositions.preview.runtime.ts"));
        assert!(preview.is_match("x.docs.mdx"));
        assert!(g.is_match("a/b.spec.ts"));
        assert!(g.is_match("b.compositions.tsx"));
        assert!(g.is_match("b.composition.tsx"));
        assert!(!g.is_match("b.tsx"));
    }

    #[test]
    fn variants() {
        let id = ComponentId::new("acme.ui", "ui/button");
        assert!(variant_specificity("*", &id, "comps/ui/button").is_some());
        assert!(variant_specificity("{comps/**}", &id, "comps/ui/button").is_none());
        assert!(variant_specificity("comps/ui", &id, "comps/ui/button").is_some());
        assert!(variant_specificity("comps, !comps/ui", &id, "comps/ui/button").is_none());
        // `{}` is matched against the name, like legacy's minimatch
        let plain = ComponentId::new("teambit.bit", "get-bit-version");
        assert!(variant_specificity("{*/**}", &plain, "components/bit/get-bit-version").is_none());
        assert!(variant_specificity("{*/**}", &id, "comps/ui/button").is_some());
        assert!(variant_specificity("{ui/*}", &id, "x").is_some());
        assert!(variant_specificity("{ui/*}", &ComponentId::new("s", "ui/a/b"), "x").is_none());
        assert!(variant_specificity("{ui/**}", &ComponentId::new("s", "ui/a/b"), "x").is_some());
        assert!(variant_specificity("{ui/**}", &ComponentId::new("s", "ui"), "x").is_none());
        assert!(variant_specificity("{*}", &id, "x").is_none());
        // a directory pattern isn't a name
        assert!(variant_specificity("ui/button", &id, "comps/ui/button").is_none());
        // more specific wins: an exact level beats a wildcard, a deeper dir beats a shallower one
        assert!(variant_specificity("{ui/button}", &id, "x") > variant_specificity("{ui/*}", &id, "x"));
        assert!(variant_specificity("comps/ui", &id, "comps/ui/button") > variant_specificity("comps", &id, "comps/ui/button"));
    }
}

#[cfg(test)]
mod env_self_peer_tests {
    use super::*;

    /// An env's own peers leave whatever field detection put them in and follow the detected packages, in env.jsonc
    /// order - legacy's packageDependencies `{ ...detected, ...selfPolicy }` - wherever their policy entries are.
    #[test]
    fn env_own_peers_follow_detected_packages_in_env_jsonc_order() {
        let mut c = Comparable::default();
        for p in ["lodash-es", "@testing-library/react", "@vitejs/plugin-react"] {
            c.packages.insert(p.into(), "1.0.0".into());
        }
        c.dev_packages.insert("@testing-library/jest-dom".into(), "6.0.0".into());
        let own: Vec<PolicyEntry> = [("react", "19.0.0"), ("vite", "^5.3.5"), ("@testing-library/jest-dom", "^6.4.0"), ("@testing-library/react", "^16.0.0")]
            .iter()
            .map(|(n, v)| PolicyEntry::new(n, v, "runtime", true, "env-own"))
            .collect();
        let mut touched: Touched = vec![("@vitejs/plugin-react".into(), "auto".into(), None, None)];
        apply_env_self_peers(&own, &mut c, &mut touched);
        assert!(c.dev_packages.is_empty());
        assert_eq!(c.packages["@testing-library/react"], "^16.0.0");
        let order: Vec<&str> = touched.iter().map(|t| t.0.as_str()).collect();
        assert_eq!(order, ["@vitejs/plugin-react", "react", "vite", "@testing-library/jest-dom", "@testing-library/react"]);
        assert!(touched[1..].iter().all(|t| t.1 == "env-own"));
    }
}

#[cfg(test)]
mod merge_conflict_tests {
    #[test]
    fn unresolved_entry_is_an_error() {
        let d = std::env::temp_dir().join(format!("mc-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let div = "-".repeat(80);
        std::fs::write(d.join("merge-conflict"), format!("# Resolve\n{div}\n[*] remote-scope/comp1\n{div}\n{{\n  \"teambit.component/deprecation\": {{\n<<<<<<< a (remote-scope/dev)\n    \"deprecate\": true\n=======\n    \"deprecate\": false\n>>>>>>> b (main)\n  }}\n}}\n")).unwrap();
        let m = super::load_merge_configs(&d);
        let _ = std::fs::remove_dir_all(&d);
        assert_eq!(m.len(), 1, "{m:?}");
        let (id, v) = m.iter().next().unwrap();
        assert_eq!(id.scope, "remote-scope");
        assert!(v.as_ref().is_err_and(|e| e.contains("unresolved configuration conflicts")), "{v:?}");
    }
}
