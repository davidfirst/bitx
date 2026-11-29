//! Manifest mode's dependencies: a component's package.json is the user's, as npm reads it - bitx never rewrites or
//! removes an entry on its own. What it does:
//!
//! - `install` adds an import nothing declares, in the field it belongs in (`add_missing`)
//! - `bitx deps fix` brings the package.json to what the component's imports and its env say (`fix`): what's missing
//!   added, a dependency in the wrong field moved, versions set to the env's / workspace's; a runtime dependency
//!   nothing imports listed (removed with `--prune`), devDependencies never pruned (tooling scripts and configs use)
//!
//! What belongs where is computed as a `.bitmap` component's dependencies are: the imports decide which packages; the
//! env's policy decides a peer (its `supportedRange`), a dev dependency, and what's `hidden` (the env's own tooling:
//! installed, never written); a test-only import is a dev dependency. The package.json's `bit` field holds the
//! exceptions, in the env.jsonc / legacy policy shape: a version forces a package in, "-" leaves a detected one out.
use serde_json::{Map, Value};

use crate::fs_version::OrderedPackageDep;

/// The dependency fields bitx writes, in the order it writes them
pub const FIELDS: [&str; 3] = ["dependencies", "devDependencies", "peerDependencies"];

/// One field change in a component's package.json
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub field: &'static str,
    pub name: String,
    /// the value there now (None: not there)
    pub from: Option<String>,
    /// the value written (None: removed)
    pub to: Option<String>,
}

/// The field a computed dependency belongs in
fn field_of(p: &OrderedPackageDep) -> &'static str {
    match p.lifecycle {
        "peer" => "peerDependencies",
        "dev" => "devDependencies",
        _ => "dependencies",
    }
}

/// What the component's package.json should have: its computed packages (not the env's hidden tooling), each at its
/// version - or `resolved`'s for one that has none yet (an import nothing declares: install resolves it). Packages
/// still without a version are left out.
/// A peer only tests import (the env lists vitest as a peer of its components) is a dev dependency.
pub fn wanted(packages: &[OrderedPackageDep], imported: &std::collections::BTreeSet<String>, imported_runtime: &std::collections::BTreeSet<String>, resolved: &dyn Fn(&str) -> Option<String>) -> Vec<(&'static str, String, String)> {
    let mut out: Vec<(&'static str, String, String)> = Vec::new();
    // what the files import, or the user's own exceptions (`bit` field: source config) - not what only the env's
    // policy adds (a core env's @types/node 12.20.4, core-js): the env decides an imported package's field and version
    for p in packages.iter().filter(|p| p.hidden != Some(true) && (imported.contains(&p.name) || p.source == "config")) {
        if out.iter().any(|(_, n, _)| *n == p.name) {
            continue;
        }
        let version = if p.version.is_empty() || p.version == "*" { resolved(&p.name) } else { Some(p.version.clone()) };
        // a detected import at the version installed: written as npm writes one, `^5.1.0` (a policy's pin stays exact)
        let version = version.map(|v| if p.source == "auto" && crate::semver::Semver::parse(&v).is_some() { format!("^{v}") } else { v });
        if let Some(v) = version.filter(|v| !v.is_empty() && v != "-") {
            let field = match field_of(p) {
                "peerDependencies" if imported.contains(&p.name) && !imported_runtime.contains(&p.name) => "devDependencies",
                f => f,
            };
            out.push((field, p.name.clone(), v));
        }
    }
    out
}

/// Leaves out what a package.json above the package (its parent folders' up to the workspace root's) provides and
/// it doesn't declare: Node resolves those from the parent's node_modules. A dev dependency (shared tooling -
/// vitest, testing-library - declared once), or anything for a private package (never published).
pub fn without_ancestor_provided(wanted: &mut Vec<(&'static str, String, String)>, package_json: &Value, ancestors: &[Value]) {
    let private = package_json["private"].as_bool() == Some(true);
    wanted.retain(|(field, name, _)| {
        let provided = ancestors.iter().any(|a| FIELDS.iter().any(|f| a[*f].get(name.as_str()).is_some()));
        !(provided && (*field == "devDependencies" || private) && declared(package_json, name).is_none())
    });
}

/// The package.json files above `dir` up to `root` (inclusive), nearest first
pub fn ancestor_package_jsons(root: &std::path::Path, dir: &std::path::Path) -> Vec<Value> {
    let mut out = Vec::new();
    let mut at = dir.parent();
    while let Some(d) = at.filter(|d| d.starts_with(root)) {
        if let Some(v) = std::fs::read(d.join("package.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()) {
            out.push(v);
        }
        if d == root {
            break;
        }
        at = d.parent();
    }
    out
}

/// Where `name` is in the package.json (any dependency field), and its value
fn declared<'a>(pj: &'a Value, name: &str) -> Option<(&'static str, &'a Value)> {
    FIELDS.iter().chain(["optionalDependencies"].iter()).find_map(|f| pj[*f].get(name).map(|v| (*f, v)))
}

fn set(pj: &mut Value, field: &str, name: &str, version: &str) {
    if !pj[field].is_object() {
        pj[field] = Value::Object(Map::new());
    }
    pj[field][name] = Value::String(version.to_string());
}

/// Removes `name` from `field`, and the field when that empties it
fn unset(pj: &mut Value, field: &str, name: &str) {
    if let Some(o) = pj[field].as_object_mut() {
        o.remove(name);
        if o.is_empty() {
            pj.as_object_mut().unwrap().remove(field);
        }
    }
}

/// `install`: what's wanted and declared nowhere, added in its field. Nothing already there is touched.
pub fn add_missing(package_json: &Value, wanted: &[(&'static str, String, String)]) -> (Value, Vec<Change>) {
    let mut pj = package_json.clone();
    let mut changes = Vec::new();
    for (field, name, version) in wanted {
        if declared(&pj, name).is_none() {
            set(&mut pj, field, name, version);
            changes.push(Change { field, name: name.clone(), from: None, to: Some(version.clone()) });
        }
    }
    (pj, changes)
}

/// What `fix` found: the package.json to write, its changes, and the runtime dependencies nothing imports (removed only
/// with `prune`)
pub struct Fixed {
    pub package_json: Value,
    pub changes: Vec<Change>,
    pub unused: Vec<String>,
    /// regular dependencies the env expects as peers (React in a library): left as they are - moving one changes what
    /// the package's consumers install - and listed
    pub peer_expected: Vec<String>,
}

/// The dependency fields `name` is declared in
fn declared_in(pj: &Value, name: &str) -> Vec<&'static str> {
    FIELDS.iter().chain(["optionalDependencies"].iter()).copied().filter(|f| pj[*f].get(name).is_some()).collect()
}

/// `bitx deps fix`: the package.json as the imports and the env say. It adds what's missing, sets versions and moves
/// only what's clearly misplaced - never what it can't see a reason for:
///
/// - in a library (published): a dependency nothing but tests imports moves from dependencies to devDependencies
/// - a library's peer (the env's: React) is added when nothing declares it, or joins a dev entry (a library's react: a
///   peer, and a dev dependency for its own tests); one declared as a regular dependency stays, listed in
///   `peer_expected`. An app keeps React a regular dependency: it's what runs it
/// - a devDependency the code imports stays: config files and scripts (tailwind.config.js, scripts/) are build-time,
///   and a dependency also satisfies a peer
/// - a runtime dependency nothing imports is reported in `unused`, and removed only with `prune` (unless `keep` says it
///   stays: a workspace package, an `@types/*`, the `bit` field's); devDependencies are never removed - scripts and
///   config files use tooling the component's files don't import
pub fn fix(package_json: &Value, wanted: &[(&'static str, String, String)], keep: &dyn Fn(&str) -> bool, prune: bool, library: bool) -> Fixed {
    let mut pj = package_json.clone();
    let mut changes = Vec::new();
    let mut peer_expected = Vec::new();
    for (field, name, version) in wanted {
        let now_in = declared_in(&pj, name);
        let value_in = |pj: &Value, f: &str| pj[f][name.as_str()].as_str().map(String::from);
        // an app's peers are what it runs on: regular dependencies
        let field: &'static str = if *field == "peerDependencies" && !library { "dependencies" } else { field };
        if now_in.contains(&field) {
            let now = value_in(&pj, field);
            if now.as_deref() != Some(version.as_str()) {
                set(&mut pj, field, name, version);
                changes.push(Change { field, name: name.clone(), from: now, to: Some(version.clone()) });
            }
            continue;
        }
        let moved_from: Option<&'static str> = match (field, now_in.as_slice()) {
            (_, []) => None,
            // an app's (or private package's) fields all install the same: a declared entry stays where it is
            _ if !library => continue,
            ("devDependencies", ["dependencies"]) => Some("dependencies"),
            ("peerDependencies", ["dependencies"]) => {
                peer_expected.push(name.clone());
                continue;
            }
            // joins the dev entry, which stays
            ("peerDependencies", ["devDependencies"]) => None,
            _ => continue,
        };
        if let Some(f) = moved_from {
            let now = value_in(&pj, f);
            unset(&mut pj, f, name);
            changes.push(Change { field: f, name: name.clone(), from: now, to: None });
        }
        set(&mut pj, field, name, version);
        changes.push(Change { field, name: name.clone(), from: None, to: Some(version.clone()) });
    }
    let mut unused = Vec::new();
    let names: Vec<String> = pj["dependencies"].as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
    for name in names {
        if wanted.iter().any(|(_, n, _)| *n == name) || keep(&name) {
            continue;
        }
        if prune {
            let now = pj["dependencies"][&name].as_str().map(String::from);
            unset(&mut pj, "dependencies", &name);
            changes.push(Change { field: "dependencies", name, from: now, to: None });
        } else {
            unused.push(name);
        }
    }
    Fixed { package_json: pj, changes, unused, peer_expected }
}

/// A change as shown: `+ react ^19.0.0 (peer)`, `− lodash`, `~ clsx 2.0.0 → ^2.1.1`
pub fn describe(c: &Change) -> String {
    let kind = match c.field {
        "peerDependencies" => " (peer)",
        "devDependencies" => " (dev)",
        "optionalDependencies" => " (optional)",
        _ => "",
    };
    match (&c.from, &c.to) {
        (None, Some(to)) => format!("+ {} {to}{kind}", c.name),
        (Some(_), None) => format!("− {}{kind}", c.name),
        (Some(from), Some(to)) => format!("~ {} {from} → {to}{kind}", c.name),
        (None, None) => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn dep(name: &str, version: &str, lifecycle: &'static str, hidden: Option<bool>) -> OrderedPackageDep {
        OrderedPackageDep { name: name.into(), version: version.into(), lifecycle, source: "auto".into(), optional: None, hidden }
    }

    #[test]
    fn the_imports_and_the_env_decide_the_fields() {
        let pkgs = [dep("react", "^17.0.0 || ^18.0.0 || ^19.0.0", "peer", None), dep("@testing-library/react", "^16.0.0", "dev", None), dep("vitest", "^4.1.0", "dev", Some(true)), dep("clsx", "", "runtime", None)];
        let all: std::collections::BTreeSet<String> = pkgs.iter().map(|p| p.name.clone()).collect();
        let w = wanted(&pkgs, &all, &all, &|n| (n == "clsx").then(|| "^2.1.1".to_string()));
        let (pj, _) = add_missing(&json!({ "name": "@my-scope/button" }), &w);
        assert_eq!(pj["peerDependencies"], json!({ "react": "^17.0.0 || ^18.0.0 || ^19.0.0" }));
        assert_eq!(pj["devDependencies"], json!({ "@testing-library/react": "^16.0.0" }));
        assert_eq!(pj["dependencies"], json!({ "clsx": "^2.1.1" }));
        // the env's hidden tooling isn't written
        assert!(pj["devDependencies"].get("vitest").is_none());
    }

    #[test]
    fn install_only_adds_what_nothing_declares() {
        // react declared (in the wrong field, at a pinned version) stays as it is
        let pj = json!({ "name": "b", "dependencies": { "react": "18.2.0", "lodash": "^4.17.0" } });
        let w = wanted(&[dep("react", "^19.0.0", "peer", None)], &["react".to_string()].into(), &["react".to_string()].into(), &|_| None);
        let (out, changes) = add_missing(&pj, &w);
        assert_eq!(out, pj);
        assert!(changes.is_empty());
    }

    #[test]
    fn deps_fix_brings_it_to_what_the_code_and_env_say() {
        let pj = json!({ "name": "b", "dependencies": { "react": "^19.3.1", "lodash": "^4.17.0", "@my-scope/card": "workspace:*", "@types/node": "^22.0.0" } });
        let w = wanted(&[dep("react", "^17.0.0 || ^18.0.0 || ^19.0.0", "peer", None)], &["react".to_string()].into(), &["react".to_string()].into(), &|_| None);
        let keep = |n: &str| n.starts_with("@my-scope/") || n.starts_with("@types/");
        let f = fix(&pj, &w, &keep, false, true);
        // react, a regular dependency the env expects as a peer: left, listed
        assert_eq!(f.package_json["dependencies"]["react"], "^19.3.1");
        assert_eq!(f.peer_expected, vec!["react".to_string()]);
        // lodash isn't imported: reported, kept without prune
        assert_eq!(f.unused, vec!["lodash".to_string()]);
        assert_eq!(f.package_json["dependencies"]["lodash"], "^4.17.0");
        // with prune: removed; a workspace package and an @types stay
        let f = fix(&pj, &w, &keep, true, true);
        assert_eq!(f.package_json["dependencies"], json!({ "react": "^19.3.1", "@my-scope/card": "workspace:*", "@types/node": "^22.0.0" }));
    }

    #[test]
    fn a_library_keeps_its_peer_and_dev_react_and_its_tooling() {
        // formik's shape: react a peer and a dev dependency, tooling in devDependencies nothing imports
        let pj = json!({ "name": "b", "peerDependencies": { "react": ">=16.8.0" }, "devDependencies": { "react": "^18.2.0", "typescript": "^4.0.3", "tsdx": "^0.14.1" } });
        // the env doesn't know react as a peer: it's a runtime import
        let w = wanted(&[dep("react", "^18.2.0", "runtime", None)], &["react".to_string()].into(), &["react".to_string()].into(), &|_| None);
        let f = fix(&pj, &w, &|_| false, true, true);
        assert_eq!(f.package_json, pj);
        assert!(f.changes.is_empty());
        // the env says peer: the peer's own range is set, the dev entry stays
        let w = wanted(&[dep("react", "^18.0.0", "peer", None)], &["react".to_string()].into(), &["react".to_string()].into(), &|_| None);
        let f = fix(&pj, &w, &|_| false, true, true);
        assert_eq!(f.package_json["devDependencies"]["react"], "^18.2.0");
        assert_eq!(f.package_json["peerDependencies"]["react"], "^18.0.0");
    }

    #[test]
    fn a_test_only_import_moves_to_dev_and_a_dev_one_stays() {
        let pj = json!({ "name": "b", "dependencies": { "chai": "^4.3.0" }, "devDependencies": { "clsx": "^2.1.1" } });
        let w = wanted(&[dep("chai", "^4.3.0", "dev", None), dep("clsx", "^2.1.1", "runtime", None)], &["chai".to_string(), "clsx".to_string()].into(), &["chai".to_string(), "clsx".to_string()].into(), &|_| None);
        let f = fix(&pj, &w, &|_| false, false, true);
        // chai: only tests import it - moved to dev; clsx stays in dev (a config file or script may be what imports it)
        assert_eq!(f.package_json["devDependencies"], json!({ "chai": "^4.3.0", "clsx": "^2.1.1" }));
        assert!(f.package_json.get("dependencies").is_none());
    }

    #[test]
    fn an_app_keeps_react_a_regular_dependency() {
        let pj = json!({ "name": "site", "dependencies": { "react": "^18.2.0", "chai": "^4.3.0" } });
        let w = wanted(&[dep("react", "^18.0.0", "peer", None), dep("react-dom", "^18.0.0", "peer", None), dep("chai", "^4.3.0", "dev", None)], &["react".to_string(), "react-dom".to_string(), "chai".to_string()].into(), &["react".to_string(), "react-dom".to_string()].into(), &|_| None);
        let f = fix(&pj, &w, &|_| false, false, false);
        // react stays a dependency; a test-only chai isn't moved (an app's fields install the same)
        assert_eq!(f.package_json["dependencies"], json!({ "react": "^18.0.0", "react-dom": "^18.0.0", "chai": "^4.3.0" }));
        assert!(f.package_json.get("peerDependencies").is_none());
    }
}

#[cfg(test)]
mod peer_tests {
    use super::*;

    #[test]
    fn a_peer_only_tests_import_is_a_dev_dependency() {
        let p = OrderedPackageDep { name: "vitest".into(), version: "^4.1.0".into(), lifecycle: "peer", source: "auto".into(), optional: None, hidden: None };
        let w = wanted(&[p], &["vitest".to_string()].into(), &Default::default(), &|_| None);
        assert_eq!(w, vec![("devDependencies", "vitest".to_string(), "^4.1.0".to_string())]);
    }
}
