//! A package's own npm script (`build`, `test`), run as `npm run <name>` runs it: its `pre<name>` and `post<name>`
//! around it, in the package's folder, with node_modules/.bin of that folder and the ones above it on PATH, and npm's
//! lifecycle variables set. Manifest mode builds a package with the script its repo already uses (tsup, tsdx, vite,
//! tsc …) instead of a Bit env's compiler: a repo adopting Bit keeps building exactly as it did.
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::Value;

/// The package.json's script `name`, when it has one
pub fn script(dir: &Path, name: &str) -> Option<String> {
    let pj: Value = serde_json::from_slice(&std::fs::read(dir.join("package.json")).ok()?).ok()?;
    pj["scripts"][name].as_str().filter(|s| !s.trim().is_empty()).map(String::from)
}

/// One script run: whether it passed, its output (stdout then stderr, per step), how long it took
pub struct ScriptRun {
    pub ok: bool,
    pub output: String,
    pub took: Duration,
}

/// Runs `pre<name>`, `<name>` and `post<name>` (those the package has) in `dir`, stopping at the first that fails.
/// No terminal input: a tool that watches when it has one (vitest) runs once.
pub fn run(root: &Path, dir: &Path, name: &str) -> Result<ScriptRun> {
    let started = Instant::now();
    let pj: Value = std::fs::read(dir.join("package.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
    let path = crate::test_runner::script_path(root, dir)?;
    let mut output = String::new();
    let mut ok = true;
    for step in [format!("pre{name}"), name.to_string(), format!("post{name}")] {
        let Some(line) = pj["scripts"][&step].as_str().filter(|s| !s.trim().is_empty()) else { continue };
        output.push_str(&format!("> {step}: {line}\n"));
        let mut cmd = crate::platform::shell(line);
        cmd.current_dir(dir)
            .env("PATH", &path)
            .env("npm_lifecycle_event", &step)
            .env("npm_lifecycle_script", line)
            .env("npm_package_name", pj["name"].as_str().unwrap_or(""))
            .env("npm_package_version", pj["version"].as_str().unwrap_or(""))
            .env("npm_package_json", dir.join("package.json"))
            .stdin(std::process::Stdio::null());
        let out = cmd.output()?;
        output.push_str(&String::from_utf8_lossy(&out.stdout));
        output.push_str(&String::from_utf8_lossy(&out.stderr));
        if !out.status.success() {
            ok = false;
            break;
        }
    }
    Ok(ScriptRun { ok, output, took: started.elapsed() })
}

/// `dirs` (package folders) ordered so a package comes after the workspace packages it depends on (by package.json
/// name, in any dependency field) - a cycle keeps the remaining ones in the order given
pub fn dependency_order(dirs: &[std::path::PathBuf]) -> Vec<std::path::PathBuf> {
    let read = |d: &std::path::PathBuf| std::fs::read(d.join("package.json")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).unwrap_or(Value::Null);
    let pjs: Vec<Value> = dirs.iter().map(read).collect();
    let names: Vec<Option<&str>> = pjs.iter().map(|p| p["name"].as_str()).collect();
    let deps: Vec<Vec<usize>> = pjs
        .iter()
        .enumerate()
        .map(|(i, pj)| {
            let mut d: Vec<usize> = Vec::new();
            for f in ["dependencies", "devDependencies", "peerDependencies", "optionalDependencies"] {
                for k in pj[f].as_object().into_iter().flat_map(|o| o.keys()) {
                    if let Some(j) = names.iter().position(|n| *n == Some(k.as_str())).filter(|j| *j != i) {
                        d.push(j);
                    }
                }
            }
            d
        })
        .collect();
    let mut done = vec![false; dirs.len()];
    let mut out = Vec::new();
    while out.len() < dirs.len() {
        let ready: Vec<usize> = (0..dirs.len()).filter(|i| !done[*i] && deps[*i].iter().all(|j| done[*j])).collect();
        // a cycle: the first one left goes next
        let next = if ready.is_empty() { (0..dirs.len()).filter(|i| !done[*i]).take(1).collect() } else { ready };
        for i in next {
            done[i] = true;
            out.push(dirs[i].clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_package_comes_after_its_workspace_dependencies() {
        let tmp = std::env::temp_dir().join(format!("bitx-pkg-order-{}", std::process::id()));
        let w = |d: &str, pj: &str| {
            std::fs::create_dir_all(tmp.join(d)).unwrap();
            std::fs::write(tmp.join(d).join("package.json"), pj).unwrap();
        };
        w("app", r#"{ "name": "app", "dependencies": { "ui": "workspace:*", "react": "^19" } }"#);
        w("ui", r#"{ "name": "ui", "dependencies": { "core": "workspace:*" } }"#);
        w("core", r#"{ "name": "core" }"#);
        let order = dependency_order(&[tmp.join("app"), tmp.join("ui"), tmp.join("core")]);
        let names: Vec<String> = order.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["core", "ui", "app"]);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn pre_and_post_scripts_run_around_it_and_a_failure_stops() {
        let tmp = std::env::temp_dir().join(format!("bitx-pkg-script-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("package.json"), r#"{ "name": "p", "scripts": { "prebuild": "echo one", "build": "echo two && exit 3", "postbuild": "echo three" } }"#).unwrap();
        let r = run(&tmp, &tmp, "build").unwrap();
        assert!(!r.ok);
        assert!(r.output.contains("one") && r.output.contains("two") && !r.output.contains("three\n"), "{}", r.output);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
