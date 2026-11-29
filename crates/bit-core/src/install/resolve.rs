//! Resolution: `name@range` → versions, with their dependencies, from the registry's metadata. Versions
//! already in the workspace (the components' stored graphs, or picked earlier in this run) are reused
//! whenever they satisfy a range, so the workspace converges on one version per package where it can.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Mutex;

use anyhow::{anyhow, bail, Result};
use rayon::prelude::*;
use serde_json::Value;

use super::overrides::{self, Override, Target};
use super::range::Range;
use super::registry::{Downloader, Registries};
use crate::semver::Semver;

#[derive(Debug, Clone)]
pub struct ResolvedPkg {
    pub id: String,
    pub name: String,
    pub version: String,
    pub integrity: String,
    /// dependency node ids (dependencies, optional and peer dependencies)
    pub deps: Vec<String>,
    /// dependencies installed under another name (`"string-width-cjs": "npm:string-width@^4"`): node id → name
    pub aliases: BTreeMap<String, String>,
    pub has_bin: bool,
    /// the registry entry (for os/cpu/libc)
    pub meta: Value,
}

/// Don't pick npm versions younger than `minutes` (hijacked releases are usually pulled within hours).
/// Bit components and the workspace's own scope are exempt, and so are exact versions someone pinned.
#[derive(Debug, Clone, Default)]
pub struct AgePolicy {
    pub minutes: u64,
    /// `@scope/` prefixes never delayed (the workspace's own)
    pub exempt_scopes: Vec<String>,
    /// `minimumReleaseAgeExclude`: names or `@scope/*` patterns
    pub exclude: Vec<String>,
}

impl AgePolicy {
    pub fn applies(&self, name: &str, regs: &Registries) -> bool {
        if self.minutes == 0 || regs.registry_for(name) != super::registry::npm_registry() {
            return false;
        }
        if self.exempt_scopes.iter().any(|s| name.starts_with(s.as_str())) {
            return false;
        }
        !self.exclude.iter().any(|p| match p.strip_suffix("/*") {
            Some(scope) => name.starts_with(&format!("{scope}/")),
            None => p == name,
        })
    }
}

#[derive(Debug, Default)]
pub struct Resolution {
    /// packages new to the workspace, by node id (`name@version`)
    pub packages: BTreeMap<String, ResolvedPkg>,
    /// what each wanted `(name, range)` resolved to
    pub picked: Vec<(String, String, String)>,
    /// specs this resolver doesn't handle yet (git, file:, …)
    pub skipped: Vec<String>,
    /// (package, the version npm would pick, the older one picked instead) under the release-age policy
    pub held_back: Vec<(String, String, String)>,
    /// packages the registry couldn't answer for (not published, an invalid name): reported, the rest installed
    pub failed: Vec<String>,
    /// packages whose registry didn't answer at all (unreachable - offline -, timed out, a server error): the install
    /// stops before node_modules, as for a download that fails - a layout without them drops what was installed
    pub unreachable: Vec<String>,
    /// packages resolved here with a dependency that didn't resolve (in `failed`): installed without it, never
    /// recorded in bit.lock as complete - the next install resolves them again instead of reusing an entry that
    /// lacks the dependency for good
    pub incomplete: BTreeSet<String>,
}

/// Resolve `wanted` (name, range; `latest` for an unversioned import). `existing`: name → (version, node
/// id) already in the workspace.
/// `prefer`: name → versions to keep when a range allows them (what an older lock had), before npm's choice.
/// `overrides` (the workspace's) rewrite every declared range they select, the roots' and every package's, before
/// it's resolved - as pnpm applies them to each manifest it reads.
#[allow(clippy::too_many_arguments)]
pub fn resolve(
    wanted: &[(String, String)],
    existing: &HashMap<String, Vec<(String, String)>>,
    prefer: &HashMap<String, Vec<String>>,
    regs: &Registries,
    dl: &Downloader,
    age: &AgePolicy,
    overrides: &[Override],
    roots: &HashMap<String, Vec<(String, String)>>,
) -> Result<Resolution> {
    let cutoff = (age.minutes > 0).then(|| crate::lane::now_ms().parse::<i64>().unwrap_or(0) / 1000 - age.minutes as i64 * 60);
    // the release-age cutoff a range resolves with (an exact version is taken at any age). Metadata trimmed to the
    // versions earlier ranges allowed is fetched whole when none of its versions old enough fits: a trimmed list
    // whose only fit was too new (stringify-entities: ^3 kept the 3.x versions and `latest`, 4.0.5 published that
    // day) made ^4.0.0 fail instead of taking 4.0.4
    let cutoff_for = |name: &str, range: &str| cutoff.filter(|_| age.applies(name, regs) && Semver::parse(range).is_none());
    // trimmed metadata (see `keep_versions`) none of whose versions old enough fits `range`: fetched again, whole
    let trimmed_miss = |partial: &std::collections::HashSet<String>, m: &Value, name: &str, range: &str| partial.contains(name) && pick(m, range, cutoff_for(name, range)).is_none();
    let mut res = Resolution::default();
    let meta_cache: Mutex<HashMap<String, Value>> = Mutex::new(HashMap::new());
    // packages whose cached metadata holds only the versions the ranges asked so far allow (`keep_versions`): a
    // later range none of them satisfies fetches the package again, whole
    let mut partial: std::collections::HashSet<String> = std::collections::HashSet::new();
    // name → versions picked in this run (node ids are `name@version`)
    let mut chosen: HashMap<String, Vec<String>> = HashMap::new();
    // name → (version, node id) of what the roots (the direct dependencies) resolved to: a transitive range they
    // satisfy reuses them first, as pnpm prefers its direct dependencies' versions (preferredVersions) - an
    // `@types/react: *` deep in the graph gets the workspace's 18, not the newest 19 something else pulled in
    let mut direct: HashMap<String, Vec<(String, String)>> = HashMap::new();
    // (link name, the range resolved - an override's when one applies -, dependent, the range as declared)
    let mut queue: VecDeque<(String, String, Option<String>, String)> =
        wanted.iter().filter_map(|(n, r)| Some((n.clone(), overridden(overrides, None, n, r)?, None, r.clone()))).collect();
    let pool = rayon::ThreadPoolBuilder::new().num_threads(32).build()?;
    // child → the packages that depend on it (to find who provides a peer)
    let mut parents: HashMap<String, Vec<String>> = HashMap::new();
    // peers wait until dependencies are resolved, then come from the nearest ancestor that has them
    // (pnpm's rule): (package, peer name, range), in resolution order (parents first)
    let mut peer_requests: Vec<(String, String, String)> = Vec::new();

    loop {
    while !queue.is_empty() {
        // fetch this level's metadata in parallel
        let level: Vec<(String, String, Option<String>, String)> = queue.drain(..).collect();
        // (and the kept-versions-only packages a range of this level finds nothing in: fetched again, whole - in
        // parallel with the rest, not one at a time when the range comes up)
        let mut whole: std::collections::HashSet<String> = std::collections::HashSet::new();
        let need: Vec<String> = {
            let cache = meta_cache.lock().unwrap();
            let mut v: Vec<String> = Vec::new();
            for (n, r, _, _) in &level {
                let (name, range, _) = unalias(n, r);
                if !registry_spec(&range) || reuse(existing, &chosen, &name, &range).is_some() {
                    continue;
                }
                match cache.get(&name) {
                    None => v.push(name),
                    Some(m) if trimmed_miss(&partial, m, &name, &range) => {
                        whole.insert(name.clone());
                        v.push(name);
                    }
                    Some(_) => {}
                }
            }
            v.sort();
            v.dedup();
            v
        };
        // what each package is asked for in this level: its metadata keeps the versions those allow
        let mut asked: HashMap<String, Vec<String>> = HashMap::new();
        for (n, r, _, _) in &level {
            let (name, range, _) = unalias(n, r);
            asked.entry(name).or_default().push(range);
        }
        let fetched: Vec<(String, Result<Value>)> = pool.install(|| {
            need.par_iter()
                .map(|n| {
                    // the release-age policy needs publish times: full metadata for those packages
                    // (only what resolving and installing read: a package's whole metadata - every version's readme,
                    // description, maintainers - held for thousands of packages took a cold install to 9.6 GB)
                    let keep: &[String] = if whole.contains(n) { &[] } else { asked.get(n).map(Vec::as_slice).unwrap_or(&[]) };
                    let r = dl.metadata(regs, n, age.applies(n, regs)).map(prune_packument).map(|v| keep_versions(v, keep));
                    crate::progress::tick();
                    (n.clone(), r)
                })
                .collect()
        });
        {
            let mut cache = meta_cache.lock().unwrap();
            for (n, r) in fetched {
                match r {
                    Ok(v) => {
                        if v.get("_partial").is_some() {
                            partial.insert(n.clone());
                        } else {
                            partial.remove(&n);
                        }
                        cache.insert(n.clone(), v);
                    }
                    // (a registry's answer - not found, not allowed - is reported; no answer stops the install)
                    // (a rate limit still in force after the retries is no answer, not an answer)
                    Err(e) if format!("{e:#}").contains("HTTP 4") && !super::registry::transient(&format!("{e:#}")) => res.failed.push(format!("{n}: {e:#}")),
                    Err(e) => res.unreachable.push(format!("{n}: {e:#}")),
                }
            }
        }
        for (link_name, spec, parent, declared) in level {
            // an npm alias resolves its target; the dependent links it under the alias
            let (name, range, alias) = unalias(&link_name, &spec);
            let id = if !registry_spec(&range) {
                res.skipped.push(format!("{name}@{range}"));
                continue;
            // (the root the workspace keeps first - its node_modules' own version -, then what other roots resolved to)
            } else if let Some(id) = parent.as_ref().and_then(|_| prefer_direct(roots, &name, &range).or_else(|| prefer_direct(&direct, &name, &range))) {
                id
            } else if let Some(id) = reuse(existing, &chosen, &name, &range) {
                id
            } else {
                // (kept versions none of which fit this range: the package's metadata again, whole)
                let needs_whole = meta_cache.lock().unwrap().get(&name).is_some_and(|m| trimmed_miss(&partial, m, &name, &range));
                if needs_whole {
                    if let Ok(v) = dl.metadata(regs, &name, age.applies(&name, regs)).map(prune_packument) {
                        meta_cache.lock().unwrap().insert(name.clone(), v);
                        partial.remove(&name);
                    }
                }
                // no version of it satisfies the range on npm: the versions bit.cloud's registry has too (legacy installs
                // through bit.cloud's registry, which serves a package's versions npm lacks - one published to npm
                // before, its later versions only to bit.cloud), once per package
                let npm_lacks = meta_cache.lock().unwrap().get(&name).is_some_and(|m| pick(m, &range, None).is_none() && !m["_withBitVersions"].as_bool().unwrap_or(false));
                if npm_lacks && regs.registry_for(&name) == super::registry::npm_registry() {
                    let npm_meta = meta_cache.lock().unwrap().get(&name).cloned().unwrap_or(Value::Null);
                    let merged = dl.with_bit_versions(regs, &name, npm_meta);
                    meta_cache.lock().unwrap().insert(name.clone(), merged);
                }
                let cache = meta_cache.lock().unwrap();
                // (its lookup failed: reported in `failed`)
                let Some(meta) = cache.get(&name) else {
                    mark_incomplete(&mut res, parent.as_deref(), &link_name);
                    continue;
                };
                let fresh_cutoff = cutoff_for(&name, &range);
                // the exact version a repo's own lockfile resolved this very range to (`name@range` keys: yarn.lock's,
                // package-lock.json's), then the versions kept by name
                let preferred = prefer
                    .get(&format!("{name}@{range}"))
                    .and_then(|vs| vs.first().cloned())
                    .filter(|v| Range::parse(&range).zip(crate::semver::Semver::parse(v)).is_some_and(|(r, s)| r.satisfies(&s)))
                    .or_else(|| prefer.get(&name).and_then(|vs| Range::parse(&range)?.max_satisfying(vs.iter().map(String::as_str)).map(String::from)))
                    .filter(|v| !meta["versions"][v.as_str()].is_null());
                let version = match preferred.clone().or_else(|| pick(meta, &range, fresh_cutoff)) {
                    Some(v) => {
                        // held back by the release-age policy (a kept version isn't)
                        if preferred.is_none() {
                            if let Some(newest) = pick(meta, &range, None).filter(|n| *n != v) {
                                res.held_back.push((name.clone(), newest, v.clone()));
                            }
                        }
                        v
                    }
                    // reported, the rest installed (like a version the registry doesn't serve)
                    None => {
                        match pick(meta, &range, None) {
                            Some(newest) => res.failed.push(format!(
                                "{name}@{range}: only versions published in the last {} hours satisfy it (newest: {newest}). to accept it, pin it exactly ({name}@{newest}) or add {name} to minimumReleaseAgeExclude",
                                age.minutes / 60
                            )),
                            // a file remote's component: only its built versions are packages
                            None => match regs.scope_packages().not_built(&name, &range) {
                                Some(why) => res.failed.push(why),
                                None => res.failed.push(format!("{name}@{range}: no published version satisfies it")),
                            },
                        }
                        drop(cache);
                        mark_incomplete(&mut res, parent.as_deref(), &link_name);
                        continue;
                    }
                };
                let entry = meta["versions"][&version].clone();
                let id = format!("{name}@{version}");
                let integrity = integrity_of(&entry).ok_or_else(|| anyhow!("{id} has no dist integrity"))?;
                chosen.entry(name.clone()).or_default().push(version.clone());
                // its dependencies (regular, optional) now; its non-optional peers after
                let mut deps: Vec<(String, String)> = Vec::new();
                for key in ["dependencies", "optionalDependencies"] {
                    for (n, r) in entry[key].as_object().into_iter().flatten() {
                        deps.push((n.clone(), r.as_str().unwrap_or("*").to_string()));
                    }
                }
                deps.sort();
                deps.dedup_by(|a, b| a.0 == b.0);
                for (n, r) in &deps {
                    if let Some(effective) = overridden(overrides, Some((name.as_str(), version.as_str())), n, r) {
                        queue.push_back((n.clone(), effective, Some(id.clone()), r.clone()));
                    }
                }
                for (n, r) in entry["peerDependencies"].as_object().into_iter().flatten() {
                    if entry["peerDependenciesMeta"][n]["optional"].as_bool() != Some(true) && !deps.iter().any(|(d, _)| d == n) {
                        if let Some(effective) = overridden(overrides, Some((name.as_str(), version.as_str())), n, r.as_str().unwrap_or("*")) {
                            // (as pnpm reads a peer range: an invalid alternative - `<9 && ^8.0.0`, a dist-tag - is `*`)
                            let effective = if effective.trim().starts_with("npm:") { effective } else { super::range::peer_range(&effective) };
                            peer_requests.push((id.clone(), n.clone(), effective));
                        }
                    }
                }
                let has_bin = !entry["bin"].is_null() && entry["bin"] != Value::Object(Default::default());
                res.packages.insert(id.clone(), ResolvedPkg { id: id.clone(), name: name.clone(), version, integrity, deps: vec![], aliases: BTreeMap::new(), has_bin, meta: entry });
                id
            };
            match &parent {
                Some(p) => {
                    if let Some(pp) = res.packages.get_mut(p) {
                        if !pp.deps.contains(&id) {
                            pp.deps.push(id.clone());
                        }
                        if let Some(a) = &alias {
                            pp.aliases.insert(id.clone(), a.clone());
                        }
                    }
                    parents.entry(id).or_default().push(p.clone());
                }
                // a root links under the name it was asked for (an alias included), recorded by the range it declared
                None => {
                    let version = id.split('(').next().unwrap_or(&id).rsplit_once('@').map(|(_, v)| v.to_string()).unwrap_or_default();
                    direct.entry(name.clone()).or_default().push((version, id.clone()));
                    res.picked.push((link_name, declared, id))
                }
            }
        }
    }
    if peer_requests.is_empty() {
        break;
    }
    // peers, parents first: the nearest ancestor's version; else resolve it like a dependency
    for (pkg, name, range) in std::mem::take(&mut peer_requests) {
        match provided_by_ancestor(&res, &parents, &pkg, &name) {
            Some(id) => {
                if let Some(p) = res.packages.get_mut(&pkg) {
                    if !p.deps.contains(&id) {
                        p.deps.push(id);
                    }
                }
            }
            None => queue.push_back((name, range.clone(), Some(pkg), range)),
        }
    }
    if queue.is_empty() {
        break;
    }
    }
    Ok(res)
}

/// `parent` (a package this resolve recorded) is missing its dependency `dep`, which didn't resolve: incomplete,
/// unless `dep` is one of its optional dependencies (those may be missing).
fn mark_incomplete(res: &mut Resolution, parent: Option<&str>, dep: &str) {
    let Some(parent) = parent else { return };
    let optional = res.packages.get(parent).is_some_and(|p| !p.meta["optionalDependencies"][dep].is_null());
    if !optional {
        res.incomplete.insert(parent.to_string());
    }
}

/// The range `name: requested` resolves to under the overrides (None: an override removes the dependency). An npm alias
/// is left as declared.
fn overridden(overrides: &[Override], dependent: Option<(&str, &str)>, name: &str, requested: &str) -> Option<String> {
    if requested.trim().starts_with("npm:") {
        return Some(requested.to_string());
    }
    match overrides::find_for_range(overrides, dependent, name, requested).map(|o| &o.target) {
        Some(Target::Remove) => None,
        Some(Target::Spec(s)) => Some(s.clone()),
        None => Some(requested.to_string()),
    }
}

/// The version of `name` the nearest ancestor of `pkg` depends on (breadth-first up the parents).
fn provided_by_ancestor(res: &Resolution, parents: &HashMap<String, Vec<String>>, pkg: &str, name: &str) -> Option<String> {
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut frontier: VecDeque<&str> = parents.get(pkg).into_iter().flatten().map(String::as_str).collect();
    while let Some(a) = frontier.pop_front() {
        if !seen.insert(a) {
            continue;
        }
        if let Some(p) = res.packages.get(a) {
            if let Some(d) = p.deps.iter().find(|d| super::parse_node_id(d).is_some_and(|(n, _)| n == name)) {
                return Some(d.clone());
            }
        }
        frontier.extend(parents.get(a).into_iter().flatten().map(String::as_str));
    }
    None
}

/// An installed or already-picked version that satisfies the range.
/// The fields of a version's manifest the install reads (resolving, linking, platform and engine checks, install
/// scripts, bins, deprecations); the rest of a registry document is dropped as soon as it arrives
const VERSION_KEYS: &[&str] = &[
    "name", "version", "dependencies", "optionalDependencies", "peerDependencies", "peerDependenciesMeta", "bundleDependencies",
    "bundledDependencies", "bin", "directories", "dist", "os", "cpu", "libc", "engines", "scripts", "hasInstallScript", "deprecated",
    "gypfile", "_hasShrinkwrap", "license",
];

/// A registry document cut down to what the install reads: `name`, `dist-tags`, `time` (the release-age policy),
/// and each version's `VERSION_KEYS`
pub(crate) fn prune_packument(mut v: Value) -> Value {
    let Some(obj) = v.as_object_mut() else { return v };
    obj.retain(|k, _| matches!(k.as_str(), "name" | "dist-tags" | "versions" | "time" | "modified"));
    if let Some(versions) = obj.get_mut("versions").and_then(Value::as_object_mut) {
        for entry in versions.values_mut() {
            if let Some(e) = entry.as_object_mut() {
                e.retain(|k, _| VERSION_KEYS.contains(&k.as_str()));
                if let Some(scripts) = e.get_mut("scripts").and_then(Value::as_object_mut) {
                    // (only the lifecycle scripts an install runs)
                    scripts.retain(|k, _| matches!(k.as_str(), "preinstall" | "install" | "postinstall" | "prepare"));
                }
            }
        }
    }
    v
}

/// `doc` keeping only the versions some of `ranges` allow, and the dist-tags' (marked `_partial`): Bit's runtime
/// pins hundreds of packages with thousands of published versions each to one of them. Kept whole when a range
/// isn't one this reads (a tag it doesn't know, an odd spec), or nothing was asked.
fn keep_versions(mut doc: Value, ranges: &[String]) -> Value {
    if ranges.is_empty() {
        return doc;
    }
    let tags: Vec<String> = doc["dist-tags"].as_object().map(|t| t.values().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
    let mut parsed = Vec::new();
    for r in ranges {
        if doc["dist-tags"][r.as_str()].is_string() {
            continue;
        }
        match Range::parse(r) {
            Some(p) => parsed.push(p),
            None => return doc,
        }
    }
    let Some(versions) = doc["versions"].as_object_mut() else { return doc };
    let before = versions.len();
    versions.retain(|v, _| tags.iter().any(|t| t == v) || Semver::parse(v).is_some_and(|sv| parsed.iter().any(|p| p.satisfies(&sv))));
    if versions.len() < before {
        doc["_partial"] = Value::Bool(true);
    }
    doc
}

/// The version a direct dependency resolved to, for a transitive `range` it satisfies (the highest of them)
fn prefer_direct(direct: &HashMap<String, Vec<(String, String)>>, name: &str, range: &str) -> Option<String> {
    let list = direct.get(name)?;
    let r = Range::parse(range)?;
    let best = r.max_satisfying(list.iter().map(|(v, _)| v.as_str()))?;
    list.iter().find(|(v, _)| v == best).map(|(_, id)| id.clone())
}

fn reuse(existing: &HashMap<String, Vec<(String, String)>>, chosen: &HashMap<String, Vec<String>>, name: &str, range: &str) -> Option<String> {
    if range == "latest" {
        // an unversioned import: whatever the workspace already has
        if let Some(v) = chosen.get(name).and_then(|v| v.first()) {
            return Some(format!("{name}@{v}"));
        }
        return existing.get(name).and_then(|v| v.first()).map(|(_, id)| id.clone());
    }
    let r = Range::parse(range)?;
    if let Some(v) = chosen.get(name).and_then(|vs| r.max_satisfying(vs.iter().map(String::as_str))) {
        return Some(format!("{name}@{v}"));
    }
    let list = existing.get(name)?;
    let best = r.max_satisfying(list.iter().map(|(v, _)| v.as_str()))?;
    list.iter().find(|(v, _)| v == best).map(|(_, id)| id.clone())
}

/// Plain semver ranges and dist-tags (not git / file: / link: / workspace: / npm: aliases / URLs).
/// `npm:target@range` (an alias) → (target, range, Some(alias)); anything else as it is.
fn unalias(name: &str, spec: &str) -> (String, String, Option<String>) {
    let Some(rest) = spec.trim().strip_prefix("npm:") else { return (name.to_string(), spec.to_string(), None) };
    // the version separator is the last `@` past a scope's leading one
    let (target, range) = match rest.get(1..).and_then(|r| r.rfind('@')).map(|i| i + 1) {
        Some(i) => (&rest[..i], &rest[i + 1..]),
        None => (rest, "latest"),
    };
    (target.to_string(), if range.is_empty() { "latest".into() } else { range.to_string() }, Some(name.to_string()))
}

fn registry_spec(range: &str) -> bool {
    let r = range.trim();
    !(r.contains(':') || r.contains('/') || r.starts_with("git") || r.starts_with("http"))
}

/// The version `bitx install <name>` adds: npm's `latest`, unless the release-age policy holds it back
/// (then the newest version old enough).
pub fn latest_allowed(dl: &Downloader, regs: &Registries, name: &str, age: &AgePolicy) -> Result<String> {
    let applies = age.applies(name, regs);
    let meta = dl.metadata(regs, name, applies)?;
    let cutoff = (applies && age.minutes > 0).then(|| crate::lane::now_ms().parse::<i64>().unwrap_or(0) / 1000 - age.minutes as i64 * 60);
    // (a file remote's component without a built version: why it isn't installable)
    pick(&meta, "latest", cutoff).ok_or_else(|| match regs.scope_packages().not_built(name, "latest") {
        Some(why) => anyhow!("{why}"),
        None => anyhow!("{name}: no version on the registry{}", if cutoff.is_some() { " old enough for the release-age policy" } else { "" }),
    })
}

/// What `spec` (a range or a dist-tag) resolves to in `meta` (fetched full when `age.applies`), as install
/// picks it: the release-age policy holds back versions too new. None: nothing satisfies it.
pub fn pick_allowed(meta: &Value, name: &str, regs: &Registries, spec: &str, age: &AgePolicy) -> Option<String> {
    let cutoff = (age.applies(name, regs) && age.minutes > 0).then(|| crate::lane::now_ms().parse::<i64>().unwrap_or(0) / 1000 - age.minutes as i64 * 60);
    pick(meta, spec, cutoff)
}

/// npm's choice: the `latest` tag when it satisfies the range, else the highest satisfying version. With
/// `cutoff` (unix seconds), only versions published by then count (a dist-tag pointing at a newer one
/// falls back to the range's best older version).
fn pick(meta: &Value, range: &str, cutoff: Option<i64>) -> Option<String> {
    let versions = meta["versions"].as_object()?;
    let old_enough = |v: &str| match cutoff {
        None => true,
        // no publish time known: can't tell, allow
        Some(c) => meta["time"][v].as_str().and_then(parse_rfc3339).is_none_or(|t| t <= c),
    };
    if let Some(tagged) = meta["dist-tags"][range].as_str() {
        if old_enough(tagged) {
            return Some(tagged.to_string());
        }
    }
    let r = Range::parse(if meta["dist-tags"][range].is_string() { "*" } else { range })?;
    if let Some(latest) = meta["dist-tags"]["latest"].as_str() {
        if Semver::parse(latest).is_some_and(|v| r.satisfies(&v)) && old_enough(latest) {
            return Some(latest.to_string());
        }
    }
    r.max_satisfying(versions.keys().map(String::as_str).filter(|v| old_enough(v))).map(String::from)
}

/// `2024-05-01T12:34:56.789Z` → unix seconds.
fn parse_rfc3339(s: &str) -> Option<i64> {
    let (date, time) = s.split_once('T')?;
    let mut d = date.split('-').map(|x| x.parse::<i64>());
    let (y, m, day) = (d.next()?.ok()?, d.next()?.ok()?, d.next()?.ok()?);
    let hms: Vec<i64> = time.trim_end_matches('Z').split(['+', '-']).next()?.split(':').map(|x| x.split('.').next().unwrap_or("0").parse().unwrap_or(0)).collect();
    // days from civil (Howard Hinnant)
    let (y2, m2) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * m2 + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + hms.first().copied().unwrap_or(0) * 3600 + hms.get(1).copied().unwrap_or(0) * 60 + hms.get(2).copied().unwrap_or(0))
}

fn integrity_of(entry: &Value) -> Option<String> {
    let dist = &entry["dist"];
    dist["integrity"].as_str().map(String::from).or_else(|| {
        dist["shasum"].as_str().map(|s| {
            use base64::Engine;
            let bytes: Vec<u8> = (0..s.len()).step_by(2).filter_map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect();
            format!("sha1-{}", base64::engine::general_purpose::STANDARD.encode(bytes))
        })
    })
}

impl Downloader {
    /// `npm_meta` (npm's metadata of `name`) with the versions only bit.cloud's registry has added, each recorded as
    /// served from there ([`Registries::serve_from_bit`]): npm's own versions and dist-tags stay as npm has them (the
    /// same version can be a different tarball on each). Marked `_withBitVersions` (asked once), unchanged when the
    /// fallback doesn't apply (an .npmrc routes the scope, `installFromBitDevRegistry: false`, bit.cloud off) or
    /// bit.cloud's registry doesn't answer for it.
    pub fn with_bit_versions(&self, regs: &Registries, name: &str, mut npm_meta: Value) -> Value {
        if npm_meta.is_object() {
            npm_meta["_withBitVersions"] = Value::Bool(true);
        }
        let Some(bit) = regs.bit_fallback_for(name) else { return npm_meta };
        let url = format!("{bit}/{}", name.replacen('/', "%2F", 1));
        let bit_meta = match self.get_json_within(regs, &bit, &url, super::registry::ABBREVIATED_METADATA, std::time::Duration::from_secs(15)) {
            Ok(v) => prune_packument(v),
            Err(e) => {
                crate::progress::log(&format!("{name}: bit.cloud's registry: {e:#}"));
                return npm_meta;
            }
        };
        let mut added = Vec::new();
        for (version, entry) in bit_meta["versions"].as_object().into_iter().flatten() {
            if npm_meta["versions"][version.as_str()].is_null() && npm_meta["versions"].is_object() {
                npm_meta["versions"][version.as_str()] = entry.clone();
                if let Some(t) = bit_meta["time"][version.as_str()].as_str() {
                    if npm_meta["time"].is_object() {
                        npm_meta["time"][version.as_str()] = Value::String(t.to_string());
                    }
                }
                regs.serve_from_bit(name, version);
                added.push(version.clone());
            }
        }
        if !added.is_empty() {
            crate::progress::log(&format!("{name}: {} version(s) npm doesn't have, from {bit}: {}", added.len(), added.join(", ")));
        }
        npm_meta
    }

    /// The registry's metadata (all versions) of a package: abbreviated, or `full` (with publish times).
    pub fn metadata(&self, regs: &Registries, name: &str, full: bool) -> Result<Value> {
        // a file remote's component: its scope answers, before any registry
        if let Some(meta) = regs.scope_packages().packument(name)? {
            return Ok((*meta).clone());
        }
        let registry = regs.registry_for(name);
        let url = format!("{registry}/{}", name.replacen('/', "%2F", 1));
        let mut last: Option<anyhow::Error> = None;
        for attempt in 0..super::registry::ATTEMPTS {
            if let Some(e) = &last {
                std::thread::sleep(super::registry::backoff(attempt, &format!("{e:#}")));
            }
            let r = self.get_packument_deadline(regs, &registry, &url, if full { "application/json" } else { super::registry::ABBREVIATED_METADATA });
            match r {
                Ok(v) => return Ok(v),
                // not on npm: a scoped package may be bit.cloud's (legacy installs through its registry)
                Err(e) if format!("{e:#}").contains("HTTP 404") => {
                    // another package of the scope, looked up at the same time, found it on bit.cloud's registry
                    // while this one was asking npm: the scope is routed there now (without this, the fallback - not
                    // offered for a scope already routed - was skipped, and the package was reported as not found:
                    // one of the core templates, a dependency of an env, missing from a cold first install)
                    let now = regs.registry_for(name);
                    if now != registry {
                        let routed = format!("{now}/{}", name.replacen('/', "%2F", 1));
                        return self.get_packument_deadline(regs, &now, &routed, if full { "application/json" } else { super::registry::ABBREVIATED_METADATA });
                    }
                    if let Some(bit) = regs.bit_fallback_for(name) {
                        let bit_url = format!("{bit}/{}", name.replacen('/', "%2F", 1));
                        // a short limit: this is a guess, and a registry that stalls must not hold the install up
                        match self.get_json_within(regs, &bit, &bit_url, super::registry::ABBREVIATED_METADATA, std::time::Duration::from_secs(15)) {
                            Ok(v) => {
                                regs.route_scope_to(name, &bit);
                                return Ok(v);
                            }
                            Err(_) => regs.bit_missed(name),
                        }
                    }
                    return Err(e);
                }
                // (an answer that stays the same - a refused token - isn't asked again)
                Err(e) if !super::registry::transient(&format!("{e:#}")) => return Err(e),
                // (a registry that took the request and never finished answering: once more, not for minutes on end)
                Err(e) if attempt >= 1 && format!("{e:#}").contains("no complete response") => return Err(e),
                Err(e) => last = Some(e),
            }
        }
        match last {
            Some(e) => Err(e),
            None => bail!("{url}: no response"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn npm_aliases() {
        assert_eq!(unalias("string-width-cjs", "npm:string-width@^4.2.0"), ("string-width".into(), "^4.2.0".into(), Some("string-width-cjs".into())));
        assert_eq!(unalias("@jest/react-is-18", "npm:react-is@^18.3.1"), ("react-is".into(), "^18.3.1".into(), Some("@jest/react-is-18".into())));
        assert_eq!(unalias("x", "npm:@scope/pkg@1.0.0"), ("@scope/pkg".into(), "1.0.0".into(), Some("x".into())));
        assert_eq!(unalias("x", "npm:@scope/pkg"), ("@scope/pkg".into(), "latest".into(), Some("x".into())));
        assert_eq!(unalias("lodash", "^4"), ("lodash".into(), "^4".into(), None));
    }
    use serde_json::json;

    #[test]
    fn release_age_skips_fresh_versions() {
        let meta = json!({
            "dist-tags": { "latest": "1.3.0" },
            "versions": { "1.1.0": {}, "1.2.0": {}, "1.3.0": {} },
            "time": { "1.1.0": "2026-01-01T00:00:00.000Z", "1.2.0": "2026-10-20T10:00:00.000Z", "1.3.0": "2026-10-27T09:30:00.000Z" }
        });
        let cutoff = parse_rfc3339("2026-10-26T12:00:00Z");
        assert_eq!(pick(&meta, "^1.0.0", None).as_deref(), Some("1.3.0"));
        assert_eq!(pick(&meta, "^1.0.0", cutoff).as_deref(), Some("1.2.0"));
        assert_eq!(pick(&meta, "latest", cutoff).as_deref(), Some("1.2.0"));
        assert_eq!(pick(&meta, "~1.3.0", cutoff), None);
        assert_eq!(parse_rfc3339("1970-01-02T00:00:01Z"), Some(86401));
    }

    /// Metadata trimmed for an earlier range keeps `latest`: a later range only that too-new version fits needs the
    /// whole metadata - judged with the cutoff (without it, 4.0.5 "fits" and ^4.0.0 failed instead of taking 4.0.4)
    #[test]
    fn trimmed_metadata_whose_only_fit_is_too_new_is_fetched_whole() {
        let whole = json!({
            "dist-tags": { "latest": "4.0.5" },
            "versions": { "3.1.0": {}, "4.0.4": {}, "4.0.5": {} },
            "time": { "3.1.0": "2020-10-19T09:07:17.684Z", "4.0.4": "2024-04-03T13:04:46.263Z", "4.0.5": "2026-11-20T13:08:14.825Z" }
        });
        let cutoff = parse_rfc3339("2026-11-19T20:00:00Z");
        let trimmed = keep_versions(whole.clone(), &["^3.0.0".to_string()]);
        assert!(trimmed.get("_partial").is_some());
        assert_eq!(pick(&trimmed, "^4.0.0", None).as_deref(), Some("4.0.5"));
        // (the check the resolver makes: nothing old enough fits → the whole metadata)
        assert_eq!(pick(&trimmed, "^4.0.0", cutoff), None);
        assert_eq!(pick(&whole, "^4.0.0", cutoff).as_deref(), Some("4.0.4"));
    }
}
