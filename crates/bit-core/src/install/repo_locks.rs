//! The versions a repo's own lockfile resolves (yarn.lock - classic and Berry -, package-lock.json, pnpm-lock.yaml):
//! what an import nothing declares already runs on there. Installing it, bitx takes that version (`^1.3.5`) rather
//! than npm's latest - a site importing a hoisted prism-react-renderer 1.x isn't moved to 2.x, whose API it
//! doesn't use.
use std::collections::HashMap;
use std::path::Path;

use crate::semver::Semver;

/// Package name → the highest version the workspace root's lockfiles resolve for it (hoisted, for npm's)
pub fn versions(root: &Path) -> HashMap<String, String> {
    all(root)
        .into_iter()
        .filter_map(|(name, vs)| {
            let best = vs.iter().filter_map(|v| Semver::parse(v).map(|s| (s, v))).max_by(|a, b| a.0.cmp(&b.0)).map(|(_, v)| v.clone())?;
            Some((name, best))
        })
        .collect()
}

/// Package name → every version yarn.lock / package-lock.json resolve for it (pnpm-lock.yaml seeds bit.lock
/// itself): the versions an adopting repo's first install keeps wherever its ranges allow them
/// Also keyed `name@range` (each range a yarn.lock entry lists, `npm:` stripped): the version yarn resolved that range to
pub fn locked(root: &Path) -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    if let Ok(s) = std::fs::read_to_string(root.join("yarn.lock")) {
        yarn(&s, &mut out);
        yarn_ranges(&s, &mut out);
    }
    if let Ok(Ok(v)) = std::fs::read(root.join("package-lock.json")).map(|b| serde_json::from_slice::<serde_json::Value>(&b)) {
        npm_all(&v, &mut out);
    }
    out
}

/// `name@range` → [version] for each spec of each yarn.lock entry
fn yarn_ranges(s: &str, out: &mut HashMap<String, Vec<String>>) {
    let mut specs: Vec<String> = Vec::new();
    for line in s.lines() {
        if !line.starts_with(' ') && !line.starts_with('#') && line.trim_end().ends_with(':') {
            specs = line
                .trim_end()
                .trim_end_matches(':')
                .split(',')
                .map(|p| p.trim().trim_matches('"').to_string())
                .filter_map(|spec| {
                    let at = if let Some(rest) = spec.strip_prefix('@') { rest.find('@').map(|i| i + 1)? } else { spec.find('@')? };
                    let (name, range) = (&spec[..at], &spec[at + 1..]);
                    Some(format!("{name}@{}", range.strip_prefix("npm:").unwrap_or(range)))
                })
                .collect();
            continue;
        }
        let t = line.trim();
        if let Some(v) = t.strip_prefix("version ").or_else(|| t.strip_prefix("version: ")) {
            let v = v.trim().trim_matches('"').to_string();
            for spec in specs.drain(..) {
                out.entry(spec).or_insert_with(|| vec![v.clone()]);
            }
        }
    }
}

fn npm_all(v: &serde_json::Value, out: &mut HashMap<String, Vec<String>>) {
    for (path, p) in v["packages"].as_object().into_iter().flatten() {
        let Some((_, name)) = path.rsplit_once("node_modules/") else { continue };
        if let Some(ver) = p["version"].as_str() {
            let vs = out.entry(name.to_string()).or_default();
            if !vs.iter().any(|x| x == ver) {
                vs.push(ver.to_string());
            }
        }
    }
}

fn all(root: &Path) -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    if let Ok(s) = std::fs::read_to_string(root.join("yarn.lock")) {
        yarn(&s, &mut out);
    }
    if let Ok(v) = std::fs::read(root.join("package-lock.json")).map(|b| serde_json::from_slice::<serde_json::Value>(&b)) {
        if let Ok(v) = v {
            npm(&v, &mut out);
        }
    }
    if let Ok(s) = std::fs::read_to_string(root.join("pnpm-lock.yaml")) {
        pnpm(&s, &mut out);
    }
    out
}

/// The package name in a lock key's first spec: `"@scope/x@^1"`, `x@npm:^2`, `"x@^1, x@^1.2"`
fn key_name(key: &str) -> Option<String> {
    let first = key.trim().trim_end_matches(':').split(',').next()?.trim().trim_matches('"');
    let at = if let Some(rest) = first.strip_prefix('@') { rest.find('@').map(|i| i + 1)? } else { first.find('@')? };
    let name = &first[..at];
    (!name.is_empty()).then(|| name.to_string())
}

fn yarn(s: &str, out: &mut HashMap<String, Vec<String>>) {
    let mut current: Option<String> = None;
    for line in s.lines() {
        if !line.starts_with(' ') && !line.starts_with('#') && line.trim_end().ends_with(':') {
            current = key_name(line);
            continue;
        }
        let t = line.trim();
        // classic: `version "1.3.5"`; Berry: `version: 1.3.5`
        if let (Some(name), Some(v)) = (&current, t.strip_prefix("version ").or_else(|| t.strip_prefix("version: "))) {
            out.entry(name.clone()).or_default().push(v.trim().trim_matches('"').to_string());
            current = None;
        }
    }
}

fn npm(v: &serde_json::Value, out: &mut HashMap<String, Vec<String>>) {
    // only the hoisted copy (`node_modules/<name>`): what an undeclared import resolves to
    for (path, p) in v["packages"].as_object().into_iter().flatten() {
        let Some(name) = path.strip_prefix("node_modules/").filter(|n| !n.contains("node_modules/")) else { continue };
        if let Some(ver) = p["version"].as_str() {
            out.entry(name.to_string()).or_default().push(ver.to_string());
        }
    }
}

fn pnpm(s: &str, out: &mut HashMap<String, Vec<String>>) {
    let mut in_packages = false;
    for line in s.lines().filter(|l| !l.trim().is_empty()) {
        if !line.starts_with(' ') {
            in_packages = line.trim_end() == "packages:";
            continue;
        }
        // `  /name@1.2.3:` (v6), `  name@1.2.3:` / `  '@scope/x@1.2.3':` (v9) - a peer suffix `(react@19.0.0)` dropped
        if !in_packages || !line.starts_with("  ") || line.starts_with("   ") {
            continue;
        }
        let key = line.trim().trim_end_matches(':').trim_matches('\'').trim_matches('"').trim_start_matches('/');
        let key = key.split('(').next().unwrap_or(key);
        let at = if let Some(rest) = key.strip_prefix('@') { rest.find('@').map(|i| i + 1) } else { key.find('@') };
        if let Some(i) = at {
            out.entry(key[..i].to_string()).or_default().push(key[i + 1..].to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_each_lockfile_kind() {
        let mut m = HashMap::new();
        yarn("prism-react-renderer@^1.2.1:\n  version \"1.3.5\"\n  resolved \"x\"\n\n\"@babel/core@^7.0.0\", \"@babel/core@^7.1.0\":\n  version \"7.22.0\"\n", &mut m);
        yarn("\"lodash@npm:^4.17.0\":\n  version: 4.17.21\n  resolution: \"lodash@npm:4.17.21\"\n", &mut m);
        npm(&serde_json::json!({ "packages": { "": {}, "node_modules/clsx": { "version": "2.1.1" }, "node_modules/a/node_modules/clsx": { "version": "1.2.1" } } }), &mut m);
        pnpm("lockfileVersion: '9.0'\n\npackages:\n\n  '@scope/x@1.0.0':\n    resolution: {}\n\n  react-dom@19.0.0(react@19.0.0):\n    resolution: {}\n", &mut m);
        assert_eq!(m["prism-react-renderer"], ["1.3.5"]);
        assert_eq!(m["@babel/core"], ["7.22.0"]);
        assert_eq!(m["lodash"], ["4.17.21"]);
        assert_eq!(m["clsx"], ["2.1.1"]);
        assert_eq!(m["@scope/x"], ["1.0.0"]);
        assert_eq!(m["react-dom"], ["19.0.0"]);
        let mut r = HashMap::new();
        yarn_ranges("\"@types/lodash@^4.14.119\", \"@types/lodash@^4.14.149\":\n  version \"4.14.149\"\n\"lodash@npm:^4.17.0\":\n  version: 4.17.21\n", &mut r);
        assert_eq!(r["@types/lodash@^4.14.119"], ["4.14.149"]);
        assert_eq!(r["@types/lodash@^4.14.149"], ["4.14.149"]);
        assert_eq!(r["lodash@^4.17.0"], ["4.17.21"]);
    }
}
