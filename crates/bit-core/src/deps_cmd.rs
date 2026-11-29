//! `bitx deps set | remove | unset | reset | eject | set-peer | unset-peer | usage` (legacy
//! scopes/dependencies/dependencies): components' dependency policy, kept in their .bitmap config
//! (`teambit.dependencies/dependency-resolver`) until the next snap or tag records it.

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Map, Value};

use crate::fs_version::{WorkspaceContext, DEP_RESOLVER_ASPECT};
use crate::models::{ext_id, ComponentId, ModelComponent};
use crate::repo::Repository;
use crate::workspace::files::WorkspaceIgnore;
use crate::workspace::{BitMapEntry, Workspace};

#[derive(Clone, Copy, PartialEq)]
pub enum Lifecycle {
    Runtime,
    Dev,
    Peer,
}

impl Lifecycle {
    fn field(self) -> &'static str {
        match self {
            Lifecycle::Runtime => "dependencies",
            Lifecycle::Dev => "devDependencies",
            Lifecycle::Peer => "peerDependencies",
        }
    }
    fn recorded(self) -> &'static str {
        match self {
            Lifecycle::Runtime => "runtime",
            Lifecycle::Dev => "dev",
            Lifecycle::Peer => "peer",
        }
    }
}

/// Everything a dependency command needs about a workspace component.
struct Comp {
    id: ComponentId,
    /// the aspect's merged config now (variants, model, .bitmap), without `__specific`
    merged: Value,
    /// the component's own config: .bitmap, else the model's component-specific one
    specific: Value,
    /// the dependency-resolver's serialized dependencies
    deps: Vec<Value>,
    missing: std::collections::BTreeSet<String>,
}

fn load(ws: &Workspace, pattern: &str) -> Result<(crate::workspace::BitMap, Vec<Comp>)> {
    let bitmap = ws.bitmap()?;
    let ids = crate::deprecation::matching(ws, &bitmap.entries, pattern)?;
    let repo = Repository::open(&ws.scope_path).ok();
    let ctx = WorkspaceContext::new(&ws.root, &bitmap.entries, ws.config()?.as_ref());
    let ignore = WorkspaceIgnore::new(&ws.root, false)?;
    let root_dirs: Vec<String> = bitmap.entries.iter().map(|e| e.root_dir().to_string()).collect();
    let mut out = Vec::new();
    let single = ids.len() == 1;
    for id in ids {
        let entry = bitmap.entries.iter().find(|e| e.id() == id).expect("matched");
        // files gone (deleted by hand, or removed with --track): nothing to read its dependencies from
        if !ws.root.join(entry.root_dir()).is_dir() {
            if single {
                bail!("{id}: its directory {} is missing (bitx checkout head {id} restores it, bitx remove {id} untracks it)", entry.root_dir());
            }
            eprintln!(" skipped {id}: its directory {} is missing", entry.root_dir());
            continue;
        }
        let model = repo.as_ref().and_then(|r| ModelComponent::load(r, &id).ok().flatten());
        let b = crate::show::build_from_workspace(&ctx, &ignore, &root_dirs, entry, repo.as_ref(), model.as_ref())?;
        let dr = |v: &Value| v["extensions"].as_array().and_then(|a| a.iter().find(|e| ext_id(e).as_deref() == Some(DEP_RESOLVER_ASPECT)).cloned()).unwrap_or(Value::Null);
        let built = dr(&b.value);
        let mut merged = built["config"].clone();
        strip_specific(&mut merged);
        let specific = match &entry.value["config"][DEP_RESOLVER_ASPECT] {
            v if v.is_object() => v.clone(),
            _ => {
                let stored = b.stored.as_ref().map(|s| dr(&s.value)).unwrap_or(Value::Null);
                if stored["config"]["__specific"] == true {
                    let mut c = stored["config"].clone();
                    strip_specific(&mut c);
                    c
                } else {
                    json!({})
                }
            }
        };
        out.push(Comp { id, merged: obj(merged), specific: obj(specific), deps: built["data"]["dependencies"].as_array().cloned().unwrap_or_default(), missing: b.missing_packages });
    }
    Ok((bitmap, out))
}

fn obj(v: Value) -> Value {
    if v.is_object() { v } else { json!({}) }
}

fn strip_specific(v: &mut Value) {
    if let Some(o) = v.as_object_mut() {
        o.remove("__specific");
    }
}

/// The component's dependency-resolver config: into its component.json when it has one (legacy
/// addSpecificComponentConfig), else its .bitmap entry.
fn write_config(ws: &Workspace, bitmap: &mut crate::workspace::BitMap, id: &ComponentId, cfg: Value) -> Result<()> {
    if let Some(e) = bitmap.entries.iter_mut().find(|e| e.id() == *id) {
        if crate::component_json::exists(&ws.root, e) {
            crate::component_json::set_component_config(&ws.root, e, DEP_RESOLVER_ASPECT, cfg, false)?;
        } else {
            set_entry_config(e, cfg);
        }
    }
    Ok(())
}

fn set_entry_config(e: &mut BitMapEntry, cfg: Value) {
    let Some(o) = e.value.as_object_mut() else { return };
    let config = o.entry("config").or_insert_with(|| json!({}));
    if let Some(c) = config.as_object_mut() {
        c.insert(DEP_RESOLVER_ASPECT.into(), cfg);
    }
}

/// lodash merge: objects deep, everything else replaced
fn merge(base: &mut Value, add: &Value) {
    match (base.as_object_mut(), add.as_object()) {
        (Some(b), Some(a)) => {
            for (k, v) in a {
                match b.get_mut(k) {
                    Some(existing) if existing.is_object() && v.is_object() => merge(existing, v),
                    _ => {
                        b.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        _ => *base = add.clone(),
    }
}

/// `name@version` (scoped names: the `@` after the first character); no version → None
pub fn split_pkg(pkg: &str) -> (String, Option<String>) {
    match pkg[1.min(pkg.len())..].find('@') {
        Some(i) => (pkg[..i + 1].to_string(), Some(pkg[i + 2..].to_string()).filter(|v| !v.is_empty())),
        None => (pkg.to_string(), None),
    }
}

pub struct SetReport {
    pub components: Vec<ComponentId>,
    pub packages: Vec<(String, String)>,
}

pub fn set(ws: &Workspace, pattern: &str, packages: &[String], lifecycle: Lifecycle, optional: bool) -> Result<SetReport> {
    let (mut bitmap, comps) = load(ws, pattern)?;
    // a package without a version gets the registry's latest (legacy resolveRemoteVersion), as is
    let regs = crate::install::registry::Registries::load(&ws.root, crate::remote::GlobalConfig::load().token());
    let dl = crate::install::registry::Downloader::new();
    let mut resolved = Vec::new();
    let mut policy = Map::new();
    for p in packages {
        let (name, version) = split_pkg(p);
        let version = match version {
            Some(v) => v,
            None => {
                let meta = dl.metadata(&regs, &name, false).map_err(|e| anyhow!("{name}: {e:#}"))?;
                meta["dist-tags"]["latest"].as_str().map(String::from).ok_or_else(|| anyhow!("unable to resolve a version for {name}"))?
            }
        };
        policy.insert(name.clone(), if optional { json!({ "optional": true, "version": version }) } else { json!(version) });
        resolved.push((name, version));
    }
    for c in &comps {
        // a component isn't its own dependency (legacy ignores its own package)
        let own = crate::deps::detect::component_package_name(&c.id);
        let mut mine = policy.clone();
        mine.shift_remove(&own);
        if mine.is_empty() {
            continue;
        }
        let add = json!({ "policy": { lifecycle.field(): Value::Object(mine) } });
        // merged with what the component has now (legacy shouldMergeWithPrevious), then the new entries
        let mut cfg = c.merged.clone();
        merge(&mut cfg, &add);
        write_config(ws, &mut bitmap, &c.id, cfg)?;
    }
    ws.write_bitmap(&bitmap)?;
    Ok(SetReport { components: comps.into_iter().map(|c| c.id).collect(), packages: resolved })
}

/// `bitx update`'s component policies (legacy addSpecificComponentConfig, merged with the previous config):
/// each component's own config with the entries (field, name, range) set - a `{ version }` entry keeps
/// its other keys.
pub fn set_specific_policy(ws: &Workspace, updates: &std::collections::BTreeMap<ComponentId, Vec<(&'static str, String, String)>>) -> Result<()> {
    let mut bitmap = ws.bitmap()?;
    for (id, entries) in updates {
        let (_, comps) = load(ws, &id.to_string())?;
        let Some(c) = comps.into_iter().find(|c| c.id == *id) else { continue };
        let mut cfg = c.specific;
        for (field, name, range) in entries {
            match &mut cfg["policy"][*field][name.as_str()] {
                Value::Object(o) => {
                    o.insert("version".into(), json!(range));
                }
                v => *v = json!(range),
            }
        }
        write_config(ws, &mut bitmap, id, cfg)?;
    }
    ws.write_bitmap(&bitmap)
}

/// (component, the dependencies removed as name@version)
pub type RemoveReport = Vec<(ComponentId, Vec<String>)>;

/// `remove`: the dependency goes - out of the component's own config if it was set there, else marked
/// "-" (removed even though the code imports it). `only_set` (unset): only what the config set.
pub fn remove(ws: &Workspace, pattern: &str, packages: &[String], lifecycle: Lifecycle, only_set: bool) -> Result<RemoveReport> {
    let (mut bitmap, comps) = load(ws, pattern)?;
    let field = lifecycle.field();
    let mut report = Vec::new();
    for c in comps {
        let mut cfg = c.specific.clone();
        let mut removed = Vec::new();
        for p in packages {
            let (name, version) = split_pkg(p);
            let dep = find_dep(&c.deps, &name, version.as_deref(), lifecycle);
            let Some(dep) = dep else {
                // a missing package can be removed from the policy so it's no longer an issue
                if c.missing.contains(&name) && !only_set {
                    cfg["policy"][field][&name] = "-".into();
                    removed.push(format!("{name}@{}", version.unwrap_or_else(|| "latest".into())));
                }
                continue;
            };
            let dep_name = dep["packageName"].as_str().or(dep["id"].as_str()).unwrap_or(&name).to_string();
            match cfg["policy"][field].get(&dep_name) {
                Some(Value::String(s)) if s == "-" => continue,
                Some(_) => {
                    cfg["policy"][field].as_object_mut().map(|o| o.remove(&dep_name));
                }
                None if only_set => continue,
                None => cfg["policy"][field][&dep_name] = "-".into(),
            }
            removed.push(format!("{dep_name}@{}", dep["version"].as_str().unwrap_or_default()));
        }
        if !removed.is_empty() {
            write_config(ws, &mut bitmap, &c.id, cfg)?;
            report.push((c.id, removed));
        }
    }
    if !report.is_empty() {
        ws.write_bitmap(&bitmap)?;
    }
    Ok(report)
}

/// legacy's findByPkgNameOrCompId: by id, package name or `id@…`; several → the lifecycle's, else the
/// first; none → a component dependency by its name (without scope). Then the version, when given.
fn find_dep<'a>(deps: &'a [Value], name: &str, version: Option<&str>, lifecycle: Lifecycle) -> Option<&'a Value> {
    let found: Vec<&Value> = deps
        .iter()
        .filter(|d| {
            let id = d["id"].as_str().unwrap_or_default();
            id == name || d["packageName"].as_str() == Some(name) || id.starts_with(&format!("{name}@"))
        })
        .collect();
    let dep = match found.as_slice() {
        [one] => Some(*one),
        [] => {
            let by_name: Vec<&Value> = deps.iter().filter(|d| d["__type"] == "component" && d["componentId"]["name"].as_str() == Some(name)).collect();
            if by_name.len() == 1 { Some(by_name[0]) } else { None }
        }
        many => many.iter().find(|d| d["lifecycle"].as_str() == Some(lifecycle.recorded())).copied().or(Some(many[0])),
    }?;
    match version {
        // snaps are recorded as the hash, without 0.0.0-
        Some(v) => {
            let have = dep["version"].as_str().unwrap_or_default();
            (have == v || v.strip_prefix("0.0.0-") == Some(have)).then_some(dep)
        }
        None => Some(dep),
    }
}

/// `reset`: the component's own dependency policy cleared.
pub fn reset(ws: &Workspace, pattern: &str) -> Result<Vec<ComponentId>> {
    let mut bitmap = ws.bitmap()?;
    let ids = crate::deprecation::matching(ws, &bitmap.entries, pattern)?;
    for id in &ids {
        write_config(ws, &mut bitmap, id, json!({ "policy": {} }))?;
    }
    ws.write_bitmap(&bitmap)?;
    Ok(ids)
}

/// `eject`: the policy set elsewhere (variants, an earlier version) written into .bitmap.
pub fn eject(ws: &Workspace, pattern: &str) -> Result<Vec<ComponentId>> {
    let (mut bitmap, comps) = load(ws, pattern)?;
    for c in &comps {
        write_config(ws, &mut bitmap, &c.id, c.merged.clone())?;
    }
    ws.write_bitmap(&bitmap)?;
    Ok(comps.into_iter().map(|c| c.id).collect())
}

/// `set-peer`: the component is always installed as a peer by its dependents (`range`: the default range).
pub fn set_peer(ws: &Workspace, id: &str, range: Option<&str>) -> Result<ComponentId> {
    let (mut bitmap, comps) = load(ws, id)?;
    let [c] = comps.as_slice() else { bail!("set-peer takes one component") };
    let mut cfg = c.merged.clone();
    let mut add = json!({ "peer": true });
    if let Some(r) = range {
        add["defaultPeerRange"] = r.into();
    }
    merge(&mut cfg, &add);
    write_config(ws, &mut bitmap, &c.id, cfg)?;
    ws.write_bitmap(&bitmap)?;
    Ok(c.id.clone())
}

pub fn unset_peer(ws: &Workspace, id: &str) -> Result<ComponentId> {
    let (mut bitmap, comps) = load(ws, id)?;
    let [c] = comps.as_slice() else { bail!("unset-peer takes one component") };
    let mut cfg = c.merged.clone();
    if let Some(o) = cfg.as_object_mut() {
        o.remove("peer");
        o.remove("defaultPeerRange");
    }
    write_config(ws, &mut bitmap, &c.id, cfg)?;
    ws.write_bitmap(&bitmap)?;
    Ok(c.id.clone())
}

/// `usage`: the workspace components that depend on a package or component (by name or pattern), with
/// the version each uses.
pub fn usage(ws: &Workspace, dep: &str) -> Result<Vec<(ComponentId, String, String, String)>> {
    let status = crate::status::status(ws)?;
    let (name, _) = split_pkg(dep);
    let glob = globset::Glob::new(&name).ok().map(|g| g.compile_matcher());
    let mut out = Vec::new();
    for st in &status.components {
        for p in &st.issues.ordered.packages {
            if p.name == name || glob.as_ref().is_some_and(|g| g.is_match(&p.name)) {
                out.push((st.id.clone(), p.name.clone(), p.version.clone(), p.lifecycle.to_string()));
            }
        }
        for c in &st.issues.ordered.components {
            let cid = c.id.to_string();
            if c.package_name == name || cid == name || glob.as_ref().is_some_and(|g| g.is_match(&c.package_name) || g.is_match(&cid)) {
                out.push((st.id.clone(), c.package_name.clone(), c.version.clone(), if c.dev { "dev".into() } else { "runtime".into() }));
            }
        }
    }
    out.sort_by(|a, b| (a.1.clone(), a.0.to_string()).cmp(&(b.1.clone(), b.0.to_string())));
    Ok(out)
}

pub struct BlameRow {
    pub snap: String,
    pub tag: Option<String>,
    pub author: String,
    pub date_ms: Option<u128>,
    pub message: String,
    /// the dependency's version from this snap on
    pub version: String,
}

/// `bitx deps blame <component> <dependency>` (legacy DependenciesMain.blame): the snaps/tags where the dependency's
/// version changed, oldest first. The dependency is a package name, or a component's id or package name.
pub fn blame(ws: &Workspace, pattern: &str, dep: &str) -> Result<Vec<BlameRow>> {
    let repo = crate::repo::Repository::open(&ws.scope_path)?;
    let bitmap = ws.bitmap()?;
    let entry = crate::show::find_entry(ws, &bitmap.entries, pattern).ok_or_else(|| anyhow::anyhow!("no workspace component matches \"{pattern}\""))?;
    let id = entry.id();
    let model = crate::models::ModelComponent::load(&repo, &id)?.ok_or_else(|| anyhow::anyhow!("{id} has no snaps yet"))?;
    let lane_head = bitmap
        .lane_id()
        .and_then(|l| crate::heads::LaneId::parse(&l))
        .and_then(|l| crate::heads::Lane::load(&repo, &l).ok().flatten())
        .and_then(|l| l.head_of(&id).cloned());
    let Some(head) = lane_head.or_else(|| model.head()) else { return Ok(vec![]) };
    // every version reachable from the head, oldest first
    let mut versions = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut frontier = vec![head];
    while let Some(h) = frontier.pop() {
        if !seen.insert(h.clone()) {
            continue;
        }
        let Some(v) = crate::models::Version::load(&repo, &h)? else { continue };
        frontier.extend(v.parents());
        versions.push(v);
    }
    versions.sort_by_key(|v| v.date_ms().unwrap_or(0));
    let find = |v: &crate::models::Version| -> Option<String> {
        let dr = v.value["extensions"].as_array()?.iter().find(|e| crate::models::ext_id(e).as_deref() == Some("teambit.dependencies/dependency-resolver"))?;
        dr["data"]["dependencies"].as_array()?.iter().find_map(|d| {
            let raw = d["id"].as_str().unwrap_or_default();
            let bare = if d["__type"] == "component" { raw.split('@').next().unwrap_or(raw) } else { raw };
            (bare == dep || raw == dep || d["packageName"].as_str() == Some(dep)).then(|| d["version"].as_str().unwrap_or_default().to_string())
        })
    };
    let mut out = Vec::new();
    let mut last = String::new();
    for v in &versions {
        let found = find(v);
        if found.as_deref() == Some(last.as_str()) {
            continue;
        }
        // legacy records a version change, and not a removal (its "<REMOVED>" row is unreachable)
        let Some(version) = found else { continue };
        last = version.clone();
        out.push(BlameRow {
            snap: v.hash.clone(),
            tag: model.tag_of(&v.hash),
            author: if v.author().is_empty() { "<N/A>".into() } else { v.value["log"]["username"].as_str().unwrap_or("<N/A>").to_string() },
            date_ms: v.date_ms().map(|d| d as u128),
            message: v.message().to_string(),
            version,
        });
    }
    Ok(out)
}

/// `bitx deps write [--target package.json]` (legacy writeDependencies): every workspace component's direct
/// package dependencies, deduped (legacy getAllDedupedDirectDependencies), written into workspace.jsonc's policy
/// (runtime, existing entries updated) or the root package.json's `dependencies`. Returns (name, range) written.
pub fn write_deps(ws: &Workspace, to_package_json: bool) -> Result<Vec<(String, String)>> {
    let deps = deduped_direct_dependencies(ws)?;
    if to_package_json {
        write_deps_to_package_json(ws, &deps)?;
    } else {
        let path = ws.root.join(crate::workspace::WORKSPACE_JSONC);
        let mut src = std::fs::read_to_string(&path)?;
        for (name, range) in &deps {
            src = crate::workspace::jsonc::set_value(&src, &[DEP_RESOLVER_ASPECT, "policy", "dependencies", name], &Value::String(range.clone()))?;
        }
        std::fs::write(&path, src)?;
    }
    Ok(deps)
}

/// The root package.json's `dependencies` with these set (legacy writeDependenciesToPackageJson).
pub fn write_deps_to_package_json(ws: &Workspace, deps: &[(String, String)]) -> Result<()> {
    let path = ws.root.join("package.json");
    let mut pj: Value = match std::fs::read(&path) {
        Ok(b) => serde_json::from_slice(&b)?,
        Err(_) => json!({}),
    };
    let obj = pj.as_object_mut().ok_or_else(|| anyhow!("{} isn't a JSON object", path.display()))?;
    let field = obj.entry("dependencies").or_insert_with(|| json!({}));
    if let Some(d) = field.as_object_mut() {
        for (name, range) in deps {
            d.insert(name.clone(), range.clone().into());
        }
    }
    std::fs::write(&path, format!("{}\n", serde_json::to_string_pretty(&pj)?))?;
    Ok(())
}

/// legacy getAllDedupedDirectDependencies: the packages of the root policy, the variants' policies and the
/// components' (their own policy and what they depend on - not the workspace's own components, not what the root
/// policy sets); per package, the root policy's range wins, else the naively highest one.
pub fn deduped_direct_dependencies(ws: &Workspace) -> Result<Vec<(String, String)>> {
    let cfg = ws.config()?.unwrap_or(Value::Null);
    let dr = &cfg[DEP_RESOLVER_ASPECT];
    let range_of = |v: &Value| v.as_str().map(String::from).or_else(|| v["version"].as_str().map(String::from)).filter(|r| r != "-");
    // (name, range, from the root policy)
    let mut all: Vec<(String, String, bool)> = Vec::new();
    for field in ["dependencies", "peerDependencies"] {
        for (name, v) in dr["policy"][field].as_object().into_iter().flatten() {
            if let Some(r) = range_of(v) {
                all.push((name.clone(), r, true));
            }
        }
    }
    let root_names: std::collections::HashSet<String> = all.iter().map(|(n, _, _)| n.clone()).collect();
    for (_, v) in cfg["teambit.workspace/variants"].as_object().into_iter().flatten() {
        for field in ["dependencies", "devDependencies", "peerDependencies"] {
            for (name, r) in v[DEP_RESOLVER_ASPECT]["policy"][field].as_object().into_iter().flatten() {
                if let Some(r) = range_of(r) {
                    all.push((name.clone(), r, false));
                }
            }
        }
    }
    let report = crate::status::status(ws)?;
    let local: std::collections::HashSet<String> = report.components.iter().map(|c| crate::deps::detect::component_package_name(&c.id)).collect();
    for st in &report.components {
        for p in st.issues.ordered.policy.iter().filter(|p| p.source == "config" && p.force && p.version != "-" && p.version != "+") {
            all.push((p.name.clone(), p.version.clone(), false));
        }
        // (legacy: not peers, only valid ranges)
        for p in st.issues.ordered.packages.iter().filter(|p| p.lifecycle != "peer" && crate::install::range::Range::parse(&p.version).is_some()) {
            if !root_names.contains(&p.name) && !local.contains(&p.name) {
                all.push((p.name.clone(), p.version.clone(), false));
            }
        }
    }
    let naive = |r: &str| crate::semver::Semver::parse(r.trim_start_matches(['^', '~', '=', 'v']));
    let mut merged: Vec<(String, String, bool)> = Vec::new();
    for dep in all {
        match merged.iter_mut().find(|m| m.0 == dep.0) {
            None => merged.push(dep),
            Some(existing) if existing.1 != dep.1 => {
                let greater = matches!((naive(&dep.1), naive(&existing.1)), (Some(a), Some(b)) if a > b);
                let overwrite = if existing.2 { dep.2 && greater } else { dep.2 || greater };
                if overwrite {
                    *existing = dep;
                }
            }
            Some(_) => {}
        }
    }
    Ok(merged.into_iter().map(|(n, r, _)| (n, r)).collect())
}

/// `bitx uninstall <packages>` (legacy removeFromRootPolicy): the packages leave workspace.jsonc's policy (runtime and
/// peer); returns the ones that were there. The install that follows removes them from node_modules.
pub fn remove_from_root_policy(ws: &Workspace, packages: &[String]) -> Result<Vec<String>> {
    let path = ws.root.join(crate::workspace::WORKSPACE_JSONC);
    let mut src = std::fs::read_to_string(&path)?;
    let mut removed = Vec::new();
    for pkg in packages {
        // `name@range` names the package too
        let name = match pkg.strip_prefix('@') {
            Some(rest) => format!("@{}", rest.split('@').next().unwrap_or(rest)),
            None => pkg.split('@').next().unwrap_or(pkg).to_string(),
        };
        let mut any = false;
        for field in ["dependencies", "peerDependencies"] {
            let (out, changed) = crate::workspace::jsonc::remove_key(&src, &[DEP_RESOLVER_ASPECT, "policy", field, &name])?;
            src = out;
            any |= changed;
        }
        if any {
            removed.push(name);
        }
    }
    std::fs::write(&path, src)?;
    Ok(removed)
}

/// `bitx install --allow-scripts=a,b --disallow-scripts=c` (legacy updateAllowedScripts): the packages go into
/// workspace.jsonc's `allowScripts`, merged over what's there. Returns how many entries were written.
pub fn set_allow_scripts(ws: &Workspace, allow: &[String], disallow: &[String]) -> Result<usize> {
    let path = ws.root.join(crate::workspace::WORKSPACE_JSONC);
    let mut src = std::fs::read_to_string(&path)?;
    let mut n = 0;
    for (names, value) in [(allow, true), (disallow, false)] {
        for name in names.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
            src = crate::workspace::jsonc::set_value(&src, &[DEP_RESOLVER_ASPECT, "allowScripts", name], &Value::Bool(value))?;
            n += 1;
        }
    }
    crate::workspace::jsonc::parse(&src)?;
    std::fs::write(&path, src)?;
    Ok(n)
}

/// `bitx deps fix` (manifest mode): each matching component's package.json brought to what its imports and its env say
/// (see `workspace::manifest_deps::fix`) - what's missing added, a dependency in the wrong field moved (React the env's
/// peer, a test-only import a dev dependency), versions set to the env's / workspace's, what nothing imports removed.
/// An entry whose range already allows the computed version keeps its own spelling (`^2.1.1` isn't rewritten to
/// `2.1.1`); workspace packages, `@types/*` and the `bit` field's entries are never removed. `dry_run`: nothing
/// written. The changes, per component root dir.
/// One component's `bitx deps fix`
pub struct FixReport {
    /// its root dir
    pub dir: String,
    pub changes: Vec<crate::workspace::manifest_deps::Change>,
    /// runtime dependencies nothing imports, kept (no --prune)
    pub unused: Vec<String>,
    /// regular dependencies its env expects as peers, kept
    pub peer_expected: Vec<String>,
    /// its env, when that isn't installed: skipped (its peers and dev-file patterns aren't known)
    pub env_missing: Option<String>,
}

pub fn fix(ws: &Workspace, pattern: Option<&str>, dry_run: bool, prune: bool) -> Result<Vec<FixReport>> {
    use crate::workspace::manifest_deps as md;
    if !ws.is_manifest_mode() {
        bail!("`bitx deps fix` is for manifest mode: a .bitmap workspace's dependencies are computed from its imports and envs, never written into package.json files");
    }
    let bitmap = ws.bitmap()?;
    let only: Option<Vec<ComponentId>> = match pattern {
        Some(p) => Some(crate::deprecation::matching_any(ws, &bitmap.entries, p)?),
        None => None,
    };
    let ws_packages: std::collections::HashSet<String> = bitmap.entries.iter().map(|e| crate::deps::detect::component_package_name(&e.id())).collect();
    let report = crate::status::status_derived_deps(ws)?;
    // `now` (what the package.json says) already fits `computed`: an exact computed version `now`'s range allows, or a
    // computed range (the env's) that allows the lowest version `now` asks for (`^16.3.3` within `^16.0.0`)
    let fits = |now: &str, computed: &str| {
        let range_allows = |range: &str, version: &str| crate::install::range::Range::parse(range).zip(crate::semver::Semver::parse(version)).is_some_and(|(r, v)| r.satisfies(&v));
        let lowest = now.trim_start_matches(['^', '~', '=', 'v', ' ']).trim_start_matches(">=").trim();
        range_allows(now, computed) || range_allows(now, computed.trim_start_matches('^')) || range_allows(computed, lowest)
    };
    // the breaking part of a range's lowest version: its major, or `0.minor` below 1 (`^0.32` → `^0.33` breaks)
    let breaking = |range: &str| {
        let v = range.trim_start_matches(['^', '~', '=', 'v', ' ']).trim_start_matches(">=").trim();
        let mut parts = v.split('.').map(|p| p.parse::<u64>().ok());
        match (parts.next().flatten(), parts.next().flatten()) {
            (Some(0), minor) => Some((0, minor)),
            (Some(major), _) => Some((major, None)),
            _ => None,
        }
    };
    // a component other components import, or nothing says is an app: a library (its peers are its consumers')
    let mut dependents: std::collections::HashMap<&ComponentId, usize> = std::collections::HashMap::new();
    for c in &report.components {
        for d in c.fs_component_deps.iter().filter(|d| **d != c.id) {
            *dependents.entry(d).or_default() += 1;
        }
    }
    let mut out = Vec::new();
    for st in &report.components {
        if only.as_ref().is_some_and(|o| !o.contains(&st.id)) {
            continue;
        }
        let Some(e) = bitmap.entries.iter().find(|e| e.id() == st.id) else { continue };
        if crate::install::env_unknown(ws, st, &|bare| bitmap.entries.iter().any(|e| e.id().to_string() == bare)) {
            let env = st.env_not_loaded.clone().or_else(|| st.issues.env.clone()).unwrap_or_default();
            out.push(FixReport { dir: e.root_dir().to_string(), changes: Vec::new(), unused: Vec::new(), peer_expected: Vec::new(), env_missing: Some(env) });
            continue;
        }
        let pj_path = ws.root.join(e.root_dir()).join("package.json");
        let Some(pj) = std::fs::read(&pj_path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { continue };
        let declared = |name: &str| md::FIELDS.iter().chain(["optionalDependencies"].iter()).find_map(|f| pj[*f][name].as_str().map(String::from));
        // an import with no version of its own (no env or workspace policy for it): the one the package.json has
        let mut wanted = md::wanted(&st.issues.ordered.packages, &st.issues.ordered.imported, &st.issues.ordered.imported_runtime, &|n| declared(n));
        let kind = crate::units::detect_kind(&ws.root.join(e.root_dir()), e.root_dir(), dependents.get(&st.id).copied().unwrap_or(0)).kind;
        // published: a library not marked private - where a dependency's field matters to whoever installs it (an
        // app's or a private package's dependencies and devDependencies all install the same: nothing moves there)
        let library = !matches!(kind, Some(crate::units::APP) | Some(crate::units::SERVICE)) && pj["private"].as_bool() != Some(true);
        // an entry staying in its field keeps its spelling when it already fits - and a peer its own range (the
        // library's promise to its consumers); one moving to another field takes the computed value (the env's peer
        // range, not the version it had as a regular dependency)
        let declared_in = |name: &str, field: &str| pj[field][name].as_str().map(String::from);
        for (field, name, version) in wanted.iter_mut() {
            if *field == "peerDependencies" && !library {
                *field = "dependencies";
            }
            if let Some(now) = declared_in(name, field) {
                // the user's own policy (workspace config, the `bit` field) is applied as it is; the env's or an
                // installed version only within the declared major - a fix never makes a breaking upgrade
                let own_policy = st.issues.ordered.packages.iter().any(|p| p.name == *name && p.source == "config");
                let crosses_major = breaking(&now).zip(breaking(version)).is_some_and(|(a, b)| a != b);
                // a spec that isn't a version range (`catalog:`, `workspace:*`, `npm:`, `file:`, a git url, a tag) is the
                // user's way of pointing at a version: kept
                let not_a_range = crate::install::range::Range::parse(&now).is_none();
                if now != *version && (not_a_range || *field == "peerDependencies" || fits(&now, version) || (crosses_major && !own_policy)) {
                    *version = now;
                }
            }
        }
        md::without_ancestor_provided(&mut wanted, &pj, &md::ancestor_package_jsons(&ws.root, &ws.root.join(e.root_dir())));
        let bit_field = |name: &str| md::FIELDS.iter().any(|f| pj["bit"][*f].get(name).is_some());
        let keep = |name: &str| ws_packages.contains(name) || name.starts_with("@types/") || bit_field(name);
        let f = md::fix(&pj, &wanted, &keep, prune, library);
        if f.changes.is_empty() && f.unused.is_empty() && f.peer_expected.is_empty() {
            continue;
        }
        if !dry_run && !f.changes.is_empty() {
            std::fs::write(&pj_path, format!("{}\n", crate::json::stringify_indent(&f.package_json, 2)?))?;
        }
        out.push(FixReport { dir: e.root_dir().to_string(), changes: f.changes, unused: f.unused, peer_expected: f.peer_expected, env_missing: None });
    }
    Ok(out)
}
