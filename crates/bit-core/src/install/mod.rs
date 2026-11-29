//! `bitx install`: link workspace components and install packages from the components' stored
//! dependency graphs (no resolution), into a pnpm-style `node_modules`.

pub mod aspects;
pub mod hoisted;
pub mod legacy_manifests;
pub mod optional_peers;
pub mod osv;
mod repo_locks;
pub mod overrides;
pub mod peers;
pub mod pnpm_lock;
pub mod range;
pub mod resolve;
pub mod roots;
pub mod scripts;
pub mod registry;
pub mod prune;
pub mod scope_registry;
pub mod semver_intersect;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use crate::platform::Canonical;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use serde_json::{json, Value};

use crate::deps::detect::component_package_name;
use crate::models::{ext_id, ComponentId, ModelComponent, Version};
use crate::remote::Remote;
use crate::repo::Repository;
use crate::workspace::files::{component_files, WorkspaceIgnore};
use crate::workspace::Workspace;
use registry::{Downloader, Registries, Store};

#[derive(Debug, Default)]
pub struct InstallReport {
    /// versions overrides replaced (`react@19.1.0` → `react@18.3.1`; removed: None)
    pub overridden: Vec<(String, Option<String>)>,
    /// overrides that couldn't be used, and why
    pub override_warnings: Vec<String>,
    pub components_linked: usize,
    pub packages: usize,
    pub packages_cached: usize,
    pub packages_downloaded: usize,
    pub bytes_downloaded: usize,
    pub roots: usize,
    pub components_without_graph: Vec<ComponentId>,
    pub failures: Vec<String>,
    /// packages the registry couldn't resolve (not published, a component package of a scope with no registry):
    /// reported; the rest is installed
    pub unresolved: Vec<String>,
    /// dependencies whose install scripts ran (allowScripts), those with scripts not allowed, and the `warn` ones
    pub scripts_built: Vec<String>,
    pub scripts_ignored: Vec<String>,
    pub scripts_warned: Vec<String>,
    pub plan_ms: u128,
    pub fetch_ms: u128,
    pub link_ms: u128,
    pub up_to_date: bool,
    /// packages couldn't be fetched (or described by the registry): nothing was laid out or recorded (`failures`)
    pub fetch_failed: bool,
    pub skipped_other_platforms: usize,
    pub env_roots: usize,
    pub core_aspects: usize,
    /// Bit's core aspects weren't linked: the workspace's envs and aspects need them, and Bit's runtime isn't on this
    /// machine - an install never downloads it. They're linked once it is (the first build, test or lint, or `bitx link`).
    pub core_aspects_pending: bool,
    /// Cargo crates whose dependencies `cargo fetch` got (count, whether it succeeded)
    pub cargo: Option<(usize, bool)>,
    /// packages resolved from the registry (not in any stored graph)
    pub resolved: usize,
    pub resolve_ms: u128,
    pub resolve_skipped: Vec<String>,
    /// versions written for unversioned imports
    pub added: Vec<String>,
    /// unversioned imports left undeclared: a pnpm workspace (pnpm-workspace.yaml) keeps its package.json files as
    /// they are - installed, reported as `name@^version → dir`
    pub undeclared: Vec<String>,
    /// component-specific versions linked in the component's own node_modules
    pub nested_links: usize,
    /// links into a global Bit install (from older installs) removed
    pub stale_global_links: usize,
    /// bit.lock's packages section was updated (pnpm mode: pnpm-lock.yaml)
    pub lock_written: bool,
    /// pnpm mode (workspace.jsonc `"installer": "pnpm"`): pnpm's engine installed, from pnpm-lock.yaml
    pub pnpm: bool,
    /// the first install took its versions from the workspace's pnpm-lock.yaml
    pub seeded_from: Option<&'static str>,
    /// an env a component uses wasn't installed when this install was planned: its peers couldn't go to the root
    /// (they come with the next planning, once the env is here)
    pub envs_unplanned: bool,
    /// a package with several versions wasn't in the store when this install was planned: whether it's an aspect (one
    /// copy per workspace) is known with the next planning, once it's fetched
    pub aspects_unplanned: bool,
    /// aspect versions that went to the workspace's one copy (`name@version`)
    pub aspects_deduped: Vec<String>,
    /// `"lockfile": "pnpm"`: pnpm-lock.yaml was written (bit.lock's resolution, in pnpm's format)
    pub pnpm_lock_written: bool,
    /// `"lockfile": "pnpm"`: bit.lock took the versions of a pnpm-lock.yaml edited since bitx wrote it
    pub adopted_pnpm_edits: bool,
    /// the workspace has a pnpm-lock.yaml bitx doesn't keep in sync (no `"lockfile": "pnpm"`)
    pub pnpm_lock_unsynced: bool,
    /// a version 1 bit.lock was resolved again (npm aliases), keeping its versions where ranges allow
    pub migrated_lock: bool,
    /// Component objects rewritten without tags that were both versions and orphaned versions
    pub repaired_components: usize,
    /// peers (and @types) resolved to one workspace version
    pub peers: usize,
    pub peer_variants_collapsed: usize,
    pub peer_conflicts: Vec<peers::Conflict>,
    /// packages removed from node_modules/.pnpm (no longer in the plan)
    pub pruned: usize,
    /// packages no longer needed but kept because an app of the workspace is running (removed by a later install)
    pub prune_deferred: usize,
    /// newly resolved versions with advisories (package@version, ids)
    pub vulnerable: Vec<(String, Vec<String>)>,
    pub osv_unavailable: Option<String>,
    /// (package, newest, picked) held back by the release-age policy
    pub held_back: Vec<(String, String, String)>,
    pub min_release_age_hours: u64,
    /// packages whose recorded integrity matched no tarball; the registry's published one was accepted
    /// (--accept-registry-integrity) and recorded in bit.lock
    pub integrity_replaced: Vec<String>,
    /// the version bitx chose for each peer, for the whole workspace (pnpm mode passes them on as overrides)
    pub peers_chosen: BTreeMap<String, String>,
    /// roots are off, and two apps would get different versions of a peer through components they share: the hint
    /// to install with roots
    pub roots_hint: Option<String>,
}

struct WsComponent {
    id: ComponentId,
    root_dir: String,
    package_name: String,
    version: Option<Version>,
    bitmap_version: String,
    main_file: String,
    /// the component's teambit.pkg/pkg config (`packageJson` props)
    pkg_config: Value,
    /// its dependency-resolver config: `peer` / `defaultPeerRange` (`bitx set-peer`), .bitmap's over the version's
    dep_resolver_config: Value,
}

/// The node the root links for a package: the one most components ask for, then the smallest id - one choice for
/// every step that asks (planning, peers, layout), so a tie never links the root to a node another step dropped
fn top_vote(votes: &BTreeMap<String, usize>) -> Option<(&String, &usize)> {
    votes.iter().max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0)))
}

/// `name@version(peer@x)(…)` → (`name`, `version`)
pub fn parse_node_id(id: &str) -> Option<(String, String)> {
    let base = id.split('(').next()?;
    let at = if let Some(rest) = base.strip_prefix('@') { rest.find('@').map(|i| i + 1)? } else { base.find('@')? };
    let (name, ver) = (&base[..at], &base[at + 1..]);
    if name.is_empty() || ver.is_empty() {
        return None;
    }
    Some((name.to_string(), ver.to_string()))
}

/// Directory name of a node in `node_modules/.pnpm`: pnpm's `depPathToFilename` (@pnpm/dependency-path) at Bit's
/// virtual store limit (120, 60 on Windows: @teambit/dependencies.pnpm.dep-path), so a node's directory is the one a
/// legacy install of the same lockfile key creates. Peers become `_`-joined (`a@1(b@2(c@3))(d@4)` → `a@1_b@2_c@3__d@4`),
/// path characters `+`; a longer name, or one with capitals, is cut and suffixed with a hash of the whole.
pub fn node_dir(id: &str) -> String {
    let max = if cfg!(windows) { 60 } else { 120 };
    let unescaped = match id.strip_prefix("file:") {
        Some(rest) => format!("file+{rest}"),
        None => id.strip_prefix('/').unwrap_or(id).to_string(),
    };
    let mut f: String = unescaped.chars().map(|c| if "\\/:*?\"<>|#".contains(c) { '+' } else { c }).collect();
    if f.contains('(') {
        if f.ends_with(')') {
            f.pop();
        }
        f = f.replace(")(", "_").replace(['(', ')'], "_");
    }
    if f.chars().count() > max || (f != f.to_lowercase() && !f.starts_with("file+")) {
        use sha2::Digest;
        let hash: String = sha2::Sha256::digest(f.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
        let head: String = f.chars().take(max - 33).collect();
        return format!("{head}_{}", &hash[..32]);
    }
    f
}

/// `legacy_roots`: also write legacy's root components (`node_modules/.bit_roots`, see `roots`); dependency-resolver
/// `"legacyRoots": true` turns them on too.
/// `frozen`: fail instead of resolving or recording anything new (CI: the lockfile must be complete).
/// `accept_registry_integrity`: a package whose recorded integrity matches no tarball the registry serves
/// is verified against the registry's published integrity, which is then recorded in bit.lock.
pub fn install(ws: &Workspace, remote: &Remote, force: bool, legacy_roots: bool, frozen: bool, accept_registry_integrity: bool) -> Result<InstallReport> {
    if let Some(file) = tracked_node_modules(&ws.root) {
        bail!(
            "node_modules is committed to git here ({file}, …): an install replaces it, and git would see those files deleted.\n\
             this repo ships its own dependencies - install with the tool it uses, or untrack node_modules first (git rm -r --cached node_modules)"
        );
    }
    // (~/.bitx is kept small by the CLI's install, inline, once it's done: prune::prune_if_due)
    let report = install_settled(ws, remote, force, legacy_roots, frozen, accept_registry_integrity)?;
    // what else watches this workspace (bitx watch, an IDE) reloads what the install replaced (legacy's onPostInstall)
    crate::watch::publish_event(&ws.scope_path, "onPostInstall");
    Ok(report)
}

/// A file under the workspace's node_modules that git tracks (a repo that commits its dependencies: npm's own CLI)
fn tracked_node_modules(root: &Path) -> Option<String> {
    let nm = root.join("node_modules");
    if !nm.is_dir() {
        return None;
    }
    let out = std::process::Command::new("git").arg("-C").arg(root).args(["ls-files", "-z", "--", "node_modules"]).stderr(std::process::Stdio::null()).output().ok()?;
    out.status.success().then_some(())?;
    out.stdout.split(|b| *b == 0).find(|f| !f.is_empty()).map(|f| String::from_utf8_lossy(f).into_owned())
}

fn install_settled(ws: &Workspace, remote: &Remote, force: bool, legacy_roots: bool, frozen: bool, accept_registry_integrity: bool) -> Result<InstallReport> {
    let first = install_once(ws, remote, if force { Force::Repair } else { Force::No }, legacy_roots, frozen, accept_registry_integrity, false)?;
    // (an env installed by this install: its peers, unread when it planned, go to the root with one more planning)
    // (and an aspect fetched by it: whether it's an aspect, one copy per workspace, is read from its files)
    if (first.envs_unplanned || first.aspects_unplanned) && first.seeded_from.is_none() && !frozen {
        // (planned for real: the fast path's fingerprint covers manifests and locks, not an env that just arrived;
        // the packages the first pass linked stay - relinking all of them again cost minutes on Windows)
        let mut second = install_once(ws, remote, Force::Replan, legacy_roots, frozen, accept_registry_integrity, false)?;
        second.packages_downloaded += first.packages_downloaded;
        second.bytes_downloaded += first.bytes_downloaded;
        second.resolved += first.resolved;
        second.lock_written |= first.lock_written;
        second.up_to_date = false;
        for (all, mine) in [(&mut second.added, first.added), (&mut second.undeclared, first.undeclared)] {
            let later = std::mem::replace(all, mine);
            all.extend(later.into_iter().filter(|a| !all.contains(a)).collect::<Vec<_>>());
        }
        return Ok(second);
    }
    if first.seeded_from.is_none() || frozen {
        return Ok(first);
    }
    // adopted from pnpm-lock.yaml: its peer choices are pnpm's, which bit.lock's own resolution then
    // revisits - plan once more from the bit.lock just written, so one install lands where every next
    // one stays (else the second install would change node_modules again)
    let mut second = install_once(ws, remote, Force::No, legacy_roots, frozen, accept_registry_integrity, false)?;
    second.seeded_from = first.seeded_from;
    second.adopted_pnpm_edits = first.adopted_pnpm_edits;
    second.pnpm_lock_written |= first.pnpm_lock_written;
    for (all, mine) in [(&mut second.added, first.added), (&mut second.undeclared, first.undeclared)] {
        let later = std::mem::replace(all, mine);
        all.extend(later.into_iter().filter(|a| !all.contains(a)).collect::<Vec<_>>());
    }
    second.up_to_date = false;
    second.lock_written |= first.lock_written;
    second.packages_downloaded += first.packages_downloaded;
    second.bytes_downloaded += first.bytes_downloaded;
    second.resolved += first.resolved;
    second.resolve_ms += first.resolve_ms;
    second.pruned += first.pruned;
    second.prune_deferred += first.prune_deferred;
    second.plan_ms += first.plan_ms;
    second.fetch_ms += first.fetch_ms;
    second.link_ms += first.link_ms;
    second.stale_global_links += first.stale_global_links;
    Ok(second)
}

/// bitx's install decisions without installing: planned like `install`, stopped once the versions and peers are
/// chosen - before node_modules, the store or bit.lock is touched (pnpm mode installs with them).
pub fn plan(ws: &Workspace, remote: &Remote) -> Result<InstallReport> {
    install_once(ws, remote, Force::Replan, false, false, false, true)
}

/// What an install pass redoes though node_modules looks current.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Force {
    /// nothing: an up-to-date workspace is left as it is
    No,
    /// planned and laid out again (the up-to-date shortcuts skipped); packages already linked stay
    Replan,
    /// `--force`: planned again and every package's files linked again from the store (a copy something wrote
    /// into is repaired)
    Repair,
}

impl Force {
    fn replan(self) -> bool {
        self != Force::No
    }
}

#[allow(clippy::too_many_arguments)]
fn install_once(ws: &Workspace, remote: &Remote, force: Force, legacy_roots: bool, frozen: bool, accept_registry_integrity: bool, plan_only: bool) -> Result<InstallReport> {
    install_once_with(ws, remote, force, legacy_roots, frozen, accept_registry_integrity, plan_only, false)
}

/// `install --lockfile-only`: resolved and bit.lock written, node_modules untouched.
pub fn install_lockfile_only(ws: &Workspace, remote: &Remote) -> Result<InstallReport> {
    install_once_with(ws, remote, Force::Replan, false, false, false, false, true)
}

#[allow(clippy::too_many_arguments)]
fn install_once_with(ws: &Workspace, remote: &Remote, force: Force, legacy_roots: bool, frozen: bool, accept_registry_integrity: bool, plan_only: bool, lockfile_only: bool) -> Result<InstallReport> {
    // one install at a time per workspace (an editor and a terminal, two terminals)
    let mut lock = InstallLock::acquire(&ws.root.join("node_modules"))?;
    let legacy_roots = legacy_roots || roots::configured(ws.config()?.as_ref());
    let t0 = Instant::now();
    let mut report = InstallReport::default();
    let repo = Repository::open(&ws.scope_path)?;
    // Component objects an older bitx wrote with a tag in both versions and orphanedVersions: repaired before anything
    // (legacy's runtime, which `bitx run` loads, refuses them)
    if !plan_only {
        report.repaired_components = crate::import::repair_orphaned_version_overlaps(&repo)?;
    }
    let bitmap = ws.bitmap()?;
    let lane = bitmap.lane_id();

    // 1. workspace components and their stored versions
    crate::progress::phase("reading components", 0);
    let comps: Vec<WsComponent> = workspace_components(ws, &repo, &bitmap);
    let ws_packages: HashMap<String, &WsComponent> = comps.iter().map(|c| (c.package_name.clone(), c)).collect();
    let pnpm_mode = pnpm_lock::enabled(ws.config()?.as_ref());
    if pnpm_mode && !cfg!(feature = "pnpm") {
        bail!("this workspace installs with pnpm (workspace.jsonc \"installer\": \"pnpm\"), and this bitx build doesn't include pnpm's engine: remove the setting to install with bitx (pnpm-lock.yaml's versions are kept), or build bitx with --features pnpm");
    }
    report.pnpm = pnpm_mode;
    // "lockfile": "pnpm": bitx's installer writes pnpm-lock.yaml too; without it, one in the workspace goes stale
    let pnpm_lockfile = !pnpm_mode && pnpm_lock::configured(ws.config()?.as_ref());
    report.pnpm_lock_unsynced = !pnpm_mode && !pnpm_lockfile && ws.root.join(pnpm_lock::PNPM_LOCK).is_file();
    let crates = bitmap.entries.iter().filter(|e| e.root_dir() != "." && ws.root.join(e.root_dir()).join("Cargo.toml").is_file()).count();
    if crates > 0 {
        // a missing toolchain fails the crates, not the npm install
        let ok = match crate::cargo::run(&ws.root, &["fetch".to_string()]) {
            Ok(ok) => ok,
            Err(e) => {
                report.failures.push(format!("cargo fetch: {e:#}"));
                false
            }
        };
        report.cargo = Some((crates, ok));
    }
    // nothing for node_modules (e.g. a Cargo-only workspace) - unless the workspace policy declares packages
    // (they're the root's, components or not, as legacy installs them)
    let policy_packages = ws.config()?.is_some_and(|c| {
        let p = &c["teambit.dependencies/dependency-resolver"]["policy"];
        ["dependencies", "devDependencies", "peerDependencies"].iter().any(|k| p[*k].as_object().is_some_and(|o| !o.is_empty()))
    });
    if comps.is_empty() && !policy_packages {
        report.up_to_date = true;
        lock.node_modules_unchanged();
        return Ok(report);
    }

    // fast path: nothing that shapes node_modules changed since the last install (component versions and
    // graphs, declared/missing packages, saved resolutions, runtime pin, flags) → no planning at all
    crate::progress::phase("checking components' dependencies", 0);
    let status_report = crate::status::status_for_install(ws)?;
    let nm_dir = ws.root.join("node_modules");
    if let Some(path) = std::env::var_os("BITX_LEGACY_MANIFESTS") {
        let integrity = lock_integrity(ws);
        let (projects, overrides) = legacy_manifests::manifests(&legacy_inputs(ws, &nm_dir, &comps, &status_report, &ws_packages, &integrity)?);
        dump_legacy_manifests(&path, &projects, &overrides)?;
    }
    let state_file = nm_dir.join(".bitx-install.json");
    let fingerprint_inputs = |status_report: &crate::status::StatusReport| -> Result<String> {
        // bump when the plan or layout logic changes: installs made before it are planned again
        let mut h = String::from("fp25\n");
        // the workspace's policy and overrides
        if let Some(cfg) = ws.config()? {
            let dr = &cfg["teambit.dependencies/dependency-resolver"];
            h.push_str(&format!("{}\n{}\n{}\n", dr["policy"], dr["overrides"], dr["aspectsAsPeers"]));
        }
        for c in &comps {
            let graph = c.version.as_ref().and_then(|v| v.value["dependenciesGraphRef"].as_str()).unwrap_or("");
            h.push_str(&format!("{}@{}:{}:{graph}\n", c.id, c.bitmap_version, c.root_dir));
        }
        let ids: HashSet<&ComponentId> = comps.iter().map(|c| &c.id).collect();
        for st in status_report.components.iter().filter(|st| ids.contains(&st.id)) {
            for p in &st.issues.ordered.packages {
                h.push_str(&format!("{} {}@{} {}\n", st.id, p.name, p.version, p.lifecycle));
            }
            for m in &st.issues.missing_packages {
                h.push_str(&format!("{} missing {m}\n", st.id));
            }
            // component dependencies too: a merge can change only those (linked per component when changed)
            for d in &st.issues.ordered.components {
                h.push_str(&format!("{} comp {}@{}\n", st.id, d.package_name, d.version));
            }
        }
        h.push_str(&format!("runtime {} {} legacy-roots {legacy_roots}\n", bit_runtime_version(), if full_runtime() { "full" } else { "linked" }));
        if pnpm_mode {
            h.push_str("installer pnpm\n");
        }
        Ok(h)
    };
    // the fingerprint: those inputs plus the lockfiles as they are now. Taken again once this install wrote them, for
    // the state it records: one taken before would make the next install, with nothing changed, plan everything again
    let fingerprint_with = |inputs: &str| -> Result<String> {
        let mut h = inputs.to_string();
        if pnpm_lockfile {
            // a missing or edited pnpm-lock.yaml installs again: written, or its edits adopted (its content: whether it
            // was bitx's when this fingerprint was taken says nothing of an edit made after the install wrote it)
            let text = fs::read(ws.root.join(pnpm_lock::PNPM_LOCK)).unwrap_or_default();
            h.push_str(&format!("lockfile pnpm {}\n", crate::hash::sha1_hex(&text)));
        }
        h.push_str(&crate::hash::sha1_hex(serde_json::to_string(&crate::workspace::manifest::read_packages(&ws.root)?)?.as_bytes()));
        // BITX_INSTALL_FP=1: the inputs, to see what made an install run again
        if std::env::var_os("BITX_INSTALL_FP").is_some() {
            let _ = fs::write(ws.root.join("node_modules").join(".bitx-install-fp.txt"), &h);
        }
        Ok(crate::hash::sha1_hex(h.as_bytes()))
    };
    let inputs = fingerprint_inputs(&status_report)?;
    let fingerprint = fingerprint_with(&inputs)?;
    // ...and the inputs again when this install changed them: versions it added to components' package.json, packages it
    // installed that were missing (or imported without a version, which status reads from node_modules)
    let reads_node_modules = status_report.components.iter().any(|st| !st.issues.missing_packages.is_empty() || st.issues.ordered.packages.iter().any(|p| p.version.is_empty()));
    let fingerprint_now = |report: &InstallReport, dirs_relinked: bool| -> Result<String> {
        if report.added.is_empty() && !reads_node_modules && !dirs_relinked {
            return fingerprint_with(&inputs);
        }
        fingerprint_with(&fingerprint_inputs(&crate::status::status_for_install(ws)?)?)
    };
    let state: Value = fs::read(&state_file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
    // packages a running app kept (see PRUNE_PENDING) go once it stopped: that needs the full pass
    let prune_due = nm_dir.join(PRUNE_PENDING).exists() && !apps_running(&nm_dir);
    // envs loaded from their roots: a missing env root (a switch brought another env version) is laid out even when
    // nothing else changed
    let env_roots_missing = !legacy_roots && roots::env_roots_configured(ws.config()?.as_ref()) && !roots::env_roots_intact(ws, &comps);
    if !force.replan() && !prune_due && !env_roots_missing && state["fingerprint"] == fingerprint.as_str() && state["plan"].is_string() && links_intact(&nm_dir, &state) {
        // core aspects an earlier install left waiting for Bit's runtime: linked now when it's here (never installed)
        if nm_dir.join(crate::ui::runtime::CORE_ASPECTS_PENDING).exists() {
            crate::ui::runtime::bit_core_if_installed();
            report.core_aspects_pending = nm_dir.join(crate::ui::runtime::CORE_ASPECTS_PENDING).exists();
        } else {
            lock.node_modules_unchanged();
        }
        report.up_to_date = true;
        report.components_linked = comps.len();
        report.packages = state["packages"].as_u64().unwrap_or(0) as usize;
        report.plan_ms = t0.elapsed().as_millis();
        return Ok(report);
    }

    crate::progress::phase("loading dependency graphs", 0);
    // 2. their dependency graphs; fetch any that aren't local yet (a lean import completes in the background)
    let mut missing: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for c in &comps {
        let Some(v) = &c.version else { continue };
        if let Some(g) = v.value["dependenciesGraphRef"].as_str() {
            if !repo.has(g) {
                let scope = lane.as_deref().and_then(|l| l.split_once('/').map(|(s, _)| s.to_string())).unwrap_or_else(|| c.id.scope.clone());
                missing.entry(scope).or_default().push(g.to_string());
            }
        }
    }
    for (scope, hashes) in &missing {
        crate::import::fetch_objects_into(&repo, remote, scope, lane.as_deref(), hashes)?;
    }
    // BITX_INSTALL_NO_GRAPHS=1 (bitx sign): no stored graph - every range resolved now, as legacy's capsule install
    // does (even with its deps-graph feature: a capsule gets today's versions, not the snap's)
    let no_graphs = std::env::var_os("BITX_INSTALL_NO_GRAPHS").is_some();
    let mut graphs: Vec<(ComponentId, Value)> = comps
        .par_iter()
        .filter(|_| !no_graphs)
        .filter_map(|c| {
            let g = c.version.as_ref()?.value["dependenciesGraphRef"].as_str()?.to_string();
            let obj = repo.load(&g).ok().flatten()?;
            Some((c.id.clone(), obj.json_value().ok()?))
        })
        .collect();
    let with_graph: HashSet<&ComponentId> = graphs.iter().map(|(id, _)| id).collect();
    report.components_without_graph =
        comps.iter().filter(|c| c.version.is_some() && !with_graph.contains(&c.id)).map(|c| c.id.clone()).collect();

    // 3. merge: packages (name@version → integrity), edges (node → neighbours), roots
    let mut integrity: BTreeMap<String, String> = BTreeMap::new();
    let mut bins: HashMap<String, bool> = HashMap::new();
    // packages built for another os/cpu/libc (optional native binaries) are skipped, like pnpm does
    let mut foreign: HashSet<String> = HashSet::new();
    let mut edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    // dependencies linked under another name (npm aliases): (dependent's package id, dependency node) → name
    let mut aliases: HashMap<(String, String), String> = HashMap::new();
    let mut root_votes: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    // names a stored graph has as a component's direct dependency
    let mut direct_in_graph: HashSet<String> = HashSet::new();
    // each package version's own non-optional peerDependencies, for choosing compatible peer versions
    let mut peer_ranges: HashMap<String, Vec<(String, String)>> = HashMap::new();
    // every package version's peer names (optional ones too), from recorded metadata only: the plan never
    // depends on what a previous install left in node_modules
    let mut recorded_peers: HashMap<String, HashSet<String>> = HashMap::new();
    // what the stored graphs record (`name@version` → integrity): a version only they vouch for is resolved again
    // from the registry, as legacy's pnpm does (below)
    let mut graph_integrity: HashMap<String, String> = HashMap::new();
    for (_, g) in &graphs {
        for (key, p) in g["packages"].as_object().into_iter().flatten() {
            if let Some(i) = p["resolution"]["integrity"].as_str() {
                integrity.entry(key.clone()).or_insert_with(|| i.to_string());
                graph_integrity.entry(key.clone()).or_insert_with(|| i.to_string());
            }
            let peers_of = required_peers(p);
            if !peers_of.is_empty() {
                peer_ranges.entry(key.clone()).or_insert(peers_of);
            }
            if let Some(m) = p["peerDependencies"].as_object() {
                recorded_peers.entry(key.clone()).or_default().extend(m.keys().cloned());
            }
            if p.get("hasBin").and_then(|b| b.as_bool()) == Some(true) {
                bins.insert(key.clone(), true);
            }
            if !platform_supported(p) {
                foreign.insert(key.clone());
            }
        }
        let mut depended: HashSet<String> = HashSet::new();
        for e in g["edges"].as_array().into_iter().flatten() {
            let Some(id) = e["id"].as_str() else { continue };
            let nbs: Vec<String> = e["neighbours"].as_array().into_iter().flatten().filter_map(|n| n["id"].as_str().map(String::from)).collect();
            depended.extend(nbs.iter().cloned());
            if id == "." {
                for n in &nbs {
                    if let Some((name, _)) = parse_node_id(n) {
                        direct_in_graph.insert(name.clone());
                        *root_votes.entry(name).or_default().entry(n.clone()).or_default() += 1;
                    }
                }
                continue;
            }
            edges.entry(id.to_string()).or_default().extend(nbs);
        }
        // nodes nobody depends on (e.g. the env) are roots too
        for e in g["edges"].as_array().into_iter().flatten() {
            if let Some(id) = e["id"].as_str() {
                if id != "." && !depended.contains(id) {
                    if let Some((name, _)) = parse_node_id(id) {
                        *root_votes.entry(name).or_default().entry(id.to_string()).or_default() += 1;
                    }
                }
            }
        }
    }
    // 3b. resolve what the stored graphs don't cover: packages a component declares (or imports without a
    // version) that nothing installed provides — new components, new dependencies
    let regs = Registries::load(&ws.root, crate::remote::GlobalConfig::load().token());
    // what earlier installs resolved from the registry: reused as-is, so only new packages hit the registry
    // the workspace's resolved packages (bit.lock), or the per-machine file earlier versions kept
    let old_cache = ws.root.join("node_modules").join(RESOLVED_CACHE);
    let mut seeded = false;
    // "lockfile": "pnpm" and a pnpm-lock.yaml changed since bitx wrote it (pnpm, Renovate, by hand): its versions, with
    // bit.lock's overrides and looked-up integrities
    let edits = if pnpm_lockfile { pnpm_lock::edited(&ws.root).then(|| pnpm_lock::seed(&ws.root)).flatten() } else { None };
    let cached: Value = match (crate::workspace::manifest::read_packages(&ws.root)?, edits) {
        // (rewritten without a version change: bit.lock stays as it is)
        (lock, Some(adopted)) if pnpm_lock::same_versions(&lock, &adopted) || pnpm_lock::no_new_versions(&ws.root, &lock, &adopted) => lock,
        (lock, Some(mut adopted)) => {
            for k in ["overrides", "integrity"] {
                if lock[k].is_object() {
                    adopted[k] = lock[k].clone();
                }
            }
            report.adopted_pnpm_edits = !lock.is_null();
            seeded = true;
            adopted
        }
        (Value::Null, None) => fs::read(&old_cache)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .map(|v| json!({ "roots": v["roots"], "resolved": v["packages"], "integrity": v["integrity"] }))
            // adopting a pnpm monorepo: start from the versions it already has
            .or_else(|| pnpm_lock::seed(&ws.root).inspect(|_| seeded = true))
            .unwrap_or(Value::Null),
        (v, None) => v,
    };
    if seeded {
        report.seeded_from = Some(pnpm_lock::PNPM_LOCK);
    }
    // a version 1 bit.lock didn't record npm aliases (`"string-width-cjs": "npm:string-width@^4"`): when an
    // installed package uses one, resolve again once, keeping the locked versions wherever ranges allow
    let mut prefer: HashMap<String, Vec<String>> = HashMap::new();
    // (packages from a pnpm-lock.yaml bitx wrote: always recorded aliases)
    let lock_version = match crate::workspace::manifest::read_lock_value(&ws.root)?["lockfileVersion"].as_u64() {
        Some(v) => v,
        None if pnpm_lock::written_by_bitx(&ws.root) => 2,
        None => 1,
    };
    let cached = if lock_version < 2 && !seeded && uses_npm_aliases(&ws.root.join("node_modules"), &cached) {
        for id in cached["resolved"].as_object().into_iter().flatten().map(|(id, _)| id) {
            if let Some((n, v)) = parse_node_id(id) {
                prefer.entry(n).or_default().push(v);
            }
        }
        report.migrated_lock = true;
        Value::Null
    } else {
        // whatever gets resolved again (a root that left the lock, a runtime pin) keeps the versions bit.lock had
        // wherever the ranges allow them, like a lockfile - nothing moves to a newer patch unless it has to
        for id in cached["resolved"].as_object().into_iter().flatten().map(|(id, _)| id) {
            if let Some((n, v)) = parse_node_id(peers::split_node_id(id).0) {
                let vs = prefer.entry(n).or_default();
                if !vs.contains(&v) {
                    vs.push(v);
                }
            }
        }
        cached
    };
    // a repo's first install (no bit.lock, none seeded from pnpm-lock.yaml): the versions its yarn.lock /
    // package-lock.json resolve, kept wherever the ranges allow - adopting bitx doesn't move it to newer releases
    if cached.is_null() && !seeded {
        for (n, vs) in repo_locks::locked(&ws.root) {
            let have = prefer.entry(n).or_default();
            for v in vs {
                if !have.contains(&v) {
                    have.push(v);
                }
            }
        }
    }
    let mut lock_changed = old_cache.exists() || seeded;
    let (overrides, override_warnings) = ws.config()?.map(|c| overrides::parse(&c)).unwrap_or_default();
    report.override_warnings = override_warnings;
    let mut cache_roots: BTreeMap<String, String> = BTreeMap::new();

    let mut cache_pkgs: BTreeMap<String, Value> = BTreeMap::new();
    for (id, p) in cached["resolved"].as_object().into_iter().flatten() {
        cache_pkgs.insert(id.clone(), p.clone());
    }
    // `--force`: a recorded package missing a dependency its manifest declares (a lock an earlier install wrote
    // when that dependency didn't resolve) isn't reused - it's resolved again, its dependency with it
    let mut cached = cached;
    if force == Force::Repair && !frozen {
        if let Ok(store) = Store::open() {
            let missing = entries_missing_dependencies(&cache_pkgs, &store);
            if !missing.is_empty() {
                crate::progress::log(&format!("install --force: bit.lock entries missing a declared dependency, resolved again: {}", missing.join(", ")));
                for id in &missing {
                    cache_pkgs.remove(id);
                    // (and not adopted back from bit.lock below)
                    if let Some(m) = cached["resolved"].as_object_mut() {
                        m.shift_remove(id);
                    }
                }
                lock_changed = true;
            }
        }
    }
    for (name, id) in cached["roots"].as_object().into_iter().flatten() {
        let Some(id) = id.as_str() else { continue };
        // a runtime pin that moved isn't reused
        if name == BIT_RUNTIME && parse_node_id(id).map(|(_, v)| v) != Some(bit_runtime_version()) {
            continue;
        }
        cache_roots.insert(name.clone(), id.to_string());
    }
    // the workspace's own dependencies (policy, root package.json): installed at the root like legacy
    let root_deps = workspace_root_deps(ws, &ws_packages)?;
    // every component's configured env: installed at the root when nothing else provides it (a component
    // not snapped yet, or snapped by bitx, whose stored package tree has its own packages only)
    let unsnapped_envs: Vec<String> = status_report
        .components
        .iter()
        .filter(|st| comps.iter().any(|c| c.id == st.id && c.version.is_none()))
        .filter_map(|st| st.issues.env.clone())
        .collect();
    let mut env_pkgs: BTreeMap<String, String> = BTreeMap::new();
    // every env version the components use (the root gets one; the others are found in the store by version when
    // the env runs - lint, format, compile, test)
    let mut env_versions: BTreeSet<(String, String)> = BTreeSet::new();
    for env in status_report.components.iter().filter(|st| comps.iter().any(|c| c.id == st.id)).filter_map(|st| st.issues.env.as_ref()) {
        let (id, ver) = ComponentId::parse_scoped(env);
        let pkg = component_package_name(&id);
        if let (Some(ver), false) = (ver, crate::env_policy::is_core_env(env) || ws_packages.contains_key(&pkg)) {
            env_versions.insert((pkg.clone(), ver.clone()));
            env_pkgs.entry(pkg).or_insert(ver);
        }
    }
    // the range legacy's root manifest gives each package the components declare differently (dedupeDependencies): the
    // root's version satisfies it - `typescript: *` in most components and `^5.4.5` in one is TypeScript 5, not the
    // newest release `*` allows (7, without the JS API every TypeScript tool loads)
    let legacy_root_ranges = legacy_root_ranges(&status_report, &comps, &ws_packages, &root_deps);
    // roots nothing asks for anymore (an import was removed, a component deleted) drop out, and so do
    // versions a declared range no longer allows (a bumped range, a stale seeded lock)
    {
        let ids: HashSet<&ComponentId> = comps.iter().map(|c| &c.id).collect();
        let mut needed: HashSet<String> = HashSet::new();
        let mut ranges: HashMap<String, Vec<String>> = HashMap::new();
        // (a Harmony app's component versions - its aspects - are its own context's, aspects.rs: they don't move the root's)
        let app_types: BTreeSet<String> = comps.iter().flat_map(|c| aspects::workspace_app_types(&ws.root.join(&c.root_dir))).collect();
        let apps: HashSet<&ComponentId> = comps.iter().filter(|c| aspects::is_harmony_app(&ws.root.join(&c.root_dir), &app_types)).map(|c| &c.id).collect();
        for st in status_report.components.iter().filter(|st| ids.contains(&st.id)) {
            needed.extend(st.issues.ordered.packages.iter().map(|p| p.name.clone()));
            needed.extend(st.issues.missing_packages.iter().cloned());
            let app = apps.contains(&st.id);
            for p in st.issues.ordered.packages.iter().filter(|p| p.lifecycle != "peer") {
                ranges.entry(p.name.clone()).or_default().push(p.version.clone());
            }
            // components outside the workspace, installed as their packages (wanted_packages)
            for c in st.issues.ordered.components.iter().filter(|c| c.peer_range.is_none() && !c.version.is_empty()) {
                needed.insert(c.package_name.clone());
                if app {
                    continue;
                }
                let version = if crate::hash::is_hash(&c.version) { format!("0.0.0-{}", c.version) } else { c.version.clone() };
                ranges.entry(c.package_name.clone()).or_default().push(version);
            }
        }
        for (name, range) in &root_deps {
            needed.insert(name.clone());
            ranges.entry(name.clone()).or_default().push(range.clone());
        }
        needed.extend(env_pkgs.keys().cloned());
            let before_ranges = cache_roots.len();
        // an overridden package's version is the override's, whatever components declare
        let overridden_names: HashSet<&str> = overrides.iter().filter(|o| o.parent.is_none()).map(|o| o.dep.name.as_str()).collect();
        cache_roots.retain(|name, id| {
            if overridden_names.contains(name.as_str()) {
                return true;
            }
            let Some(v) = parse_node_id(id).and_then(|(_, v)| crate::semver::Semver::parse(&v)) else { return true };
            // the workspace policy sets the root's version (legacy: the root importer's direct dependency), over
            // what components not snapped since still declare - e.g. a merge bumped it
            if let Some(policy) = root_deps.get(name) {
                return range::Range::parse(policy).is_none_or(|r| r.satisfies(&v));
            }
            // (several ranges: the one legacy's root manifest has)
            if let Some(r) = legacy_root_ranges.get(name).and_then(|r| range::Range::parse(r)) {
                return r.satisfies(&v);
            }
            // the root holds one version (components that pin another get their own copy): the one an earlier install
            // chose stays while a component still declares a range it fits; a range bumped everywhere drops it
            ranges.get(name).is_none_or(|declared| declared.iter().any(|r| range::Range::parse(r).is_none_or(|r| r.satisfies(&v))))
        });
        if cache_roots.len() != before_ranges {
            lock_changed = true;
        }
        let before = cache_roots.len();
        let runtime_used = comps.iter().any(|c| c.version.as_ref().and_then(|v| v.env()).is_some_and(|e| uses_bit_framework(&e)))
            || unsnapped_envs.iter().any(|e| uses_bit_framework(e));
        cache_roots.retain(|name, _| needed.contains(name) || (name == BIT_RUNTIME && runtime_used && full_runtime()));
        if cache_roots.len() != before {
            lock_changed = true;
        }
    }
    // only what the roots reach
    // override targets resolved earlier (bit.lock's packages.overrides), for the overrides still configured
    let mut cache_overrides: BTreeMap<String, String> = overrides
        .iter()
        .filter_map(|o| cached["overrides"][o.key.as_str()].as_str().map(|id| (o.key.clone(), id.to_string())))
        .collect();
    if cached["overrides"].as_object().map_or(0, |m| m.len()) != cache_overrides.len() {
        lock_changed = true;
    }
    let mut reach: Vec<String> = cache_roots.values().chain(cache_overrides.values()).cloned().collect();
    // a component's own range the root's version doesn't satisfy keeps the version resolved for it (linked in the
    // component's node_modules): the newest recorded one that satisfies it
    // and every env version the components use
    for (pkg, ver) in &env_versions {
        let at = format!("{pkg}@{ver}");
        if let Some(id) = cache_pkgs.keys().find(|id| *id == &at || id.starts_with(&format!("{at}("))) {
            reach.push(id.clone());
        }
    }
    for (_, name, _, r) in own_ranges(&status_report, &comps, &ws_packages, &root_deps) {
        let fits = |id: &str| parse_node_id(id).and_then(|(n, v)| (n == name).then_some(v)).and_then(|v| crate::semver::Semver::parse(&v)).filter(|v| r.satisfies(v));
        if cache_roots.get(&name).is_some_and(|id| fits(id).is_some()) {
            continue;
        }
        if let Some((id, _)) = cache_pkgs.keys().filter_map(|id| fits(id).map(|v| (id, v))).max_by(|a, b| a.1.cmp(&b.1)) {
            reach.push(id.clone());
        }
    }
    // ...and the versions of components outside the workspace a component depends on that the root's aren't (resolved for
    // its node_modules, wanted_packages): kept, or every install resolves them from the registry again
    for st in status_report.components.iter().filter(|st| comps.iter().any(|c| c.id == st.id)) {
        for d in st.issues.ordered.components.iter().filter(|d| d.peer_range.is_none() && !d.version.is_empty() && !ws_packages.contains_key(&d.package_name)) {
            let version = if crate::hash::is_hash(&d.version) { format!("0.0.0-{}", d.version) } else { d.version.clone() };
            let at = format!("{}@{version}", d.package_name);
            if let Some(id) = cache_pkgs.keys().find(|id| **id == at || id.starts_with(&format!("{at}("))) {
                reach.push(id.clone());
            }
        }
    }
    // ...and a published version of a workspace aspect a component declares itself (a Harmony app's own pin, aspects.rs):
    // the lock keeps it, so the next install needn't resolve it again
    for st in status_report.components.iter().filter(|st| comps.iter().any(|c| c.id == st.id)) {
        let declared = st.issues.ordered.packages.iter().filter(|p| p.lifecycle != "peer").map(|p| (&p.name, &p.version)).chain(st.issues.ordered.components.iter().map(|d| (&d.package_name, &d.version)));
        for (name, spec) in declared {
            let Some(c) = ws_packages.get(name) else { continue };
            let Some(r) = range::Range::parse(spec) else { continue };
            if workspace_provides(c, spec) || !aspects::workspace_component_is_aspect(&ws.root.join(&c.root_dir), None) {
                continue;
            }
            let fits = |id: &str| parse_node_id(id).and_then(|(n, v)| (n == *name).then_some(v)).and_then(|v| crate::semver::Semver::parse(&v)).filter(|v| r.satisfies(v));
            if let Some((id, _)) = cache_pkgs.keys().filter_map(|id| fits(id).map(|v| (id, v))).max_by(|a, b| a.1.cmp(&b.1)) {
                reach.push(id.clone());
            }
        }
    }
    let mut keep: BTreeSet<String> = BTreeSet::new();
    while let Some(id) = reach.pop() {
        if !keep.insert(id.clone()) {
            continue;
        }
        // a root recorded with its peers (`x@1.0.0(react@18.3.1)`) reaches the package entry, which is kept by its
        // plain id: else every install drops it and resolves the root again
        let base = peers::split_node_id(&id).0;
        if base != id && cache_pkgs.contains_key(base) {
            reach.push(base.to_string());
        }
        for d in cache_pkgs.get(&id).and_then(|p| p["deps"].as_array()).into_iter().flatten() {
            if let Some(d) = d.as_str() {
                reach.push(d.to_string());
            }
        }
    }
    cache_pkgs.retain(|id, _| keep.contains(id));
    let peer_store = Store::open().ok();
    // `"aspectsAsPeers": false` after an install with it on: a package whose recorded dependency on a workspace component
    // is a version its manifest doesn't ask for (the aspect rule linked it to the component) is resolved again, so it
    // gets the version it pins
    let aspects_off = !aspects::enabled(ws.config()?.as_ref());
    let mut relinked_by_rule: Vec<String> = Vec::new();
    for (id, p) in cache_pkgs.iter_mut() {
        // the package's manifest, from the store (content-addressed by the recorded integrity)
        let manifest = |integrity: Option<&str>| {
            peer_store
                .as_ref()
                .zip(integrity)
                .filter(|(st, i)| st.has(i))
                .and_then(|(st, i)| st.path_for(i).ok())
                .and_then(|d| fs::read(d.join("package.json")).ok())
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        };
        // entries recorded before bit.lock kept peers: read once, then recorded
        if p.get("peers").is_none() {
            if let Some(m) = manifest(p["integrity"].as_str()) {
                record_peers(p, &m);
                lock_changed = true;
            }
        }
        // several versions of one dependency (merged peer variants): healed, and recorded
        let recorded = p["integrity"].as_str().map(String::from);
        if heal_lock_entry(p, || manifest(recorded.as_deref())) {
            lock_changed = true;
        }
        if aspects_off {
            let m = manifest(recorded.as_deref());
            let asks_other = |d: &str| {
                let Some((name, ver)) = parse_node_id(d).filter(|(n, _)| ws_packages.contains_key(n)) else { return false };
                let spec = m.as_ref().and_then(|m| m["dependencies"][&name].as_str().or(m["optionalDependencies"][&name].as_str()));
                spec.and_then(range::Range::parse).zip(crate::semver::Semver::parse(&ver)).is_some_and(|(r, v)| !r.satisfies(&v))
            };
            if p["deps"].as_array().into_iter().flatten().filter_map(|d| d.as_str()).any(asks_other) {
                relinked_by_rule.push(id.clone());
                continue;
            }
        }
        adopt_locked(id, p, &mut integrity, &mut bins, &mut foreign, &mut edges, &mut aliases, &mut peer_ranges, &mut recorded_peers);
    }
    for id in &relinked_by_rule {
        cache_pkgs.remove(id);
        lock_changed = true;
    }
    duplicate_name_aliases(&edges, &integrity, &regs, peer_store.as_ref(), &mut aliases);
    let mut env_wanted: Vec<(String, String)> = Vec::new();
    // env-declared versions that aren't the root's, nothing known satisfies: resolved for those components' own
    // node_modules (an env's @types/node 12.20.4 where most components' envs have 22)
    let mut env_own: Vec<(String, String)> = Vec::new();
    // what the components get from their env (source "env": @types/*, the tester…), unless the workspace policy
    // pins it: the version most workspace components declare, like legacy's root - not the one most recorded
    // graphs happened to resolve (only snapped components have one, and newer ones dominate)
    {
        let mut declared: HashMap<String, HashMap<String, usize>> = HashMap::new();
        let ids: HashSet<&ComponentId> = comps.iter().map(|c| &c.id).collect();
        for st in status_report.components.iter().filter(|st| ids.contains(&st.id)) {
            for p in st.issues.ordered.packages.iter().filter(|p| p.source == "env" && p.lifecycle != "peer" && !p.version.is_empty()) {
                *declared.entry(p.name.clone()).or_default().entry(p.version.clone()).or_default() += 1;
            }
        }
        // the versions known to this install: recorded graphs, current roots, bit.lock's resolved packages
        let known: Vec<String> = edges.keys().chain(edges.values().flatten()).chain(root_votes.values().flat_map(|v| v.keys())).chain(cache_pkgs.keys()).cloned().collect();
        for (name, specs) in declared {
            if root_deps.contains_key(&name) {
                continue;
            }
            let candidates: BTreeSet<&String> = known.iter().filter(|id| parse_node_id(id).is_some_and(|(n, _)| n == name)).collect();
            let mut votes: BTreeMap<String, usize> = BTreeMap::new();
            let mut unresolved: Vec<(String, usize)> = Vec::new();
            for (spec, n) in specs {
                let Some(r) = range::Range::parse(&spec) else { continue };
                // the highest known version the declaration allows
                let best = candidates
                    .iter()
                    .filter_map(|id| parse_node_id(id).and_then(|(_, v)| crate::semver::Semver::parse(&v)).filter(|v| r.satisfies(v)).map(|v| (v, *id)))
                    .max_by(|a, b| a.0.cmp(&b.0));
                match best {
                    Some((_, id)) => *votes.entry(id.clone()).or_default() += n,
                    None => unresolved.push((spec, n)),
                }
            }
            let top_known = votes.values().copied().max().unwrap_or(0);
            let top = unresolved.iter().max_by_key(|(_, n)| *n).filter(|(_, n)| *n > top_known).map(|(spec, _)| spec.clone());
            env_own.extend(unresolved.iter().filter(|(spec, _)| Some(spec) != top.as_ref()).map(|(spec, _)| (name.clone(), spec.clone())));
            match unresolved.iter().max_by_key(|(_, n)| *n) {
                // the most declared version isn't installed or locked yet: resolved from the registry
                Some((spec, n)) if *n > top_known => {
                    root_votes.remove(&name);
                    env_wanted.push((name, spec.clone()));
                }
                _ if !votes.is_empty() => {
                    root_votes.insert(name, votes);
                }
                _ => {}
            }
        }
    }
    // the workspace policy's own dependencies are the root's (legacy: the root importer's direct dependencies):
    // a root version its range doesn't allow - what components' stored graphs vote for, a lock entry - goes, so
    // the range is resolved (e.g. a merge bumped the policy)
    for (name, range) in &root_deps {
        let Some(r) = range::Range::parse(range) else { continue };
        if let Some(votes) = root_votes.get_mut(name) {
            votes.retain(|id, _| parse_node_id(id).and_then(|(_, v)| crate::semver::Semver::parse(&v)).is_some_and(|v| r.satisfies(&v)));
            if votes.is_empty() {
                root_votes.remove(name);
            }
        }
    }
    for (name, id) in &cache_roots {
        let votes = root_votes.entry(name.clone()).or_default();
        if votes.is_empty() {
            votes.insert(id.clone(), 1);
        }
    }
    // a locked version nothing describes (a lock root without a `resolved` entry, a dependency recorded without an
    // integrity) whose copy is already here is described from it, without the registry: from the store's copy (its
    // integrity known: recorded in bit.lock), else from the `.pnpm` node an earlier install laid out - used only when
    // the registry can't be reached (offline: else its lookup fails, and the install with it)
    let mut from_install: BTreeMap<String, Vec<String>> = BTreeMap::new();
    {
        let store = Store::open().ok();
        let mut described: HashSet<String> = edges.keys().chain(cache_pkgs.keys()).map(|k| peers::split_node_id(k).0.to_string()).collect();
        let mut queue: Vec<String> = cache_roots.values().map(|id| peers::split_node_id(id).0.to_string()).collect();
        queue.extend(edges.values().flatten().map(|d| peers::split_node_id(d).0.to_string()).filter(|d| !integrity.contains_key(d)));
        queue.retain(|id| !described.contains(id));
        while let Some(id) = queue.pop() {
            if !described.insert(id.clone()) {
                continue;
            }
            // its dependencies the lock describes (left out above: nothing the lock describes reached them)
            if let Some(p) = cached["resolved"].get(id.as_str()).filter(|p| p.is_object() && !relinked_by_rule.contains(&id)) {
                adopt_locked(&id, p, &mut integrity, &mut bins, &mut foreign, &mut edges, &mut aliases, &mut peer_ranges, &mut recorded_peers);
                queue.extend(p["deps"].as_array().into_iter().flatten().filter_map(|d| d.as_str()).map(|d| peers::split_node_id(d).0.to_string()));
                cache_pkgs.insert(id, p.clone());
                continue;
            }
            let Some((name, ver)) = parse_node_id(&id).filter(|(n, v)| ws_packages.get(n).is_none_or(|c| !workspace_provides(c, v))) else { continue };
            let known = integrity.get(&id).cloned().or_else(|| cached["integrity"][id.as_str()].as_str().map(String::from));
            let Some((manifest, deps)) = describe_installed(&nm_dir, store.as_ref(), known.as_deref(), &name, &ver) else { continue };
            queue.extend(deps.iter().cloned());
            let Some(i) = known else {
                from_install.insert(id, deps);
                continue;
            };
            let has_bin = !manifest["bin"].is_null() && manifest["bin"] != json!({});
            let mut v = json!({ "integrity": i, "deps": deps, "hasBin": has_bin });
            // a copy laid out without one of its dependencies (an install that couldn't resolve it) describes it
            // incompletely: left to the registry, which resolves it again with every dependency
            if !missing_dependencies(&manifest, &v).is_empty() {
                continue;
            }
            record_peers(&mut v, &manifest);
            for k in ["os", "cpu", "libc"] {
                if !manifest[k].is_null() {
                    v[k] = manifest[k].clone();
                }
            }
            adopt_locked(&id, &v, &mut integrity, &mut bins, &mut foreign, &mut edges, &mut aliases, &mut peer_ranges, &mut recorded_peers);
            cache_pkgs.insert(id, v);
            lock_changed = true;
        }
    }
    // aspects: one copy per workspace (aspects.rs) - before anything is wanted, so no other version of one is resolved
    let aspect_detector = aspects::Detector::new();
    let aspect_exempt: HashSet<String> = env_versions
        .iter()
        .map(|(p, _)| p.clone())
        .chain(env_pkgs.keys().cloned())
        .chain([BIT_RUNTIME.to_string(), "@teambit/harmony".to_string(), "@teambit/legacy".to_string()])
        .collect();
    let mut aspect_rule = aspect_rule_for(ws, &aspect_detector, &comps, &status_report, &edges, &root_votes, &integrity, &foreign, &root_deps, &aspect_exempt);
    {
        let applied = aspects::apply(&aspect_rule, &mut edges, &mut root_votes, &mut graphs, &mut cache_pkgs, &mut cache_roots);
        lock_changed |= applied.lock_changed;
        report.aspects_deduped.extend(applied.collapsed);
    }
    // a lock root whose dependencies nothing records - no stored graph describes it, bit.lock has no `resolved`
    // entry (a lock written before its subtree was recorded): resolved again at its locked version, else it would
    // be installed without its dependencies. Roots a graph or the lock describes are left as they are
    let described: HashSet<&str> = edges.keys().map(|k| peers::split_node_id(k).0).chain(cache_pkgs.keys().map(|k| peers::split_node_id(k).0)).collect();
    let undescribed: Vec<(String, String)> = cache_roots
        .iter()
        .filter(|(name, id)| !described.contains(peers::split_node_id(id).0) && root_votes.get(*name).is_some_and(|v| v.len() == 1 && v.contains_key(*id)))
        .filter_map(|(name, id)| parse_node_id(peers::split_node_id(id).0).map(|(_, v)| (name.clone(), v)))
        .collect();
    for (name, _) in &undescribed {
        root_votes.remove(name);
    }
    let known: Vec<&String> = edges.keys().chain(edges.values().flatten()).chain(root_votes.values().flat_map(|v| v.keys())).collect();
    let (mut wanted, missing_by_comp, mut own_extras) = wanted_packages(&status_report, &comps, &root_votes, &ws_packages, &root_deps, &known, &legacy_root_ranges, &repo_locks::versions(&ws.root));
    for w in env_own {
        if !wanted.contains(&w) {
            wanted.push(w.clone());
        }
        own_extras.insert(w);
    }
    for (name, ver) in &undescribed {
        match wanted.iter_mut().find(|(n, _)| n == name) {
            Some(w) => w.1 = ver.clone(),
            None => wanted.push((name.clone(), ver.clone())),
        }
    }
    // an env version no installed node provides: resolved too (not for the root - its version stays)
    for (pkg, ver) in &env_versions {
        let at = format!("{pkg}@{ver}");
        let installed = known.iter().any(|id| **id == at || id.starts_with(&format!("{at}(")));
        // (the root's own version, when nothing has one yet, is wanted below with the root's - not when a graph already
        // provides another version: then nothing below wants it, and the env's root would have no env)
        let other_version = known.iter().any(|id| parse_node_id(id).is_some_and(|(n, _)| n == *pkg));
        let for_root = !root_votes.contains_key(pkg) && !other_version && env_pkgs.get(pkg) == Some(ver);
        if !installed && !for_root && !wanted.iter().any(|(n, r)| n == pkg && r == ver) {
            wanted.push((pkg.clone(), ver.clone()));
            own_extras.insert((pkg.clone(), ver.clone()));
        }
    }
    // the env-declared versions nothing provides yet, then the envs' own peers (legacy's mergeEnvPeersToRoot), then
    // the workspace policy's
    let mut root_wanted: Vec<(String, String)> = env_wanted.clone();
    let (env_peers, envs_unplanned) = env_peers_to_root(ws, &status_report, &comps, &ws_packages, &root_deps);
    report.envs_unplanned = envs_unplanned;
    let peers_new: Vec<(String, String)> = env_peers.into_iter().filter(|(n, _)| !root_wanted.iter().any(|(w, _)| w == n)).collect();
    // an env peer the root has at another version only because a component's peer range resolved it (to the newest it
    // allows: react 19.3.1) before the env's env.jsonc was read - a first install, which installs the env itself - is
    // the env's version (react 19.2.4), as legacy's build capsule installs it: else react-dom, which no component
    // imports, gets the env's version and react another, and React refuses to render. Never a version a snapped
    // component's graph records, nor one a component declares a range for that the env's version is outside of.
    for (name, version) in &peers_new {
        let (Some(votes), Some(v)) = (root_votes.get(name), crate::semver::Semver::parse(version)) else { continue };
        if direct_in_graph.contains(name) || votes.keys().any(|id| parse_node_id(peers::split_node_id(id).0).is_some_and(|(_, at)| at == *version)) {
            continue;
        }
        let declared = status_report.components.iter().flat_map(|st| st.issues.ordered.packages.iter()).filter(|p| p.name == *name && !p.version.is_empty());
        if declared.clone().all(|p| range::Range::parse(&p.version).is_some_and(|r| r.satisfies(&v))) {
            root_votes.remove(name);
        }
    }
    root_wanted.extend(peers_new);
    root_wanted.extend(root_deps.iter().map(|(n, r)| (n.clone(), r.clone())));
    // (a component's own config pin is its own: on a first install, with no root version yet, it's resolved next to
    // the policy's, for that component's node_modules)
    let config_pins: HashSet<(String, String)> = own_ranges(&status_report, &comps, &ws_packages, &root_deps).into_iter().map(|(_, n, raw, _)| (n, raw)).collect();
    for (name, range) in &root_wanted {
        if root_votes.contains_key(name) {
            continue;
        }
        // the policy's range, over a version components want (legacy: the policy sets it for all)
        match wanted.iter_mut().find(|(n, _)| n == name) {
            Some(w) if w.1 != *range && config_pins.contains(&(name.clone(), w.1.clone())) => {
                own_extras.insert((name.clone(), w.1.clone()));
                wanted.push((name.clone(), range.clone()));
            }
            Some(w) => w.1 = range.clone(),
            None => wanted.push((name.clone(), range.clone())),
        }
    }
    // envs nothing provides yet (no version of the package anywhere in the install)
    let provided: HashSet<String> = edges.keys().chain(edges.values().flatten()).filter_map(|id| parse_node_id(id).map(|(n, _)| n)).collect();
    for (name, ver) in &env_pkgs {
        // (another version of the env, wanted above for the components on it, isn't the root's: this one still is)
        if !root_votes.contains_key(name) && !provided.contains(name) && !wanted.iter().any(|(n, r)| n == name && !own_extras.contains(&(n.clone(), r.clone()))) {
            wanted.push((name.clone(), ver.clone()));
        }
    }
    // Bit's own @teambit/legacy (and @teambit/harmony, unless the policy pins it) is never resolved for a component that
    // declares it (Bit's repository's teambit.harmony/bit records @teambit/legacy 2.1.0): legacy drops it from every
    // component's manifest (WorkspaceManifestFactory) and overrides both to "-" (removedCoreDependencyOverrides), and
    // the runtime's copies are linked at the root
    if !full_runtime() && !is_bitx_tool_install(&ws.root) {
        let forced = ws.config()?.is_some_and(|c| harmony_in_policy(&c));
        wanted.retain(|(name, _)| !bit_owns_root(name, forced));
    }
    // Bit's framework, for components built on it (aspects, Bit envs): they use its core aspects without
    // declaring them, so the workspace gets a pinned runtime like any dependency (no global bit needed)
    let needs_runtime = comps.iter().any(|c| c.version.as_ref().and_then(|v| v.env()).is_some_and(|e| uses_bit_framework(&e)))
        || unsnapped_envs.iter().any(|e| uses_bit_framework(e))
        // a capsule install (bitx sign): every component gets them, as legacy links Bit's core aspects into each
        // capsule (a node component importing `@teambit/component` compiles there, and its schema resolves it)
        || capsule_install();
    if needs_runtime && full_runtime() && !root_votes.contains_key(BIT_RUNTIME) {
        wanted.push((BIT_RUNTIME.to_string(), bit_runtime_version()));
    }
    // likewise a package the plan reaches only as some package's dependency, with nothing recording its own
    // dependencies (a version an earlier resolve reused because a graph named it as a neighbour): resolved at its
    // version, for its dependencies only - not a root. Else it's installed bare and Node finds whatever is hoisted in
    // its place (execa 10 for a package declaring execa ^5, mdast-util-from-markdown 0.8 for one declaring ^2)
    let mut describe_only = undescribed_dependencies(&edges, &described, &integrity, &ws_packages);
    describe_only.retain(|d| !wanted.contains(d));
    wanted.extend(describe_only.iter().cloned());
    wanted.retain(|w| !(own_extras.contains(w) && aspect_rule.is_aspect(&w.0)));
    for (_, name, spec) in &aspect_rule.unresolved_pins {
        let w = (name.clone(), spec.clone());
        if !wanted.contains(&w) {
            wanted.push(w.clone());
        }
        own_extras.insert(w);
    }
    if frozen && !wanted.is_empty() {
        let list: Vec<String> = wanted.iter().take(8).map(|(n, r)| format!("{n}@{r}")).collect();
        bail!("bit.lock is out of date: {} package(s) would be resolved ({}{}). run bitx install and commit bit.lock", wanted.len(), list.join(", "), if wanted.len() > 8 { ", …" } else { "" });
    }
    // manifest mode: the versions this install resolves for imports nothing declared yet (written by the pass below)
    let mut resolved_now: HashMap<String, String> = HashMap::new();
    if !wanted.is_empty() {
        let t_res = Instant::now();
        let mut existing: HashMap<String, Vec<(String, String)>> = HashMap::new();
        // a lock root resolved again because nothing records its dependencies is looked up, not reused: reusing the
        // id a graph only names as a neighbour records nothing, and every install would resolve it again
        let refetch: HashSet<String> = undescribed.iter().chain(&describe_only).map(|(n, v)| format!("{n}@{v}")).collect();
        for id in edges.keys().chain(edges.values().flatten()).chain(root_votes.values().flat_map(|v| v.keys())) {
            if refetch.contains(peers::split_node_id(id).0) {
                continue;
            }
            if let Some((n, v)) = parse_node_id(id) {
                let e = existing.entry(n).or_default();
                if !e.iter().any(|(_, i)| i == id) {
                    e.push((v, id.clone()));
                }
            }
        }
        crate::progress::phase(format!("resolving {} packages from the registry", wanted.len()), 0);
        crate::progress::log(&format!("install: resolving {}", wanted.iter().take(20).map(|(n, r)| format!("{n}@{r}")).collect::<Vec<_>>().join(", ")));
        let age = age_policy(ws)?;
        let mut r = resolve::resolve(&wanted, &existing, &prefer, &regs, &Downloader::new(), &age, &overrides, &kept_roots(&root_votes))?;
        // a locked version the registry was asked to describe that an earlier install laid out: offline, that copy
        if !r.unreachable.is_empty() {
            let name_of = |f: &String| f.split(": ").next().unwrap_or_default().to_string();
            let unreachable: HashSet<String> = r.unreachable.iter().map(name_of).collect();
            let covered: Vec<String> = unreachable
                .iter()
                .filter(|n| wanted.iter().filter(|(w, _)| w == *n).all(|(w, v)| refetch.contains(&format!("{w}@{v}")) && from_install.contains_key(&format!("{w}@{v}"))))
                .cloned()
                .collect();
            let mut stack: Vec<String> = wanted.iter().filter(|(w, _)| covered.contains(w)).map(|(w, v)| format!("{w}@{v}")).collect();
            while let Some(id) = stack.pop() {
                let Some(deps) = from_install.remove(&id) else { continue };
                stack.extend(deps.iter().cloned());
                edges.entry(id.clone()).or_default().extend(deps);
                // (a lock root stays the root)
                if let Some(nv) = parse_node_id(&id).filter(|nv| undescribed.contains(nv)) {
                    root_votes.entry(nv.0).or_default().insert(id.clone(), 1);
                }
            }
            r.unreachable.retain(|f| !covered.contains(&name_of(f)));
        }
        // a registry that didn't answer (offline): nothing changes - no layout, no bit.lock - and the install fails, as
        // when a download fails; a layout without those packages would remove what the last install linked
        if !r.unreachable.is_empty() {
            report.failures.extend(r.unreachable.iter().map(|f| format!("couldn't resolve {f}")));
            report.fetch_failed = true;
            return Ok(report);
        }
        // (packages resolved only for their dependencies stay where the plan has them: not roots)
        r.picked.retain(|(n, range, _)| !describe_only.contains(&(n.clone(), range.clone())));
        // known-bad versions block before anything is linked (OSV: malicious packages + advisories)
        crate::progress::phase(format!("checking {} new packages for known issues", r.packages.len()), 0);
        // (a file remote's components are private packages: not sent to OSV)
        let osv = osv::check(&r.packages.values().filter(|p| !regs.scope_packages().owns(&p.name)).map(|p| (p.name.clone(), p.version.clone())).collect::<Vec<_>>());
        if !osv.malicious.is_empty() {
            let list: Vec<String> = osv.malicious.iter().map(|(p, ids)| format!("{p} ({})", ids.join(", "))).collect();
            bail!("refusing to install known-malicious versions: {}\nnothing was installed or recorded; pin a safe version of these packages", list.join("; "));
        }
        report.vulnerable = osv.vulnerable;
        report.osv_unavailable = osv.unavailable;
        report.held_back = r.held_back.clone();
        // packages the registry couldn't answer for: reported, the rest installed (like an unpublished version)
        report.unresolved.extend(r.failed.iter().cloned());
        report.min_release_age_hours = age.minutes / 60;
        for p in r.packages.values() {
            if let Some(m) = p.meta["peerDependencies"].as_object() {
                recorded_peers.entry(p.id.clone()).or_default().extend(m.keys().cloned());
            }
            let peers_of = required_peers(&p.meta);
            if !peers_of.is_empty() {
                peer_ranges.entry(p.id.clone()).or_insert(peers_of);
            }
            integrity.insert(p.id.clone(), p.integrity.clone());
            if p.has_bin {
                bins.insert(p.id.clone(), true);
            }
            if !platform_supported(&p.meta) {
                foreign.insert(p.id.clone());
            }
            edges.entry(p.id.clone()).or_default().extend(p.deps.iter().cloned());
            for (target, alias) in &p.aliases {
                aliases.insert((p.id.clone(), target.clone()), alias.clone());
            }
        }
        for (name, range, id) in &r.picked {
            // (a component's own range is linked in its node_modules, not the root's)
            if own_extras.contains(&(name.clone(), range.clone())) && r.picked.iter().any(|(n, rr, _)| n == name && !own_extras.contains(&(n.clone(), rr.clone()))) {
                continue;
            }
            let votes = root_votes.entry(name.clone()).or_default();
            if votes.is_empty() {
                votes.insert(id.clone(), 1);
            }
        }
        // remember the resolution: the packages the roots reach (new ones plus reused cached ones)
        for (name, range, id) in &r.picked {
            // a component's own range: its version is linked in its node_modules, the root's stays
            if own_extras.contains(&(name.clone(), range.clone())) {
                continue;
            }
            cache_roots.insert(name.clone(), id.clone());
        }
        // (a package missing a dependency that didn't resolve isn't recorded: the next install resolves it again)
        for p in r.packages.values().filter(|p| !r.incomplete.contains(&p.id)) {
            let mut v = json!({ "integrity": p.integrity, "deps": p.deps, "hasBin": p.has_bin });
            record_peers(&mut v, &p.meta);
            if !p.aliases.is_empty() {
                v["aliases"] = json!(p.aliases);
            }
            for k in ["os", "cpu", "libc"] {
                if !p.meta[k].is_null() {
                    v[k] = p.meta[k].clone();
                }
            }
            cache_pkgs.insert(p.id.clone(), v);
        }
        lock_changed = true;
        // unversioned imports get a version (written into the component's package.json by the pass below); a pnpm
        // workspace's manifests stay untouched - the imports are installed and reported
        let keep_manifests = ws.root.join("pnpm-workspace.yaml").is_file();
        for (root_dir, names) in &missing_by_comp {
            for n in names {
                let Some((_, _, id)) = r.picked.iter().find(|(pn, _, _)| pn == n) else { continue };
                let Some((_, ver)) = parse_node_id(id) else { continue };
                if keep_manifests {
                    report.undeclared.push(format!("{n}@^{ver} → {root_dir}"));
                    continue;
                }
                resolved_now.insert(n.clone(), format!("^{ver}"));
            }
        }
        report.resolved = r.packages.len();
        report.resolve_skipped = r.skipped;
        report.resolve_ms = t_res.elapsed().as_millis();
    }
    // manifest mode: each component's package.json dependency fields as its imports and its env say (see
    // workspace::manifest_deps) - not in a frozen install (CI: nothing written) nor a pnpm workspace (its manifests are
    // pnpm's: reported above)
    if ws.is_manifest_mode() && !frozen && !ws.root.join("pnpm-workspace.yaml").is_file() {
        report.added.extend(sync_manifest_deps(ws, &status_report, &comps, &resolved_now)?);
    }
    // overrides: every matching reference - in the stored graphs, bit.lock's packages, the roots - goes to
    // the override's version (or is removed); what only the replaced versions used drops out
    // name → the version a plain override gives it
    let mut override_pins: BTreeMap<String, String> = BTreeMap::new();
    if !overrides.is_empty() {
        // each override's target node: recorded in bit.lock, else the best version the install already
        // has, else resolved from the registry (and recorded)
        let mut ids_of: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for id in edges.keys().chain(edges.values().flatten()).chain(root_votes.values().flat_map(|v| v.keys())) {
            ids_of.entry(peers::split_node_id(id).0.to_string()).or_default().insert(id.clone());
        }
        for base in integrity.keys() {
            ids_of.entry(base.clone()).or_default().insert(base.clone());
        }
        // a version's complete copy: most dependencies, then the shortest id, then by name
        let best_id = |base: &str, ids_of: &BTreeMap<String, BTreeSet<String>>, edges: &BTreeMap<String, BTreeSet<String>>| -> String {
            ids_of
                .get(base)
                .and_then(|ids| ids.iter().max_by(|a, b| edges.get(*a).map_or(0, |d| d.len()).cmp(&edges.get(*b).map_or(0, |d| d.len())).then(b.len().cmp(&a.len())).then(b.cmp(a))))
                .cloned()
                .unwrap_or_else(|| base.to_string())
        };
        let mut targets: BTreeMap<String, String> = BTreeMap::new();
        let mut to_resolve: Vec<(String, String, String)> = Vec::new();
        for o in &overrides {
            let overrides::Target::Spec(spec) = &o.target else { continue };
            let Some(r) = range::Range::parse(spec) else {
                report.override_warnings.push(format!("{}: \"{spec}\" isn't a version or range", o.key));
                continue;
            };
            let fits = |id: &str| parse_node_id(id).is_some_and(|(n, v)| n == o.dep.name && crate::semver::Semver::parse(&v).is_some_and(|v| r.satisfies(&v)));
            if let Some(id) = cache_overrides.get(&o.key).filter(|id| fits(id) && integrity.contains_key(peers::split_node_id(id).0)) {
                targets.insert(o.key.clone(), best_id(peers::split_node_id(id).0, &ids_of, &edges));
                continue;
            }
            let versions: Vec<String> = ids_of.keys().filter_map(|b| parse_node_id(b).filter(|(n, _)| *n == o.dep.name).map(|(_, v)| v)).filter(|v| integrity.contains_key(&format!("{}@{v}", o.dep.name))).collect();
            match r.max_satisfying(versions.iter().map(String::as_str)) {
                Some(v) => {
                    targets.insert(o.key.clone(), best_id(&format!("{}@{v}", o.dep.name), &ids_of, &edges));
                }
                None => to_resolve.push((o.key.clone(), o.dep.name.clone(), spec.clone())),
            }
        }
        if !to_resolve.is_empty() {
            if frozen {
                bail!("bit.lock is out of date: overrides need versions it doesn't have ({}). run bitx install and commit bit.lock", to_resolve.iter().map(|(k, _, s)| format!("{k} → {s}")).collect::<Vec<_>>().join(", "));
            }
            let wanted: Vec<(String, String)> = to_resolve.iter().map(|(_, n, s)| (n.clone(), s.clone())).collect();
            let mut existing: HashMap<String, Vec<(String, String)>> = HashMap::new();
            for (base, ids) in &ids_of {
                if let Some((n, v)) = parse_node_id(base) {
                    existing.entry(n).or_default().extend(ids.iter().map(|id| (v.clone(), id.clone())));
                }
            }
            crate::progress::phase(format!("resolving {} overrides from the registry", wanted.len()), 0);
            let r = resolve::resolve(&wanted, &existing, &prefer, &regs, &Downloader::new(), &age_policy(ws)?, &overrides, &kept_roots(&root_votes))?;
            // (a registry that didn't answer: nothing changes, as below)
            if !r.unreachable.is_empty() {
                report.failures.extend(r.unreachable.iter().map(|f| format!("couldn't resolve {f}")));
                report.fetch_failed = true;
                return Ok(report);
            }
            for p in r.packages.values() {
                if let Some(m) = p.meta["peerDependencies"].as_object() {
                    recorded_peers.entry(p.id.clone()).or_default().extend(m.keys().cloned());
                }
                let peers_of = required_peers(&p.meta);
                if !peers_of.is_empty() {
                    peer_ranges.entry(p.id.clone()).or_insert(peers_of);
                }
                integrity.insert(p.id.clone(), p.integrity.clone());
                if p.has_bin {
                    bins.insert(p.id.clone(), true);
                }
                if !platform_supported(&p.meta) {
                    foreign.insert(p.id.clone());
                }
                edges.entry(p.id.clone()).or_default().extend(p.deps.iter().cloned());
                for (target, alias) in &p.aliases {
                    aliases.insert((p.id.clone(), target.clone()), alias.clone());
                }
                let mut v = json!({ "integrity": p.integrity, "deps": p.deps, "hasBin": p.has_bin });
                record_peers(&mut v, &p.meta);
                if !p.aliases.is_empty() {
                    v["aliases"] = json!(p.aliases);
                }
                for k in ["os", "cpu", "libc"] {
                    if !p.meta[k].is_null() {
                        v[k] = p.meta[k].clone();
                    }
                }
                if !r.incomplete.contains(&p.id) {
                    cache_pkgs.insert(p.id.clone(), v);
                }
            }
            report.unresolved.extend(r.failed.iter().filter(|f| !report.unresolved.contains(f)).cloned().collect::<Vec<_>>());
            for (key, name, spec) in &to_resolve {
                if let Some((_, _, id)) = r.picked.iter().find(|(n, s, _)| n == name && s == spec) {
                    targets.insert(key.clone(), id.clone());
                }
            }
            lock_changed = true;
        }
        // a plain override (`"@types/react": "^18.0.0"`) is the workspace's one version of that package, peers included
        for o in overrides.iter().filter(|o| o.parent.is_none() && o.dep.range.is_none()) {
            if let Some((_, v)) = targets.get(&o.key).and_then(|id| parse_node_id(peers::split_node_id(id).0)) {
                override_pins.insert(o.dep.name.clone(), v);
            }
        }
        let recorded: BTreeMap<String, String> = targets.iter().map(|(k, id)| (k.clone(), peers::split_node_id(id).0.to_string())).collect();
        if recorded != cache_overrides {
            cache_overrides = recorded;
            lock_changed = true;
        }

        // the rewrite: a reference → the target node, or None (removed)
        let lookup = |dependent: Option<&str>, name: &str, ver: &str| {
            let dependent = dependent.and_then(parse_node_id);
            overrides::find(&overrides, dependent.as_ref().map(|(n, v)| (n.as_str(), v.as_str())), name, ver).cloned()
        };
        // peer suffixes follow too: `x@1(react@19.1.0)` → `x@1(react@18.3.1)`
        let with_groups = |id: &str| -> String {
            let (base, groups) = peers::split_node_id(id);
            let mut out = base.to_string();
            for g in groups {
                let gb = peers::split_node_id(g).0;
                match parse_node_id(gb).and_then(|(n, v)| lookup(Some(base), &n, &v)) {
                    Some(o) => match &o.target {
                        overrides::Target::Remove => {}
                        overrides::Target::Spec(_) => out.push_str(&format!("({})", targets.get(&o.key).map(|t| peers::split_node_id(t).0).unwrap_or(gb))),
                    },
                    None => out.push_str(&format!("({g})")),
                }
            }
            out
        };
        let overridden: std::sync::Mutex<BTreeSet<(String, Option<String>)>> = std::sync::Mutex::new(BTreeSet::new());
        let rewrite = |dependent: Option<&str>, dep: &str| -> Option<String> {
            let Some((name, ver)) = parse_node_id(dep) else { return Some(dep.to_string()) };
            let Some(o) = lookup(dependent, &name, &ver) else { return Some(with_groups(dep)) };
            match &o.target {
                overrides::Target::Remove => {
                    overridden.lock().unwrap().insert((peers::split_node_id(dep).0.to_string(), None));
                    None
                }
                overrides::Target::Spec(_) => match targets.get(&o.key) {
                    Some(t) if peers::split_node_id(t).0 != peers::split_node_id(dep).0 => {
                        overridden.lock().unwrap().insert((peers::split_node_id(dep).0.to_string(), Some(peers::split_node_id(t).0.to_string())));
                        Some(t.clone())
                    }
                    _ => Some(with_groups(dep)),
                },
            }
        };
        let reachable = |edges: &BTreeMap<String, BTreeSet<String>>, votes: &BTreeMap<String, BTreeMap<String, usize>>| -> HashSet<String> {
            let mut seen: HashSet<String> = HashSet::new();
            let mut stack: Vec<&String> = votes.values().flat_map(|v| v.keys()).collect();
            while let Some(id) = stack.pop() {
                if seen.insert(id.clone()) {
                    stack.extend(edges.get(id).into_iter().flatten());
                }
            }
            seen
        };
        let before = reachable(&edges, &root_votes);
        let mut new_edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (id, deps) in &edges {
            let new_id = with_groups(id);
            let new_deps: Vec<String> = deps.iter().filter_map(|d| rewrite(Some(id), d)).filter(|d| *d != new_id).collect();
            new_edges.entry(new_id).or_default().extend(new_deps);
        }
        let mut new_votes: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
        for votes in root_votes.values() {
            for (id, n) in votes {
                if let Some(new_id) = rewrite(None, id) {
                    if let Some((name, _)) = parse_node_id(&new_id) {
                        *new_votes.entry(name).or_default().entry(new_id).or_default() += n;
                    }
                }
            }
        }
        for (_, g) in graphs.iter_mut() {
            for e in g["edges"].as_array_mut().into_iter().flatten() {
                let id = e["id"].as_str().unwrap_or(".").to_string();
                let dependent = (id != ".").then_some(id.as_str());
                if let Some(nbs) = e["neighbours"].as_array_mut() {
                    nbs.retain_mut(|n| match n["id"].as_str().map(|d| rewrite(dependent, d)) {
                        Some(Some(new)) => {
                            n["id"] = Value::String(new);
                            true
                        }
                        Some(None) => false,
                        None => true,
                    });
                }
                if id != "." {
                    e["id"] = Value::String(with_groups(&id));
                }
            }
        }
        let after = reachable(&new_edges, &new_votes);
        new_edges.retain(|id, _| after.contains(id) || !before.contains(id));
        edges = new_edges;
        root_votes = new_votes;
        // bit.lock's own records too (a lock resolved before the override, or by a bitx that applied overrides to the
        // stored graphs only): the dependencies each resolved package lists, and the roots; what only the replaced
        // versions reached drops out
        let lock_ref = |dependent: Option<&str>, d: &str| rewrite(dependent, d).map(|t| peers::split_node_id(&t).0.to_string());
        let lock_reach = |pkgs: &BTreeMap<String, Value>, start: Vec<String>| -> HashSet<String> {
            let mut seen: HashSet<String> = HashSet::new();
            let mut stack = start;
            while let Some(id) = stack.pop() {
                if seen.insert(id.clone()) {
                    stack.extend(pkgs.get(&id).and_then(|p| p["deps"].as_array()).into_iter().flatten().filter_map(|d| d.as_str().map(String::from)));
                }
            }
            seen
        };
        let referenced: HashSet<String> = cache_pkgs.values().flat_map(|p| p["deps"].as_array().into_iter().flatten().filter_map(|d| d.as_str().map(String::from))).collect();
        // (entries nothing references: env versions, components' own copies)
        let sources: Vec<String> = cache_pkgs.keys().filter(|id| !referenced.contains(*id)).cloned().collect();
        let lock_before = lock_reach(&cache_pkgs, cache_roots.values().chain(cache_overrides.values()).chain(sources.iter()).cloned().collect());
        for (id, p) in cache_pkgs.iter_mut() {
            let Some(deps) = p["deps"].as_array() else { continue };
            let mut new: Vec<String> = Vec::new();
            for d in deps.iter().filter_map(|d| d.as_str()) {
                if let Some(t) = lock_ref(Some(id), d).filter(|t| t != id && !new.contains(t)) {
                    new.push(t);
                }
            }
            if deps.iter().filter_map(|d| d.as_str()).ne(new.iter().map(String::as_str)) {
                p["deps"] = json!(new);
                lock_changed = true;
            }
        }
        let roots_before = cache_roots.clone();
        cache_roots = cache_roots.into_iter().filter_map(|(name, id)| lock_ref(None, &id).map(|t| (name, t))).collect();
        lock_changed |= roots_before != cache_roots;
        let kept_sources = sources.iter().filter(|id| lock_ref(None, id).as_deref() == Some(id.as_str())).cloned();
        let lock_after = lock_reach(&cache_pkgs, cache_roots.values().chain(cache_overrides.values()).cloned().chain(kept_sources).collect());
        let before_len = cache_pkgs.len();
        cache_pkgs.retain(|id, _| !lock_before.contains(id) || lock_after.contains(id));
        lock_changed |= cache_pkgs.len() != before_len;
        report.overridden = overridden.into_inner().unwrap_or_default().into_iter().collect();
    }
    // aspects again, with what resolution and the overrides added (a new dependency on another version of one)
    aspect_rule = aspect_rule_for(ws, &aspect_detector, &comps, &status_report, &edges, &root_votes, &integrity, &foreign, &root_deps, &aspect_exempt);
    report.aspects_unplanned = aspect_rule.undecided;
    let (app_nodes, app_links) = {
        let applied = aspects::apply(&aspect_rule, &mut edges, &mut root_votes, &mut graphs, &mut cache_pkgs, &mut cache_roots);
        lock_changed |= applied.lock_changed;
        report.aspects_deduped.extend(applied.collapsed);
        report.aspects_deduped.sort();
        report.aspects_deduped.dedup();
        (applied.app_nodes, applied.app_links)
    };
    let nm_for_envs = ws.root.join("node_modules");
    // peers and @types: one version for the whole workspace (constraints: envs' env.jsonc supportedRange,
    // workspace pins), packages peer-depending on them rewritten to that one copy; conflicts reported
    crate::progress::phase("resolving peers for the workspace", 0);
    let peer_plan = {
        let mut constraints = peers::Constraints::new();
        let mut peer_names: BTreeSet<String> = BTreeSet::new();
        let mut envs: BTreeSet<(String, String)> = BTreeSet::new();
        // how many components each env speaks for: when envs disagree, the ones most of the workspace uses win
        let mut env_users: HashMap<(String, String), usize> = HashMap::new();
        for c in &comps {
            if let Some(v) = &c.version {
                if let Some(e) = env_with_version(v).or_else(|| v.env().map(|e| (e.split('@').next().unwrap_or(&e).to_string(), String::new()))) {
                    *env_users.entry(e.clone()).or_default() += 1;
                    envs.insert(e);
                }
            }
        }
        let mut weights: HashMap<String, usize> = HashMap::new();
        for (env, ver) in &envs {
            let Some(policy) = env_peer_policy(ws, &nm_for_envs, env, ver, &integrity) else { continue };
            for p in policy["peers"].as_array().into_iter().flatten() {
                let (Some(name), Some(range)) = (p["name"].as_str(), p["supportedRange"].as_str().or(p["version"].as_str())) else { continue };
                peer_names.insert(name.to_string());
                let who = format!("env {env}{}", if ver.is_empty() { String::new() } else { format!("@{ver}") });
                weights.insert(who.clone(), env_users.get(&(env.clone(), ver.clone())).copied().unwrap_or(1));
                constraints.entry(name.to_string()).or_default().push((who, range.to_string()));
            }
        }
        // installed versions; peer names also come from packages' peer suffixes, and every @types package
        // installed versions and how much the workspace uses each (every reference: dependency edges and
        // peer suffixes). One workspace version for what envs declare as peers, and every @types package;
        // other peer-dependencies (typescript, eslint, webpack…) can differ per env and keep their own
        let mut available: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
        let count = |id: &str, available: &mut BTreeMap<String, BTreeMap<String, usize>>| {
            let (base, groups) = peers::split_node_id(id);
            if let Some((n, v)) = parse_node_id(base) {
                *available.entry(n).or_default().entry(v).or_default() += 1;
            }
            for g in groups {
                if let Some((n, v)) = parse_node_id(peers::split_node_id(g).0) {
                    *available.entry(n).or_default().entry(v).or_default() += 1;
                }
            }
        };
        for (id, deps) in &edges {
            count(id, &mut available);
            for d in deps {
                count(d, &mut available);
            }
        }
        for v in root_votes.values() {
            for (id, n) in v {
                for _ in 0..(*n).min(1000) {
                    count(id, &mut available);
                }
            }
        }
        peer_names.extend(available.keys().filter(|n| n.starts_with("@types/")).cloned());
        // what components themselves declare for those packages (bit-cloud's react-dom@18.3.1)
        {
            let ids: HashSet<&ComponentId> = comps.iter().map(|c| &c.id).collect();
            for st in status_report.components.iter().filter(|st| ids.contains(&st.id)) {
                for p in &st.issues.ordered.packages {
                    // an env's broad peer ranges don't constrain (react-dom), but the @types it declares do: they're
                    // the versions its tester and code are written against (legacy's root has them) - and so do the
                    // dev tools it gives its components (vitest 3.2.4, vite ^6.2.6): legacy's root takes the version
                    // most components have, so 88 components on vitest 3 outvote old packages' references to vitest 2
                    if peer_names.contains(&p.name) && !p.version.is_empty() && (p.source != "env" || p.lifecycle != "peer" || p.name.starts_with("@types/")) {
                        constraints.entry(p.name.clone()).or_default().push((st.id.to_string(), p.version.clone()));
                    }
                }
            }
        }
        // overrides win over everything: every reference to the package already is the override's version
        for (name, v) in &override_pins {
            if peer_names.contains(name) {
                constraints.entry(name.clone()).or_default().push(("workspace.jsonc".into(), v.clone()));
            }
        }
        // workspace pins (dependency-resolver policy) win
        if let Some(cfg) = ws.config()? {
            let policy = &cfg["teambit.dependencies/dependency-resolver"]["policy"];
            for key in ["peerDependencies", "dependencies", "devDependencies"] {
                for (name, range) in policy[key].as_object().into_iter().flatten() {
                    if peer_names.contains(name) {
                        if let Some(r) = range.as_str().or(range["version"].as_str()) {
                            constraints.entry(name.clone()).or_default().push(("workspace.jsonc".into(), r.to_string()));
                        }
                    }
                }
            }
        }
        peer_names.retain(|n| !ws_packages.contains_key(n) && !aspect_rule.is_aspect(n));
        peers::plan_weighted(&peer_names, &constraints, &available, &peer_ranges, &weights)
    };
    report.peers_chosen = peer_plan.chosen.clone();
    if plan_only {
        return Ok(report);
    }
    // components' own declared versions (their config's or their env's - not a peer they take from the workspace), and
    // the peer versions they pin that the workspace version doesn't satisfy: those stay (in that component's
    // node_modules), as pnpm installs a component importer's own dependency - packages' peers still converge. (An env's
    // @types/node 12.20.4 is the component's, though jest-tester's peer @types/node is 22.10.5 workspace-wide.)
    let explicit_pins: HashMap<(ComponentId, String), String> = status_report
        .components
        .iter()
        .flat_map(|st| st.issues.ordered.packages.iter().filter(|p| p.lifecycle != "peer" && !p.version.is_empty()).map(move |p| ((st.id.clone(), p.name.clone()), p.version.clone())))
        .collect();
    let mut pinned_exceptions: HashMap<(ComponentId, String), String> = HashMap::new();
    for (cid, g) in &graphs {
        for raw in g["edges"].as_array().into_iter().flatten().filter(|e| e["id"] == ".").flat_map(|e| e["neighbours"].as_array().into_iter().flatten().filter_map(|n| n["id"].as_str())) {
            let Some((name, ver)) = parse_node_id(peers::split_node_id(raw).0) else { continue };
            let (Some(ws_ver), Some(pin)) = (peer_plan.chosen.get(&name), explicit_pins.get(&(cid.clone(), name.clone()))) else { continue };
            let Some(r) = range::Range::parse(pin) else { continue };
            let excluded = crate::semver::Semver::parse(ws_ver).is_none_or(|v| !r.satisfies(&v));
            if excluded && crate::semver::Semver::parse(&ver).is_some_and(|v| r.satisfies(&v)) {
                pinned_exceptions.insert((cid.clone(), name), peers::canonical_id(raw, &peer_plan.chosen));
            }
        }
    }
    let mut exception_ids: HashSet<String> = pinned_exceptions.values().cloned().collect();
    // (an app's own context keeps its variants)
    exception_ids.extend(app_nodes.iter().cloned());
    // ...and a component's own declared version of a peer its stored graph doesn't record (an env's @types/node
    // 12.20.4, the workspace's 22.10.5): the newest version the range allows stays, for its node_modules
    for (_, name, _, r) in own_ranges(&status_report, &comps, &ws_packages, &root_deps) {
        if aspect_rule.is_aspect(&name) {
            continue;
        }
        if peer_plan.chosen.get(&name).and_then(|v| crate::semver::Semver::parse(v)).is_none_or(|v| r.satisfies(&v)) {
            continue;
        }
        let newest = edges
            .keys()
            .filter(|id| peers::split_node_id(id).1.is_empty())
            .filter_map(|id| parse_node_id(id).filter(|(n, _)| *n == name).and_then(|(_, v)| crate::semver::Semver::parse(&v).filter(|s| r.satisfies(s))).map(|s| (s, id)))
            .max_by(|a, b| a.0.cmp(&b.0));
        if let Some((_, id)) = newest {
            exception_ids.insert(id.clone());
        }
    }
    if !peer_plan.chosen.is_empty() {
        // exceptions keep their own version (their peers still converge)
        // the workspace versions a package's peers converge to: those its declared ranges accept
        // (@rspack/dev-server@2.2.0's "@rspack/core": "^2.0.0" keeps its core 2.x when the workspace chose 1.7.11)
        let chosen_for = |id: &str| -> std::borrow::Cow<'_, BTreeMap<String, String>> {
            let base = peers::split_node_id(id).0;
            let Some(ranges) = peer_ranges.get(base) else { return std::borrow::Cow::Borrowed(&peer_plan.chosen) };
            let rejected: Vec<&String> = ranges
                .iter()
                .filter(|(q, r)| peer_plan.chosen.get(q).and_then(|v| crate::semver::Semver::parse(v)).is_some_and(|v| range::Range::parse(r).is_some_and(|rr| !rr.satisfies(&v))))
                .map(|(q, _)| q)
                .collect();
            if rejected.is_empty() {
                return std::borrow::Cow::Borrowed(&peer_plan.chosen);
            }
            let mut m = peer_plan.chosen.clone();
            for q in rejected {
                m.remove(q);
            }
            std::borrow::Cow::Owned(m)
        };
        let canon = |id: &str| {
            let chosen = chosen_for(id);
            let suffix_only = peers::canonical_id(id, &chosen);
            if exception_ids.contains(&suffix_only) { suffix_only } else { canonical_full(id, &chosen) }
        };
        // only a peer reference converges to the workspace version: a package's regular dependency keeps
        // the version it resolved to (`"@testing-library/jest-dom": "5.16.5"` stays 5.16.5)
        let peer_names = |id: &str| -> HashSet<String> {
            recorded_peers.get(id).cloned().unwrap_or_default()
        };
        // ...except a workspace singleton (an env's peer marked workspaceSingleton: webpack, react): one version
        // for every package that uses it, like legacy's install - two webpacks in one build mix their parsers
        let singletons: HashSet<String> = status_report
            .components
            .iter()
            .flat_map(|st| st.issues.ordered.policy.iter())
            .filter(|p| p.value.as_ref().is_some_and(|v| v["workspaceSingleton"] == true))
            .map(|p| p.name.clone())
            .collect();
        // ...and a regular dependency whose declared range allows the workspace's version (`"webpack": "^5.88.2"`
        // with 5.109.2 chosen): an older graph recorded another version, the range never asked for it
        let manifest_store = Store::open().ok();
        let manifests: std::sync::Mutex<HashMap<String, Option<Value>>> = std::sync::Mutex::new(HashMap::new());
        // (a graph that recorded no peer context lists a declared peer as a plain dependency: the manifest says
        // `"peerDependencies": {"webpack": "^5.20.0"}`, so it's the workspace's webpack all the same)
        let range_allows_chosen = |dependent: &str, name: &str| -> bool {
            let Some(chosen) = peer_plan.chosen.get(name).and_then(|v| crate::semver::Semver::parse(v)) else { return false };
            let base = peers::split_node_id(dependent).0.to_string();
            let manifest = manifests
                .lock()
                .unwrap()
                .entry(base.clone())
                .or_insert_with(|| {
                    let st = manifest_store.as_ref()?;
                    let i = integrity.get(&base)?;
                    st.has(i).then(|| st.path_for(i).ok()).flatten().and_then(|d| fs::read(d.join("package.json")).ok()).and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                })
                .clone();
            let Some(m) = manifest else { return false };
            if m["peerDependencies"].get(name).is_some() {
                return true;
            }
            let spec = m["dependencies"][name].as_str().or_else(|| m["optionalDependencies"][name].as_str());
            match spec {
                Some(spec) => range::Range::parse(spec).is_some_and(|r| r.satisfies(&chosen)),
                // a capsule install (bitx sign): not declared at all (design.themes.base-theme's @types/react), the
                // graph took it from the developer's workspace - the capsule resolves it from its root
                None => capsule_install(),
            }
        };
        let peer_cache: std::sync::Mutex<HashMap<String, HashSet<String>>> = std::sync::Mutex::new(HashMap::new());
        let is_peer_ref = |dependent: &str, dep: &str| -> bool {
            let Some((name, _)) = parse_node_id(dep) else { return false };
            if !peer_plan.chosen.contains_key(&name) || singletons.contains(&name) || range_allows_chosen(dependent, &name) {
                return true;
            }
            let base = peers::split_node_id(dependent).0.to_string();
            let mut cache = peer_cache.lock().unwrap();
            let names = cache.entry(base.clone()).or_insert_with(|| {
                let mut n = peer_names(&base);
                n.extend(peers::split_node_id(dependent).1.iter().filter_map(|g| parse_node_id(g).map(|(n, _)| n)));
                n
            });
            names.contains(&name)
        };
        // a peer reference the package's range rejects the workspace version for keeps its own version
        let peer_fits = |dependent: &str, dep: &str| -> bool { parse_node_id(dep).is_none_or(|(name, _)| chosen_for(dependent).contains_key(&name) || !peer_plan.chosen.contains_key(&name)) };
        // versions some package depends on regularly - or as a peer whose range rejects the workspace version
        // (vitest-tester's `"vitest": "^2.0.4"` with vitest 3 chosen keeps vitest 2): they stay, next to the workspace
        // version, with their own dependencies - else the reference points at a node whose edges went to the
        // workspace version, laid out without its dependencies (vitest 2 finding a hoisted execa 2)
        let mut kept: HashSet<String> = HashSet::new();
        for (old, deps) in &edges {
            for d in deps {
                if !is_peer_ref(old, d) || !peer_fits(old, d) {
                    kept.insert(peers::split_node_id(d).0.to_string());
                }
            }
        }
        let canon_node = |id: &str| -> String {
            if kept.contains(peers::split_node_id(id).0) { peers::canonical_id(id, &chosen_for(id)) } else { canon(id) }
        };
        let before: BTreeSet<String> = edges.keys().cloned().collect();
        let mut new_edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (old, deps) in &edges {
            let new = canon_node(old);
            let entry = new_edges.entry(new.clone()).or_default();
            // a node remapped to another version of a peer keeps that version's own dependencies only
            let same_version = parse_node_id(peers::split_node_id(old).0) == parse_node_id(peers::split_node_id(&new).0);
            if same_version {
                entry.extend(
                    deps.iter()
                        .map(|d| match (is_peer_ref(old, d), peer_fits(old, d)) {
                            (true, true) => canon(d),
                            (true, false) => peers::canonical_id(d, &chosen_for(d)),
                            _ => canon_node(d),
                        })
                        .filter(|d| *d != new),
                );
            }
        }
        for id in &exception_ids {
            new_edges.entry(id.clone()).or_default();
        }
        // a reference without dependencies (a graph that recorded no peer context) goes to the complete
        // copy of the same version, when there is one
        let mut richest: BTreeMap<String, (usize, String)> = BTreeMap::new();
        for (id, deps) in &new_edges {
            let base = peers::split_node_id(id).0.to_string();
            let e = richest.entry(base).or_insert((0, id.clone()));
            // most dependencies, then the shortest id, then the first by name: the same choice every run
            if deps.len() > e.0 || (deps.len() == e.0 && (id.len() < e.1.len() || (id.len() == e.1.len() && *id < e.1))) {
                *e = (deps.len(), id.clone());
            }
        }
        let redirect: HashMap<String, String> = new_edges
            .iter()
            .filter(|(_, deps)| deps.is_empty())
            .filter_map(|(id, _)| {
                let (n, best) = richest.get(peers::split_node_id(id).0)?;
                (*n > 0 && best != id).then(|| (id.clone(), best.clone()))
            })
            .collect();
        if !redirect.is_empty() {
            new_edges.retain(|id, _| !redirect.contains_key(id));
            for deps in new_edges.values_mut() {
                let moved: Vec<String> = deps.iter().filter(|d| redirect.contains_key(*d)).cloned().collect();
                for d in moved {
                    deps.remove(&d);
                    deps.insert(redirect[&d].clone());
                }
            }
        }
        edges = new_edges;
        let mut votes: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
        for (name, v) in &root_votes {
            let m = votes.entry(name.clone()).or_default();
            for (id, n) in v {
                *m.entry(canon(id)).or_default() += n;
            }
        }
        for v in votes.values_mut() {
            let moved: Vec<(String, usize)> = v.iter().filter(|(id, _)| redirect.contains_key(*id)).map(|(id, n)| (id.clone(), *n)).collect();
            for (id, n) in moved {
                v.remove(&id);
                *v.entry(redirect[&id].clone()).or_default() += n;
            }
        }
        root_votes = votes;
        for (name, ver) in &peer_plan.chosen {
            let plain = format!("{name}@{ver}");
            // the complete copy (most dependencies), then the shortest id
            let id = edges
                .iter()
                .filter(|(k, _)| peers::split_node_id(k).0 == plain)
                .max_by(|a, b| a.1.len().cmp(&b.1.len()).then(b.0.len().cmp(&a.0.len())).then(b.0.cmp(a.0)))
                .map(|(k, _)| k.clone())
                .unwrap_or(plain);
            root_votes.insert(name.clone(), BTreeMap::from([(id, usize::MAX / 2)]));
        }
        report.peers = peer_plan.chosen.len();
        report.peer_variants_collapsed = before.len().saturating_sub(edges.len());
        report.peer_conflicts = peer_plan.conflicts.clone();
    }
    // the runtime's core aspects at the root, where envs and aspects require them from
    if let Some(bit_id) = root_votes.get(BIT_RUNTIME).and_then(top_vote).map(|(id, _)| id.clone()) {
        let deps: Vec<String> = edges.get(&bit_id).map(|e| e.iter().cloned().collect()).unwrap_or_default();
        let core: HashSet<&str> = crate::deps::core_aspects::CORE_ASPECT_PACKAGES.iter().copied().chain(["@teambit/harmony", "@teambit/legacy"]).collect();
        for dep in deps {
            if let Some((name, _)) = parse_node_id(&dep) {
                if core.contains(name.as_str()) && !ws_packages.contains_key(&name) {
                    root_votes.insert(name, BTreeMap::from([(dep.clone(), usize::MAX / 2)]));
                    report.core_aspects += 1;
                }
            }
        }
    }
    // a declared peer the workspace root has resolves to the root's version (Bit's pnpm runs with
    // resolvePeersFromWorkspaceRoot): `html-webpack-plugin@5.3.2` gets the workspace's webpack 5.108.4, not the
    // 5.97.1 another graph recorded - two webpacks in one build ("The 'compilation' argument must be an
    // instance of Compilation")
    {
        let root_version = |votes: &BTreeMap<String, BTreeMap<String, usize>>, q: &str| -> Option<String> {
            votes.get(q).and_then(top_vote).map(|(id, _)| id.clone())
        };
        let mut renamed: HashMap<String, String> = HashMap::new();
        let mut rewired: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (id, deps) in &edges {
            let (base, groups) = peers::split_node_id(id);
            let Some(needed) = peer_ranges.get(base) else { continue };
            let mut new_deps = deps.clone();
            let mut new_groups: BTreeSet<String> = groups.iter().map(|g| g.to_string()).collect();
            for (q, range) in needed {
                let Some(have) = deps.iter().find(|d| parse_node_id(d).is_some_and(|(n, _)| n == *q)) else { continue };
                let Some(want) = root_version(&root_votes, q) else { continue };
                let want_base = peers::split_node_id(&want).0;
                if peers::split_node_id(have).0 == want_base {
                    continue;
                }
                let fits = parse_node_id(want_base).and_then(|(_, v)| crate::semver::Semver::parse(&v)).is_some_and(|v| range::Range::parse(range).is_some_and(|r| r.satisfies(&v)));
                if !fits {
                    continue;
                }
                new_deps.remove(have);
                new_deps.insert(want.clone());
                new_groups.retain(|g| parse_node_id(g).is_none_or(|(n, _)| n != *q));
                new_groups.insert(want_base.to_string());
            }
            if new_deps != *deps {
                let variant = format!("{base}{}", new_groups.iter().map(|g| format!("({g})")).collect::<String>());
                renamed.insert(id.clone(), variant.clone());
                rewired.entry(variant).or_insert(new_deps);
            }
        }
        if !renamed.is_empty() {
            edges.retain(|id, _| !renamed.contains_key(id));
            for (id, deps) in rewired {
                edges.entry(id).or_insert(deps);
            }
            for deps in edges.values_mut() {
                let moved: Vec<String> = deps.iter().filter(|d| renamed.contains_key(*d)).cloned().collect();
                for d in moved {
                    deps.remove(&d);
                    deps.insert(renamed[&d].clone());
                }
            }
            for votes in root_votes.values_mut() {
                let moved: Vec<(String, usize)> = votes.iter().filter(|(id, _)| renamed.contains_key(*id)).map(|(id, n)| (id.clone(), *n)).collect();
                for (id, n) in moved {
                    votes.remove(&id);
                    *votes.entry(renamed[&id].clone()).or_default() += n;
                }
            }
        }
        // ...and the root's copy of a version is the only one (dedupePeerDependents)
        dedupe_to_root_copies(&mut edges, &mut root_votes, &peer_ranges, &exception_ids);
    }
    // peers next to their dependents (pnpm's layout): a package whose graph entry didn't record its peers
    // (`react-dom@19.2.9` with no `(react@…)`) gets them linked at the workspace's version, else it finds
    // whatever is hoisted (react 17 under react-dom 19: "Cannot read properties of undefined (reading 'S')")
    {
        let workspace_version = |q: &str| -> Option<String> {
            root_votes.get(q).and_then(top_vote).map(|(id, _)| id.clone())
        };
        let mut all: BTreeSet<String> = edges.keys().cloned().collect();
        for nbs in edges.values() {
            all.extend(nbs.iter().cloned());
        }
        for n in all.clone() {
            let base = peers::split_node_id(&n).0.to_string();
            let Some(needed) = peer_ranges.get(&base) else { continue };
            let Some((self_name, _)) = parse_node_id(&base) else { continue };
            let have: HashSet<String> = edges.get(&n).into_iter().flatten().filter_map(|d| parse_node_id(d).map(|(name, _)| name)).collect();
            let mut add: Vec<String> = Vec::new();
            for (q, range) in needed {
                if *q == self_name || have.contains(q) || ws_packages.contains_key(q) {
                    continue;
                }
                let Some(id) = workspace_version(q) else { continue };
                // never a version outside the peer's range when the install has one inside it (the newest)
                let r = range::Range::parse(range);
                let version_of = |id: &str| parse_node_id(peers::split_node_id(id).0).and_then(|(_, v)| crate::semver::Semver::parse(&v));
                let fits = |id: &str| r.as_ref().is_none_or(|r| version_of(id).is_some_and(|v| r.satisfies(&v)));
                if fits(&id) {
                    add.push(id);
                    continue;
                }
                let inside = all
                    .iter()
                    .filter(|c| parse_node_id(c).is_some_and(|(n, _)| n == *q) && fits(c))
                    .max_by(|a, b| version_of(a).cmp(&version_of(b)).then(edges.get(*a).map_or(0, |e| e.len()).cmp(&edges.get(*b).map_or(0, |e| e.len()))).then(b.len().cmp(&a.len())));
                add.push(inside.cloned().unwrap_or(id));
            }
            if !add.is_empty() {
                edges.entry(n).or_default().extend(add);
            }
        }
    }
    // the versions a component gets in its own node_modules that its stored graph doesn't record (a component without
    // one - snapped by bitx - or changed since its snap): its declared component versions and the newest version
    // its own ranges allow. Each is a start in the component's context (pnpm resolves a component importer's peers from
    // its own dependencies and the workspace root) - not whatever context reached that version first: an env's,
    // whose peers come from the policy alone (cloud-provider@0.0.49 with another @apollo/client than the component's)
    let own_starts: BTreeMap<String, String> = {
        let ids: HashSet<&ComponentId> = comps.iter().map(|c| &c.id).collect();
        let mut bases: BTreeSet<String> = BTreeSet::new();
        for st in status_report.components.iter().filter(|st| ids.contains(&st.id)) {
            for d in st.issues.ordered.components.iter().filter(|d| d.peer_range.is_none() && !d.version.is_empty() && !ws_packages.contains_key(&d.package_name)) {
                if aspect_rule.is_aspect(&d.package_name) && aspect_rule.app_pins(&st.id, &d.package_name).is_none() {
                    continue;
                }
                let version = if crate::hash::is_hash(&d.version) { format!("0.0.0-{}", d.version) } else { d.version.clone() };
                bases.insert(format!("{}@{version}", d.package_name));
            }
        }
        for (cid, name, _, r) in own_ranges(&status_report, &comps, &ws_packages, &root_deps) {
            if aspect_rule.is_aspect(&name) && aspect_rule.app_pins(&cid, &name).is_none() {
                continue;
            }
            let newest = edges
                .keys()
                .filter_map(|id| parse_node_id(peers::split_node_id(id).0).filter(|(n, _)| *n == name).and_then(|(_, v)| crate::semver::Semver::parse(&v).filter(|s| r.satisfies(s)).map(|s| (s, v))))
                .max_by(|a, b| a.0.cmp(&b.0));
            if let Some((_, v)) = newest {
                bases.insert(format!("{name}@{v}"));
            }
        }
        // one node per version: the complete copy (most dependencies), then the shortest id, then the first by name
        let mut best: BTreeMap<String, (usize, String)> = BTreeMap::new();
        for (id, deps) in &edges {
            let base = peers::split_node_id(id).0;
            if !bases.contains(base) {
                continue;
            }
            let e = best.entry(base.to_string()).or_insert((deps.len(), id.clone()));
            if deps.len() > e.0 || (deps.len() == e.0 && (id.len() < e.1.len() || (id.len() == e.1.len() && *id < e.1))) {
                *e = (deps.len(), id.clone());
            }
        }
        best.into_iter().map(|(base, (_, id))| (base, id)).collect()
    };
    // optional peers as pnpm resolves them: from the packages above each dependent, a variant per context, and none
    // when nothing above provides one (an env's eslint parser gets no workspace typescript: Node finds the env's own)
    let renamed: HashMap<String, String> = {
        let mut optional: HashMap<String, BTreeSet<String>> = HashMap::new();
        let store = Store::open().ok();
        // a peer the package also depends on is its own dependency (the manifest, when the store has it, says)
        let own_dependency = |id: &str| -> Box<dyn Fn(&String) -> bool> {
            let manifest = store
                .as_ref()
                .zip(integrity.get(id))
                .filter(|(st, i)| st.has(i))
                .and_then(|(st, i)| st.path_for(i).ok())
                .and_then(|d| fs::read(d.join("package.json")).ok())
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
            match manifest {
                Some(m) => Box::new(move |q: &String| m["dependencies"].get(q).is_some() || m["optionalDependencies"].get(q).is_some()),
                None => Box::new(|_: &String| false),
            }
        };
        for (id, names) in &recorded_peers {
            let required: HashSet<&str> = peer_ranges.get(id).into_iter().flatten().map(|(q, _)| q.as_str()).collect();
            let mut opt: BTreeSet<String> = names.iter().filter(|q| !required.contains(q.as_str())).cloned().collect();
            if opt.is_empty() {
                continue;
            }
            let depends = own_dependency(id);
            opt.retain(|q| !depends(q));
            if !opt.is_empty() {
                optional.insert(id.clone(), opt);
            }
        }
        let link = |node: &str, dep: &str| pnpm_lock::link_name(&aliases, node, dep).unwrap_or_default();
        let fixed = |id: &str| parse_node_id(id).is_none_or(|(name, ver)| ws_packages.contains_key(&name) || foreign.contains(&format!("{name}@{ver}")));
        let root: BTreeMap<String, String> = root_votes
            .iter()
            .filter(|(name, _)| !ws_packages.contains_key(*name))
            .filter_map(|(name, votes)| top_vote(votes).map(|(id, _)| (name.clone(), id.clone())))
            .collect();
        // ...and the required peers whose declared range rejects the version the root links (react-swipeable's
        // `"react": "^16.8.3 || ^17"` with React 19 at the root): pnpm resolves them from the context all the same, out of
        // range, so a component's dependency gets the component's React - not another version a stored graph
        // recorded next to it (two Reacts in one test: "Cannot read properties of null (reading 'useRef')")
        let mut required: HashMap<String, BTreeSet<String>> = HashMap::new();
        for (id, ranges) in &peer_ranges {
            let rejected: BTreeSet<String> = ranges
                .iter()
                .filter(|(q, range)| {
                    root.get(q)
                        .and_then(|id| parse_node_id(peers::split_node_id(id).0))
                        .and_then(|(_, v)| crate::semver::Semver::parse(&v))
                        .is_some_and(|v| range::Range::parse(range).is_some_and(|r| !r.satisfies(&v)))
                })
                .map(|(q, _)| q.clone())
                .collect();
            if rejected.is_empty() {
                continue;
            }
            let depends = own_dependency(id);
            let rejected: BTreeSet<String> = rejected.into_iter().filter(|q| !depends(q)).collect();
            if !rejected.is_empty() {
                required.insert(id.clone(), rejected);
            }
        }
        let policy: BTreeSet<String> = root_deps.keys().cloned().collect();
        let envs: HashSet<String> = env_versions.iter().map(|(p, v)| format!("{p}@{v}")).collect();
        // what's linked from outside the graph: every root candidate, components' own copies
        let mut extra: Vec<String> = root_votes.values().flat_map(|v| v.keys().cloned()).collect();
        extra.extend(pinned_exceptions.values().cloned());
        extra.extend(own_starts.values().cloned());
        for (_, g) in &graphs {
            for e in g["edges"].as_array().into_iter().flatten().filter(|e| e["id"] == ".") {
                extra.extend(e["neighbours"].as_array().into_iter().flatten().filter_map(|n| n["id"].as_str()).map(|raw| canonical_full(raw, &peer_plan.chosen)));
            }
        }
        // a start no node has any more - a graph's direct dependency recorded with peers an earlier step rewired to the
        // root's copy (`eslint-plugin-jest@27.6.3(…)(typescript@5.8.3)` went to the `typescript@5.5.3` one) - is that
        // copy: else it's laid out as a node of its own, with no dependencies at all
        let stale: HashMap<String, String> = {
            let referenced: HashSet<&String> = edges.values().flatten().collect();
            let mut by_base: HashMap<&str, Vec<&String>> = HashMap::new();
            for k in edges.keys() {
                by_base.entry(peers::split_node_id(k).0).or_default().push(k);
            }
            extra
                .iter()
                .filter(|id| !edges.contains_key(*id) && !referenced.contains(id))
                .filter_map(|id| {
                    let (base, groups) = peers::split_node_id(id);
                    let shared = |k: &str| peers::split_node_id(k).1.iter().filter(|g| groups.contains(g)).count();
                    let best = by_base.get(base)?.iter().max_by(|a, b| {
                        shared(a).cmp(&shared(b)).then(edges[**a].len().cmp(&edges[**b].len())).then(b.len().cmp(&a.len())).then(b.cmp(a))
                    })?;
                    Some((id.clone(), (*best).clone()))
                })
                .collect()
        };
        let mut extra: Vec<String> = extra.into_iter().map(|id| stale.get(&id).cloned().unwrap_or(id)).collect();
        extra.sort();
        extra.dedup();
        let graph = optional_peers::Graph { edges: &edges, optional: &optional, required: &required, link_name: &link, fixed: &fixed };
        let r = optional_peers::resolve(&graph, &optional_peers::Starts { root: &root, policy: &policy, envs: &envs, extra });
        edges = r.edges;
        for votes in root_votes.values_mut() {
            let moved: Vec<(String, usize)> = votes.iter().filter(|(id, _)| r.renamed.contains_key(*id)).map(|(id, n)| (id.clone(), *n)).collect();
            for (id, n) in moved {
                votes.remove(&id);
                *votes.entry(r.renamed[&id].clone()).or_default() += n;
            }
        }
        for own in pinned_exceptions.values_mut() {
            if let Some(new) = r.renamed.get(own) {
                *own = new.clone();
            }
        }
        let mut renamed = r.renamed;
        for (old, best) in stale {
            let now = renamed.get(&best).cloned().unwrap_or(best);
            renamed.insert(old, now);
        }
        renamed
    };
    // a node id recorded in a component's graph → the node it is now
    // Bit's own harmony and legacy: no package gets a copy of its own (legacy's install overrides `@teambit/legacy@*`
    // and `@teambit/harmony@*` to `-` in every manifest - removedCoreDependencyOverrides, lynx.ts - and links the
    // running Bit's): an aspect package with its own harmony 0.4.6 next to Bit's 0.4.12 gives a component two `Aspect`
    // and `SlotRegistry` types. A workspace policy pinning harmony makes it that version everywhere (legacy's
    // forcedHarmonyVersion override): the root's
    if !full_runtime() && !is_bitx_tool_install(&ws.root) {
        let forced = ws.config()?.is_some_and(|c| harmony_in_policy(&c));
        let forced_root: Option<String> = forced.then(|| root_votes.get("@teambit/harmony").and_then(top_vote).map(|(id, _)| id.clone())).flatten();
        let owned = |id: &str| parse_node_id(id).is_some_and(|(n, _)| n == "@teambit/legacy" || (n == "@teambit/harmony" && !forced));
        let harmony = |id: &str| parse_node_id(id).is_some_and(|(n, _)| n == "@teambit/harmony");
        edges.retain(|id, _| !owned(id));
        for (id, deps) in edges.iter_mut() {
            deps.retain(|d| !owned(d));
            if let Some(root) = forced_root.as_ref().filter(|r| !harmony(id) && deps.iter().any(|d| harmony(d) && d != *r)) {
                deps.retain(|d| !harmony(d));
                deps.insert(root.clone());
            }
        }
        for name in ["@teambit/legacy", "@teambit/harmony"] {
            if bit_owns_root(name, forced) {
                root_votes.remove(name);
            }
        }
    }
    let follow = |id: String| -> String { renamed.get(&id).cloned().unwrap_or(id) };
    // every node: those with edges plus leaf neighbours
    let mut nodes: BTreeSet<String> = edges.keys().cloned().collect();
    for nbs in edges.values() {
        nodes.extend(nbs.iter().cloned());
    }
    for votes in root_votes.values() {
        nodes.extend(votes.keys().cloned());
    }
    // a stored graph's version of a package the workspace policy decides, outside the policy's range (the policy
    // moved on, e.g. bitx update): not installed, and neither is what only it depends on - it may not even be
    // published. A version some component's config pins stays.
    {
        let pinned: HashSet<&str> = status_report.components.iter().flat_map(|st| st.issues.ordered.packages.iter()).filter(|p| p.source == "config").map(|p| p.name.as_str()).collect();
        let outside: Vec<String> = nodes
            .iter()
            .filter(|n| {
                parse_node_id(peers::split_node_id(n).0).is_some_and(|(name, ver)| {
                    !pinned.contains(name.as_str())
                        && root_deps.get(&name).and_then(|r| range::Range::parse(r)).is_some_and(|r| crate::semver::Semver::parse(&ver).is_some_and(|v| !r.satisfies(&v)))
                })
            })
            .cloned()
            .collect();
        if !outside.is_empty() {
            let reach = |start: Vec<String>| -> HashSet<String> {
                let mut seen: HashSet<String> = HashSet::new();
                let mut stack = start;
                while let Some(n) = stack.pop() {
                    if seen.insert(n.clone()) {
                        stack.extend(edges.get(&n).into_iter().flatten().cloned());
                    }
                }
                seen
            };
            let outside_set: HashSet<&String> = outside.iter().collect();
            let candidates = reach(outside.clone());
            // (what the root links stays with what it reaches, though an outside version reaches it too: the policy's own
            // version that an older version's dependencies cycle back to - else the root's link has no node)
            let roots = root_votes.values().flat_map(|v| v.keys()).filter(|id| !outside_set.contains(id)).cloned();
            let kept = reach(nodes.iter().filter(|n| !candidates.contains(*n)).cloned().chain(roots).collect());
            let drop: HashSet<String> = candidates.into_iter().filter(|n| !kept.contains(n)).collect();
            nodes.retain(|n| !drop.contains(n));
            edges.retain(|n, _| !drop.contains(n));
        }
    }
    // workspace components are linked, not installed - except the published versions external packages
    // depend on: like pnpm, a package gets the versions it was published with, not the workspace's copy
    // (a package published against carousel@4.8.9 keeps it, whatever version the workspace has); other platforms'
    // binaries are skipped
    // only versions recorded as published (with an integrity): one recorded without (a snap linked in the
    // workspace that built it) stays a link to the workspace component
    let published_ws: HashSet<String> = edges
        .values()
        .flatten()
        .filter(|d| parse_node_id(peers::split_node_id(d).0).is_some_and(|(name, ver)| ws_packages.contains_key(&name) && integrity.contains_key(&format!("{name}@{ver}"))))
        // (a workspace aspect is always the component - except a version a Harmony app pins for itself)
        .filter(|d| parse_node_id(d).is_some_and(|(name, _)| !aspect_rule.is_aspect(&name)) || app_nodes.contains(*d))
        .cloned()
        .collect();
    nodes.retain(|n| {
        parse_node_id(n).is_some_and(|(name, ver)| (!ws_packages.contains_key(&name) || published_ws.contains(n) || app_nodes.contains(n)) && !foreign.contains(&format!("{name}@{ver}")))
    });
    report.skipped_other_platforms = foreign.len();
    // every package laid out with its own dependencies (pnpm's invariant): a node the plan left without one its recorded
    // entry lists - a peer variant whose edges went to another version, a node only a later step named - gets it, at the
    // version recorded (its laid-out node), else it finds whatever is hoisted in its place. Peers (resolved from the
    // context), Bit's own packages, other platforms' binaries and workspace components are the plan's to decide.
    {
        let by_base: HashMap<&str, Vec<&String>> = nodes.iter().fold(HashMap::new(), |mut m, n| {
            m.entry(peers::split_node_id(n).0).or_default().push(n);
            m
        });
        let mut healed: Vec<(String, Vec<String>)> = Vec::new();
        for n in &nodes {
            let base = peers::split_node_id(n).0;
            let Some(entry) = cache_pkgs.get(base) else { continue };
            let have: HashSet<String> = edges.get(n).into_iter().flatten().filter_map(|d| pnpm_lock::link_name(&aliases, n, d)).collect();
            let peers_of = recorded_peers.get(base);
            let mut add: Vec<String> = Vec::new();
            for d in entry["deps"].as_array().into_iter().flatten().filter_map(|d| d.as_str()) {
                let d_base = peers::split_node_id(d).0;
                let Some((name, _)) = parse_node_id(d_base) else { continue };
                let link = entry["aliases"][d].as_str().map(String::from).unwrap_or_else(|| name.clone());
                if have.contains(&link)
                    || peers_of.is_some_and(|p| p.contains(&name))
                    || ws_packages.contains_key(&name)
                    || foreign.contains(d_base)
                    || matches!(name.as_str(), "@teambit/legacy" | "@teambit/harmony")
                {
                    continue;
                }
                // its node: the copy with the most dependencies, then the shortest id
                let Some(target) = by_base.get(d_base).and_then(|ids| ids.iter().max_by(|a, b| edges.get(**a).map_or(0, |e| e.len()).cmp(&edges.get(**b).map_or(0, |e| e.len())).then(b.len().cmp(&a.len())))) else { continue };
                add.push((*target).clone());
            }
            if !add.is_empty() {
                healed.push((n.clone(), add));
            }
        }
        for (n, add) in healed {
            crate::progress::log(&format!("install: {n} was planned without {} of its dependencies ({}): linked", add.len(), add.join(", ")));
            edges.entry(n).or_default().extend(add);
        }
    }

    let plan_hash = {
        // bump when the layout logic changes (the hidden hoist, the root's Bit-owned links, unplanned root links pruned,
        // components' own versions in their dirs): node_modules is laid out again
        let mut h = String::from("layout 12\n");
        // each node with its dependencies: a node whose links changed (an optional peer no longer provided) lays out again
        for n in &nodes {
            h.push_str(n);
            for d in edges.get(n).into_iter().flatten() {
                h.push(' ');
                h.push_str(d);
            }
            h.push('\n');
        }
        for c in &comps {
            h.push_str(&format!("{}@{}:{}\n", c.id, c.bitmap_version, c.root_dir));
        }
        // a changed component's current component versions decide its own links
        for st in &status_report.components {
            for d in &st.issues.ordered.components {
                h.push_str(&format!("{} comp {}@{}\n", st.id, d.package_name, d.version));
            }
        }
        if legacy_roots {
            h.push_str("legacy-roots\n");
        }
        // the layout: switching nodeLinker relays node_modules out
        if hoisted::enabled(ws.config().ok().flatten().as_ref()) {
            h.push_str("node-linker hoisted\n");
        }
        // the install-script policy: allowing a package builds it on the next install
        if let Some(cfg) = ws.config().ok().flatten() {
            let dr = &cfg["teambit.dependencies/dependency-resolver"];
            for k in ["allowScripts", "dangerouslyAllowAllScripts", "neverBuiltDependencies"] {
                if !dr[k].is_null() {
                    h.push_str(&format!("{k} {}\n", dr[k]));
                }
            }
        }
        if let Ok(v) = std::env::var("BIT_ALLOW_SCRIPTS") {
            h.push_str(&format!("BIT_ALLOW_SCRIPTS {v}\n"));
        }
        if pnpm_mode {
            h.push_str("installer pnpm\n");
        }
        if pnpm_lockfile {
            h.push_str("lockfile pnpm\n");
        }
        if let Some(root) = global_virtual_store_root() {
            // where it is too: an install moved to another root relinks every node there
            h.push_str(&format!("global virtual store {}\n", root.display()));
        }
        if std::env::var_os("BITX_PNPM_GVS").is_some() {
            h.push_str("pnpm global virtual store\n");
        }
        // older layouts linked Bit's core aspects from a global Bit install (~/.bvm): relayout, so they're replaced
        // with links into bitx's runtime (or wait for it)
        if has_global_bit_links(&ws.root.join("node_modules")) {
            h.push_str("global-bit-links\n");
        }
        crate::hash::sha1_hex(h.as_bytes())
    };
    let nm = ws.root.join("node_modules");
    let state_path = nm.join(".bitx-install.json");
    report.packages = nodes.len();
    report.roots = root_votes.len();
    report.plan_ms = t0.elapsed().as_millis();
    // record what resolution added (or migrate the old per-machine file) even when node_modules is current: now when
    // nothing is fetched (lockfile only, the same layout below), else once every package is fetched
    let same_layout = !force.replan() && !prune_due && !env_roots_missing && state["plan"] == plan_hash.as_str() && links_intact(&nm, &state);
    if !frozen && lock_changed && !pnpm_mode && (lockfile_only || same_layout) {
        report.lock_written |= write_lock_if_changed(&ws.root, json!({ "roots": cache_roots, "resolved": cache_pkgs, "overrides": cache_overrides, "integrity": cached["integrity"] }))?;
        let _ = fs::remove_file(&old_cache);
        lock_changed = false;
    }
    if lockfile_only {
        return Ok(report);
    }
    // (pnpm mode writes pnpm-lock.yaml with the install: a changed resolution installs)
    let pnpm_lock_stale = pnpm_mode
        && lock_changed
        && lock_sections(&cached) != lock_sections(&json!({ "roots": cache_roots, "resolved": cache_pkgs, "overrides": cache_overrides, "integrity": cached["integrity"] }));
    // ("lockfile": "pnpm": a missing or edited pnpm-lock.yaml is written with the install)
    let pnpm_lock_due = pnpm_lockfile && !frozen && !pnpm_lock::intact(&ws.root);
    // a type package nothing declares - no component (its graph's direct dependencies, its package.json, its env), not
    // the workspace policy - only another package depends on it. The peer plan gives every @types package one workspace
    // version, but legacy's install keeps @types out of the public hoist (Bit's publicHoistPattern is only
    // eslint/prettier plugins, pnpm.package-manager.ts): such a package isn't at the root, only in the hidden hoist. At
    // the root it would be an implicit type library of every compile (TypeScript loads each node_modules/@types) - a
    // stub without type definitions fails them all (TS2688), and @types/jasmine's globals replace jest's
    let declared: HashSet<&str> = status_report.components.iter().flat_map(|st| st.issues.ordered.packages.iter().map(|p| p.name.as_str())).collect();
    let policy_names: HashSet<String> = ws
        .config()?
        .map(|c| {
            let p = &c["teambit.dependencies/dependency-resolver"]["policy"];
            ["dependencies", "devDependencies", "peerDependencies"].iter().flat_map(|k| p[*k].as_object().into_iter().flatten().map(|(n, _)| n.clone())).collect::<Vec<_>>()
        })
        .unwrap_or_default()
        .into_iter()
        .chain(root_deps.keys().cloned())
        .collect();
    let undeclared_types = |name: &str| {
        name.starts_with("@types/") && !direct_in_graph.contains(name) && !cache_roots.contains_key(name) && !declared.contains(name) && !policy_names.contains(name)
    };
    // (nodeLinker "hoisted" is flat: every package at the root, as legacy's hoisted install)
    let flat = hoisted::enabled(ws.config()?.as_ref());
    // the packages the plan links at the root (the version most components ask for)
    let planned_roots: BTreeSet<&str> = root_votes
        .iter()
        .filter(|(name, votes)| !ws_packages.contains_key(*name) && !votes.is_empty() && (flat || !undeclared_types(name)))
        .map(|(name, _)| name.as_str())
        .collect();
    // ...recorded with the install for what installs the components apart (the build's capsules root, which tells them
    // from links an older install left; pnpm mode: pnpm's layout decides the root, none recorded)
    let components_roots: Option<BTreeSet<&str>> = (!pnpm_mode).then(|| planned_roots.iter().copied().filter(|n| !undeclared_types(n)).collect());
    if same_layout && !pnpm_lock_stale && !pnpm_lock_due {
        // same layout: record the fingerprint so the next run takes the fast path
        fs::write(&state_path, serde_json::to_string_pretty(&json!({ "plan": plan_hash, "packages": nodes.len(), "fingerprint": fingerprint_now(&report, false)?, "roots": components_roots }))?)?;
        report.up_to_date = true;
        report.components_linked = comps.len();
        return Ok(report);
    }

    // 4. fetch every package version missing from the store, in parallel
    let t1 = Instant::now();
    let store = Store::open()?;
    let mut versions: BTreeMap<(String, String), String> = BTreeMap::new();
    let mut unknown: BTreeSet<(String, String)> = BTreeSet::new();
    // (installed copies whose integrity only bit.lock's lookups record: not fetched again, but pnpm-lock.yaml lists them)
    let mut laid_out_integrity: BTreeMap<(String, String), String> = BTreeMap::new();
    // integrities looked up by earlier installs
    let mut cached_integrity: BTreeMap<String, String> =
        cached["integrity"].as_object().into_iter().flatten().filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string()))).collect();
    for n in &nodes {
        let (name, ver) = parse_node_id(n).unwrap();
        match integrity.get(&format!("{name}@{ver}")) {
            Some(i) => {
                versions.insert((name, ver), i.clone());
            }
            // (a copy an earlier install laid out stays as it is: offline, the registry can't say - bit.lock's
            // recorded lookup still vouches for it, so pnpm-lock.yaml keeps it: an install over an earlier one, like
            // the second pass after an env arrived, writes the lockfile the first did)
            None if installed_node(&nm, n, &name, &ver) => {
                if let Some(i) = cached_integrity.get(&format!("{name}@{ver}")) {
                    laid_out_integrity.insert((name, ver), i.clone());
                }
            }
            None => {
                unknown.insert((name, ver));
            }
        }
    }
    // entries recorded without integrity (components that were linked in the tagging workspace):
    // ask the registry for their dist
    let downloader = Downloader::new();
    unknown.retain(|(n, v)| match cached_integrity.get(&format!("{n}@{v}")) {
        Some(i) => {
            versions.insert((n.clone(), v.clone()), i.clone());
            false
        }
        None => true,
    });
    if !unknown.is_empty() {
        if frozen {
            bail!("bit.lock is out of date: {} package(s) have no recorded integrity. run bitx install and commit bit.lock", unknown.len());
        }
        crate::progress::phase("looking up package integrity", unknown.len());
    }
    let meta_pool = rayon::ThreadPoolBuilder::new().num_threads(32).build()?;
    let resolved: Vec<((String, String), Result<String>)> = meta_pool.install(|| {
        unknown
            .par_iter()
            .map(|(n, v)| {
                let r = downloader.dist_integrity(&regs, n, v);
                crate::progress::tick();
                ((n.clone(), v.clone()), r)
            })
            .collect()
    });
    let mut meta_failures = Vec::new();
    for (key, r) in resolved {
        match r {
            Ok(i) => {
                cached_integrity.insert(format!("{}@{}", key.0, key.1), i.clone());
                versions.insert(key, i);
            }
            Err(e) => meta_failures.push(format!("{}@{}: {e:#}", key.0, key.1)),
        }
    }
    // bit.lock is written once every package is fetched (below): an install that can't fetch changes nothing
    let lock_due = !frozen && !pnpm_mode && (lock_changed || cached_integrity.len() != cached["integrity"].as_object().map_or(0, |o| o.len()));
    // the workspace's own lockfiles vouch for a version's integrity over the graphs bit.cloud recorded:
    // pnpm-lock.yaml, then bit.lock (lookups and integrities accepted earlier)
    let mut trusted = pnpm_lock::integrities(&ws.root);
    trusted.extend(cached_integrity.iter().map(|(k, v)| (k.clone(), v.clone())));
    // versions only a component's dependency graph vouches for (recorded wherever the component was snapped - a
    // company mirror's repack of an old package, say): legacy hands pnpm such graphs, pnpm resolves them again from
    // the registry (graphs saved without the resolution settings / pnpmfile checksum always are) and installs what
    // the registry publishes. So does bitx, out loud: the registry's integrity is accepted, reported and recorded in
    // bit.lock. The workspace's own lockfiles stay strict (--accept-registry-integrity)
    let lock_vouches = |id: &str, i: &str| {
        let prefix = format!("{id}(");
        cache_pkgs.iter().any(|(k, p)| (k == id || k.starts_with(&prefix)) && p["integrity"].as_str() == Some(i))
    };
    let graph_only: HashSet<(String, String)> = versions
        .iter()
        .filter(|((n, v), i)| {
            let id = format!("{n}@{v}");
            !trusted.contains_key(&id) && graph_integrity.get(&id) == Some(*i) && !lock_vouches(&id, i)
        })
        .map(|(k, _)| k.clone())
        .collect();
    for ((n, v), i) in versions.iter_mut() {
        if let Some(t) = trusted.get(&format!("{n}@{v}")) {
            *i = t.clone();
        }
    }
    let pnpm = nm.join(".pnpm");
    let mut root_links = 0;
    let mut root_choice: BTreeMap<&str, &str> = BTreeMap::new();
    // the hoisted layout: where each `name@version` went (install scripts build every copy)
    let mut hoisted_placements: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    let t2;
    if pnpm_mode {
        // pnpm mode: pnpm's engine fetches and links the plan, from the pnpm-lock.yaml written for it
        for (name, votes) in &root_votes {
            if !planned_roots.contains(name.as_str()) {
                continue;
            }
            let Some((n, _)) = top_vote(votes) else { continue };
            if nodes.contains(n) {
                root_choice.insert(name.as_str(), n.as_str());
            }
        }
        // versions the registry doesn't serve: nothing is installed (pnpm stops before node_modules when it can't fetch)
        if !meta_failures.is_empty() {
            report.failures.extend(std::mem::take(&mut meta_failures));
            report.fetch_failed = true;
            return Ok(report);
        }
        manifest_aliases(&nodes, &edges, &cache_pkgs, &versions, &store, &mut aliases);
        let packages = json!({ "roots": cache_roots, "resolved": cache_pkgs, "overrides": cache_overrides, "integrity": cached_integrity });
        let ws_names: HashSet<String> = ws_packages.keys().cloned().collect();
        let plan = pnpm_lock::Plan { packages: &packages, nodes: &nodes, edges: &edges, aliases: &aliases, integrity: &versions, bins: &bins, root_choice: &root_choice, ws_packages: &ws_names };
        crate::progress::phase(format!("installing {} packages with pnpm", nodes.len()), 0);
        // node_modules is about to change: the record of the last complete install goes until this one
        // completes, so an interrupted install is never taken for an up-to-date one
        let _ = fs::remove_file(&state_path);
        report.lock_written |= pnpm_layout(ws, &nm, &regs, &plan, frozen)?;
        root_links = root_choice.len();
        report.fetch_ms = t1.elapsed().as_millis();
        t2 = Instant::now();
    } else {
        let to_fetch: Vec<((String, String), String)> = versions.iter().filter(|(_, i)| !store.has_and_mark(i)).map(|(k, i)| (k.clone(), i.clone())).collect();
        crate::progress::phase("downloading packages", to_fetch.len());
        report.packages_cached = versions.len() - to_fetch.len();
        let bytes = AtomicUsize::new(0);
        let failures = std::sync::Mutex::new(Vec::new());
        let replaced = std::sync::Mutex::new(Vec::new());
        let pool = rayon::ThreadPoolBuilder::new().num_threads(48).build()?;
        pool.install(|| {
            to_fetch.par_iter().for_each(|(key, integ)| {
                let (name, ver) = key;
                let accept = accept_registry_integrity || graph_only.contains(key);
                match downloader.fetch_into_store(&regs, &store, name, ver, integ, accept) {
                    Ok((n, new_integrity)) => {
                        bytes.fetch_add(n, Ordering::Relaxed);
                        if let Some(i) = new_integrity {
                            replaced.lock().unwrap().push(((name.clone(), ver.clone()), i));
                        }
                    }
                    Err(e) => failures.lock().unwrap().push(format!("{name}@{ver}: {e:#}")),
                }
                crate::progress::tick();
            });
        });
        // (after the resolve's failures: a package the registry doesn't have must not read as installed)
        let download_failed = failures.into_inner().unwrap();
        let download_failures = download_failed.len();
        let fetch_failed = download_failures > 0 || !meta_failures.is_empty();
        report.failures.extend(meta_failures);
        report.failures.extend(download_failed);
        report.packages_downloaded = to_fetch.len().saturating_sub(download_failures);
        report.bytes_downloaded = bytes.into_inner();
        report.fetch_ms = t1.elapsed().as_millis();
        // a package that couldn't be fetched (or whose version the registry doesn't describe): nothing changes - no
        // prune, no relink, no bit.lock - as pnpm stops before node_modules when it can't fetch. A layout without
        // them would drop what the last install linked (the root's react, eslint…) for links to nothing
        if fetch_failed {
            report.fetch_failed = true;
            return Ok(report);
        }
        // recorded integrities no registry serves: the registry's, from now on (bit.lock too)
        let replaced = replaced.into_inner().unwrap();
        for (key, i) in &replaced {
            cached_integrity.insert(format!("{}@{}", key.0, key.1), i.clone());
            versions.insert(key.clone(), i.clone());
            report.integrity_replaced.push(format!("{}@{}", key.0, key.1));
        }
        report.integrity_replaced.sort();
        if lock_due || (!replaced.is_empty() && !frozen) {
            report.lock_written |= write_lock_if_changed(&ws.root, json!({ "roots": cache_roots, "resolved": cache_pkgs, "overrides": cache_overrides, "integrity": cached_integrity }))?;
            let _ = fs::remove_file(&old_cache);
        }
        // node_modules is about to change: the record of the last complete install goes until this one
        // completes, so an interrupted install is never taken for an up-to-date one
        let _ = fs::remove_file(&state_path);

        // npm aliases only a package's manifest names (a stored graph's dependency, recorded by its package id)
        manifest_aliases(&nodes, &edges, &cache_pkgs, &versions, &store, &mut aliases);
        // 5. layout
        crate::progress::phase(format!("linking {} packages", nodes.len()), 0);
        t2 = Instant::now();
        if hoisted::enabled(ws.config()?.as_ref()) {
            // nodeLinker "hoisted": a flat node_modules of real directories, no .pnpm virtual store
            let _ = fs::remove_dir_all(&pnpm);
            let mut roots: BTreeMap<String, String> = BTreeMap::new();
            for (name, votes) in &root_votes {
                if ws_packages.contains_key(name) {
                    continue;
                }
                let Some((n, _)) = top_vote(votes) else { continue };
                roots.insert(name.clone(), n.clone());
                root_choice.insert(name.as_str(), n.as_str());
                root_links += 1;
            }
            let skip: HashSet<String> = ws_packages.keys().cloned().collect();
            hoisted_placements = hoisted::link(&nm, &nodes, &edges, &roots, &versions, &store, &aliases, &foreign, &skip)?;
        } else {
        fs::create_dir_all(&pnpm)?;
            // packages the plan no longer has (old peer variants, removed dependencies) leave .pnpm
            {
                let keep: HashSet<String> = nodes.iter().map(|n| node_dir(n)).collect();
                let stale: Vec<PathBuf> = fs::read_dir(&pnpm)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter(|e| {
                        let n = e.file_name().to_string_lossy().to_string();
                        n != "node_modules" && !n.starts_with('.') && !keep.contains(&n)
                    })
                    .map(|e| e.path())
                    .collect();
                // a running app (bitx run) has these paths loaded (webpack resolves into .pnpm): they stay until an install
                // runs while nothing is
                if !stale.is_empty() && apps_running(&nm) {
                    report.prune_deferred = stale.len();
                    let _ = fs::write(nm.join(PRUNE_PENDING), "");
                } else {
                    report.pruned = stale.len();
                    stale.par_iter().for_each(|p| {
                        let _ = fs::remove_dir_all(p);
                    });
                    let _ = fs::remove_file(nm.join(PRUNE_PENDING));
                }
            }
            // a global virtual store (BITX_GVS=1 or BITX_VIRTUAL_STORE): nodes built once per store, linked from .pnpm
            let global: HashSet<String> = if let Some(root) = global_virtual_store_root() {
                // packages whose install scripts will run write into their own directory: they stay in the workspace
                let dr = ws.config()?.map(|c| c["teambit.dependencies/dependency-resolver"].clone()).unwrap_or(Value::Null);
                let policy = scripts::Policy::load(&dr)?;
                let built: HashSet<&str> = if policy.can_run_any() {
                    nodes
                        .iter()
                        .filter(|n| {
                            let (name, ver) = parse_node_id(n).unwrap_or_default();
                            policy.verdict(&name, &ver) == scripts::Verdict::Run
                                && versions.get(&(name, ver)).and_then(|i| store.path_for(i).ok()).is_some_and(|p| !scripts::lifecycle_scripts(&p).is_empty())
                        })
                        .map(String::as_str)
                        .collect()
                } else {
                    HashSet::new()
                };
                global_virtual_store(&root, &nm, &nodes, &edges, &aliases, &versions, &store, &ws_packages, &foreign, &built)?
            } else {
                HashSet::new()
            };
            // package files: node_modules/.pnpm/<node>/node_modules/<name>, hard-linked from the store
            nodes.par_iter().try_for_each(|n| -> Result<()> {
                if global.contains(n) {
                    return Ok(());
                }
                let (name, ver) = parse_node_id(n).unwrap();
                let Some(integ) = versions.get(&(name.clone(), ver)) else { return Ok(()) };
                let Ok(src) = store.path_for(integ) else { return Ok(()) };
                if !src.join(".complete").exists() {
                    return Ok(());
                }
                let dest = pnpm.join(node_dir(n)).join("node_modules").join(&name);
                if force == Force::Repair && fs::symlink_metadata(&dest).is_ok() {
                    // --force: every package's files again from the store, so a copy something wrote into is repaired
                    // (the old copy is moved aside, never written into: its files may be the store's)
                    let old = dest.with_extension(format!("old{}", uuid::Uuid::new_v4().simple()));
                    fs::rename(&dest, &old)?;
                    link_tree(&src, &dest)?;
                    let _ = fs::remove_dir_all(&old);
                } else if !dest.join("package.json").exists() {
                    link_tree(&src, &dest)?;
                }
                Ok(())
            })?;
            // dependency links inside each node
            nodes.par_iter().try_for_each(|n| -> Result<()> {
                if global.contains(n) {
                    return Ok(());
                }
                let base = pnpm.join(node_dir(n)).join("node_modules");
                let pkg_id = n.split('(').next().unwrap_or(n).to_string();
                // links an earlier plan made that this one hasn't (an optional peer nothing provides now): Node would
                // still find them
                let wanted: HashSet<String> = edges.get(n).into_iter().flatten().filter_map(|d| pnpm_lock::link_name(&aliases, n, d)).collect();
                remove_unplanned_links(&base, &wanted);
                for dep in edges.get(n).into_iter().flatten() {
                    let Some((dep_name, dep_ver)) = parse_node_id(dep) else { continue };
                    if foreign.contains(&format!("{dep_name}@{dep_ver}")) {
                        continue;
                    }
                    // an alias links the dependency under the name its dependent asked for
                    let link_name = aliases
                        .get(&(pkg_id.clone(), dep.clone()))
                        .or_else(|| aliases.get(&(n.clone(), dep.clone())))
                        .or_else(|| aliases.get(&(pkg_id.clone(), dep.split('(').next().unwrap_or(dep).to_string())))
                        .cloned()
                        .unwrap_or_else(|| dep_name.clone());
                    let link = base.join(&link_name);
                    // a workspace component's package: its published version when installed for this dependent
                    let target = match ws_packages.get(&dep_name) {
                        Some(_) if !nodes.contains(dep) => nm.join(&dep_name),
                        _ => pnpm.join(node_dir(dep)).join("node_modules").join(&dep_name),
                    };
                    symlink_relative(&target, &link)?;
                }
                Ok(())
            })?;
            // hoisted fallbacks for undeclared ("phantom") dependencies: node_modules/.pnpm/node_modules/<name>.
            // Not a name the root links (pnpm's hoistGraph skips the root importer's own dependencies): a package's
            // phantom lookup walks past .pnpm/node_modules to the root's copy, so every package sees the version the
            // components get - not a second one (two @types/react in one program: "ReactNode is not assignable")
            let mut hoisted: BTreeMap<String, &String> = BTreeMap::new();
            for n in &nodes {
                if let Some((name, _)) = parse_node_id(n) {
                    if planned_roots.contains(name.as_str()) {
                        // (a previous install's hoisted link would still shadow the root's)
                        let stale = pnpm.join("node_modules").join(&name);
                        if fs::symlink_metadata(&stale).is_ok_and(|m| m.file_type().is_symlink()) {
                            crate::platform::remove_link(&stale);
                        }
                        continue;
                    }
                    hoisted.entry(name).or_insert(n);
                }
            }
            // ...and a package the root doesn't link though the plan chose its workspace version (a type package nothing
            // declares) is hoisted at that version: the one every package peer-depending on it has
            for (name, votes) in &root_votes {
                if !planned_roots.contains(name.as_str()) && !ws_packages.contains_key(name) {
                    if let Some((n, _)) = top_vote(votes).filter(|(n, _)| nodes.contains(*n)) {
                        hoisted.insert(name.clone(), n);
                    }
                }
            }
            hoisted.par_iter().try_for_each(|(name, n)| -> Result<()> {
                symlink_relative(&pnpm.join(node_dir(n)).join("node_modules").join(name), &pnpm.join("node_modules").join(name))
            })?;
            // hoist links the plan no longer makes go (a pruned node's dangles; Node would still try it) - not while a
            // running app keeps the pruned nodes
            if report.prune_deferred == 0 {
                remove_unplanned_links(&pnpm.join("node_modules"), &hoisted.keys().cloned().collect());
            }
            // root links: the version most components ask for
            for (name, votes) in &root_votes {
                if !planned_roots.contains(name.as_str()) {
                    continue;
                }
                let Some((n, _)) = top_vote(votes) else { continue };
                // the package's own directory in its node: under its real name - an npm alias (`pl-b-alias`:
                // npm:pl-dep-b) is linked at the root under the alias, to the node's `pl-dep-b`
                let real = parse_node_id(n).map(|(real, _)| real).unwrap_or_else(|| name.clone());
                symlink_relative(&pnpm.join(node_dir(n)).join("node_modules").join(&real), &nm.join(name))?;
                root_choice.insert(name.as_str(), n.as_str());
                root_links += 1;
                link_bins(&nm, name)?;
            }
            remove_unplanned_root_links(&nm, &planned_roots);
        }
    }
    report.roots = root_links;
    // Bit's runtime outside the workspace (~/.bitx, as legacy keeps it in its own install): its core aspects linked at
    // the root, where envs, aspects and the packages they use require them without declaring them - not ~3,500
    // packages in the workspace's install, lock and audit (BITX_RUNTIME=full installs it in the workspace)
    let forced_harmony = ws.config()?.is_some_and(|c| harmony_in_policy(&c));
    // (never for bitx's own installs in ~/.bitx/runtime: every link of Bit's runtime itself resolves into the runtime,
    // and would be taken for a stale one and removed)
    if !is_bitx_tool_install(&ws.root) {
        let (linked, pending) = link_runtime_core(&nm, &ws_packages, &root_choice, needs_runtime && !full_runtime(), forced_harmony)?;
        report.core_aspects += linked;
        report.core_aspects_pending = pending;
    }
    report.stale_global_links = remove_global_bit_links(&nm)?;
    // links left by another install (legacy's, an older plan) whose target is gone: Node can't follow them,
    // and the next install would take them for a broken layout
    remove_dangling_links(&nm)?;
    // workspace components: node_modules/<pkg>/ with links to the source files + generated package.json
    let ignore = WorkspaceIgnore::new(&ws.root, false)?;
    let root_dirs: Vec<String> = comps.iter().map(|c| c.root_dir.clone()).collect();
    // legacy's per-component node_modules (in the component's dir): its links outlive the packages a later
    // install removed, and a broken one there shadows nothing but still reads as the component's own copy
    for dir in &root_dirs {
        remove_dangling_links(&ws.root.join(dir).join("node_modules"))?;
    }
    // components not snapped yet: the env's package.json changes come from the env itself
    let env_pkg: HashMap<ComponentId, Value> = comps
        .iter()
        .filter(|c| c.version.is_none())
        .filter_map(|c| {
            let env = status_report.components.iter().find(|st| st.id == c.id)?.issues.env.clone()?;
            Some((c.id.clone(), crate::env_aspects::pkg_modification(&ws.root, &env, &c.main_file)?))
        })
        .collect();
    comps.par_iter().try_for_each(|c| -> Result<()> { link_component(ws, &nm, &ignore, &root_dirs, c, env_pkg.get(&c.id)) })?;
    link_component_bins(ws, &nm, &comps)?;
    // a component whose own graph wants another version than the root's gets it in its own node_modules
    // (node resolves node_modules/<pkg>/node_modules first), like legacy's per-component placement
    let graph_of: HashMap<&ComponentId, &Value> = graphs.iter().map(|(id, g)| (id, g)).collect();
    // what the workspace policy lists is the policy's version in every component (the root's copy), unless a
    // component's own config pins it (legacy: the workspace policy, then component config, decide the version)
    let config_pinned: HashSet<(ComponentId, String)> = status_report
        .components
        .iter()
        .flat_map(|st| st.issues.ordered.packages.iter().filter(|p| p.source == "config").map(move |p| (st.id.clone(), p.name.clone())))
        .collect();
    let policy_decides = |c: &ComponentId, name: &str| root_deps.contains_key(name) && !config_pinned.contains(&(c.clone(), name.to_string()));
    // links an earlier install made there whose package this one pruned: Node can't follow them
    for c in &comps {
        remove_dangling_links(&nm.join(&c.package_name).join("node_modules"))?;
    }
    // a version a component gets on its own: the node resolved in its context (see own_starts)
    let own_node = |base: &str| own_starts.get(base).map(|id| follow(id.clone())).filter(|id| nodes.contains(id));
    let mut nested = 0usize;
    // whether a component dir's own-version link changed: its status (which reads them) is taken again for the state
    let mut dirs_relinked = false;
    // legacy's root components (`rootComponents`): every component is a pnpm importer with its whole manifest, and pnpm
    // links into the component's node_modules each dependency whose version isn't the root importer's (dedupeDirectDeps).
    // A component declaring `vue: ^3.0.0` where legacy's root has 3.2.47 gets its own vue - Nuxt resolves its runtime from
    // `<rootDir>/node_modules` only (modulesDir): without it the SSR bundle inlines vue and fails to find
    // `@vue/server-renderer` (HTTP 500). Linked first: the rules below (graphs, pins, apps) decide over these.
    if !flat && !pnpm_mode && ws.config()?.is_some_and(|c| c["teambit.dependencies/dependency-resolver"]["rootComponents"] == true) {
        let integrity_by_id: BTreeMap<String, String> = versions.iter().map(|((n, v), i)| (format!("{n}@{v}"), i.clone())).collect();
        let (projects, _) = legacy_manifests::manifests(&legacy_inputs(ws, &nm, &comps, &status_report, &ws_packages, &integrity_by_id)?);
        let spec_in = |m: &legacy_manifests::Manifest, name: &str| -> Option<String> {
            [&m.dependencies, &m.dev_dependencies, &m.optional_dependencies].iter().find_map(|s| s.get(name).and_then(Value::as_str).map(String::from))
        };
        let root_manifest = projects.iter().find(|p| p.dir == ".").map(|p| p.manifest.clone()).unwrap_or_default();
        // name → (version, node) of every installed version
        let mut installed: HashMap<String, Vec<(crate::semver::Semver, String)>> = HashMap::new();
        for n in nodes.iter().filter(|n| !foreign.contains(peers::split_node_id(n).0)) {
            if let Some((name, v)) = parse_node_id(peers::split_node_id(n).0) {
                if let Some(sv) = crate::semver::Semver::parse(&v) {
                    installed.entry(name).or_default().push((sv, n.clone()));
                }
            }
        }
        let highest = |name: &str, spec: &str| -> Option<(crate::semver::Semver, String)> {
            let r = range::Range::parse(spec)?;
            installed.get(name)?.iter().filter(|(v, _)| r.satisfies(v)).max_by(|a, b| a.0.cmp(&b.0).then(b.1.len().cmp(&a.1.len()))).cloned()
        };
        let version_of = |id: &str| parse_node_id(peers::split_node_id(id).0).and_then(|(_, v)| crate::semver::Semver::parse(&v));
        // the version of `peer` a node links (None: none)
        let peer_version = |node: &str, peer: &str| edges.get(node).into_iter().flatten().find(|d| parse_node_id(d).is_some_and(|(n, _)| n == peer)).and_then(|d| version_of(d));
        for c in &comps {
            let Some(p) = projects.iter().find(|p| p.dir == c.root_dir) else { continue };
            let names: BTreeSet<&String> = p.manifest.dependencies.keys().chain(p.manifest.dev_dependencies.keys()).chain(p.manifest.optional_dependencies.keys()).collect();
            // the component's own versions: name → its node
            let mut own: BTreeMap<String, String> = BTreeMap::new();
            for name in &names {
                if ws_packages.contains_key(name.as_str()) || bit_owns_root(name, forced_harmony) || (aspect_rule.is_aspect(name) && aspect_rule.app_pins(&c.id, name).is_none()) {
                    continue;
                }
                let Some(spec) = spec_in(&p.manifest, name) else { continue };
                let Some((own_v, _)) = highest(name, &spec) else { continue };
                let root_v = spec_in(&root_manifest, name).and_then(|r| highest(name, &r)).map(|(v, _)| v);
                if root_v.as_ref() == Some(&own_v) {
                    continue;
                }
                // its node: the root's when it's that version, else the most complete copy
                let node = root_choice
                    .get(name.as_str())
                    .filter(|r| version_of(r).as_ref() == Some(&own_v))
                    .map(|r| r.to_string())
                    .or_else(|| {
                        installed.get(name.as_str())?.iter().filter(|(v, _)| *v == own_v).map(|(_, n)| n).max_by(|a, b| edges.get(*a).map_or(0, |e| e.len()).cmp(&edges.get(*b).map_or(0, |e| e.len())).then(b.len().cmp(&a.len()))).cloned()
                    });
                if let Some(node) = node {
                    own.insert(name.to_string(), node);
                }
            }
            // pnpm resolves the component's other dependencies' peers against its own versions (per-project peers): a
            // dependency peering on one of them (`@testing-library/react` on react-dom) gets the variant built against it,
            // linked next to it. With no such variant in the install, the component's own version isn't linked either -
            // react-dom 19 next to the root's testing-library built against react-dom 18 is two Reacts in one test
            // ("Objects are not valid as a React child")
            let mut variants: BTreeMap<String, String> = BTreeMap::new();
            loop {
                let mut dropped: Vec<String> = Vec::new();
                for (peer, peer_node) in &own {
                    let Some(want) = version_of(peer_node) else { continue };
                    // (the component's dependencies, and whatever else it finds at the root - its env's test libraries)
                    let candidates: BTreeSet<&str> = names.iter().map(|n| n.as_str()).chain(root_choice.keys().copied()).collect();
                    for dep in candidates.into_iter().filter(|d| *d != peer.as_str()) {
                        // what the component sees for it: its own copy, a variant chosen here, else the root's
                        let Some(seen) = own.get(dep).or_else(|| variants.get(dep)).cloned().or_else(|| root_choice.get(dep).map(|r| r.to_string())) else { continue };
                        let base = peers::split_node_id(&seen).0.to_string();
                        if !recorded_peers.get(&base).is_some_and(|ps| ps.contains(peer.as_str())) {
                            continue;
                        }
                        if peer_version(&seen, peer).is_none_or(|v| v == want) {
                            continue;
                        }
                        let alt = nodes.iter().filter(|n| peers::split_node_id(n).0 == base && peer_version(n, peer).as_ref() == Some(&want)).min_by(|a, b| a.len().cmp(&b.len()).then(a.cmp(b))).cloned();
                        match alt {
                            Some(a) if !own.contains_key(dep) => {
                                variants.insert(dep.to_string(), a);
                            }
                            _ => {
                                dropped.push(peer.clone());
                                break;
                            }
                        }
                    }
                }
                if dropped.is_empty() {
                    break;
                }
                for d in dropped {
                    own.remove(&d);
                }
                // (variants chosen for a dropped version go with it: decided again)
                variants.clear();
            }
            for (name, node) in own.iter().chain(variants.iter()) {
                dirs_relinked |= link_own_version(&ws.root, &nm, forced_harmony, c, name, &pnpm.join(node_dir(node)).join("node_modules").join(name.as_str()))?;
                nested += 1;
            }
            // what an earlier install linked here by this rule and no longer does (the rules below link their own again)
            for name in names.iter().filter(|n| !own.contains_key(n.as_str()) && !variants.contains_key(n.as_str())) {
                if !ws_packages.contains_key(name.as_str()) {
                    dirs_relinked |= unlink_own_version(&ws.root, &nm, c, name);
                }
            }
        }
    }
    for c in &comps {
        let Some(g) = graph_of.get(&c.id) else { continue };
        let direct: Vec<&str> = g["edges"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|e| e["id"] == ".")
            .flat_map(|e| e["neighbours"].as_array().into_iter().flatten().filter_map(|n| n["id"].as_str()))
            .collect();
        for raw in direct {
            let canon_id = follow(canonical_full(raw, &peer_plan.chosen));
            let id = canon_id.as_str();
            let Some((name, ver)) = parse_node_id(peers::split_node_id(id).0) else { continue };
            if policy_decides(&c.id, &name) {
                dirs_relinked |= unlink_own_version(&ws.root, &nm, c, &name);
                continue;
            }
            // peers have one workspace version; only a component's own declared version (its config's or its env's)
            // that the workspace version doesn't satisfy keeps its version
            if peer_plan.chosen.contains_key(&name) {
                match pinned_exceptions.get(&(c.id.clone(), name.clone())) {
                    Some(own) => {
                        dirs_relinked |= link_own_version(&ws.root, &nm, forced_harmony, c, &name, &pnpm.join(node_dir(own)).join("node_modules").join(&name))?;
                        nested += 1;
                    }
                    None => dirs_relinked |= unlink_own_version(&ws.root, &nm, c, &name),
                }
                continue;
            }
            // (a Harmony app's own context: its pinned aspects and the variants reaching them)
            let app_node = app_nodes.contains(raw);
            if (ws_packages.contains_key(&name) && !app_node) || foreign.contains(&format!("{name}@{ver}")) || !nodes.contains(id) {
                continue;
            }
            let differs = app_node || root_choice.get(name.as_str()).is_none_or(|r| parse_node_id(r).map(|(_, rv)| rv) != Some(ver.clone()));
            if differs {
                dirs_relinked |= link_own_version(&ws.root, &nm, forced_harmony, c, &name, &pnpm.join(node_dir(id)).join("node_modules").join(&name))?;
                nested += 1;
            } else {
                dirs_relinked |= unlink_own_version(&ws.root, &nm, c, &name);
            }
        }
    }
    // a component changed since its snap (a merge brought newer dependencies) declares component versions its
    // stored graph doesn't have: those that differ from the root's are linked the same way (legacy installs each
    // component's current manifest)
    for c in &comps {
        let Some(st) = status_report.components.iter().find(|s| s.id == c.id) else { continue };
        let in_graph: HashSet<(String, String)> = graph_of
            .get(&c.id)
            .map(|g| {
                g["edges"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|e| e["id"] == ".")
                    .flat_map(|e| e["neighbours"].as_array().into_iter().flatten().filter_map(|n| n["id"].as_str()))
                    .filter_map(|raw| parse_node_id(peers::split_node_id(raw).0))
                    .collect()
            })
            .unwrap_or_default();
        for d in &st.issues.ordered.components {
            // a snap's package version is 0.0.0-<hash> (as resolved, and as own_starts has it)
            let ver = if crate::hash::is_hash(&d.version) { format!("0.0.0-{}", d.version) } else { d.version.clone() };
            let (name, ver) = (&d.package_name, &ver);
            if policy_decides(&c.id, name) {
                continue;
            }
            if in_graph.contains(&(name.clone(), ver.clone())) || peer_plan.chosen.contains_key(name) || ws_packages.contains_key(name) || foreign.contains(&format!("{name}@{ver}")) {
                continue;
            }
            // another version of an aspect is the workspace's copy, except an app's own pin
            if aspect_rule.is_aspect(name) && aspect_rule.app_pins(&c.id, name).is_none() {
                dirs_relinked |= unlink_own_version(&ws.root, &nm, c, name);
                continue;
            }
            let Some(node) = own_node(&format!("{name}@{ver}"))
                .or_else(|| nodes.iter().find(|n| parse_node_id(peers::split_node_id(n).0).is_some_and(|(n2, v2)| n2 == *name && v2 == *ver)).cloned())
            else {
                continue;
            };
            if root_choice.get(name.as_str()).is_none_or(|r| parse_node_id(r).map(|(_, rv)| rv).as_ref() != Some(ver)) {
                dirs_relinked |= link_own_version(&ws.root, &nm, forced_harmony, c, name, &pnpm.join(node_dir(&node)).join("node_modules").join(name))?;
                nested += 1;
            }
        }
    }
    // a component's own declared range its stored graph doesn't cover (snapped by bitx: no graph; changed since
    // the snap) and the root's version doesn't satisfy: the newest installed version that does, in its
    // node_modules (legacy installs each component's current manifest)
    for (cid, name, _, r) in own_ranges(&status_report, &comps, &ws_packages, &root_deps) {
        let Some(c) = comps.iter().find(|c| c.id == cid) else { continue };
        if aspect_rule.is_aspect(&name) && aspect_rule.app_pins(&cid, &name).is_none() {
            dirs_relinked |= unlink_own_version(&ws.root, &nm, c, &name);
            continue;
        }
        // a workspace peer's version the range allows is the component's too; one it doesn't allow isn't: the
        // component's own version, in its node_modules (as pnpm installs a component importer's dependency)
        if !policy_decides(&c.id, &name) && peer_plan.chosen.get(&name).and_then(|v| crate::semver::Semver::parse(v)).is_some_and(|v| r.satisfies(&v)) {
            continue;
        }
        let satisfies = |v: &str| crate::semver::Semver::parse(v).is_some_and(|v| r.satisfies(&v));
        let from_graph: Option<String> = graph_of.get(&c.id).and_then(|g| {
            g["edges"]
                .as_array()?
                .iter()
                .filter(|e| e["id"] == ".")
                .flat_map(|e| e["neighbours"].as_array().into_iter().flatten().filter_map(|n| n["id"].as_str()))
                .filter_map(|raw| parse_node_id(peers::split_node_id(raw).0))
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v)
        });
        if from_graph.as_deref().is_some_and(satisfies) {
            continue;
        }
        if root_choice.get(name.as_str()).and_then(|id| parse_node_id(id)).is_some_and(|(_, v)| satisfies(&v)) {
            // the graph's version (linked above) is one its current range no longer allows: the root's
            if from_graph.is_some() {
                dirs_relinked |= unlink_own_version(&ws.root, &nm, c, &name);
            }
            continue;
        }
        let best = nodes
            .iter()
            .filter(|id| !foreign.contains(*id))
            .filter_map(|id| parse_node_id(peers::split_node_id(id).0).filter(|(n, _)| *n == name).and_then(|(_, v)| crate::semver::Semver::parse(&v).filter(|v| r.satisfies(v)).map(|v| (id, v))))
            .max_by(|a, b| a.1.cmp(&b.1));
        if let Some((id, _)) = best {
            let id = own_node(peers::split_node_id(id).0).unwrap_or_else(|| id.clone());
            dirs_relinked |= link_own_version(&ws.root, &nm, forced_harmony, c, &name, &pnpm.join(node_dir(&id)).join("node_modules").join(&name))?;
            nested += 1;
        }
    }
    // a Harmony app's own versions of aspects (aspects.rs) in its dirs - a workspace aspect's pinned version too, which
    // the component links above leave to the workspace: its node, in the app's context when it has one
    for app in &aspect_rule.apps {
        let Some(c) = comps.iter().find(|c| c.id == app.id) else { continue };
        for (name, base) in &app.pins {
            let in_context = |n: &String| app_nodes.contains(n) || renamed.iter().any(|(old, new)| new == n && app_nodes.contains(old));
            let Some(node) = nodes.iter().filter(|n| peers::split_node_id(n).0 == base.as_str()).max_by_key(|n| (in_context(n), std::cmp::Reverse(n.len()))) else { continue };
            dirs_relinked |= link_own_version(&ws.root, &nm, forced_harmony, c, name, &pnpm.join(node_dir(node)).join("node_modules").join(name))?;
            nested += 1;
        }
    }
    // ...and an app without a stored graph: its own dependencies reaching a pinned aspect, at their variants in its context
    for (cid, name, node) in &app_links {
        let Some(c) = comps.iter().find(|c| c.id == *cid) else { continue };
        let node = follow(node.clone());
        if nodes.contains(&node) {
            dirs_relinked |= link_own_version(&ws.root, &nm, forced_harmony, c, name, &pnpm.join(node_dir(&node)).join("node_modules").join(name))?;
            nested += 1;
        }
    }
    report.nested_links = nested;
    report.components_linked = comps.len();
    // legacy's root components: opt-in; a default install removes any (bitx start's preview entries stay - a running
    // dev server watches them) and says when they'd help
    {
        let layout = roots::Layout {
            ws,
            nm: &nm,
            comps: &comps,
            status: &status_report,
            graphs: &graphs,
            nodes: &nodes,
            edges: &edges,
            root_choice: &root_choice,
            integrity: &integrity,
            versions: &versions,
            aliases: &aliases,
            foreign: &foreign,
            store: &store,
            hoisted: hoisted::enabled(ws.config()?.as_ref()),
        };
        let roots_dir = roots::roots_dir(ws);
        if legacy_roots {
            report.env_roots = roots::link(&layout, &roots_dir)?;
        } else if roots::env_roots_configured(ws.config()?.as_ref()) {
            // envs load from their roots (`bitx run` through Bit's runtime): those roots, as links, and none removed
            report.env_roots = roots::link_env_roots(&layout, &roots_dir)?;
            report.roots_hint = roots::hint(&layout)?;
        } else {
            roots::remove_all(&roots_dir)?;
            if roots_dir != nm.join(".bit_roots") {
                roots::remove_all(&nm.join(".bit_roots"))?;
            }
            report.roots_hint = roots::hint(&layout)?;
        }
    }
    // dependencies' install scripts: only those the policy allows (legacy/pnpm 10 block them by default)
    {
        let dr = ws.config()?.map(|c| c["teambit.dependencies/dependency-resolver"].clone()).unwrap_or(Value::Null);
        let policy = scripts::Policy::load(&dr)?;
        let flat = hoisted::enabled(ws.config()?.as_ref());
        let location = |n: &str| -> Vec<PathBuf> {
            if flat {
                // the hoisted layout: every directory the version was placed in
                hoisted_placements.get(n.split('(').next().unwrap_or(n)).cloned().unwrap_or_default()
            } else {
                scripts::isolated_location(&pnpm, n)
            }
        };
        match scripts::run(&nm, &policy, &nodes, &edges, &location) {
            Ok(r) => {
                report.scripts_built = r.built;
                report.scripts_ignored = r.ignored;
                report.scripts_warned = r.warned;
            }
            Err(e) => report.failures.push(format!("{e:#}")),
        }
    }
    report.link_ms = t2.elapsed().as_millis();
    // the installed graph, for `bitx why`: packages and their dependencies, what each component uses
    // directly, the root versions, and the workspace's peers
    {
        let mut importers = serde_json::Map::new();
        for c in &comps {
            let direct: BTreeSet<String> = graph_of
                .get(&c.id)
                .map(|g| {
                    g["edges"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|e| e["id"] == ".")
                        .flat_map(|e| e["neighbours"].as_array().into_iter().flatten().filter_map(|n| n["id"].as_str()))
                        .map(|raw| follow(canonical_full(raw, &peer_plan.chosen)))
                        .filter(|id| nodes.contains(id) || edges.contains_key(id))
                        .collect()
                })
                .unwrap_or_default();
            // components without a stored graph (new, or packages install resolved): what they declare
            let mut direct = direct;
            if let Some(st) = status_report.components.iter().find(|st| st.id == c.id) {
                for p in st.issues.ordered.packages.iter().map(|p| &p.name).chain(st.issues.missing_packages.iter()) {
                    if let Some(id) = root_choice.get(p.as_str()) {
                        direct.insert(id.to_string());
                    }
                }
            }
            importers.insert(c.id.to_string(), json!(direct));
        }
        let graph_nodes: serde_json::Map<String, Value> =
            nodes.iter().map(|n| (n.clone(), json!(edges.get(n).map(|d| d.iter().filter(|x| nodes.contains(*x)).collect::<Vec<_>>()).unwrap_or_default()))).collect();
        let conflicts: Vec<Value> = peer_plan.conflicts.iter().map(|c| json!({ "name": c.name, "chosen": c.chosen, "unsatisfied": c.unsatisfied })).collect();
        // each package's integrity, as resolved: a snap records it in the components' dependencies graphs
        let node_integrity: serde_json::Map<String, Value> = versions.iter().map(|((n, v), i)| (format!("{n}@{v}"), Value::String(i.clone()))).collect();
        let graph = json!({ "nodes": graph_nodes, "importers": importers, "roots": root_choice, "peers": peer_plan.chosen, "peerConflicts": conflicts, "integrity": node_integrity });
        fs::write(nm.join(GRAPH_FILE), serde_json::to_vec(&graph)?)?;
    }

    // "lockfile": "pnpm": the same resolution as pnpm-lock.yaml, for pnpm, Renovate and the tools that read it
    if pnpm_lockfile {
        let packages = json!({ "roots": cache_roots, "resolved": cache_pkgs, "overrides": cache_overrides, "integrity": cached_integrity });
        let ws_names: HashSet<String> = ws_packages.keys().cloned().collect();
        let mut lock_integrity = versions.clone();
        for (k, i) in &laid_out_integrity {
            lock_integrity.entry(k.clone()).or_insert_with(|| i.clone());
        }
        let plan = pnpm_lock::Plan { packages: &packages, nodes: &nodes, edges: &edges, aliases: &aliases, integrity: &lock_integrity, bins: &bins, root_choice: &root_choice, ws_packages: &ws_names };
        let (lock, wanted) = if ws.config()?.is_some_and(|c| c["teambit.dependencies/dependency-resolver"]["rootComponents"] == true) {
            // legacy's form (root components): what a legacy `bit install` keeps as is
            let integrity_by_id: BTreeMap<String, String> = versions.iter().map(|((n, v), i)| (format!("{n}@{v}"), i.clone())).collect();
            let (legacy_projects, legacy_overrides) = legacy_manifests::manifests(&legacy_inputs(ws, &nm, &comps, &status_report, &ws_packages, &integrity_by_id)?);
            let comp_dirs: HashMap<String, String> = comps.iter().map(|c| (c.package_name.clone(), c.root_dir.clone())).collect();
            // versions legacy's manifests pin that the plan has none of (an aspect a component pins at another version
            // than the workspace's one copy, aspects.rs): resolved for the lockfile only - legacy installs them, bitx's
            // layout and links stay as they are
            let pins = legacy_pins_missing(&legacy_projects, &nodes, |n| ws_packages.contains_key(n));
            let mut lock_packages = packages.clone();
            let mut lock_nodes = nodes.clone();
            let mut lock_edges = edges.clone();
            let mut lock_aliases = aliases.clone();
            let mut lock_bins = bins.clone();
            if !pins.is_empty() {
                let mut existing: HashMap<String, Vec<(String, String)>> = HashMap::new();
                for id in &nodes {
                    if let Some((n, v)) = parse_node_id(id) {
                        existing.entry(n).or_default().push((v, id.clone()));
                    }
                }
                let resolved = resolve::resolve(&pins, &existing, &HashMap::new(), &regs, &Downloader::new(), &age_policy(ws)?, &overrides, &kept_roots(&root_votes));
                match resolved {
                    Ok(r) if r.unreachable.is_empty() => {
                        for p in r.packages.values().filter(|p| !r.incomplete.contains(&p.id)) {
                            lock_integrity.insert((p.name.clone(), p.version.clone()), p.integrity.clone());
                            lock_nodes.insert(p.id.clone());
                            lock_edges.entry(p.id.clone()).or_default().extend(p.deps.iter().cloned());
                            for (target, alias) in &p.aliases {
                                lock_aliases.insert((p.id.clone(), target.clone()), alias.clone());
                            }
                            if p.has_bin {
                                lock_bins.insert(p.id.clone(), true);
                            }
                            let mut v = json!({ "integrity": p.integrity, "deps": p.deps, "hasBin": p.has_bin });
                            record_peers(&mut v, &p.meta);
                            if !p.aliases.is_empty() {
                                v["aliases"] = json!(p.aliases);
                            }
                            for k in ["os", "cpu", "libc"] {
                                if !p.meta[k].is_null() {
                                    v[k] = p.meta[k].clone();
                                }
                            }
                            lock_packages["resolved"][p.id.as_str()] = v;
                        }
                    }
                    // (offline: the lockfile goes without them, and a legacy install resolves them itself)
                    Ok(r) => crate::progress::log(&format!("install: pnpm-lock.yaml without {}: unreachable", r.unreachable.join(", "))),
                    Err(e) => crate::progress::log(&format!("install: pnpm-lock.yaml without legacy's pinned versions: {e:#}")),
                }
            }
            let plan = pnpm_lock::Plan { packages: &lock_packages, nodes: &lock_nodes, edges: &lock_edges, aliases: &lock_aliases, integrity: &lock_integrity, bins: &lock_bins, root_choice: &root_choice, ws_packages: &ws_names };
            let pick = legacy_picker(&nm, &comps, &lock_nodes, &root_choice);
            let requiring_build: BTreeSet<String> = nodes
                .iter()
                .filter(|n| parse_node_id(n).is_some_and(|(name, _)| !scripts::lifecycle_scripts(&nm.join(".pnpm").join(node_dir(n)).join("node_modules").join(name)).is_empty()))
                .cloned()
                .collect();
            let dr = ws.config()?.map(|c| c["teambit.dependencies/dependency-resolver"].clone()).unwrap_or(Value::Null);
            let form = pnpm_lock::LegacyForm {
                projects: &legacy_projects,
                overrides: &legacy_overrides,
                components: &comp_dirs,
                pick: &pick,
                requiring_build: &requiring_build,
                auto_install_peers: dr["autoInstallPeers"].as_bool().unwrap_or(true),
                dedupe_peers: dr["dedupePeers"].as_bool().unwrap_or(true),
            };
            let lock = pnpm_lock::legacy_lockfile(&plan, &form);
            let wanted = vec![pnpm_lock::legacy_specifiers(&legacy_projects), pnpm_lock::importer_specifiers(&lock["importers"])];
            (lock, wanted)
        } else {
            let projects = pnpm_importers(&nm, &comps, &status_report, &root_deps, &root_choice, &nodes, &ws_packages);
            let lock = pnpm_lock::workspace_lockfile(&plan, &projects);
            let wanted = vec![pnpm_lock::importer_specifiers(&lock["importers"])];
            (lock, wanted)
        };
        // a pnpm-lock.yaml that already says this (legacy's own, an earlier install's) stays as it is
        let kept = pnpm_lock::keeps(&ws.root, &wanted, &packages);
        if frozen {
            // (an edited one was installed from: its versions are what bit.lock adopts next)
            if !kept && pnpm_lock::intact(&ws.root) && fs::read_to_string(ws.root.join(pnpm_lock::PNPM_LOCK))? != pnpm_lock::render(&lock) {
                bail!("pnpm-lock.yaml is out of date: run bitx install and commit it");
            }
        } else if kept {
            pnpm_lock::mark(&ws.root)?;
        } else {
            report.pnpm_lock_written = pnpm_lock::write(&ws.root, &lock)?;
        }
    }
    // (nor after packages that didn't resolve: the next install plans again, and resolves them again)
    if report.failures.is_empty() && report.unresolved.is_empty() {
        fs::write(&state_path, serde_json::to_string_pretty(&json!({ "plan": plan_hash, "packages": nodes.len(), "fingerprint": fingerprint_now(&report, dirs_relinked)?, "roots": components_roots }))?)?;
    }
    Ok(report)
}

/// What legacy's install builds its pnpm manifests from (see `legacy_manifests`): each component's dependency list
/// and env, each env's own peers and package, the workspace policy and overrides.
fn legacy_inputs(ws: &Workspace, nm: &Path, comps: &[WsComponent], status_report: &crate::status::StatusReport, ws_packages: &HashMap<String, &WsComponent>, integrity: &BTreeMap<String, String>) -> Result<legacy_manifests::Inputs> {
    use legacy_manifests::{Comp, CompDep, Env, Inputs, Pkg};
    let mut inp = Inputs::default();
    let cfg = ws.config()?.unwrap_or(Value::Null);
    let dr = &cfg["teambit.dependencies/dependency-resolver"];
    for (key, lifecycle) in [("dependencies", "runtime"), ("devDependencies", "dev"), ("peerDependencies", "peer")] {
        for (name, v) in dr["policy"][key].as_object().into_iter().flatten() {
            let version = v.as_str().map(String::from).or_else(|| v["version"].as_str().map(String::from)).unwrap_or_default();
            inp.root_policy.push((name.clone(), version, lifecycle.to_string()));
        }
    }
    if let Some(o) = dr["overrides"].as_object() {
        inp.overrides = o.clone();
    }
    let mut env_order: Vec<(String, Option<String>)> = Vec::new();
    for c in comps {
        let Some(st) = status_report.components.iter().find(|st| st.id == c.id) else { continue };
        // the component's env as configured now (its version from the stored one when the config names none)
        let stored = c.version.as_ref().and_then(env_with_version);
        let (env, ver) = match st.issues.env.as_deref() {
            Some(e) => {
                let (id, ver) = ComponentId::parse_scoped(e);
                let id = id.to_string();
                let ver = ver.or_else(|| stored.as_ref().filter(|(s, _)| *s == id).map(|(_, v)| v.clone()));
                (id, ver)
            }
            None => stored.map(|(e, v)| (e, Some(v))).unwrap_or_else(|| ("teambit.harmony/node".to_string(), None)),
        };
        let env_key = match &ver {
            Some(v) => format!("{env}@{v}"),
            None => env.clone(),
        };
        if !env_order.iter().any(|(e, v)| *e == env && *v == ver) {
            env_order.push((env.clone(), ver.clone()));
        }
        let extensions: HashSet<String> = st.issues.extensions.iter().map(|(id, _, _)| id.split('@').next().unwrap_or(id).to_string()).collect();
        let packages = st.issues.ordered.packages.iter().map(|p| Pkg { name: p.name.clone(), version: p.version.clone(), lifecycle: p.lifecycle.to_string(), optional: p.optional == Some(true) }).collect();
        // the component's aspects (its env among them) are dev component dependencies in legacy's list, after the rest
        let aspect_deps: Vec<CompDep> = st
            .issues
            .extensions
            .iter()
            .filter_map(|(id, _, ver)| {
                let ver = ver.clone()?;
                let bare = id.split('@').next().unwrap_or(id);
                if crate::fs_version::is_core_aspect_id(bare) || st.issues.ordered.components.iter().any(|d| d.id.to_string() == bare) {
                    return None;
                }
                let pkg = component_package_name(&ComponentId::parse_scoped(bare).0);
                Some(CompDep { in_workspace: ws_packages.contains_key(&pkg), package_name: pkg, version: ver, lifecycle: "dev".to_string(), extension: true })
            })
            .collect();
        let components = st
            .issues
            .ordered
            .components
            .iter()
            .map(|d| {
                let bare = d.id.to_string();
                CompDep {
                    package_name: d.package_name.clone(),
                    version: d.version.clone(),
                    lifecycle: if d.dev { "dev" } else if d.peer_range.is_some() { "peer" } else { "runtime" }.to_string(),
                    in_workspace: ws_packages.contains_key(&d.package_name),
                    extension: extensions.contains(&bare) || bare == env,
                }
            })
            .chain(aspect_deps)
            // env peers that are components (an env.jsonc peer naming a component's package)
            .chain(st.issues.env_peer_components.iter().filter(|(cid, ..)| !st.issues.ordered.components.iter().any(|d| d.id == *cid)).map(|(_, version, _, pkg, _)| CompDep {
                package_name: pkg.clone(),
                version: version.clone(),
                lifecycle: "peer".to_string(),
                in_workspace: ws_packages.contains_key(pkg),
                extension: false,
            }))
            .collect();
        let missing = st.issues.missing_packages.iter().map(|m| (m.clone(), false)).collect();
        inp.comps.push(Comp { dir: c.root_dir.clone(), package_name: c.package_name.clone(), env: env_key, packages, components, missing });
    }
    for app in crate::apps::list(ws).map(|l| l.apps).unwrap_or_default() {
        let Some(c) = comps.iter().find(|c| c.id == app.id) else { continue };
        inp.apps.push(legacy_manifests::App { package_name: c.package_name.clone(), root_dir: format!("node_modules/.bit_roots/{}", app.id.to_string().replace('/', "_")) });
    }
    for (env, ver) in env_order {
        let id = match &ver {
            Some(v) => format!("{env}@{v}"),
            None => env.clone(),
        };
        let (cid, _) = ComponentId::parse_scoped(&env);
        let pkg = component_package_name(&cid);
        let core = crate::env_policy::is_core_env(&env);
        let in_ws = ws_packages.contains_key(&pkg);
        let mut self_peers = Vec::new();
        if let Some(policy) = env_peer_policy(ws, nm, &env, ver.as_deref().unwrap_or_default(), integrity) {
            match policy["peers"].as_array() {
                Some(peers) => {
                    for p in peers {
                        let (Some(name), Some(version)) = (p["name"].as_str(), p["version"].as_str()) else { continue };
                        if self_peers.iter().any(|(n, ..): &(String, String, bool, bool)| n == name) {
                            continue;
                        }
                        self_peers.push((name.to_string(), version.to_string(), p["workspaceSingleton"] == true, p["override"] == true));
                    }
                }
                // (an env without `peers`: its legacy peerDependencies, as core envs have them)
                None => {
                    for (name, v) in policy["peerDependencies"].as_object().into_iter().flatten() {
                        self_peers.push((name.clone(), v.as_str().unwrap_or("*").to_string(), false, false));
                    }
                }
            }
        }
        let external = !core && !in_ws;
        let dir = match (&ver, external) {
            (Some(v), true) => format!("{}@{v}", env.replace('/', "_")),
            _ => env.replace('/', "_"),
        };
        let package = match (&ver, external) {
            (Some(v), true) => Some((pkg, v.clone())),
            _ => None,
        };
        inp.envs.push(Env { id, self_peers, package, root_dir: format!("node_modules/.bit_roots/{dir}") });
    }
    Ok(inp)
}

/// The (name, specifier) pairs legacy's manifests ask for that no planned node satisfies: registry specifiers (ranges
/// and versions) of packages that aren't workspace components.
fn legacy_pins_missing(projects: &[legacy_manifests::Project], nodes: &BTreeSet<String>, is_component: impl Fn(&str) -> bool) -> Vec<(String, String)> {
    let mut by_name: HashMap<String, Vec<crate::semver::Semver>> = HashMap::new();
    for n in nodes {
        if let Some((name, v)) = parse_node_id(n) {
            if let Some(v) = crate::semver::Semver::parse(&v) {
                by_name.entry(name).or_default().push(v);
            }
        }
    }
    let mut out: Vec<(String, String)> = Vec::new();
    for p in projects {
        for m in [&p.manifest].into_iter().chain(p.raw.as_ref()) {
            for section in [&m.dependencies, &m.optional_dependencies, &m.dev_dependencies, &m.peer_dependencies] {
                for (name, spec) in section {
                    let Some(spec) = spec.as_str() else { continue };
                    if is_component(name) || out.iter().any(|(n, s)| n == name && s == spec) {
                        continue;
                    }
                    let Some(r) = range::Range::parse(spec).filter(|_| spec.starts_with(|c: char| c.is_ascii_digit() || "^~<>=*".contains(c))) else { continue };
                    if by_name.get(name).is_some_and(|vs| vs.iter().any(|v| r.satisfies(v))) {
                        continue;
                    }
                    out.push((name.clone(), spec.to_string()));
                }
            }
        }
    }
    out
}

/// How legacy's importers get bitx's nodes: a component's dependency the node bitx links for it (its own copy, else
/// the root's) when that fits the specifier, else the highest planned version that does (the root's first).
fn legacy_picker<'a>(nm: &'a Path, comps: &'a [WsComponent], nodes: &'a BTreeSet<String>, root_choice: &'a BTreeMap<&'a str, &'a str>) -> impl Fn(&str, &str, &str) -> Option<String> + 'a {
    let by_dir: HashMap<String, &String> = nodes.iter().map(|n| (node_dir(n), n)).collect();
    let mut by_name: HashMap<String, Vec<&String>> = HashMap::new();
    for n in nodes {
        if let Some((name, _)) = parse_node_id(n) {
            by_name.entry(name).or_default().push(n);
        }
    }
    let comp_by_dir: HashMap<&str, &WsComponent> = comps.iter().map(|c| (c.root_dir.as_str(), c)).collect();
    move |dir: &str, name: &str, spec: &str| -> Option<String> {
        // an npm alias: the aliased package at its range
        let (pkg, range) = match spec.strip_prefix("npm:") {
            Some(rest) => match rest[1..].find('@') {
                Some(i) => (rest[..i + 1].to_string(), rest[i + 2..].to_string()),
                None => (rest.to_string(), "*".to_string()),
            },
            None => (name.to_string(), spec.to_string()),
        };
        let parsed = range::Range::parse(&range);
        let fits = |n: &str| -> bool {
            let Some((nname, v)) = parse_node_id(n) else { return false };
            nname == pkg && parsed.as_ref().is_none_or(|r| crate::semver::Semver::parse(&v).is_some_and(|sv| r.satisfies(&sv)))
        };
        let own = comp_by_dir.get(dir).and_then(|c| fs::read_link(nm.join(&c.package_name).join("node_modules").join(name)).ok()).and_then(|t| {
            let parts: Vec<String> = t.components().map(|p| p.as_os_str().to_string_lossy().to_string()).collect();
            let at = parts.iter().position(|p| p == ".pnpm")?;
            by_dir.get(parts.get(at + 1)?).map(|n| n.to_string())
        });
        let root = root_choice.get(name).map(|n| n.to_string());
        for c in [&own, &root].into_iter().flatten() {
            if fits(c) {
                return Some(c.clone());
            }
        }
        let mut best: Option<(&String, crate::semver::Semver)> = None;
        for n in by_name.get(&pkg).into_iter().flatten() {
            if !fits(n) {
                continue;
            }
            let Some(v) = parse_node_id(n).and_then(|(_, v)| crate::semver::Semver::parse(&v)) else { continue };
            let better = match &best {
                None => true,
                Some((b, bv)) => v > *bv || (v == *bv && (n.len(), n.as_str()) < (b.len(), b.as_str())),
            };
            if better {
                best = Some((n, v));
            }
        }
        best.map(|(n, _)| n.clone()).or(own).or(root)
    }
}

/// `BITX_LEGACY_MANIFESTS=<file>`: the manifests legacy would hand pnpm, as bitx computes them (for comparing with
/// legacy's own).
fn dump_legacy_manifests(path: &std::ffi::OsStr, projects: &[legacy_manifests::Project], overrides: &serde_json::Map<String, Value>) -> Result<()> {
    let mut out = serde_json::Map::new();
    for p in projects {
        out.insert(p.dir.clone(), json!({ "manifest": p.manifest.to_json(), "raw": p.raw.as_ref().map(|r| r.to_json()) }));
    }
    fs::write(path, serde_json::to_vec_pretty(&json!({ "projects": out, "overrides": overrides }))?)?;
    Ok(())
}

/// The workspace's projects as pnpm importers: the root with the workspace's own dependencies, and each component with
/// what it declares - resolved to the node it gets (its own copy in `node_modules/<pkg>/node_modules`, else the root's),
/// workspace components as links.
fn pnpm_importers(
    nm: &Path,
    comps: &[WsComponent],
    status_report: &crate::status::StatusReport,
    root_deps: &BTreeMap<String, String>,
    root_choice: &BTreeMap<&str, &str>,
    nodes: &BTreeSet<String>,
    ws_packages: &HashMap<String, &WsComponent>,
) -> Vec<pnpm_lock::Importer> {
    use pnpm_lock::{DepTarget, Importer, ImporterDep};
    let by_dir: HashMap<String, &String> = nodes.iter().map(|n| (node_dir(n), n)).collect();
    let target = |c: Option<&WsComponent>, name: &str| -> Option<DepTarget> {
        if let Some(other) = ws_packages.get(name) {
            return Some(DepTarget::Component(other.root_dir.clone()));
        }
        // a component's own copy: linked into .pnpm/<node>/node_modules/<name>
        let own = c.and_then(|c| fs::read_link(nm.join(&c.package_name).join("node_modules").join(name)).ok()).and_then(|t| {
            let parts: Vec<String> = t.components().map(|p| p.as_os_str().to_string_lossy().to_string()).collect();
            let at = parts.iter().position(|p| p == ".pnpm")?;
            by_dir.get(parts.get(at + 1)?).map(|n| n.to_string())
        });
        own.or_else(|| root_choice.get(name).map(|n| n.to_string())).map(DepTarget::Node)
    };
    let dep = |name: &str, section: &'static str, specifier: &str, target: DepTarget| -> ImporterDep {
        let specifier = match (&target, specifier) {
            (DepTarget::Component(_), _) => "workspace:*".to_string(),
            (DepTarget::Node(n), "") => parse_node_id(n).map(|(_, v)| v).unwrap_or_default(),
            (_, s) => s.to_string(),
        };
        ImporterDep { name: name.to_string(), section, specifier, target }
    };
    let mut out = vec![Importer {
        dir: ".".to_string(),
        deps: root_deps.iter().filter_map(|(name, range)| Some(dep(name, "dependencies", range, target(None, name)?))).collect(),
    }];
    for c in comps {
        let Some(st) = status_report.components.iter().find(|st| st.id == c.id) else { continue };
        let mut seen: HashSet<String> = HashSet::new();
        let mut deps = Vec::new();
        for p in &st.issues.ordered.packages {
            let section = if p.optional == Some(true) {
                "optionalDependencies"
            } else if p.lifecycle == "dev" {
                "devDependencies"
            } else {
                // peers too: pnpm installs a project's peers (autoInstallPeers)
                "dependencies"
            };
            if seen.insert(p.name.clone()) {
                if let Some(t) = target(Some(c), &p.name) {
                    deps.push(dep(&p.name, section, &p.version, t));
                }
            }
        }
        for d in &st.issues.ordered.components {
            let version = if crate::hash::is_hash(&d.version) { format!("0.0.0-{}", d.version) } else { d.version.clone() };
            let specifier = d.peer_range.clone().unwrap_or(version);
            if seen.insert(d.package_name.clone()) {
                if let Some(t) = target(Some(c), &d.package_name) {
                    deps.push(dep(&d.package_name, if d.dev { "devDependencies" } else { "dependencies" }, &specifier, t));
                }
            }
        }
        out.push(Importer { dir: c.root_dir.clone(), deps });
    }
    out
}

/// `bitx install <packages>` (legacy `bit install <pkg>`): each package goes into workspace.jsonc's
/// dependency policy - `dependencies`, or `peerDependencies` with `peer` - as given (`name@range`) or as
/// `<prefix><latest>` (`^` by default), comments and formatting kept. Returns (name, range, field).
pub fn add_to_policy(ws: &Workspace, specs: &[String], peer: bool, prefix: &str) -> Result<Vec<(String, String, &'static str)>> {
    let regs = Registries::load(&ws.root, crate::remote::GlobalConfig::load().token());
    let dl = Downloader::new();
    let age = age_policy(ws)?;
    let field = if peer { "peerDependencies" } else { "dependencies" };
    let path = ws.root.join(crate::workspace::WORKSPACE_JSONC);
    let mut src = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let mut added = Vec::new();
    for spec in specs {
        // `@scope/name@range`: the version separator is an `@` after the first character
        let (name, range) = match spec[1..].find('@') {
            Some(i) => (spec[..i + 1].to_string(), spec[i + 2..].to_string()),
            None => (spec.clone(), String::new()),
        };
        anyhow::ensure!(!name.is_empty() && !name.contains(' '), "{spec}: not a package name");
        let range = if range.is_empty() || range == "latest" {
            format!("{prefix}{}", resolve::latest_allowed(&dl, &regs, &name, &age)?)
        } else if range.starts_with('~') || range.starts_with('^') || crate::semver::Semver::parse(&range).is_some() {
            range
        } else {
            // another range (`1`, `>=2`): the prefix and the version it resolves to (legacy getVersionWithSavePrefix)
            let meta = dl.metadata(&regs, &name, age.applies(&name, &regs))?;
            match resolve::pick_allowed(&meta, &name, &regs, &range, &age) {
                Some(v) => format!("{prefix}{v}"),
                None => anyhow::bail!("{name}@{range}: no published version satisfies it"),
            }
        };
        src = crate::workspace::jsonc::set_string(&src, &["teambit.dependencies/dependency-resolver", "policy", field, &name], &range)?;
        added.push((name, range, field));
    }
    // valid before it's written
    crate::workspace::jsonc::parse(&src)?;
    fs::write(&path, src)?;
    Ok(added)
}

/// bit.lock's packages, written when they differ from what's there (or it's missing, or an older version):
/// an install that changes nothing leaves it alone. Returns whether it was written.
/// A packages section's non-empty sections (what a lock records).
fn lock_sections(v: &Value) -> BTreeMap<String, Value> {
    v.as_object().into_iter().flatten().filter(|(_, s)| s.as_object().is_some_and(|o| !o.is_empty())).map(|(k, s)| (k.clone(), s.clone())).collect()
}

fn write_lock_if_changed(root: &Path, packages: Value) -> Result<bool> {
    let lock = crate::workspace::manifest::read_lock_value(root)?;
    if lock["lockfileVersion"].as_u64() == Some(2) && lock_sections(&lock["packages"]) == lock_sections(&packages) {
        return Ok(false);
    }
    crate::workspace::manifest::write_packages(root, &packages)?;
    Ok(true)
}

/// Switching lanes: bit.lock goes with the lane, like a lockfile with its branch. The current one is kept as
/// `from`'s (`node_modules/.bitx-locks/`, never committed) and `to`'s comes back if it has one, so the install that
/// follows starts from the versions that lane had - nothing to resolve unless the lane itself changed. Returns
/// whether a lock was restored.
pub fn swap_lock_for_lane(root: &Path, from: &str, to: &str) -> Result<bool> {
    let dir = root.join("node_modules").join(".bitx-locks");
    let key = |lane: &str| dir.join(format!("{}.lock", lane.replace('/', "+")));
    let lock = root.join(crate::workspace::manifest::LOCK);
    if !root.join("node_modules").is_dir() {
        return Ok(false);
    }
    fs::create_dir_all(&dir)?;
    if lock.exists() {
        fs::copy(&lock, key(from))?;
    }
    // pnpm mode's lockfile (one bitx wrote) goes with the lane the same way
    let pnpm_key = |lane: &str| dir.join(format!("{}.pnpm-lock.yaml", lane.replace('/', "+")));
    let pnpm_lock = root.join(pnpm_lock::PNPM_LOCK);
    if pnpm_lock::written_by_bitx(root) {
        fs::copy(&pnpm_lock, pnpm_key(from))?;
    }
    let mut restored = false;
    if pnpm_key(to).exists() {
        fs::copy(pnpm_key(to), &pnpm_lock)?;
        restored = true;
    }
    if key(to).exists() {
        fs::copy(key(to), &lock)?;
        restored = true;
    }
    Ok(restored)
}

/// Marks packages an install left in .pnpm because an app was running: the next install after it stops removes them.
const PRUNE_PENDING: &str = ".bitx-prune-pending";

/// Whether an app of this workspace is running (`bitx run`: a node process whose arguments name the workspace's
/// node_modules).
fn apps_running(nm: &Path) -> bool {
    let Ok(out) = std::process::Command::new("ps").args(["-axo", "args="]).output() else { return false };
    // paths compared resolved (the app may name /tmp/x, the install /private/tmp/x)
    let Ok(target) = nm.canonical() else { return false };
    let root = target.parent().map(Path::to_path_buf);
    let text = String::from_utf8_lossy(&out.stdout);
    // a `bitx run` app (its paths in this node_modules), or one of `bitx start`'s preview servers (this workspace)
    let app = text
        .lines()
        .filter(|l| l.contains("bitx-run-"))
        .flat_map(|l| l.split_whitespace())
        .filter_map(|tok| tok.find("/node_modules").map(|i| &tok[..i + "/node_modules".len()]))
        .any(|p| Path::new(p).canonical().is_ok_and(|c| c == target));
    app || text
        .lines()
        .filter(|l| l.contains("bitx-preview-host"))
        .flat_map(|l| l.split_whitespace())
        .any(|tok| root.as_ref().is_some_and(|r| Path::new(tok).canonical().is_ok_and(|c| &c == r)))
}

/// npm aliases (`"ramda": "npm:@pnpm/ramda@0.28.1"`) of the packages no bit.lock entry describes - a component's stored
/// graph records a dependency by its package id only (legacy's graph keeps no name for a transitive dependency): from
/// the package's manifest in the store, so the dependency is linked under the name its dependent requires
/// (`ramda`, not `@pnpm/ramda`: "Cannot find module 'ramda/src/isEmpty'").
fn manifest_aliases(
    nodes: &BTreeSet<String>,
    edges: &BTreeMap<String, BTreeSet<String>>,
    recorded: &BTreeMap<String, Value>,
    versions: &BTreeMap<(String, String), String>,
    store: &Store,
    aliases: &mut HashMap<(String, String), String>,
) {
    let recorded_bases: HashSet<&str> = recorded.keys().map(|k| peers::split_node_id(k).0).collect();
    let mut seen: HashSet<&str> = HashSet::new();
    for n in nodes {
        let base = peers::split_node_id(n).0;
        if !seen.insert(base) || recorded_bases.contains(base) {
            continue;
        }
        let Some(deps) = edges.get(n).filter(|d| !d.is_empty()) else { continue };
        let Some((name, ver)) = parse_node_id(base) else { continue };
        let Some(i) = versions.get(&(name, ver)).filter(|i| store.has(i)) else { continue };
        let Ok(text) = store.path_for(i).and_then(|d| Ok(fs::read_to_string(d.join("package.json"))?)) else { continue };
        if !text.contains("npm:") {
            continue;
        }
        let Ok(manifest) = serde_json::from_str::<Value>(&text) else { continue };
        aliases_from_manifest(base, deps, &manifest, aliases);
    }
}

/// A stored graph's package depending on two versions of one name (`@isaacs/cliui` on string-width 5 and, as
/// `string-width-cjs`, string-width 4): one of them is an npm alias, named before anything is planned by name - else
/// the plan keeps one of the two (each dependent links one package per name). From the package's manifest: the store's
/// copy, else the registry's.
fn duplicate_name_aliases(
    edges: &BTreeMap<String, BTreeSet<String>>,
    integrity: &BTreeMap<String, String>,
    regs: &Registries,
    store: Option<&Store>,
    aliases: &mut HashMap<(String, String), String>,
) {
    let dl = Downloader::new();
    let mut done: HashSet<&str> = HashSet::new();
    for (id, deps) in edges {
        let base = peers::split_node_id(id).0;
        let mut names: HashMap<String, usize> = HashMap::new();
        for d in deps {
            if let Some((n, _)) = parse_node_id(d) {
                *names.entry(n).or_default() += 1;
            }
        }
        if !names.values().any(|n| *n > 1) || !done.insert(base) {
            continue;
        }
        if deps.iter().any(|d| aliases.contains_key(&(base.to_string(), peers::split_node_id(d).0.to_string()))) {
            continue;
        }
        let Some((name, ver)) = parse_node_id(base) else { continue };
        let from_store = store
            .zip(integrity.get(base))
            .filter(|(st, i)| st.has(i))
            .and_then(|(st, i)| st.path_for(i).ok())
            .and_then(|d| fs::read(d.join("package.json")).ok())
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        let manifest = from_store.or_else(|| dl.metadata(regs, &name, false).ok().map(|m| m["versions"][&ver].clone()).filter(|m| m.is_object()));
        if let Some(m) = manifest {
            aliases_from_manifest(base, deps, &m, aliases);
        }
    }
}

/// The npm aliases `manifest` declares, for the dependencies of `base` among `deps`: (base, dependency) → alias. A
/// dependency on the target under its own name too keeps that one (the alias takes the version its range allows that
/// the other's doesn't).
fn aliases_from_manifest(base: &str, deps: &BTreeSet<String>, manifest: &Value, aliases: &mut HashMap<(String, String), String>) {
    for key in ["dependencies", "optionalDependencies"] {
        for (alias, spec) in manifest[key].as_object().into_iter().flatten() {
            let Some(target_spec) = spec.as_str().and_then(|s| s.trim().strip_prefix("npm:")) else { continue };
            // the version separator is the last `@` past a scope's leading one
            let (target, alias_range) = match target_spec.get(1..).and_then(|r| r.rfind('@')) {
                Some(at) => (&target_spec[..at + 1], &target_spec[at + 2..]),
                None => (target_spec, "*"),
            };
            if target == alias {
                continue;
            }
            let own_range = manifest["dependencies"][target].as_str().or_else(|| manifest["optionalDependencies"][target].as_str());
            let fits = |r: &str, v: &str| range::Range::parse(r).zip(crate::semver::Semver::parse(v)).is_some_and(|(r, v)| r.satisfies(&v));
            let candidates: Vec<&String> = deps.iter().filter(|d| parse_node_id(d).is_some_and(|(dn, _)| dn == target)).collect();
            let pick = candidates.iter().find(|d| {
                let v = parse_node_id(peers::split_node_id(d).0).map(|(_, v)| v).unwrap_or_default();
                fits(alias_range, &v) && own_range.is_none_or(|own| !fits(own, &v))
            });
            // (declared under its own name too, with one copy satisfying both: the plain name keeps it)
            let pick = match (pick, own_range) {
                (Some(p), _) => Some(*p),
                (None, None) if candidates.len() == 1 => Some(candidates[0]),
                _ => None,
            };
            if let Some(d) = pick {
                aliases.entry((base.to_string(), peers::split_node_id(d).0.to_string())).or_insert_with(|| alias.clone());
            }
        }
    }
}

/// A package's non-optional peers (name, range).
fn required_peers(meta: &Value) -> Vec<(String, String)> {
    meta["peerDependencies"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(n, _)| meta["peerDependenciesMeta"][n.as_str()]["optional"].as_bool() != Some(true))
        .filter_map(|(n, r)| r.as_str().map(|r| (n.clone(), range::peer_range(r))))
        .collect()
}

/// The packages (name, version) the plan names as some package's dependency that nothing describes: no edges of their
/// own (a stored graph's, a bit.lock entry's) and no stored graph entry with an integrity (a package
/// without dependencies). Workspace components are linked, never installed: not these.
/// The recorded packages (bit.lock's `resolved` entries) whose manifest - the package's package.json in the store -
/// declares a dependency the entry doesn't record: a registry dependency (not a git / file / link spec), neither
/// optional nor bundled. Packages not in the store aren't judged.
fn entries_missing_dependencies(cache_pkgs: &BTreeMap<String, Value>, store: &Store) -> Vec<String> {
    let mut out = Vec::new();
    for (id, entry) in cache_pkgs {
        let Some(integrity) = entry["integrity"].as_str() else { continue };
        let Ok(dir) = store.path_for(integrity) else { continue };
        if !dir.join(".complete").exists() {
            continue;
        }
        let Some(manifest) = fs::read(dir.join("package.json")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { continue };
        if !missing_dependencies(&manifest, entry).is_empty() {
            out.push(id.clone());
        }
    }
    out
}

/// The dependencies `manifest` declares that a bit.lock `entry` (its `deps`, by name or `aliases`) doesn't record.
fn missing_dependencies(manifest: &Value, entry: &Value) -> Vec<String> {
    let aliases = &entry["aliases"];
    let recorded: HashSet<String> = entry["deps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| d.as_str())
        .filter_map(|d| aliases[d].as_str().map(String::from).or_else(|| parse_node_id(peers::split_node_id(d).0).map(|(n, _)| n)))
        .collect();
    let bundled: HashSet<&str> = ["bundleDependencies", "bundledDependencies"].iter().flat_map(|k| manifest[*k].as_array().into_iter().flatten().filter_map(|v| v.as_str())).collect();
    manifest["dependencies"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(name, range)| {
            let range = range.as_str().unwrap_or("*");
            let registry = !(range.contains(':') && !range.starts_with("npm:")) && !range.contains('/') && !range.starts_with("git") && !range.starts_with("http");
            registry && !recorded.contains(name.as_str()) && !bundled.contains(name.as_str()) && manifest["optionalDependencies"][name.as_str()].is_null()
        })
        .map(|(name, _)| name.clone())
        .collect()
}

fn undescribed_dependencies(
    edges: &BTreeMap<String, BTreeSet<String>>,
    described: &HashSet<&str>,
    integrity: &BTreeMap<String, String>,
    ws_packages: &HashMap<String, &WsComponent>,
) -> Vec<(String, String)> {
    let recorded: HashSet<&str> = integrity.keys().map(|k| peers::split_node_id(k).0).collect();
    let mut found: BTreeSet<(String, String)> = BTreeSet::new();
    for dep in edges.values().flatten() {
        let base = peers::split_node_id(dep).0;
        if described.contains(base) || recorded.contains(base) {
            continue;
        }
        // (a workspace component's own version, or a snap, is the workspace's copy; another version is the registry's)
        if let Some((name, ver)) = parse_node_id(base).filter(|(n, v)| ws_packages.get(n).is_none_or(|c| !workspace_provides(c, v))) {
            found.insert((name, ver));
        }
    }
    found.into_iter().collect()
}

/// A locked version nothing records the dependencies of, described from what's already here instead of the registry:
/// its manifest from the store (by a known integrity) or from the `.pnpm` node an earlier install laid out, and its
/// dependencies - none when the manifest declares none, else each one it declares, linked next to it in that node (an
/// optional one may be absent). None when they don't say (a dependency missing there, an npm alias): the registry
/// describes it.
fn describe_installed(nm: &Path, store: Option<&Store>, integrity: Option<&str>, name: &str, ver: &str) -> Option<(Value, Vec<String>)> {
    let siblings = nm.join(".pnpm").join(node_dir(&format!("{name}@{ver}"))).join("node_modules");
    let manifest_at = |dir: &Path| fs::read(dir.join("package.json")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    let manifest = store
        .zip(integrity)
        .filter(|(st, i)| st.has(i))
        .and_then(|(st, i)| st.path_for(i).ok())
        .and_then(|d| manifest_at(&d))
        .or_else(|| manifest_at(&siblings.join(name)))
        .filter(|m| m["name"] == name && m["version"] == ver)?;
    let mut deps = Vec::new();
    for (key, optional) in [("dependencies", false), ("optionalDependencies", true)] {
        for (dep, spec) in manifest[key].as_object().into_iter().flatten() {
            if spec.as_str().is_some_and(|s| s.starts_with("npm:")) {
                return None;
            }
            // (a sibling the declared range doesn't allow isn't its dependency: a workspace component an earlier install
            // linked in its place)
            let allowed = |v: &str| spec.as_str().and_then(range::Range::parse).zip(crate::semver::Semver::parse(v)).is_none_or(|(r, v)| r.satisfies(&v));
            match manifest_at(&siblings.join(dep)).filter(|m| m["name"] == dep.as_str()).and_then(|m| m["version"].as_str().map(String::from)).filter(|v| allowed(v)) {
                Some(v) => deps.push(format!("{dep}@{v}")),
                None if optional => {}
                None => return None,
            }
        }
    }
    deps.sort();
    deps.dedup();
    Some((manifest, deps))
}

/// Whether node `n` (`name@ver`, with its peers) has its package in `.pnpm`, as an earlier install laid it out.
fn installed_node(nm: &Path, n: &str, name: &str, ver: &str) -> bool {
    let pj = nm.join(".pnpm").join(node_dir(n)).join("node_modules").join(name).join("package.json");
    fs::read(pj).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).is_some_and(|m| m["name"] == name && m["version"] == ver)
}

/// Whether a dependency on version `ver` of a workspace component's package is the component itself: its own
/// version, or a snap (`0.0.0-<hash>`, built where it's linked). Another version - a registry package pinning
/// spinner@1.0.213 while the workspace has 6.2.2 - is installed from the registry, as pnpm links a workspace package
/// only when its version satisfies the range (Bit's linkWorkspacePackages).
fn workspace_provides(c: &WsComponent, ver: &str) -> bool {
    // (a component not snapped yet: `0.0.0`, the version its link node gets - aspect_rule_for's workspace aspects)
    ver == c.bitmap_version || (c.bitmap_version.is_empty() && ver == "0.0.0") || ver.strip_prefix("0.0.0-").is_some_and(crate::hash::is_hash) || c.version.as_ref().and_then(|v| v.value["version"].as_str()).is_some_and(|v| v == ver)
}

/// The aspect rule (aspects.rs) for what the install has merged so far: which packages are aspects - workspace
/// components among them -, the version each gets, and the Harmony apps' own pins.
#[allow(clippy::too_many_arguments)]
fn aspect_rule_for(
    ws: &Workspace,
    detector: &aspects::Detector,
    comps: &[WsComponent],
    report: &crate::status::StatusReport,
    edges: &BTreeMap<String, BTreeSet<String>>,
    root_votes: &BTreeMap<String, BTreeMap<String, usize>>,
    integrity: &BTreeMap<String, String>,
    foreign: &HashSet<String>,
    root_deps: &BTreeMap<String, String>,
    exempt: &HashSet<String>,
) -> aspects::Rule {
    // (`"aspectsAsPeers": false`: every dependent gets the version it pins, as legacy installs them)
    if !aspects::enabled(ws.config().ok().flatten().as_ref()) {
        return aspects::Rule::default();
    }
    let status_of = |c: &WsComponent| report.components.iter().find(|st| st.id == c.id);
    let env_of = |c: &WsComponent| status_of(c).and_then(|st| st.issues.env.clone()).or_else(|| c.version.as_ref().and_then(|v| v.env()));
    let mut ws_aspects: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut app_types: BTreeSet<String> = BTreeSet::new();
    for c in comps {
        let dir = ws.root.join(&c.root_dir);
        app_types.extend(aspects::workspace_app_types(&dir));
        if !aspects::workspace_component_is_aspect(&dir, env_of(c).as_deref()) {
            continue;
        }
        // the node id linked to the component (one no registry version is: never laid out from the store), and the
        // version a range is checked against (a snap's package version is 0.0.0-<hash>; a new component's 0.0.0)
        let at = if c.bitmap_version.is_empty() { "0.0.0" } else { c.bitmap_version.as_str() };
        let version = if crate::hash::is_hash(at) { format!("0.0.0-{at}") } else { at.to_string() };
        ws_aspects.insert(c.package_name.clone(), (format!("{}@{at}", c.package_name), version));
    }
    let declared_by = |c: &WsComponent| -> Vec<(String, String)> {
        let Some(st) = status_of(c) else { return vec![] };
        let packages = st.issues.ordered.packages.iter().filter(|p| p.lifecycle != "peer" && !p.version.is_empty()).map(|p| (p.name.clone(), p.version.clone()));
        let components = st.issues.ordered.components.iter().filter(|d| d.peer_range.is_none() && !d.version.is_empty()).map(|d| {
            let version = if crate::hash::is_hash(&d.version) { format!("0.0.0-{}", d.version) } else { d.version.clone() };
            (d.package_name.clone(), version)
        });
        packages.chain(components).collect()
    };
    // (packages not laid out here - other platforms' - are never read)
    let edges_here: BTreeMap<String, BTreeSet<String>> =
        edges.iter().filter(|(id, _)| !foreign.contains(peers::split_node_id(id).0)).map(|(id, d)| (id.clone(), d.iter().filter(|d| !foreign.contains(peers::split_node_id(d).0)).cloned().collect())).collect();
    let mut inputs = aspects::Inputs { edges: &edges_here, root_votes, integrity, ws_aspects: &ws_aspects, exempt, policy: root_deps, apps: &[] };
    let rule = aspects::plan(detector, &inputs);
    // Harmony apps, once the aspects read have said which application types they register
    app_types.extend(detector.app_types());
    let apps: Vec<(ComponentId, Vec<(String, String)>)> =
        comps.iter().filter(|c| aspects::is_harmony_app(&ws.root.join(&c.root_dir), &app_types)).map(|c| (c.id.clone(), declared_by(c))).collect();
    if apps.is_empty() {
        return rule;
    }
    inputs.apps = &apps;
    aspects::plan(detector, &inputs)
}

/// A locked package's record (a bit.lock `resolved` entry) into the install's state.
#[allow(clippy::too_many_arguments)]
fn adopt_locked(
    id: &str,
    p: &Value,
    integrity: &mut BTreeMap<String, String>,
    bins: &mut HashMap<String, bool>,
    foreign: &mut HashSet<String>,
    edges: &mut BTreeMap<String, BTreeSet<String>>,
    aliases: &mut HashMap<(String, String), String>,
    peer_ranges: &mut HashMap<String, Vec<(String, String)>>,
    recorded_peers: &mut HashMap<String, HashSet<String>>,
) {
    let id = id.to_string();
    if let Some(m) = p["peers"].as_object() {
        recorded_peers.entry(id.clone()).or_default().extend(m.keys().cloned());
        let meta = json!({ "peerDependencies": p["peers"], "peerDependenciesMeta": optional_meta(p) });
        let peers_of = required_peers(&meta);
        if !peers_of.is_empty() {
            peer_ranges.entry(id.clone()).or_insert(peers_of);
        }
    }
    if let Some(i) = p["integrity"].as_str() {
        integrity.insert(id.clone(), i.to_string());
    }
    if p["hasBin"].as_bool() == Some(true) {
        bins.insert(id.clone(), true);
    }
    if !platform_supported(p) {
        foreign.insert(id.clone());
    }
    edges.entry(id.clone()).or_default().extend(p["deps"].as_array().into_iter().flatten().filter_map(|d| d.as_str().map(String::from)));
    for (target, alias) in p["aliases"].as_object().into_iter().flatten() {
        if let Some(a) = alias.as_str() {
            aliases.insert((id.clone(), target.clone()), a.to_string());
        }
    }
}

/// `node_modules/.bitx-install.lock` (the owner's pid) for the length of an install. Another live install
/// is waited for; a lock left by a process that died is taken over.
/// Creating and removing it changes node_modules' own mtime, and Bit drops its whole dependencies cache
/// (`.bit/cache/components/deps`) when node_modules is newer than the cache's oldest entry. A `bitx run` after an
/// install that changed nothing then recomputed the dependencies of every component it loaded: minutes, not seconds,
/// in a workspace of hundreds. So an install that leaves node_modules as it was ([`InstallLock::node_modules_unchanged`])
/// gives node_modules its mtime back.
struct InstallLock {
    path: PathBuf,
    mtime: NodeModulesMtime,
    unchanged: bool,
}

impl InstallLock {
    fn acquire(nm: &Path) -> Result<Self> {
        fs::create_dir_all(nm)?;
        let path = nm.join(".bitx-install.lock");
        let started = Instant::now();
        let mut said = false;
        loop {
            // (as it is once the install this one waited for is done)
            let mtime = NodeModulesMtime::capture(nm);
            match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut f) => {
                    use std::io::Write;
                    let _ = write!(f, "{}", std::process::id());
                    return Ok(Self { path, mtime, unchanged: false });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let owner: Option<u32> = fs::read_to_string(&path).ok().and_then(|s| s.trim().parse().ok());
                    let alive = owner.is_some_and(process_alive);
                    let old = fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|d| d.as_secs() > 30 * 60);
                    if !alive || old {
                        // the install that held it is gone
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    if !said {
                        eprintln!("bitx: waiting for another bitx install in this workspace (pid {})…", owner.unwrap_or(0));
                        said = true;
                    }
                    if started.elapsed().as_secs() > 15 * 60 {
                        return Err(anyhow::anyhow!("another bitx install (pid {}) has held this workspace for 15 minutes", owner.unwrap_or(0)));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
}

impl InstallLock {
    /// This install left node_modules as it was: its mtime is given back once the lock is removed.
    fn node_modules_unchanged(&mut self) {
        self.unchanged = true;
    }
}

impl Drop for InstallLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        if self.unchanged {
            self.mtime.restore();
        }
    }
}

/// node_modules' own mtime and entries, to give the mtime back after bitx's own bookkeeping in it (a lock file
/// created and removed) when nothing else changed: Bit compares it with its dependencies cache ([`InstallLock`]).
pub(crate) struct NodeModulesMtime {
    dir: PathBuf,
    taken: Option<(std::time::SystemTime, std::collections::BTreeSet<std::ffi::OsString>)>,
}

impl NodeModulesMtime {
    pub(crate) fn capture(dir: &Path) -> Self {
        let taken = fs::metadata(dir).and_then(|m| m.modified()).ok().zip(Self::entries(dir));
        Self { dir: dir.to_path_buf(), taken }
    }

    fn entries(dir: &Path) -> Option<std::collections::BTreeSet<std::ffi::OsString>> {
        Some(fs::read_dir(dir).ok()?.filter_map(|e| e.ok().map(|e| e.file_name())).collect())
    }

    /// The mtime as captured, when node_modules has the same entries as then (something else that added or removed
    /// one keeps the mtime it gave it).
    pub(crate) fn restore(&self) {
        let Some((mtime, entries)) = &self.taken else { return };
        if Self::entries(&self.dir).as_ref() != Some(entries) || fs::metadata(&self.dir).and_then(|m| m.modified()).ok() == Some(*mtime) {
            return;
        }
        if let Err(e) = crate::platform::set_dir_mtime(&self.dir, *mtime) {
            crate::progress::log(&format!("install: node_modules' mtime not restored: {e}"));
        }
    }
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    // signal 0: only checks that the process exists (EPERM: it exists, owned by someone else)
    unsafe { libc::kill(pid as i32, 0) == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) }
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    // a handle to it, and its exit code still STILL_ACTIVE; one it may not open (access denied) exists
    use std::ffi::c_void;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    const ERROR_ACCESS_DENIED: i32 = 5;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn GetExitCodeProcess(process: *mut c_void, code: *mut u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return std::io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED);
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code) != 0;
        CloseHandle(h);
        !ok || code == STILL_ACTIVE
    }
}

#[cfg(not(any(unix, windows)))]
fn process_alive(_pid: u32) -> bool {
    // no cheap check: a lock is held until it's 30 minutes old
    true
}

/// Remove broken symlinks at node_modules' top level and in its @scope dirs.
fn remove_dangling_links(nm: &Path) -> Result<usize> {
    let mut removed = 0;
    let Ok(rd) = fs::read_dir(nm) else { return Ok(0) };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let entries: Vec<PathBuf> =
            if name.starts_with('@') { fs::read_dir(e.path()).map(|r| r.flatten().map(|x| x.path()).collect()).unwrap_or_default() } else { vec![e.path()] };
        for p in entries {
            if fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) && fs::metadata(&p).is_err() {
                crate::platform::remove_symlink(&p)?;
                removed += 1;
            }
        }
    }
    Ok(removed)
}

/// A `.pnpm` node's `node_modules`: the dependency links whose names `wanted` doesn't have go (the package's own
/// directory is a real one, never a link).
fn remove_unplanned_links(base: &Path, wanted: &HashSet<String>) {
    let Ok(rd) = fs::read_dir(base) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let entries: Vec<(String, PathBuf)> = if name.starts_with('@') {
            fs::read_dir(e.path()).map(|r| r.flatten().map(|x| (format!("{name}/{}", x.file_name().to_string_lossy()), x.path())).collect()).unwrap_or_default()
        } else {
            vec![(name, e.path())]
        };
        for (link, p) in entries {
            if !wanted.contains(&link) && fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) {
                crate::platform::remove_link(&p);
            }
        }
    }
}

/// The root's links into the virtual store (`node_modules/.pnpm`) whose names the plan doesn't link at the root go:
/// an older install's (another version's plan, pnpm's public hoist), which every tool resolving from the root still
/// finds - a stale `@types/*` there becomes an implicit type library of every compile. Only such links, the kind the
/// root-link pass makes: never a directory, Bit's runtime links or a link elsewhere (`npm link`).
fn remove_unplanned_root_links(nm: &Path, planned: &BTreeSet<&str>) {
    let store = nm.join(".pnpm");
    for (name, p) in top_level_entries(nm) {
        let Ok(target) = fs::read_link(&p) else { continue };
        let at = if target.is_absolute() { target } else { p.parent().unwrap_or(nm).join(target) };
        if !planned.contains(name.as_str()) && crate::build_store::normalize(&at).starts_with(&store) {
            crate::platform::remove_link(&p);
        }
    }
}

/// The root's copy of a version is the only one (pnpm's dedupePeerDependents): another node of that version - webpack
/// 5.108.4 recorded with other optional peers (esbuild, postcss), another directory, another module instance - goes to
/// the root's, in the edges and in the root votes.
fn dedupe_to_root_copies(
    edges: &mut BTreeMap<String, BTreeSet<String>>,
    root_votes: &mut BTreeMap<String, BTreeMap<String, usize>>,
    peer_ranges: &HashMap<String, Vec<(String, String)>>,
    exception_ids: &HashSet<String>,
) {
    let mut same: HashMap<String, String> = HashMap::new();
    let mut ids: BTreeSet<&String> = edges.keys().collect();
    ids.extend(edges.values().flatten());
    // (only when the root's copy has peers the package accepts: @rspack/dev-server@2.2.0 wants
    // "@rspack/core": "^2.0.0", so the root's copy resolved with core 1.7.11 isn't its copy)
    let peers_fit = |root: &str| -> bool {
        let (base, groups) = peers::split_node_id(root);
        let Some(ranges) = peer_ranges.get(base) else { return true };
        groups.iter().all(|g| {
            let Some((name, ver)) = parse_node_id(g) else { return true };
            match (ranges.iter().find(|(q, _)| *q == name), crate::semver::Semver::parse(&ver)) {
                (Some((_, range)), Some(v)) => range::Range::parse(range).is_none_or(|r| r.satisfies(&v)),
                _ => true,
            }
        })
    };
    for id in ids {
        let Some((name, _)) = parse_node_id(id) else { continue };
        let Some(root) = root_votes.get(&name).and_then(top_vote).map(|(id, _)| id.clone()) else { continue };
        if *id != root && peers::split_node_id(id).0 == peers::split_node_id(&root).0 && !exception_ids.contains(id) && peers_fit(&root) {
            same.insert(id.clone(), root);
        }
    }
    if !same.is_empty() {
        edges.retain(|id, _| !same.contains_key(id));
        for (id, deps) in edges.iter_mut() {
            let moved: Vec<String> = deps.iter().filter(|d| same.contains_key(*d)).cloned().collect();
            for d in moved {
                deps.remove(&d);
                if same[&d] != *id {
                    deps.insert(same[&d].clone());
                }
            }
        }
        // ...and a root candidate that was such a copy votes for the root's: left as is, it names a node the plan
        // no longer has (laid out as an empty package directory: vitest-tester without its dependencies)
        for votes in root_votes.values_mut() {
            let moved: Vec<(String, usize)> = votes.iter().filter(|(id, _)| same.contains_key(*id)).map(|(id, n)| (id.clone(), *n)).collect();
            for (id, n) in moved {
                votes.remove(&id);
                *votes.entry(same[&id].clone()).or_default() += n;
            }
        }
    }
}

/// A component's own version of a package (`target`, one the root's link isn't), linked under `name` where both its
/// sides resolve it: its package's `node_modules` (the compiled files in `node_modules/<pkg>`) and its dir's (its
/// source files: editors, type checks, the build's capsules) - as pnpm links a component importer's dependencies into
/// `<rootDir>/node_modules`. Something there that isn't a link (a package installed into the dir by hand) stays.
/// Whether the dir's link changed (what the component's status reads from there).
fn link_own_version(ws_root: &Path, nm: &Path, forced_harmony: bool, c: &WsComponent, name: &str, target: &Path) -> Result<bool> {
    symlink_relative(target, &nm.join(&c.package_name).join("node_modules").join(name))?;
    let dir = ws_root.join(&c.root_dir);
    let at = dir.join("node_modules").join(name);
    let not_a_link = fs::symlink_metadata(&at).is_ok_and(|m| !m.file_type().is_symlink());
    // (Bit's own harmony and legacy stay the root's: legacy never installs them for a component)
    if !dir.is_dir() || not_a_link || bit_owns_root(name, forced_harmony) {
        return Ok(false);
    }
    let before = fs::read_link(&at).ok();
    symlink_relative(target, &at)?;
    Ok(fs::read_link(&at).ok() != before)
}

/// A component's own version of `name` unlinked (the root's is its version now): from its package's `node_modules`,
/// and from its dir's when it's a link into the virtual store (bitx's, or an earlier pnpm install's). Whether the
/// dir's went.
fn unlink_own_version(ws_root: &Path, nm: &Path, c: &WsComponent, name: &str) -> bool {
    crate::platform::remove_link(&nm.join(&c.package_name).join("node_modules").join(name));
    let at = ws_root.join(&c.root_dir).join("node_modules").join(name);
    let Ok(target) = fs::read_link(&at) else { return false };
    let real = if target.is_absolute() { target } else { at.parent().unwrap_or(&at).join(target) };
    let ours = crate::build_store::normalize(&real).starts_with(nm.join(".pnpm"));
    if ours {
        crate::platform::remove_link(&at);
    }
    ours
}

/// A `node_modules`' top-level entries (`name`, `@scope/name`) with their paths; hidden ones (`.pnpm`, `.bin`) left out.
fn top_level_entries(nm: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    for e in fs::read_dir(nm).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        if name.starts_with('@') {
            out.extend(fs::read_dir(e.path()).into_iter().flatten().flatten().map(|s| (format!("{name}/{}", s.file_name().to_string_lossy()), s.path())));
        } else {
            out.push((name, e.path()));
        }
    }
    out
}

/// A bit.lock entry lists one version of each dependency (by the name it's linked under). Locks seeded from a
/// pnpm-lock.yaml by an older bitx merged a package's peer variants into one entry (`typescript@5.5.3` …
/// `typescript@6.0.3` side by side), and the linker linked whichever came last. A name listed more than once goes -
/// install resolves peers per dependent - unless `manifest` (the package's package.json, when the store has it)
/// declares it a dependency: then the highest version its range allows stays (read only for such an entry). Whether
/// the entry changed.
fn heal_lock_entry(entry: &mut Value, manifest: impl FnOnce() -> Option<Value>) -> bool {
    let Some(deps) = entry["deps"].as_array() else { return false };
    let link_of = |d: &str| -> String { entry["aliases"][d].as_str().map(String::from).or_else(|| parse_node_id(d).map(|(n, _)| n)).unwrap_or_default() };
    let mut by_link: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for d in deps.iter().filter_map(|d| d.as_str()) {
        by_link.entry(link_of(d)).or_default().push(d.to_string());
    }
    if by_link.values().all(|ids| ids.len() == 1) {
        return false;
    }
    let manifest = manifest();
    let mut drop: HashSet<String> = HashSet::new();
    for (link, ids) in by_link.iter().filter(|(_, ids)| ids.len() > 1) {
        let declared = manifest.as_ref().and_then(|m| m["dependencies"][link.as_str()].as_str().or_else(|| m["optionalDependencies"][link.as_str()].as_str())).and_then(range::Range::parse);
        let keep = declared.and_then(|r| {
            ids.iter()
                .filter_map(|id| parse_node_id(id).and_then(|(_, v)| crate::semver::Semver::parse(&v)).filter(|v| r.satisfies(v)).map(|v| (v, id)))
                .max_by(|a, b| a.0.cmp(&b.0))
                .map(|(_, id)| id.clone())
        });
        drop.extend(ids.iter().filter(|id| Some(*id) != keep.as_ref()).cloned());
    }
    let kept: Vec<Value> = deps.iter().filter(|d| d.as_str().is_none_or(|d| !drop.contains(d))).cloned().collect();
    entry["deps"] = Value::Array(kept);
    true
}

/// A link into a global Bit install outside bitx (`~/.bvm/...`): how older installs (legacy's `bit link`, an earlier
/// bitx) linked Bit's core aspects. Read from the link itself - the install it points into is never looked at.
fn is_global_bit_link(p: &Path) -> bool {
    fs::read_link(p).is_ok_and(|t| t.components().any(|c| c.as_os_str() == ".bvm"))
}

/// Whether node_modules/@teambit (where Bit's core aspects are) has a link into a global Bit install
/// ([`is_global_bit_link`])
fn has_global_bit_links(nm: &Path) -> bool {
    fs::read_dir(nm.join("@teambit")).into_iter().flatten().flatten().any(|e| is_global_bit_link(&e.path()))
}

/// Older installs linked Bit's core aspects from a global Bit install ([`is_global_bit_link`]); bitx links them from
/// its own runtime instead (or the workspace waits for it), so links pointing there are removed - whether the install
/// they point into is on this machine or not.
fn remove_global_bit_links(nm: &Path) -> Result<usize> {
    let mut removed = 0;
    for dir in [nm.to_path_buf(), nm.join("@teambit")] {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if is_global_bit_link(&p) {
                crate::platform::remove_symlink(&p)?;
                removed += 1;
            }
        }
    }
    Ok(removed)
}

/// A node id with converged peers applied: its suffix, and its own version when it is a peer.
/// A bit.lock package entry's `peers` (name → range, `{}` when it has none) and `optionalPeers`, from the
/// package's manifest.
fn record_peers(entry: &mut Value, manifest: &Value) {
    entry["peers"] = manifest["peerDependencies"].as_object().map(|m| Value::Object(m.clone())).unwrap_or_else(|| json!({}));
    let optional: Vec<&String> = manifest["peerDependenciesMeta"].as_object().into_iter().flatten().filter(|(_, m)| m["optional"].as_bool() == Some(true)).map(|(n, _)| n).collect();
    if !optional.is_empty() {
        entry["optionalPeers"] = json!(optional);
    }
}

/// `peerDependenciesMeta` for a bit.lock entry's `optionalPeers`.
fn optional_meta(entry: &Value) -> Value {
    let mut meta = serde_json::Map::new();
    for n in entry["optionalPeers"].as_array().into_iter().flatten().filter_map(|n| n.as_str()) {
        meta.insert(n.to_string(), json!({ "optional": true }));
    }
    Value::Object(meta)
}

fn canonical_full(id: &str, chosen: &BTreeMap<String, String>) -> String {
    let c = peers::canonical_id(id, chosen);
    let (base, groups) = peers::split_node_id(&c);
    match parse_node_id(base) {
        Some((name, ver)) => match chosen.get(&name) {
            Some(v) if *v != ver => {
                let mut out = format!("{name}@{v}");
                for g in groups {
                    out.push_str(&format!("({g})"));
                }
                out
            }
            _ => c,
        },
        None => c,
    }
}

/// An env's `env.jsonc` policy: a workspace env component's, the installed or stored package's, or a core env's.
fn env_peer_policy(ws: &Workspace, nm: &Path, env: &str, ver: &str, integrity: &BTreeMap<String, String>) -> Option<Value> {
    if let Some(p) = crate::env_policy::core_env_policy(env) {
        return Some(p);
    }
    let (id, _) = ComponentId::parse_scoped(env);
    let pkg = component_package_name(&id);
    if let Ok(bitmap) = ws.bitmap() {
        if let Some(e) = bitmap.entries.iter().find(|e| e.id() == id) {
            if let Some(p) = crate::env_policy::env_jsonc_policy(&ws.root.join(e.root_dir())) {
                return Some(p);
            }
        }
    }
    // the stored package (content-addressed by the recorded integrity), then an installed copy
    if let Some(dir) = integrity.get(&format!("{pkg}@{ver}")).and_then(|i| Store::open().ok()?.path_for(i).ok()).filter(|d| d.join(".complete").exists()) {
        if let Some(p) = crate::env_policy::env_jsonc_policy(&dir) {
            return Some(p);
        }
    }
    let dir = crate::compile::find_package_version(nm, &pkg, ver)?;
    crate::env_policy::env_jsonc_policy(&dir)
}

/// bit.lock's recorded integrities (`name@version` → integrity).
fn lock_integrity(ws: &Workspace) -> BTreeMap<String, String> {
    let Ok(p) = crate::workspace::manifest::read_packages(&ws.root) else { return BTreeMap::new() };
    let mut out: BTreeMap<String, String> = p["resolved"].as_object().into_iter().flatten().filter_map(|(k, v)| Some((k.clone(), v["integrity"].as_str()?.to_string()))).collect();
    out.extend(p["integrity"].as_object().into_iter().flatten().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))));
    out
}

/// The peers an env makes its components' (env.jsonc `policy.peers`, a core env's built-in policy): (name, version).
/// A snap records them in a component's dependencies graph, as legacy's env root has them.
pub(crate) fn env_peers(ws: &Workspace, env: &str, ver: &str) -> Vec<(String, String)> {
    let integrity: BTreeMap<String, String> = crate::workspace::manifest::read_packages(&ws.root)
        .ok()
        .map(|p| p["integrity"].as_object().into_iter().flatten().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect())
        .unwrap_or_default();
    let Some(policy) = env_peer_policy(ws, &ws.root.join("node_modules"), env, ver, &integrity) else { return Vec::new() };
    policy["peers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| Some((p["name"].as_str()?.to_string(), p["version"].as_str().or(p["supportedRange"].as_str()).unwrap_or("*").to_string())))
        .collect()
}

/// The installed graph (`bitx why` reads it).
pub const GRAPH_FILE: &str = ".bitx-graph.json";

/// The release-age policy: `minimumReleaseAge` (minutes, as in legacy; default one day here) and
/// `minimumReleaseAgeExclude` from the dependency-resolver config; `BITX_MIN_RELEASE_AGE` overrides.
/// The workspace's own scope owners are exempt (Bit components are your snaps).
pub(crate) fn age_policy(ws: &Workspace) -> Result<resolve::AgePolicy> {
    let cfg = ws.config()?.unwrap_or(Value::Null);
    let dr = &cfg["teambit.dependencies/dependency-resolver"];
    let minutes = std::env::var("BITX_MIN_RELEASE_AGE").ok().and_then(|v| v.parse().ok()).or_else(|| dr["minimumReleaseAge"].as_u64()).unwrap_or(1440);
    let exclude = dr["minimumReleaseAgeExclude"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect();
    let mut exempt_scopes: BTreeSet<String> = BTreeSet::new();
    let owner_of = |scope: &str| scope.split_once('.').map(|(o, _)| format!("@{o}/"));
    if let Some(s) = ws.default_scope()?.as_deref().and_then(owner_of) {
        exempt_scopes.insert(s);
    }
    for e in ws.bitmap()?.entries {
        if let Some(s) = owner_of(&e.id().scope) {
            exempt_scopes.insert(s);
        }
    }
    Ok(resolve::AgePolicy { minutes, exempt_scopes: exempt_scopes.into_iter().collect(), exclude })
}

/// Every top-level link in node_modules still resolves (nothing deleted the packages under it, like
/// another tool's install or a removed store entry), and every root the last install recorded (`state`'s `roots`) is
/// still there (nothing removed the link itself): otherwise "up to date" would be a lie.
fn links_intact(nm: &Path, state: &Value) -> bool {
    if state["roots"].as_array().into_iter().flatten().filter_map(Value::as_str).any(|name| fs::metadata(nm.join(name)).is_err()) {
        return false;
    }
    let Ok(rd) = fs::read_dir(nm) else { return false };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let entries: Vec<PathBuf> = if name.starts_with('@') {
            fs::read_dir(e.path()).map(|r| r.flatten().map(|x| x.path()).collect()).unwrap_or_default()
        } else {
            vec![e.path()]
        };
        for p in entries {
            // (a link into a global Bit install outside bitx: replaced by a full pass)
            if fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) && (fs::metadata(&p).is_err() || is_global_bit_link(&p)) {
                return false;
            }
        }
    }
    true
}

/// Whether a package in `cached` (bit.lock's packages section), as installed, depends on an npm alias.
fn uses_npm_aliases(nm: &Path, cached: &Value) -> bool {
    cached["resolved"].as_object().into_iter().flatten().any(|(id, _)| {
        let Some((name, _)) = parse_node_id(id) else { return false };
        let pj = nm.join(".pnpm").join(node_dir(id)).join("node_modules").join(&name).join("package.json");
        let Ok(bytes) = fs::read(&pj) else { return false };
        let Ok(v) = serde_json::from_slice::<Value>(&bytes) else { return false };
        ["dependencies", "optionalDependencies"].iter().any(|k| v[*k].as_object().is_some_and(|m| m.values().any(|r| r.as_str().is_some_and(|r| r.starts_with("npm:")))))
    })
}

/// Packages resolved from the registry by earlier installs (roots + what they reach).
pub(crate) const RESOLVED_CACHE: &str = ".bitx-resolved.json";

/// Bit's runtime package: its dependencies are the core aspects.
pub const BIT_RUNTIME: &str = "@teambit/bit";

/// `BITX_RUNTIME=full`: Bit's runtime installed in the workspace (its packages in bit.lock), else linked from ~/.bitx
/// BITX_INSTALL_CAPSULES=1 (bitx sign's build workspace): installed as legacy installs its capsules - Bit's core
/// aspects linked for every component, the components' own peers installed, a recorded edge its package doesn't
/// declare resolved from the root.
/// The envs' own peers for the workspace root, as legacy merges them (WorkspaceManifestFactory.mergeEnvPeersToRoot):
/// each env.jsonc `peers` entry at its `version` - what the env installs and runs with (a component gets the
/// `supportedRange` as its peer). One version across the envs goes to the root; envs disagreeing: a peer marked
/// `workspaceSingleton` or `overrides` gets the version most envs ask for, any other stays off the root. Not a
/// workspace component's package (linked, not installed), the workspace policy's (it decides), Bit's own, nor a
/// `+`/`-` version. Also: whether an env a component uses wasn't installed yet (its env.jsonc unread).
fn env_peers_to_root(ws: &Workspace, report: &crate::status::StatusReport, comps: &[WsComponent], ws_packages: &HashMap<String, &WsComponent>, root_deps: &BTreeMap<String, String>) -> (Vec<(String, String)>, bool) {
    let ids: HashSet<&ComponentId> = comps.iter().map(|c| &c.id).collect();
    let envs: BTreeSet<String> = report.components.iter().filter(|st| ids.contains(&st.id)).filter_map(|st| st.issues.env.clone()).map(|e| e.split('@').next().unwrap_or(&e).to_string()).collect();
    // package → version → the envs asking for it; and the flags any env sets
    let mut versions: BTreeMap<String, BTreeMap<String, BTreeSet<String>>> = BTreeMap::new();
    let mut singleton: HashSet<String> = HashSet::new();
    let mut unplanned = false;
    for env in &envs {
        // (core envs are Bit's: their peers come with its runtime)
        if crate::env_policy::is_core_env(env) {
            continue;
        }
        let pkg = crate::deps::detect::component_package_name(&ComponentId::parse(env).0);
        let dir = match ws_packages.get(&pkg) {
            Some(c) => ws.root.join(&c.root_dir),
            None => ws.root.join("node_modules").join(&pkg),
        };
        let Some(policy) = crate::env_policy::env_jsonc_policy(&dir) else {
            unplanned |= !dir.join("package.json").exists();
            continue;
        };
        for p in policy["peers"].as_array().into_iter().flatten() {
            let (Some(name), Some(version)) = (p["name"].as_str(), p["version"].as_str()) else { continue };
            if version.is_empty() || version.starts_with('+') || version == "-" || ws_packages.contains_key(name) || root_deps.contains_key(name) || bit_owns_root(name, false) {
                continue;
            }
            versions.entry(name.to_string()).or_default().entry(version.to_string()).or_default().insert(env.clone());
            if p["workspaceSingleton"] == true || p["override"] == true || p["overrides"] == true {
                singleton.insert(name.to_string());
            }
        }
    }
    let mut out = Vec::new();
    for (name, by_version) in versions {
        let chosen = if by_version.len() == 1 {
            by_version.keys().next().cloned()
        } else if singleton.contains(&name) {
            // the version most envs ask for (ties: the higher one)
            by_version.iter().max_by(|a, b| a.1.len().cmp(&b.1.len()).then_with(|| crate::semver::Semver::parse(a.0).cmp(&crate::semver::Semver::parse(b.0)))).map(|(v, _)| v.clone())
        } else {
            None
        };
        if let Some(v) = chosen {
            out.push((name, v));
        }
    }
    (out, unplanned)
}

/// The roots kept from recorded graphs, the most voted version of each (name → [(version, node id)]): what a
/// transitive range prefers when it allows them, as pnpm prefers its direct dependencies' versions
fn kept_roots(root_votes: &BTreeMap<String, BTreeMap<String, usize>>) -> HashMap<String, Vec<(String, String)>> {
    root_votes
        .iter()
        .filter_map(|(name, votes)| {
            let id = votes.iter().max_by_key(|(_, n)| **n).map(|(id, _)| id.clone())?;
            let (_, version) = parse_node_id(peers::split_node_id(&id).0)?;
            Some((name.clone(), vec![(version, id)]))
        })
        .collect()
}

fn capsule_install() -> bool {
    std::env::var("BITX_INSTALL_CAPSULES").is_ok_and(|v| v != "0")
}

fn full_runtime() -> bool {
    std::env::var("BITX_RUNTIME").is_ok_and(|v| v == "full")
}

/// A project bitx installs for itself in ~/.bitx/runtime (Bit's runtime, the core templates, the default preview): an
/// install of packages, as Bit's release bundle is installed with pnpm - not a Bit workspace, whose core dependencies are
/// Bit's own.
pub fn is_bitx_tool_install(root: &Path) -> bool {
    let runtime = crate::platform::bitx_dir().join("runtime");
    root.starts_with(&runtime) || root.canonical().is_ok_and(|r| runtime.canonical().is_ok_and(|rt| r.starts_with(rt)))
}

/// Links `node_modules/@teambit/<core aspect>` (and Bit itself) to Bit's runtime in ~/.bitx when `wanted`; a package
/// this install puts at the root (or a workspace component) of that name stays. Links into another runtime version
/// (or any, when not wanted) go.
/// A link into bitx's shared runtime (`~/.bitx/runtime/…`) - by where it resolves (a dangling one: by its target's
/// path components), on any platform (symlink or junction).
fn points_into_runtime(p: &Path) -> bool {
    let base = crate::platform::bitx_dir().join("runtime");
    let base = base.canonical().unwrap_or(base);
    let is_link = fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) || (cfg!(windows) && fs::read_link(p).is_ok());
    if !is_link {
        return false;
    }
    match p.canonical() {
        Ok(resolved) => resolved.starts_with(&base),
        Err(_) => fs::read_link(p).is_ok_and(|t| t.components().zip(t.components().skip(1)).any(|(a, b)| a.as_os_str() == ".bitx" && b.as_os_str() == "runtime")),
    }
}

/// Whether the workspace policy pins `@teambit/harmony` (legacy's harmonyVersionInRootPolicy: the workspace's version
/// is installed then, not Bit's).
fn harmony_in_policy(config: &Value) -> bool {
    let policy = &config["teambit.dependencies/dependency-resolver"]["policy"];
    ["dependencies", "devDependencies", "peerDependencies"].iter().any(|k| !policy[*k]["@teambit/harmony"].is_null())
}

/// `@teambit/harmony` and `@teambit/legacy` at the root are always Bit's own, whatever version a component declares
/// (legacy never installs them - removedCoreDependencies - and links the running Bit's: DependencyLinker's
/// harmonyLink), unless the workspace policy pins harmony: an aspect typed against another harmony than the core
/// aspects' fails to compile ("Types have separate declarations of a private property 'registerFn'").
fn bit_owns_root(name: &str, forced_harmony: bool) -> bool {
    name == "@teambit/legacy" || (name == "@teambit/harmony" && !forced_harmony)
}

/// [`bit_owns_root`] for the workspace's own policy: what a component's own node_modules (the build's capsules) never
/// gets a version of - legacy installs neither into a capsule and links the running Bit's.
pub(crate) fn bit_owns_package(ws: &Workspace, name: &str) -> bool {
    bit_owns_root(name, ws.config().ok().flatten().is_some_and(|c| harmony_in_policy(&c)))
}

/// Never installs the runtime: when it isn't on the machine, the workspace is marked as waiting for its core aspects
/// ([`crate::ui::runtime::want_core_aspects`]) and they're linked by the first command that installs it (a build,
/// a test, `bitx link`). Returns (links made, whether they're pending).
fn link_runtime_core(nm: &Path, ws_packages: &HashMap<String, &WsComponent>, planned_roots: &BTreeMap<&str, &str>, wanted: bool, forced_harmony: bool) -> Result<(usize, bool)> {
    let scope_dir = nm.join("@teambit");
    let rt = if wanted { crate::ui::runtime::bit_core_if_installed() } else { None };
    // stale links: another runtime version's, or all of them when the runtime isn't wanted - never the workspace's
    // own (a link into its own node_modules: the projects bitx installs for itself live in ~/.bitx/runtime too, and
    // their every root link points there - pruning those emptied Bit's runtime on its first install)
    let current = rt.as_ref().map(|r| r.canonical().unwrap_or_else(|_| r.clone()));
    let own = nm.canonical().unwrap_or_else(|_| nm.to_path_buf());
    for e in fs::read_dir(&scope_dir).into_iter().flatten().flatten() {
        let p = e.path();
        let target = p.canonical().ok();
        if target.as_ref().is_some_and(|t| t.starts_with(&own)) {
            continue;
        }
        if points_into_runtime(&p) && current.as_ref().is_none_or(|c| !target.as_ref().is_some_and(|t| t.starts_with(c))) {
            crate::platform::remove_link(&p);
        }
    }
    let Some(rt) = rt else {
        if wanted {
            crate::ui::runtime::want_core_aspects(nm)?;
        } else {
            let _ = fs::remove_file(nm.join(crate::ui::runtime::CORE_ASPECTS_PENDING));
        }
        return Ok((0, wanted));
    };
    let _ = fs::remove_file(nm.join(crate::ui::runtime::CORE_ASPECTS_PENDING));
    let core: HashSet<&str> = crate::deps::core_aspects::CORE_ASPECT_PACKAGES.iter().copied().chain(["@teambit/harmony", "@teambit/legacy", BIT_RUNTIME]).collect();
    fs::create_dir_all(&scope_dir)?;
    let mut linked = 0;
    for e in fs::read_dir(rt.join("@teambit"))?.flatten() {
        let name = format!("@teambit/{}", e.file_name().to_string_lossy());
        if !core.contains(name.as_str()) || ws_packages.contains_key(&name) || (planned_roots.contains_key(name.as_str()) && !bit_owns_root(&name, forced_harmony)) {
            continue; // the workspace's own package
        }
        let at = nm.join(&name);
        // whatever an earlier install left there (the runtime's copy when it was installed in the workspace)
        if at.symlink_metadata().is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink()) {
            let _ = fs::remove_dir_all(&at);
        }
        // a symlink on Unix, a junction on Windows (no privileges needed), like every other link bitx makes - by its
        // absolute path: the runtime is outside the workspace, and a relative link breaks when the workspace is moved
        // or copied (a CI cache, a copy at another depth)
        let target = e.path().canonical().unwrap_or_else(|_| e.path());
        crate::platform::link_dir_absolute(&target, &at)?;
        linked += 1;
    }
    Ok((linked, false))
}

/// Bit's core aspects (and Bit itself) from `rt` (a runtime's node_modules) linked into `nm`, a workspace's
/// node_modules whose install found no runtime ([`link_runtime_core`]), each where nothing is in its place: what an
/// install put there (a workspace component, a package it resolved) is the workspace's own. A link into a Bit install
/// outside bitx's runtime ([`is_global_bit_link`]), one whose target is gone, and one into the runtime to another copy
/// than the runtime's own (an update of the runtime replaced it) are replaced. Returns the links made.
pub(crate) fn link_missing_core_aspects(nm: &Path, rt: &Path) -> Result<usize> {
    let core: HashSet<&str> = crate::deps::core_aspects::CORE_ASPECT_PACKAGES.iter().copied().chain(["@teambit/harmony", "@teambit/legacy", BIT_RUNTIME]).collect();
    fs::create_dir_all(nm.join("@teambit"))?;
    let mut linked = 0;
    for e in fs::read_dir(rt.join("@teambit"))?.flatten() {
        let name = format!("@teambit/{}", e.file_name().to_string_lossy());
        let at = nm.join(&name);
        let target = e.path().canonical().unwrap_or_else(|_| e.path());
        // (a link into the runtime to another copy than its own now: one an update of the runtime replaced)
        let stale = points_into_runtime(&at) && at.canonical().is_ok_and(|t| t != target);
        let foreign = is_global_bit_link(&at) || (at.symlink_metadata().is_ok() && fs::metadata(&at).is_err());
        if !core.contains(name.as_str()) || (at.symlink_metadata().is_ok() && !foreign && !stale) {
            continue;
        }
        crate::platform::link_dir_absolute(&target, &at)?;
        linked += 1;
    }
    Ok(linked)
}

/// The pinned runtime version (`BITX_BIT_RUNTIME` overrides).
pub fn bit_runtime_version() -> String {
    std::env::var("BITX_BIT_RUNTIME").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "2.2.164".to_string())
}

/// Envs whose components run on Bit's framework: anything but the plain core node/react envs.
fn uses_bit_framework(env: &str) -> bool {
    let bare = env.split('@').next().unwrap_or(env);
    !matches!(bare, "teambit.harmony/node" | "teambit.react/react")
}

/// The component's env as (`scope/name`, version), from the envs aspect data and the env's extension entry.
pub(crate) fn env_with_version(v: &Version) -> Option<(String, String)> {
    let env = v.env()?.split('@').next()?.to_string();
    let ext = v.value["extensions"].as_array()?.iter().find(|e| ext_id(e).as_deref() == Some(env.as_str()))?;
    let ver = ext["extensionId"]["version"].as_str()?;
    Some((env, ver.to_string()))
}

/// What needs resolving: each component's declared packages (name, range) that nothing installed
/// provides, and imports with no version anywhere (`latest`; also returned per component dir, to record).
#[allow(clippy::type_complexity)]
/// Dependencies of the workspace itself: workspace.jsonc's dependency-resolver policy, and in manifest
/// mode the root package.json (tools like typescript or eslint). Components and workspace links aren't
/// packages to install.
fn workspace_root_deps(ws: &Workspace, ws_packages: &HashMap<String, &WsComponent>) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    if let Some(cfg) = ws.config()? {
        for (name, range) in cfg["teambit.dependencies/dependency-resolver"]["policy"]["dependencies"].as_object().into_iter().flatten() {
            if let Some(r) = range.as_str() {
                out.insert(name.clone(), r.to_string());
            }
        }
    }
    if ws.is_manifest_mode() {
        if let Some(pj) = fs::read_to_string(ws.root.join("package.json")).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()) {
            for key in ["dependencies", "devDependencies", "optionalDependencies"] {
                for (name, range) in pj[key].as_object().into_iter().flatten() {
                    let Some(r) = range.as_str() else { continue };
                    if ["workspace:", "link:", "file:"].iter().any(|p| r.starts_with(p)) || ws_packages.contains_key(name) {
                        continue;
                    }
                    out.entry(name.clone()).or_insert_with(|| crate::workspace::manifest::resolve_catalog(&ws.root, name, r));
                }
            }
        }
    }
    Ok(out)
}

/// Each component's own declared package ranges (component, name, range as declared, parsed), for what the workspace policy doesn't
/// decide (its range, unless the component's config pins one) - peers, workspace components and specs that aren't
/// semver ranges (tags, urls, aliases) left out.
fn own_ranges(
    report: &crate::status::StatusReport,
    comps: &[WsComponent],
    ws_packages: &HashMap<String, &WsComponent>,
    root_deps: &BTreeMap<String, String>,
) -> Vec<(ComponentId, String, String, range::Range)> {
    let ids: HashSet<&ComponentId> = comps.iter().map(|c| &c.id).collect();
    let mut out = Vec::new();
    for st in report.components.iter().filter(|st| ids.contains(&st.id)) {
        for p in &st.issues.ordered.packages {
            if p.version.is_empty() || p.lifecycle == "peer" || ws_packages.contains_key(&p.name) || (root_deps.contains_key(&p.name) && p.source != "config") {
                continue;
            }
            if let Some(r) = range::Range::parse(&p.version) {
                out.push((st.id.clone(), p.name.clone(), p.version.clone(), r));
            }
        }
    }
    out
}

/// Per package the components declare with different ranges (dependencies, dev and peer, as legacy's component
/// manifests have them): the range legacy's root manifest gives it (legacy_manifests::root_range). Not a package the
/// workspace policy declares: legacy's root keeps the policy's range (dedupe's preserved root policy), and a component
/// pinning another version gets its own copy (root components: react 16 in one app's root, the policy's 17 in another's).
fn legacy_root_ranges(
    report: &crate::status::StatusReport,
    comps: &[WsComponent],
    ws_packages: &HashMap<String, &WsComponent>,
    root_deps: &BTreeMap<String, String>,
) -> HashMap<String, String> {
    let ids: HashSet<&ComponentId> = comps.iter().map(|c| &c.id).collect();
    let mut by_name: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for st in report.components.iter().filter(|st| ids.contains(&st.id)) {
        for p in st.issues.ordered.packages.iter().filter(|p| !p.version.is_empty() && !ws_packages.contains_key(&p.name) && !root_deps.contains_key(&p.name)) {
            by_name.entry(p.name.as_str()).or_default().push(p.version.as_str());
        }
    }
    by_name
        .into_iter()
        .filter(|(_, ranges)| ranges.iter().any(|r| *r != ranges[0]) && ranges.iter().all(|r| range::Range::parse(r).is_some()))
        .map(|(name, ranges)| (name.to_string(), legacy_manifests::root_range(&ranges)))
        .filter(|(_, r)| range::Range::parse(r).is_some() && r != "0.0.0")
        .collect()
}

/// A component whose env isn't loaded or installed yet: its policy (peers, dev dependencies, hidden tooling) and its
/// dev-file patterns aren't known, so what belongs in its package.json can't be told
pub(crate) fn env_unknown(ws: &Workspace, st: &crate::status::ComponentStatus, is_ws_component: &dyn Fn(&str) -> bool) -> bool {
    st.env_not_loaded.is_some()
        || st.issues.env.as_deref().is_some_and(|env| {
            let (id, ver) = ComponentId::parse_scoped(env);
            let bare = id.to_string();
            !crate::env_policy::is_core_env(&bare)
                && !is_ws_component(&bare)
                && crate::compile::find_package_version(&ws.root.join("node_modules"), &crate::deps::detect::component_package_name(&id), ver.as_deref().unwrap_or("")).is_none()
        })
}

/// Manifest mode: the imports nothing in a component's package.json declares, added in the field each belongs in
/// (`manifest_deps::add_missing`: React the env's peer, a test-only import a dev dependency) - nothing already there
/// touched; the changes, as `install` reports them (`+ clsx ^2.1.1 → packages/button/package.json`)
fn sync_manifest_deps(ws: &Workspace, report: &crate::status::StatusReport, comps: &[WsComponent], resolved: &HashMap<String, String>) -> Result<Vec<String>> {
    use crate::workspace::manifest_deps as md;
    let mut out = Vec::new();
    for st in &report.components {
        let Some(c) = comps.iter().find(|c| c.id == st.id) else { continue };
        // its env not installed yet (the first round of a fresh install): its policy - peers, dev dependencies, what's
        // hidden - isn't known, so nothing is added for it until the round that has it
        if env_unknown(ws, st, &|bare| comps.iter().any(|c| c.id.to_string() == bare)) {
            continue;
        }
        let pj_path = ws.root.join(&c.root_dir).join("package.json");
        let Some(pj) = fs::read(&pj_path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { continue };
        let mut wanted = md::wanted(&st.issues.ordered.packages, &st.issues.ordered.imported, &st.issues.ordered.imported_runtime, &|n| resolved.get(n).cloned());
        md::without_ancestor_provided(&mut wanted, &pj, &md::ancestor_package_jsons(&ws.root, &ws.root.join(&c.root_dir)));
        let (new_pj, changes) = md::add_missing(&pj, &wanted);
        if !changes.is_empty() {
            fs::write(&pj_path, format!("{}\n", crate::json::stringify_indent(&new_pj, 2)?))?;
            out.extend(changes.iter().map(|ch| format!("{} → {}/package.json", md::describe(ch), c.root_dir)));
        }
    }
    Ok(out)
}

fn wanted_packages(
    report: &crate::status::StatusReport,
    comps: &[WsComponent],
    root_votes: &BTreeMap<String, BTreeMap<String, usize>>,
    ws_packages: &HashMap<String, &WsComponent>,
    root_deps: &BTreeMap<String, String>,
    known: &[&String],
    legacy_root_ranges: &HashMap<String, String>,
    repo_locked: &HashMap<String, String>,
) -> (Vec<(String, String)>, BTreeMap<String, Vec<String>>, HashSet<(String, String)>) {
    let dirs: HashMap<&ComponentId, &str> = comps.iter().map(|c| (&c.id, c.root_dir.as_str())).collect();
    let mut wanted: BTreeMap<String, String> = BTreeMap::new();
    // a component's own range no root version and nothing installed satisfies (the root holds another major a
    // stored graph voted for): resolved for it, linked in its node_modules
    let mut extras: BTreeSet<(String, String)> = BTreeSet::new();
    for (_, name, raw, r) in own_ranges(report, comps, ws_packages, root_deps) {
        let fits = |id: &str| parse_node_id(id).is_some_and(|(n, v)| n == name && crate::semver::Semver::parse(&v).is_some_and(|v| r.satisfies(&v)));
        let Some(votes) = root_votes.get(&name) else { continue };
        if votes.keys().any(|id| fits(id)) || known.iter().any(|id| fits(id)) {
            continue;
        }
        extras.insert((name.clone(), raw));
    }
    let mut missing: BTreeMap<String, Vec<String>> = BTreeMap::new();
    // a capsule install (bitx sign): a component's own peers installed too, as legacy's capsule install has them
    // (pnpm's auto-install-peers for the capsule's package) - its spec importing a peer compiles
    let peers_too = capsule_install();
    // a component's peer nothing else provides (no root version, no policy, no env, no component depending on it):
    // installed at the root at the component's range, as legacy's pnpm install does it (auto-install-peers) -
    // a design system whose components all peer @emotion/styled gets it, else none of them compiles
    let mut unprovided_peers: BTreeMap<String, String> = BTreeMap::new();
    for st in &report.components {
        let Some(dir) = dirs.get(&st.id) else { continue };
        for p in &st.issues.ordered.packages {
            if p.version.is_empty() || ws_packages.contains_key(&p.name) || root_votes.contains_key(&p.name) {
                continue;
            }
            if p.lifecycle == "peer" && !peers_too {
                if !root_deps.contains_key(&p.name) {
                    unprovided_peers.entry(p.name.clone()).or_insert_with(|| p.version.clone());
                }
                continue;
            }
            wanted.entry(p.name.clone()).or_insert_with(|| legacy_root_ranges.get(&p.name).cloned().unwrap_or_else(|| p.version.clone()));
        }
        // dependencies on components outside the workspace, as their packages (a component without a
        // stored graph has them nowhere else): a tag as is, a snap as 0.0.0-<hash>
        for c in st.issues.ordered.components.iter().filter(|c| c.peer_range.is_none() && !c.version.is_empty()) {
            if ws_packages.contains_key(&c.package_name) {
                continue;
            }
            let version = if crate::hash::is_hash(&c.version) { format!("0.0.0-{}", c.version) } else { c.version.clone() };
            // the root has (or another component wants) another version: this one is the component's own, resolved
            // for its node_modules - as legacy's capsule installs it from the component's dependencies (a block built
            // against merge-button@0.0.31 when its Version records 0.0.33)
            if root_votes.contains_key(&c.package_name) || wanted.get(&c.package_name).is_some_and(|v| *v != version) {
                let installed = |id: &&String| parse_node_id(peers::split_node_id(id).0).is_some_and(|(n, v)| n == c.package_name && v == version);
                if !known.iter().any(installed) && !root_votes.get(&c.package_name).is_some_and(|votes| votes.keys().any(|id| installed(&id))) {
                    extras.insert((c.package_name.clone(), version));
                }
                continue;
            }
            wanted.entry(c.package_name.clone()).or_insert(version);
        }
        // (missing: not installed - declared ones have their version already)
        for name in &st.issues.missing_packages {
            if ws_packages.contains_key(name) || root_votes.contains_key(name) || st.issues.ordered.packages.iter().any(|p| p.name == *name && !p.version.is_empty()) {
                continue;
            }
            // the version the repo's own lockfile resolves it to (hoisted there: what it runs on), else the latest
            wanted.entry(name.clone()).or_insert_with(|| repo_locked.get(name).map(|v| format!("^{v}")).unwrap_or_else(|| "latest".to_string()));
            missing.entry(dir.to_string()).or_default().push(name.clone());
        }
    }
    // (a component depending on it decides its version; an env's peer or the policy overrides it after)
    for (name, range) in unprovided_peers {
        wanted.entry(name).or_insert(range);
    }
    let own_extras: HashSet<(String, String)> = extras.iter().cloned().collect();
    let mut out: Vec<(String, String)> = wanted.into_iter().collect();
    out.extend(extras);
    (out, missing, own_extras)
}

/// npm's `os` / `cpu` / `libc` fields against the current machine (`!x` excludes).
fn platform_supported(p: &Value) -> bool {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let cpu = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        "x86" => "ia32",
        other => other,
    };
    let libc = if os == "linux" {
        if Path::new("/lib/ld-musl-x86_64.so.1").exists() || Path::new("/lib/ld-musl-aarch64.so.1").exists() { "musl" } else { "glibc" }
    } else {
        ""
    };
    let matches = |field: &str, current: &str| -> bool {
        let Some(list) = p[field].as_array() else { return true };
        let list: Vec<&str> = list.iter().filter_map(|v| v.as_str()).collect();
        if list.is_empty() {
            return true;
        }
        if list.iter().any(|v| v.strip_prefix('!') == Some(current)) {
            return false;
        }
        let positives: Vec<&&str> = list.iter().filter(|v| !v.starts_with('!')).collect();
        positives.is_empty() || (!current.is_empty() && positives.iter().any(|v| **v == current))
    };
    matches("os", os) && matches("cpu", cpu) && matches("libc", libc)
}

pub(crate) fn recorded_package_name(v: &Version) -> Option<String> {
    v.value["extensions"]
        .as_array()?
        .iter()
        .find(|e| ext_id(e).as_deref() == Some("teambit.dependencies/dependency-resolver"))
        .and_then(|e| e["data"]["packageName"].as_str().map(String::from))
}

/// Materialize a stored package at `dest`: one APFS clonefile of the whole tree on macOS (copy-on-write,
/// instant, no extra disk), else hard links per file.
fn link_tree(src: &Path, dest: &Path) -> Result<()> {
    if let Some(p) = dest.parent() {
        fs::create_dir_all(p)?;
    }
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let (s, d) = (CString::new(src.as_os_str().as_bytes())?, CString::new(dest.as_os_str().as_bytes())?);
        // CLONE_NOFOLLOW | CLONE_NOOWNERCOPY
        if unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), 0x0001 | 0x0002) } == 0 {
            let _ = fs::remove_file(dest.join(".complete"));
            return Ok(());
        }
        if dest.join("package.json").exists() {
            return Ok(()); // raced with another node of the same package
        }
    }
    let tmp = dest.with_extension(format!("tmp{}", uuid::Uuid::new_v4().simple()));
    link_files(src, &tmp, true)?;
    fs::create_dir_all(&tmp)?;
    if let Some(p) = dest.parent() {
        fs::create_dir_all(p)?;
    }
    if fs::rename(&tmp, dest).is_err() {
        let _ = fs::remove_dir_all(&tmp);
    }
    Ok(())
}

/// `src`'s files hard-linked (copied where a hard link fails) at the same paths under `out`; the store's `.complete`
/// marker left out. A directory is made once, before its first file (one with no files isn't made): a
/// `create_dir_all` per file cost two more system calls per file, which on Windows added up across a store's
/// hundreds of thousands of files.
fn link_files(src: &Path, out: &Path, top: bool) -> Result<()> {
    let mut made = false;
    for e in fs::read_dir(src).with_context(|| src.display().to_string())? {
        let e = e?;
        let ft = e.file_type()?;
        let name = e.file_name();
        if ft.is_dir() {
            link_files(&e.path(), &out.join(&name), false)?;
        } else if ft.is_file() {
            if top && name == ".complete" {
                continue;
            }
            if !made {
                fs::create_dir_all(out)?;
                made = true;
            }
            let (from, to) = (e.path(), out.join(&name));
            if fs::hard_link(&from, &to).is_err() {
                fs::copy(&from, &to)?;
            }
        }
    }
    Ok(())
}

/// Without pnpm's engine (built without the `pnpm` feature): install stops before planning (above), so never reached.
#[cfg(not(feature = "pnpm"))]
fn pnpm_layout(_ws: &Workspace, _nm: &Path, _regs: &Registries, _plan: &pnpm_lock::Plan, _frozen: bool) -> Result<bool> {
    bail!("this bitx build doesn't include pnpm's engine (build with --features pnpm)")
}

/// pnpm mode's fetch and layout: the plan as the workspace's pnpm-lock.yaml, installed by pnpm's engine as it is
/// (frozen). Where pnpm names a .pnpm entry differently, bitx's name links to it: the paths the rest of the install
/// and bitx's tools use. Returns whether pnpm-lock.yaml changed.
#[cfg(feature = "pnpm")]
fn pnpm_layout(ws: &Workspace, nm: &Path, regs: &Registries, plan: &pnpm_lock::Plan, frozen: bool) -> Result<bool> {
    let (lock, manifests) = pnpm_lock::lockfile(plan);
    // BITX_PNPM_GVS=1 (experiment): pnpm's global virtual store - each package once per machine, linked from here
    let gvs = std::env::var_os("BITX_PNPM_GVS").is_some();
    let extra_links = lock["importers"][pnpm_lock::EXTRA_IMPORTER]["dependencies"].clone();
    // BITX_DEBUG_PNPM_LOCK=1: each pass's bitx packages, to check what pnpm-lock.yaml reads back
    if std::env::var_os("BITX_DEBUG_PNPM_LOCK").is_some() {
        let n = (0..).find(|i| !nm.join(format!(".bitx-pnpm-packages-{i}.json")).exists()).unwrap_or(0);
        fs::write(nm.join(format!(".bitx-pnpm-packages-{n}.json")), serde_json::to_vec(&json!({ "packages": plan.packages }))?)?;
    }
    let written = if frozen {
        let want = bit_pnpm::lockfile_yaml(lock).map_err(|e| anyhow::anyhow!("{e}"))?;
        if fs::read_to_string(ws.root.join(pnpm_lock::PNPM_LOCK)).ok().as_deref() != Some(want.as_str()) {
            bail!("pnpm-lock.yaml is out of date: run bitx install and commit it");
        }
        false
    } else {
        let written = bit_pnpm::write_lockfile(&ws.root, lock).map_err(|e| anyhow::anyhow!("{e}"))?;
        if std::env::var_os("BITX_DEBUG_PNPM_LOCK").is_some() {
            let n = (0..).find(|i| !nm.join(format!(".bitx-pnpm-lock-{i}")).exists()).unwrap_or(0);
            fs::create_dir_all(nm.join(format!(".bitx-pnpm-lock-{n}")))?;
            fs::copy(ws.root.join(pnpm_lock::PNPM_LOCK), nm.join(format!(".bitx-pnpm-lock-{n}")).join(pnpm_lock::PNPM_LOCK))?;
        }
        crate::workspace::manifest::drop_packages(&ws.root)?;
        written
    };
    let pnpm = nm.join(".pnpm");
    // bitx's names from the last install go (pnpm's engine keeps .pnpm by its own records)
    for e in fs::read_dir(&pnpm).into_iter().flatten().flatten() {
        if e.file_type().is_ok_and(|t| t.is_symlink()) {
            crate::platform::remove_link(&e.path());
        }
    }
    let (registries, auth) = regs.pnpm_config();
    let root = ws.root.display().to_string();
    let projects: Vec<Value> = manifests
        .into_iter()
        .map(|(dir, manifest)| json!({ "rootDir": if dir == "." { root.clone() } else { ws.root.join(dir).display().to_string() }, "manifest": manifest }))
        .collect();
    let options: bit_pnpm::InstallOptions = serde_json::from_value(json!({
        "dir": root,
        "projects": projects,
        "registries": registries,
        "authHeaderByUri": auth,
        "nodeLinker": "isolated",
        "hoistPattern": ["*"],
        "publicHoistPattern": [],
        "autoInstallPeers": true,
        "excludeLinksFromLockfile": false,
        // like bitx's installer: no package scripts
        "ignoreScripts": true,
        "enableGlobalVirtualStore": gvs,
    }))?;
    bit_pnpm::install_frozen(options).map_err(|e| anyhow::anyhow!("pnpm: {e}"))?;
    if gvs {
        // where each node landed in the global store: followed from the importers' links along the plan's edges,
        // then bitx's .pnpm names link there (the paths the rest of the install and bitx's tools use)
        fs::create_dir_all(&pnpm)?;
        let nm_of = |pkg_dir: &Path, name: &str| -> PathBuf {
            let mut d = pkg_dir.to_path_buf();
            for _ in name.split('/') {
                d.pop();
            }
            d
        };
        let mut queue: Vec<(String, PathBuf)> = Vec::new();
        for (name, n) in plan.root_choice {
            if let Ok(p) = nm.join(name).canonical() {
                queue.push((n.to_string(), p));
            }
        }
        for (alias, dep) in extra_links.as_object().into_iter().flatten() {
            if let (Some(n), Ok(p)) = (dep["version"].as_str(), nm.join(".bitx-pnpm/node_modules").join(alias).canonical()) {
                queue.push((n.to_string(), p));
            }
        }
        let mut dir_of: HashMap<String, PathBuf> = HashMap::new();
        while let Some((n, pkg_dir)) = queue.pop() {
            if dir_of.contains_key(&n) {
                continue;
            }
            let Some((name, _)) = parse_node_id(&n) else { continue };
            let deps_dir = nm_of(&pkg_dir, &name);
            for dep in plan.edges.get(&n).into_iter().flatten() {
                if !plan.nodes.contains(dep) || dir_of.contains_key(dep) {
                    continue;
                }
                let Some(link) = pnpm_lock::link_name(plan.aliases, &n, dep) else { continue };
                if let Ok(p) = deps_dir.join(&link).canonical() {
                    queue.push((dep.clone(), p));
                }
            }
            dir_of.insert(n, pkg_dir);
        }
        for (n, pkg_dir) in &dir_of {
            let Some((name, _)) = parse_node_id(n) else { continue };
            if let Some(container) = nm_of(pkg_dir, &name).parent() {
                symlink_relative(container, &pnpm.join(node_dir(n)))?;
            }
        }
        if std::env::var_os("BITX_DEBUG").is_some() {
            eprintln!("global virtual store: {} of {} nodes located", dir_of.len(), plan.nodes.len());
        }
        // the global store is shared by every project: bitx writes nothing into it (packages there can't link a
        // workspace component)
        return Ok(written);
    }
    for n in plan.nodes {
        let (ours, theirs) = (node_dir(n), bit_pnpm::virtual_store_name(n));
        if ours != theirs && pnpm.join(&theirs).is_dir() {
            symlink_relative(&pnpm.join(&theirs), &pnpm.join(&ours))?;
        }
    }
    // a package's dependency on a workspace component: the component's link (the lockfile leaves it out)
    for n in plan.nodes {
        for dep in plan.edges.get(n).into_iter().flatten() {
            let Some((dep_name, _)) = parse_node_id(dep) else { continue };
            if plan.ws_packages.contains(&dep_name) && !plan.nodes.contains(dep) {
                let link = pnpm_lock::link_name(plan.aliases, n, dep).unwrap_or(dep_name.clone());
                symlink_relative(&nm.join(&dep_name), &pnpm.join(node_dir(n)).join("node_modules").join(link))?;
            }
        }
    }
    Ok(written)
}

/// Where the global virtual store is, when it's on: `BITX_VIRTUAL_STORE`, else `virtual` inside the package store
/// (`BITX_STORE`, `~/.bitx/store`). Its files are hard links into the package store, and hard links don't cross
/// filesystems (two mounts of one NFS export are two filesystems too): inside the store they share one by default.
/// On with `BITX_GVS=1` or a `BITX_VIRTUAL_STORE`; `BITX_GVS=0` turns it off either way. CI sets
/// `BITX_VIRTUAL_STORE` on its shared cache volume, so every job reuses what any job built.
pub fn global_virtual_store_root() -> Option<PathBuf> {
    let flag = std::env::var_os("BITX_GVS");
    if flag.as_deref() == Some(std::ffi::OsStr::new("0")) {
        return None;
    }
    if let Some(dir) = std::env::var_os("BITX_VIRTUAL_STORE").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    flag?;
    let store = std::env::var_os("BITX_STORE").map(PathBuf::from).unwrap_or_else(|| crate::platform::bitx_dir().join("store"));
    Some(store.join("virtual"))
}

/// The global virtual store: each node, wired to its exact dependencies, built once in
/// `<root>/<hash>/node_modules/<name>` - keyed by its whole dependency subtree, so projects (and CI jobs sharing the
/// root) share it - and the workspace's `.pnpm/<node>` links there. Nodes that reach a workspace component (linked
/// per workspace), a package not in the store, or one in `built` (its install scripts run: they write into its
/// directory) stay local. Returns the nodes made global.
///
/// Many processes may build into one root at once (CI pods on a shared volume): a node is built in a temporary
/// sibling and renamed into place whole, so a node directory that exists is complete; whoever loses the rename uses
/// the winner's.
#[allow(clippy::too_many_arguments)]
fn global_virtual_store(
    root: &Path,
    nm: &Path,
    nodes: &BTreeSet<String>,
    edges: &BTreeMap<String, BTreeSet<String>>,
    aliases: &HashMap<(String, String), String>,
    versions: &BTreeMap<(String, String), String>,
    store: &Store,
    ws_packages: &HashMap<String, &WsComponent>,
    foreign: &HashSet<String>,
    built: &HashSet<&str>,
) -> Result<HashSet<String>> {
    let pnpm = nm.join(".pnpm");
    // each node's links: (link name, dependency node), as the per-workspace layout makes them
    let link_name = |n: &str, dep: &str| -> Option<String> {
        let pkg_id = n.split('(').next().unwrap_or(n);
        let (dep_name, _) = parse_node_id(dep)?;
        Some(
            aliases
                .get(&(pkg_id.to_string(), dep.to_string()))
                .or_else(|| aliases.get(&(n.to_string(), dep.to_string())))
                .or_else(|| aliases.get(&(pkg_id.to_string(), dep.split('(').next().unwrap_or(dep).to_string())))
                .cloned()
                .unwrap_or(dep_name),
        )
    };
    let mut links: HashMap<&str, Vec<(String, &str)>> = HashMap::new();
    let mut local: HashSet<&str> = HashSet::new();
    for n in nodes {
        let (name, ver) = parse_node_id(n).unwrap_or_default();
        let in_store = versions.get(&(name, ver)).and_then(|i| store.path_for(i).ok()).is_some_and(|p| p.join(".complete").exists());
        if !in_store || built.contains(n.as_str()) {
            local.insert(n);
        }
        let mut l = Vec::new();
        for dep in edges.get(n).into_iter().flatten() {
            let Some((dep_name, dep_ver)) = parse_node_id(dep) else { continue };
            if foreign.contains(&format!("{dep_name}@{dep_ver}")) {
                continue;
            }
            if nodes.contains(dep) {
                if let Some(link) = link_name(n, dep) {
                    l.push((link, dep.as_str()));
                }
            } else if ws_packages.contains_key(&dep_name) {
                local.insert(n);
            }
        }
        l.sort();
        links.insert(n, l);
    }
    // whatever reaches a local node is local too
    let mut dependents: HashMap<&str, Vec<&str>> = HashMap::new();
    for (n, l) in &links {
        for (_, d) in l {
            dependents.entry(*d).or_default().push(*n);
        }
    }
    let mut stack: Vec<&str> = local.iter().copied().collect();
    while let Some(n) = stack.pop() {
        for d in dependents.get(n).into_iter().flatten() {
            if local.insert(*d) {
                stack.push(*d);
            }
        }
    }
    // a node's key: its subtree, hashed over strongly connected components (dependency cycles) bottom-up
    let ids: Vec<&str> = nodes.iter().map(String::as_str).filter(|n| !local.contains(n)).collect();
    let index: HashMap<&str, usize> = ids.iter().enumerate().map(|(i, n)| (*n, i)).collect();
    let succ: Vec<Vec<usize>> = ids.iter().map(|n| links[n].iter().filter_map(|(_, d)| index.get(d).copied()).collect()).collect();
    let comps = tarjan(&succ);
    let mut comp_of = vec![0usize; ids.len()];
    for (c, members) in comps.iter().enumerate() {
        for &m in members {
            comp_of[m] = c;
        }
    }
    // tarjan yields components dependencies-first: each component's successors are already hashed
    let mut comp_hash: Vec<String> = vec![String::new(); comps.len()];
    for (c, members) in comps.iter().enumerate() {
        let mut lines: Vec<String> = Vec::new();
        for &m in members {
            let mut line = ids[m].to_string();
            for (link, d) in &links[ids[m]] {
                line.push_str(&format!(" {link}={d}"));
                if let Some(&j) = index.get(d) {
                    if comp_of[j] != c {
                        line.push_str(&format!("#{}", comp_hash[comp_of[j]]));
                    }
                }
            }
            lines.push(line);
        }
        lines.sort();
        comp_hash[c] = crate::hash::sha1_hex(lines.join("\n").as_bytes());
    }
    let dir_of = |i: usize| -> PathBuf {
        let h = crate::hash::sha1_hex(format!("{}#{}", ids[i], comp_hash[comp_of[i]]).as_bytes());
        root.join(&h[..2]).join(&h[2..24])
    };
    // build what the machine doesn't have yet: files cloned from the store, links within the virtual store
    (0..ids.len()).into_par_iter().try_for_each(|i| -> Result<()> {
        let dir = dir_of(i);
        if dir.join(".complete").exists() {
            return Ok(());
        }
        let n = ids[i];
        let (name, ver) = parse_node_id(n).unwrap_or_default();
        let src = store.path_for(&versions[&(name.clone(), ver)])?;
        let tmp = dir.with_extension(format!("tmp{}", uuid::Uuid::new_v4().simple()));
        link_tree(&src, &tmp.join("node_modules").join(&name))?;
        for (link, d) in &links[n] {
            let (dep_name, _) = parse_node_id(d).unwrap_or_default();
            if let Some(&j) = index.get(d) {
                symlink_relative(&dir_of(j).join("node_modules").join(&dep_name), &tmp.join("node_modules").join(link))?;
            }
        }
        fs::write(tmp.join(".complete"), "")?;
        publish_virtual_node(&tmp, &dir)
    })?;
    // the workspace's .pnpm names link into it
    (0..ids.len()).into_par_iter().try_for_each(|i| -> Result<()> {
        let at = pnpm.join(node_dir(ids[i]));
        if fs::symlink_metadata(&at).is_ok_and(|m| m.is_dir()) {
            fs::remove_dir_all(&at)?;
        }
        symlink_relative(&dir_of(i), &at)
    })?;
    if std::env::var_os("BITX_DEBUG").is_some() {
        eprintln!("global virtual store: {} of {} nodes shared, {} local", ids.len(), nodes.len(), local.len());
    }
    Ok(ids.iter().map(|n| n.to_string()).collect())
}

/// Moves a built virtual-store node from `tmp` to `dir`. A rename onto a directory that has entries fails, so when
/// another process got there first its copy stays and this one goes. Nothing here ever removes or replaces a `dir`
/// that exists: other processes may be reading it, and on a network filesystem a complete one can briefly look
/// otherwise (cached attributes). A failure that leaves no complete `dir` - permissions, a full disk, a `dir` no
/// rename made - is an error, never a link to nothing.
fn publish_virtual_node(tmp: &Path, dir: &Path) -> Result<()> {
    let e = match fs::rename(tmp, dir) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    let _ = fs::remove_dir_all(tmp);
    // (on NFS a rename whose reply was lost is retried and fails though it happened: dir is there, complete)
    if dir.join(".complete").exists() {
        return Ok(());
    }
    anyhow::bail!("global virtual store: placing {}: {e} (remove it if it's left from an interrupted copy)", dir.display())
}

/// Strongly connected components (Tarjan), dependencies before dependents.
fn tarjan(succ: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let n = succ.len();
    let (mut index, mut low, mut on) = (vec![usize::MAX; n], vec![0; n], vec![false; n]);
    let (mut stack, mut comps, mut next) = (Vec::new(), Vec::new(), 0);
    for start in 0..n {
        if index[start] != usize::MAX {
            continue;
        }
        // iterative DFS: (node, next successor position)
        let mut work: Vec<(usize, usize)> = vec![(start, 0)];
        index[start] = next;
        low[start] = next;
        next += 1;
        stack.push(start);
        on[start] = true;
        while let Some(&mut (v, ref mut pos)) = work.last_mut() {
            if *pos < succ[v].len() {
                let w = succ[v][*pos];
                *pos += 1;
                if index[w] == usize::MAX {
                    index[w] = next;
                    low[w] = next;
                    next += 1;
                    stack.push(w);
                    on[w] = true;
                    work.push((w, 0));
                } else if on[w] {
                    low[v] = low[v].min(index[w]);
                }
            } else {
                work.pop();
                if let Some(&(u, _)) = work.last() {
                    low[u] = low[u].min(low[v]);
                }
                if low[v] == index[v] {
                    let mut comp = Vec::new();
                    while let Some(w) = stack.pop() {
                        on[w] = false;
                        comp.push(w);
                        if w == v {
                            break;
                        }
                    }
                    comps.push(comp);
                }
            }
        }
    }
    comps
}

/// A directory link (symlink on Unix, junction on Windows).
fn symlink_relative(target: &Path, link: &Path) -> Result<()> {
    crate::platform::link_dir(target, link)
}


/// Manifest mode: `node_modules/.bin/<cmd>` for each workspace package's own `bin` (a repo's build tool kept as a
/// package - radix's `radix-build` -, run by its other packages' scripts), its source file linked, as pnpm links a
/// workspace package's bins
fn link_component_bins(ws: &Workspace, nm: &Path, comps: &[WsComponent]) -> Result<()> {
    if !ws.is_manifest_mode() {
        return Ok(());
    }
    for c in comps {
        let dir = ws.root.join(&c.root_dir);
        let Some(pj) = fs::read(dir.join("package.json")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { continue };
        let leaf = c.package_name.rsplit('/').next().unwrap_or(&c.package_name).to_string();
        let bins: Vec<(String, String)> = match &pj["bin"] {
            Value::String(s) => vec![(leaf, s.clone())],
            Value::Object(m) => m.iter().filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string()))).collect(),
            _ => Vec::new(),
        };
        for (cmd, rel) in bins {
            let target = dir.join(rel.trim_start_matches("./"));
            if target.is_file() {
                crate::platform::link_bin(&target, &nm.join(".bin"), &cmd)?;
            }
        }
    }
    Ok(())
}

/// `node_modules/.bin/<cmd>` for a root package's `bin` entries.
fn link_bins(nm: &Path, name: &str) -> Result<()> {
    let pkg_dir = nm.join(name);
    let Ok(src) = fs::read(pkg_dir.join("package.json")) else { return Ok(()) };
    let Ok(pj) = serde_json::from_slice::<Value>(&src) else { return Ok(()) };
    let mut bins: Vec<(String, String)> = Vec::new();
    match &pj["bin"] {
        Value::String(s) => bins.push((name.rsplit('/').next().unwrap_or(name).to_string(), s.clone())),
        Value::Object(m) => bins.extend(m.iter().filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))),
        _ => {}
    }
    for (cmd, rel) in bins {
        let target = pkg_dir.join(rel.trim_start_matches("./"));
        crate::platform::link_bin(&target, &nm.join(".bin"), &cmd)?;
    }
    Ok(())
}

/// The legacy layout for a workspace component: a directory of symlinks to its source files, its
/// compiled `dist` (kept if present) and a generated package.json.
fn link_component(ws: &Workspace, nm: &Path, ignore: &WorkspaceIgnore, root_dirs: &[String], c: &WsComponent, env_pkg: Option<&Value>) -> Result<()> {
    let dir = nm.join(&c.package_name);
    let prefix = format!("{}/", c.root_dir);
    let nested: Vec<String> = root_dirs.iter().filter(|d| d.starts_with(&prefix) && d.len() > prefix.len()).cloned().collect();
    let files = component_files(ignore, &c.root_dir, &nested)?;
    // the installed package where the component's link goes (a link into .pnpm, a hoisted install's copy) goes
    // first, never linked or written into: its files are the installed package's, on Linux hard links into the
    // machine's package store
    // (another bitx linking it at the same time - a watcher compiling what an import just brought - may have removed
    // it already: gone is what's wanted)
    let removed = match fs::symlink_metadata(&dir) {
        Ok(m) if m.file_type().is_symlink() => crate::platform::remove_symlink(&dir),
        Ok(m) if m.is_dir() && is_installed_package_dir(&dir) => fs::remove_dir_all(&dir),
        _ => Ok(()),
    };
    if let Err(e) = removed.or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) }) {
        return Err(e).with_context(|| format!("linking {}", dir.display()));
    }
    fs::create_dir_all(&dir)?;
    // a package.json the component tracks (trackAllFiles) stays its source file: the package gets the generated one
    // (legacy), written as a real file - a link from an earlier install goes first, never written through
    for f in files.iter().filter(|f| f.relative_path != "package.json") {
        symlink_absolute(&f.abs, &dir.join(&f.relative_path))?;
    }
    let pj_path = dir.join("package.json");
    let mut pj = component_package_json(c, env_pkg);
    // declarations the local compile doesn't emit (the build does): editors resolve types from the source
    for key in ["types", "typings"] {
        if pj[key].as_str().is_some_and(|t| !c.main_file.is_empty() && !ws.root.join(&c.root_dir).join(t).exists() && !dir.join(t).exists()) {
            pj[key] = json!(c.main_file);
        }
    }
    add_types_condition(&mut pj);
    // renamed into place: a link from an earlier install is replaced, never written through, and a compile reading it
    // at the same time (is it the component's own package?) never sees it half written
    crate::platform::write_replacing(&pj_path, format!("{}\n", crate::json::stringify_indent(&pj, 2)?).as_bytes())?;
    let _ = ws;
    Ok(())
}

/// With `exports`, TypeScript's node16/nodenext/bundler resolution ignores the top-level `types` and only looks for
/// a `types` condition (or a .d.ts next to the export's file, which the local compile doesn't write): editors then
/// report "could not be resolved when respecting package.json exports" (TS7016). The workspace link's package.json
/// gets a `types` condition first in each condition object, pointing at the same file as `types` (the source). Only
/// the linked package is touched - the published package.json is the pipeline's.
fn add_types_condition(pj: &mut Value) {
    let Some(types) = pj["types"].as_str().or_else(|| pj["typings"].as_str()).map(|t| if t.starts_with('.') { t.to_string() } else { format!("./{t}") }) else { return };
    fn walk(v: &mut Value, types: &str) {
        let Some(obj) = v.as_object_mut() else { return };
        // a subpath map ("." / "./x") or a conditions object
        let is_conditions = obj.keys().all(|k| !k.starts_with('.'));
        if is_conditions && !obj.contains_key("types") && obj.keys().any(|k| matches!(k.as_str(), "require" | "import" | "default" | "node")) {
            let mut new = serde_json::Map::new();
            new.insert("types".into(), Value::String(types.to_string()));
            for (k, val) in std::mem::take(obj) {
                new.insert(k, val);
            }
            *obj = new;
        }
        // only the root export ("." or the bare conditions) points at the main types
        for (k, child) in obj.iter_mut() {
            if k == "." || k == "node" || k == "browser" {
                walk(child, types);
            }
        }
    }
    if let Some(exports) = pj.get_mut("exports") {
        walk(exports, &types);
    }
}

/// A package directory an install made (its package.json a real file without the component link's `_bit_local`),
/// not a workspace component's link.
fn is_installed_package_dir(dir: &Path) -> bool {
    let pj = dir.join("package.json");
    fs::symlink_metadata(&pj).is_ok_and(|m| m.is_file()) && fs::read(&pj).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).is_some_and(|v| v["_bit_local"] != true)
}

/// After a workspace component's link left node_modules (remove, delete): the package of that name an install put in
/// `node_modules/.pnpm`, linked at the root again - the dependency resolves to the installed package once more, as
/// before the component was imported. The highest installed version; nothing when none is installed or something is
/// already there. Returns the directory linked to.
pub fn relink_installed_package(nm: &Path, name: &str) -> Result<Option<PathBuf>> {
    let at = nm.join(name);
    if fs::symlink_metadata(&at).is_ok() {
        return Ok(None);
    }
    let prefix = format!("{}@", name.replace('/', "+"));
    let Ok(rd) = fs::read_dir(nm.join(".pnpm")) else { return Ok(None) };
    let best = rd
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
        .map(|e| e.path().join("node_modules").join(name))
        .filter_map(|p| {
            let pj: Value = serde_json::from_slice(&fs::read(p.join("package.json")).ok()?).ok()?;
            Some((crate::semver::Semver::parse(pj["version"].as_str()?)?, p))
        })
        .max_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
    let Some((_, target)) = best else { return Ok(None) };
    symlink_relative(&target, &at)?;
    link_bins(nm, name)?;
    Ok(Some(target))
}

/// The workspace's npm components (not Cargo crates: cargo fetches them) with their stored versions.
/// (each component's stored Version read in parallel: a big workspace has hundreds)
fn workspace_components(ws: &Workspace, repo: &Repository, bitmap: &crate::workspace::BitMap) -> Vec<WsComponent> {
    bitmap
        .entries
        .par_iter()
        .filter(|e| e.root_dir() != "." && e.is_available_on_current_lane())
        .filter(|e| !ws.root.join(e.root_dir()).join("Cargo.toml").is_file())
        // a component deleted locally (until it's snapped) isn't the workspace's: its package comes from its scope
        .filter(|e| !e.is_soft_removed())
        .map(|e| {
            let id = e.id();
            let version = ModelComponent::load(repo, &id).ok().flatten().and_then(|m| m.resolve(e.version())).and_then(|h| Version::load(repo, &h).ok().flatten());
            let package_name = version.as_ref().and_then(recorded_package_name).unwrap_or_else(|| component_package_name(&id));
            // (a component.json is the component's own config too, after .bitmap's)
            let config_file = crate::component_json::ComponentJson::load(&ws.root.join(e.root_dir())).ok().flatten();
            let from_file = |aspect: &str| config_file.as_ref().and_then(|c| c.get(aspect).cloned());
            WsComponent {
                id,
                root_dir: e.root_dir().to_string(),
                package_name,
                bitmap_version: e.version().to_string(),
                main_file: e.main_file().to_string(),
                pkg_config: e.config().and_then(|c| c.iter().find(|(k, _)| k.split('@').next() == Some("teambit.pkg/pkg")).map(|(_, v)| v.clone())).or_else(|| from_file("teambit.pkg/pkg")).unwrap_or(Value::Null),
                dep_resolver_config: e
                    .config()
                    .and_then(|c| c.get("teambit.dependencies/dependency-resolver").cloned())
                    .or_else(|| from_file("teambit.dependencies/dependency-resolver"))
                    .or_else(|| {
                        version.as_ref().and_then(|v| {
                            v.value["extensions"].as_array()?.iter().find(|x| ext_id(x).as_deref() == Some("teambit.dependencies/dependency-resolver")).map(|x| x["config"].clone())
                        })
                    })
                    .unwrap_or(Value::Null),
                version,
            }
        })
        .collect()
}

#[derive(Default)]
pub struct LinkReport {
    /// (component id with version, package name, the link's directory)
    pub components: Vec<(String, String, PathBuf)>,
    /// (package name, the runtime directory it points to)
    pub core_aspects: Vec<(String, PathBuf)>,
}

/// `bitx link [patterns] [--target dir]` (legacy `bit link`): the workspace components' packages in
/// node_modules again - their files linked, their package.json written - without installing; `target`: into
/// another project's node_modules (like npm link). Bit's core aspects, when this workspace links them from
/// bitx's runtime: those links again, never over a package an install put there.
pub fn link(ws: &Workspace, patterns: &[String], target: Option<&Path>) -> Result<LinkReport> {
    let repo = Repository::open(&ws.scope_path)?;
    let bitmap = ws.bitmap()?;
    let mut comps = workspace_components(ws, &repo, &bitmap);
    // every workspace component's package, not only the linked ones (for the core aspects' links below)
    let ws_packages: HashSet<String> = comps.iter().map(|c| c.package_name.clone()).collect();
    if !patterns.is_empty() {
        let matches = |id: &ComponentId, p: &String| crate::models::matches_pattern(id, p) || id.to_string() == *p || id.name == *p;
        comps.retain(|c| patterns.iter().any(|p| matches(&c.id, p)));
        // the workspace root is never linked: naming it links nothing, it isn't an unknown component
        let root_named = bitmap.entries.iter().any(|e| e.root_dir() == "." && patterns.iter().any(|p| matches(&e.id(), p)));
        anyhow::ensure!(!comps.is_empty() || root_named, "no workspace component matches {}", patterns.join(", "));
    }
    let nm = target.map(|t| t.join("node_modules")).unwrap_or_else(|| ws.root.join("node_modules"));
    let ignore = WorkspaceIgnore::new(&ws.root, false)?;
    let root_dirs: Vec<String> = bitmap.entries.iter().map(|e| e.root_dir().to_string()).collect();
    // an unsnapped component's package.json takes its env's changes (a snapped one's are recorded)
    let env_pkg: HashMap<ComponentId, Value> = if comps.iter().any(|c| c.version.is_none()) {
        let status_report = crate::status::status(ws)?;
        comps
            .iter()
            .filter(|c| c.version.is_none())
            .filter_map(|c| {
                let env = status_report.components.iter().find(|st| st.id == c.id)?.issues.env.clone()?;
                Some((c.id.clone(), crate::env_aspects::pkg_modification(&ws.root, &env, &c.main_file)?))
            })
            .collect()
    } else {
        HashMap::new()
    };
    let mut report = LinkReport::default();
    // (each component's package in its own directory: linked in parallel)
    comps.par_iter().map(|c| link_component(ws, &nm, &ignore, &root_dirs, c, env_pkg.get(&c.id))).collect::<Result<Vec<()>>>()?;
    link_component_bins(ws, &nm, &comps)?;
    for c in &comps {
        let id = if c.bitmap_version.is_empty() { c.id.to_string() } else { format!("{}@{}", c.id, c.bitmap_version) };
        report.components.push((id, c.package_name.clone(), nm.join(&c.package_name)));
    }
    let ours = |p: &Path| points_into_runtime(p);
    // (and when an install that found no runtime left the workspace waiting for them) - from the runtime on the
    // machine, never installed here: snap, export and add link too (`bitx link` installs it first: core_aspects_wanted)
    let pending = nm.join(crate::ui::runtime::CORE_ASPECTS_PENDING);
    let rt = if target.is_none() && core_aspects_wanted(&nm) { crate::ui::runtime::bit_core_if_installed() } else { None };
    if let Some(rt) = rt {
        let _ = fs::remove_file(&pending);
        let core: HashSet<&str> = crate::deps::core_aspects::CORE_ASPECT_PACKAGES.iter().copied().chain(["@teambit/harmony", "@teambit/legacy", BIT_RUNTIME]).collect();
        for e in fs::read_dir(rt.join("@teambit"))?.flatten() {
            let name = format!("@teambit/{}", e.file_name().to_string_lossy());
            let at = nm.join(&name);
            // the workspace's own, or what an install put there (not a link into a global Bit install: replaced)
            if !core.contains(name.as_str()) || ws_packages.contains(&name) || (at.symlink_metadata().is_ok() && !ours(&at) && !is_global_bit_link(&at)) {
                continue;
            }
            let to = e.path().canonical().unwrap_or_else(|_| e.path());
            crate::platform::link_dir(&to, &at)?;
            report.core_aspects.push((name, to));
        }
    }
    Ok(report)
}

/// Whether the workspace whose node_modules is `nm` links Bit's core aspects from Bit's runtime: it has those links, or
/// an install left it waiting for them (no runtime on the machine then), or an older install linked them from a global
/// Bit install ([`is_global_bit_link`]: replaced with links into bitx's runtime). `bitx link` installs the runtime for it.
pub fn core_aspects_wanted(nm: &Path) -> bool {
    points_into_runtime(&nm.join(BIT_RUNTIME)) || nm.join(crate::ui::runtime::CORE_ASPECTS_PENDING).exists() || is_global_bit_link(&nm.join(BIT_RUNTIME))
}

/// `bitx link --target <dir> --peers` (legacy's _getLinksToPeers): the peer dependencies of the components the
/// patterns name (all when none), linked from the workspace's node_modules into `<target>/node_modules`. Returns
/// (package name, the directory it points to).
pub fn link_peers(ws: &Workspace, patterns: &[String], target: &Path) -> Result<Vec<(String, PathBuf)>> {
    let report = crate::status::status(ws)?;
    let matches = |id: &ComponentId| patterns.is_empty() || patterns.iter().any(|p| crate::models::matches_pattern(id, p) || id.to_string() == *p || id.name == *p);
    let peers: std::collections::BTreeSet<&str> =
        report.components.iter().filter(|c| matches(&c.id)).flat_map(|c| c.issues.ordered.packages.iter().filter(|p| p.lifecycle == "peer").map(|p| p.name.as_str())).collect();
    let nm = target.join("node_modules");
    let mut out = Vec::new();
    let ws_nm = ws.root.join("node_modules");
    for name in peers {
        // the workspace's root link, else pnpm's hidden hoist (node_modules/.pnpm/node_modules), where an env's
        // peers land when nothing at the root asks for them
        let Some(real) = ws_nm.join(name).canonical().ok().or_else(|| crate::compile::resolve_package(&ws_nm.join(".pnpm"), name)) else { continue };
        crate::platform::link_dir_absolute(&real, &nm.join(name))?;
        out.push((name.to_string(), real));
    }
    Ok(out)
}

/// A file link (symlink; on Windows symlink → hard link → copy).
fn symlink_absolute(target: &Path, link: &Path) -> Result<()> {
    crate::platform::link_file(target, link)
}

/// The package.json legacy generates for a linked workspace component (pkg aspect): the base props, the
/// env's package.json changes (from the stored version, or the env itself before the first snap), then the
/// component's own `packageJson` config — what gets published, so the workspace resolves it the same way.
fn component_package_json(c: &WsComponent, env_pkg: Option<&Value>) -> Value {
    let main_no_ext = c.main_file.rsplit_once('.').map(|(b, _)| b).unwrap_or(&c.main_file).to_string();
    let modification = c
        .version
        .as_ref()
        .and_then(|v| {
            v.value["extensions"]
                .as_array()?
                .iter()
                .find(|e| ext_id(e).as_deref() == Some("teambit.pkg/pkg"))
                .map(|e| e["data"]["packageJsonModification"].clone())
        })
        .filter(|m| m.is_object())
        .or_else(|| env_pkg.cloned())
        .unwrap_or(Value::Null);
    // a new component (no version yet) links as 0.0.1-new, its componentId without a version (legacy)
    let version = if crate::hash::is_hash(&c.bitmap_version) {
        format!("0.0.0-{}", c.bitmap_version)
    } else if c.bitmap_version.is_empty() {
        "0.0.1-new".to_string()
    } else {
        c.bitmap_version.clone()
    };
    let (owner, scope_name) = c.id.scope.split_once('.').unwrap_or(("", c.id.scope.as_str()));
    let fill = |v: &Value| fill_placeholders(v, &main_no_ext, &c.id.name, scope_name, owner, &c.id.scope);
    let maps = |key: &str| c.version.as_ref().map(|v| v.value[key].clone()).filter(|v| v.is_object()).unwrap_or_else(|| json!({}));
    let mut pj = json!({
        "name": c.package_name,
        "version": version,
        "homepage": format!("https://bit.cloud/{owner}/{scope_name}/{}", c.id.name),
        "main": fill(&json!("dist/{main}.js")),
        "componentId": if c.bitmap_version.is_empty() { json!({ "scope": c.id.scope, "name": c.id.name }) } else { json!({ "scope": c.id.scope, "name": c.id.name, "version": c.bitmap_version }) },
        "dependencies": maps("packageDependencies"),
        "devDependencies": maps("devPackageDependencies"),
        "peerDependencies": maps("peerPackageDependencies"),
        "license": "SEE LICENSE IN UNLICENSED",
        "exported": !c.id.scope.is_empty(),
        "optionalDependencies": {},
        "peerDependenciesMeta": {},
        "types": fill(&json!("{main}.ts")),
    });
    let obj = pj.as_object_mut().unwrap();
    // the env's changes, then the component's own props (legacy mergeToNewProps); dependencies stay Bit's
    for props in [&modification, &c.pkg_config["packageJson"]] {
        for (k, v) in props.as_object().into_iter().flatten() {
            if ["extensions", "dependencies", "devDependencies", "peerDependencies", "name"].contains(&k.as_str()) {
                continue;
            }
            obj.insert(k.clone(), fill(v));
        }
    }
    // legacy's dependency-resolver package.json transformer: dependents read `bit.peer` to record it as a peer
    if c.dep_resolver_config["peer"] == true {
        let mut bit = json!({ "peer": true });
        if let Some(r) = c.dep_resolver_config["defaultPeerRange"].as_str() {
            bit["defaultPeerRange"] = r.into();
        }
        obj.insert("bit".into(), bit);
    }
    obj.insert("_bit_local".into(), json!(true));
    obj.insert("source".into(), json!(c.main_file));
    pj
}

/// The package.json a Version publishes as `name@version` (`local_build` packs it): the workspace link's props
/// (base props, the env's changes, the component's `packageJson` config), without what only the link has
/// (`pack::WORKSPACE_LINK_ONLY`).
/// Dependencies are the caller's: a published package lists its component dependencies too.
pub(crate) fn version_package_json(id: &ComponentId, name: &str, version: &str, v: &Version) -> Value {
    let ext = |aspect: &str| v.value["extensions"].as_array().into_iter().flatten().find(|e| ext_id(e).as_deref() == Some(aspect)).map(|e| e["config"].clone()).unwrap_or(Value::Null);
    let c = WsComponent {
        id: id.clone(),
        root_dir: String::new(),
        package_name: name.to_string(),
        version: Some(Version { hash: v.hash.clone(), value: v.value.clone() }),
        bitmap_version: version.strip_prefix("0.0.0-").filter(|h| crate::hash::is_hash(h)).unwrap_or(version).to_string(),
        main_file: v.main_file().unwrap_or("index.js").to_string(),
        pkg_config: ext("teambit.pkg/pkg"),
        dep_resolver_config: ext("teambit.dependencies/dependency-resolver"),
    };
    let mut pj = component_package_json(&c, None);
    if let Some(o) = pj.as_object_mut() {
        for k in crate::pack::WORKSPACE_LINK_ONLY {
            o.shift_remove(k);
        }
    }
    pj
}

/// `{main}`, `{name}`, `{scope}`, `{owner}`, `{scopeId}` in package.json values (replacePlaceHolderForPackageValue).
fn fill_placeholders(v: &Value, main: &str, name: &str, scope: &str, owner: &str, scope_id: &str) -> Value {
    match v {
        Value::String(s) => Value::String(
            s.replace("{main}", main).replace("{name}", &name.replace('/', ".")).replace("{scopeId}", scope_id).replace("{scope}", scope).replace("{owner}", owner),
        ),
        Value::Array(a) => Value::Array(a.iter().map(|x| fill_placeholders(x, main, name, scope, owner, scope_id)).collect()),
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (k.clone(), fill_placeholders(x, main, name, scope, owner, scope_id))).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    /// A lock entry missing a registry dependency its manifest declares is found; one recording it (by name, through
    /// an alias, with a peer suffix) isn't, nor are optional, bundled and non-registry dependencies.
    #[test]
    fn a_lock_entry_missing_a_declared_dependency() {
        use serde_json::json;
        let manifest = json!({
            "dependencies": { "a": "^1.0.0", "b-alias": "npm:b@^2", "c": "1.0.0", "opt": "^1", "bun": "^1", "local": "file:../x", "gh": "user/repo" },
            "optionalDependencies": { "opt": "^1" },
            "bundleDependencies": ["bun"]
        });
        let complete = json!({ "deps": ["a@1.2.0", "b@2.0.0", "c@1.0.0(react@19.0.0)"], "aliases": { "b@2.0.0": "b-alias" } });
        assert!(super::missing_dependencies(&manifest, &complete).is_empty());
        let lossy = json!({ "deps": ["a@1.2.0", "b@2.0.0"], "aliases": { "b@2.0.0": "b-alias" } });
        assert_eq!(super::missing_dependencies(&manifest, &lossy), vec!["c".to_string()]);
    }

    use super::*;

    /// A graph's package depending on a package through an npm alias - alone, or next to another version of it under
    /// its own name - links it under the alias.
    #[test]
    fn npm_aliases_from_the_dependents_manifest() {
        let deps: BTreeSet<String> = ["string-width@5.1.2", "string-width@4.2.3", "@pnpm/ramda@0.28.1"].iter().map(|s| s.to_string()).collect();
        let manifest = json!({ "dependencies": { "string-width": "^5.1.2", "string-width-cjs": "npm:string-width@^4.2.0", "ramda": "npm:@pnpm/ramda@0.28.1" } });
        let mut aliases = HashMap::new();
        aliases_from_manifest("@isaacs/cliui@8.0.2", &deps, &manifest, &mut aliases);
        let at = |d: &str| aliases.get(&("@isaacs/cliui@8.0.2".to_string(), d.to_string())).cloned();
        assert_eq!(at("string-width@4.2.3").as_deref(), Some("string-width-cjs"));
        assert_eq!(at("string-width@5.1.2"), None);
        assert_eq!(at("@pnpm/ramda@0.28.1").as_deref(), Some("ramda"));
    }

    #[test]
    fn bits_harmony_is_the_roots_unless_the_policy_pins_one() {
        let plain = json!({ "teambit.dependencies/dependency-resolver": { "policy": { "dependencies": { "react": "19.0.0" } } } });
        let pinned = json!({ "teambit.dependencies/dependency-resolver": { "policy": { "dependencies": { "@teambit/harmony": "0.4.6" } } } });
        assert!(!harmony_in_policy(&plain) && harmony_in_policy(&pinned));
        assert!(bit_owns_root("@teambit/harmony", false) && !bit_owns_root("@teambit/harmony", true));
        assert!(bit_owns_root("@teambit/legacy", true));
        assert!(!bit_owns_root("@teambit/react", false));
    }

    /// a temporary directory of its own, removed by the caller
    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bitx-{name}-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn built(dir: &Path, marker: &str) {
        fs::create_dir_all(dir.join("node_modules/x")).unwrap();
        fs::write(dir.join("node_modules/x/index.js"), marker).unwrap();
        fs::write(dir.join(".complete"), "").unwrap();
    }

    #[test]
    fn a_virtual_node_is_renamed_into_place() {
        let root = scratch("gvs-place");
        let (tmp, dir) = (root.join("ab/c.tmp1"), root.join("ab/c"));
        built(&tmp, "mine");
        publish_virtual_node(&tmp, &dir).unwrap();
        assert_eq!(fs::read_to_string(dir.join("node_modules/x/index.js")).unwrap(), "mine");
        assert!(!tmp.exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_virtual_node_another_process_placed_first_stays() {
        let root = scratch("gvs-race");
        let (tmp, dir) = (root.join("ab/c.tmp1"), root.join("ab/c"));
        built(&dir, "theirs");
        built(&tmp, "mine");
        publish_virtual_node(&tmp, &dir).unwrap();
        assert_eq!(fs::read_to_string(dir.join("node_modules/x/index.js")).unwrap(), "theirs");
        assert!(!tmp.exists(), "the loser's copy is removed");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_incomplete_virtual_node_is_an_error_and_stays() {
        let root = scratch("gvs-incomplete");
        let (tmp, dir) = (root.join("ab/c.tmp1"), root.join("ab/c"));
        fs::create_dir_all(dir.join("node_modules/x")).unwrap();
        fs::write(dir.join("node_modules/x/half.js"), "").unwrap();
        built(&tmp, "mine");
        assert!(publish_virtual_node(&tmp, &dir).is_err());
        assert!(dir.join("node_modules/x/half.js").exists(), "never removed: another process may be reading it");
        assert!(!tmp.exists());
        fs::remove_dir_all(&root).unwrap();
    }
    /// What legacy's manifests pin that no planned node satisfies: an aspect pinned at another version than the
    /// workspace's one copy; workspace components, links and versions the plan has left out.
    #[test]
    fn legacy_pins_the_plan_lacks() {
        use legacy_manifests::{Manifest, Project};
        let deps = |pairs: &[(&str, &str)]| -> serde_json::Map<String, Value> { pairs.iter().map(|(n, v)| (n.to_string(), Value::String(v.to_string()))).collect() };
        let project = Project {
            dir: "envs/my-env".into(),
            name: Some("@acme/envs.my-env".into()),
            manifest: Manifest { dependencies: deps(&[("@acme/docs-app", "0.0.10"), ("react", "^19.0.0"), ("@acme/ui.button", "workspace:*")]), ..Default::default() },
            raw: None,
        };
        let root = Project { dir: ".".into(), name: None, manifest: Manifest { dependencies: deps(&[("@acme/docs-app", "^0.0.5"), ("left-pad", "link:../left-pad")]), ..Default::default() }, raw: None };
        let nodes: BTreeSet<String> = ["@acme/docs-app@0.0.5(react@19.0.0)", "react@19.0.0"].iter().map(|s| s.to_string()).collect();
        let pins = legacy_pins_missing(&[project, root], &nodes, |n| n == "@acme/ui.button");
        assert_eq!(pins, vec![("@acme/docs-app".to_string(), "0.0.10".to_string())]);
    }

    #[test]
    fn node_ids() {
        assert_eq!(parse_node_id("@apollo/client@3.12.11(react@18.3.1)"), Some(("@apollo/client".into(), "3.12.11".into())));
        assert_eq!(parse_node_id("ws@7.5.11"), Some(("ws".into(), "7.5.11".into())));
        assert_eq!(node_dir("@a/b@1.0.0(react@18.3.1)"), "@a+b@1.0.0_react@18.3.1");
        // as a legacy install names them (pnpm's depPathToFilename)
        // (each checked against @pnpm/dependency-path's depPathToFilename(id, 120))
        assert_eq!(node_dir("a@1.0.0(b@2.0.0(c@3.0.0))(d@4.0.0)"), "a@1.0.0_b@2.0.0_c@3.0.0__d@4.0.0");
        assert_eq!(node_dir("file:duc/behaviors/close"), "file+duc+behaviors+close");
        // (names past 60 characters: Windows' limit is 60, elsewhere 120)
        if !cfg!(windows) {
            assert_eq!(node_dir("jest@29.7.0(@types/node@18.19.130)(ts-node@10.4.0(@types/node@18.19.130)(typescript@4.9.5))"), "jest@29.7.0_@types+node@18.19.130_ts-node@10.4.0_@types+node@18.19.130_typescript@4.9.5_");
            let long = "@testing-library/react@16.2.0(@testing-library/dom@10.4.2)(@types/react-dom@19.2.7)(@types/react@19.2.18)(react-dom@19.2.9(react@19.2.9))(react@19.2.9)";
            assert_eq!(node_dir(long), "@testing-library+react@16.2.0_@testing-library+dom@10.4.2_@types+react-dom@19.2.7_@type_0dee83564bb3047a598458ba17ed3064");
            assert_eq!(node_dir("JSONStream@1.3.5"), "JSONStream@1.3.5_fb8f73c374dcf7070ffed90b688edabd");
        }
        assert_eq!(crate::platform::relative(Path::new("/w/node_modules/.pnpm/x/node_modules"), Path::new("/w/node_modules/.pnpm/y/node_modules/z")), PathBuf::from("../../y/node_modules/z"));
    }

    /// Two copies of one version (vitest-tester recorded with two peer contexts), as many root votes each: the root links
    /// the copy the dedupe keeps, which has its dependencies - not the other one, whose votes were never moved (it was
    /// laid out as a package directory without its dependency links, and envs failed to load from it)
    #[test]
    fn a_deduped_copy_votes_for_the_root_copy() {
        let set = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<BTreeSet<String>>();
        let (a, b) = ("tester@1.0.0(core@1.0.0)", "tester@1.0.0(core@2.0.0)");
        let mut edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        edges.insert(a.into(), set(&["minimatch@5.1.0"]));
        edges.insert(b.into(), set(&["minimatch@5.1.0"]));
        edges.insert("env@1.0.0".into(), set(&[a]));
        let mut votes: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
        votes.insert("tester".into(), BTreeMap::from([(a.to_string(), 4), (b.to_string(), 4)]));
        dedupe_to_root_copies(&mut edges, &mut votes, &HashMap::new(), &HashSet::new());
        let root = top_vote(&votes["tester"]).unwrap().0.clone();
        assert_eq!(root, a, "a tie goes to the smallest id, the same choice every step makes");
        assert_eq!(votes["tester"].len(), 1, "{votes:?}");
        assert_eq!(edges.get(&root).map(|d| d.len()), Some(1), "the root's copy has its dependencies");
        assert!(!edges.contains_key(b));
    }

    #[test]
    fn lock_entries_heal_to_one_version_per_dependency() {
        // merged peer variants: every typescript goes (install resolves the peer per dependent)
        let mut e = json!({ "deps": ["debug@4.4.3", "typescript@5.5.3", "typescript@6.0.3"], "peers": {}, "optionalPeers": ["typescript"] });
        assert!(heal_lock_entry(&mut e, || None));
        assert_eq!(e["deps"], json!(["debug@4.4.3"]));
        // a declared dependency keeps the version its range allows
        let mut e = json!({ "deps": ["semver@6.3.1", "semver@7.6.0"] });
        assert!(heal_lock_entry(&mut e, || Some(json!({ "dependencies": { "semver": "^7.5.0" } }))));
        assert_eq!(e["deps"], json!(["semver@7.6.0"]));
        // an alias of another version is another dependency
        let mut e = json!({ "deps": ["string-width@5.1.2", "string-width@4.2.3"], "aliases": { "string-width@4.2.3": "string-width-cjs" } });
        assert!(!heal_lock_entry(&mut e, || panic!("no manifest needed")));
    }
}
