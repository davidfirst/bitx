//! Manifest mode's dependencies: a component's package.json is the user's, as npm reads it - bitx never rewrites or
//! removes an entry on its own. `bitx deps fix` brings it to what the component's imports and its env say: a package
//! the env provides as a peer (React) added to peerDependencies at the env's range (one already a regular dependency
//! listed, not moved), a test-only import moved to devDependencies. A runtime dependency nothing imports is listed, and removed only with `--prune` (workspace packages,
//! `@types/*` and the `bit` field's entries kept); devDependencies are never pruned - scripts and config files use
//! tooling the code doesn't import. An entry already in the right field keeps its own (fitting) range. A `.bitmap`
//! workspace's dependencies are computed, never written: `deps fix` refuses there.

mod common;

use common::Helper;
use serde_json::{json, Value};

/// A manifest workspace (no .bitmap) with `packages/button` on the core React env: react imported by its code,
/// `chai` only by its spec - both declared in `dependencies`, with an unused `lodash`, an `@types/node`, and
/// `typescript` in devDependencies (tooling: nothing imports it)
fn workspace() -> Helper {
    let h = Helper::new();
    h.remove(".bitmap");
    h.write("package.json", &json!({ "name": "root", "private": true, "workspaces": ["packages/*"] }).to_string());
    h.write(
        "packages/button/package.json",
        &json!({
            "name": "@my-scope/button",
            "main": "index.tsx",
            "bit": { "env": "teambit.react/react" },
            "dependencies": { "react": "^19.3.1", "chai": "^4.3.0", "lodash": "^4.17.21", "@types/node": "^22.0.0" },
            "devDependencies": { "typescript": "^5.4.0" }
        })
        .to_string(),
    );
    h.write("packages/button/index.tsx", "import React from 'react';\nexport const Button = () => <button>ok</button>;\n");
    h.write("packages/button/button.spec.tsx", "import { expect } from 'chai';\nimport { Button } from './index';\nit('renders', () => expect(Button).to.exist);\n");
    h
}

fn package_json(h: &Helper) -> Value {
    serde_json::from_str(&h.read("packages/button/package.json")).unwrap()
}

#[test]
fn deps_fix_moves_peers_and_test_only_imports_and_lists_unused() {
    let h = workspace();
    let out = h.bit("deps fix");
    let pj = package_json(&h);
    // react: the env expects it as a peer - a regular dependency stays (moving it changes what consumers install),
    // listed
    assert_eq!(pj["dependencies"]["react"], "^19.3.1", "{out}\n{pj}");
    assert!(out.contains("expects as peers") && out.contains("react"), "{out}");
    // chai: only the spec imports it - a dev dependency, at the version it had
    assert_eq!(pj["devDependencies"]["chai"], "^4.3.0", "{pj}");
    // lodash: nothing imports it - listed, kept; tooling in devDependencies untouched
    assert!(out.contains("--prune") && out.contains("lodash"), "{out}");
    assert_eq!(pj["dependencies"]["lodash"], "^4.17.21", "{pj}");
    assert_eq!(pj["devDependencies"]["typescript"], "^5.4.0", "{pj}");
    // --prune removes it; @types/node and the tooling stay
    h.bit("deps fix --prune");
    let pj = package_json(&h);
    assert!(pj["dependencies"].get("lodash").is_none(), "{pj}");
    assert_eq!(pj["dependencies"]["@types/node"], "^22.0.0", "{pj}");
    assert_eq!(pj["devDependencies"]["typescript"], "^5.4.0", "{pj}");
    // and again: nothing left to change
    let before = h.read("packages/button/package.json");
    let again = h.bit("deps fix");
    assert!(!again.contains("package.json ·"), "{again}");
    assert_eq!(h.read("packages/button/package.json"), before);
}

#[test]
fn a_peer_nothing_declares_is_added_as_a_peer() {
    let h = workspace();
    let mut pj = package_json(&h);
    pj["dependencies"] = json!({ "chai": "^4.3.0" });
    h.write("packages/button/package.json", &pj.to_string());
    h.bit("deps fix");
    let after = package_json(&h);
    assert!(after["peerDependencies"]["react"].as_str().is_some_and(|r| r.contains("^19")), "{after}");
    assert!(after["dependencies"].get("react").is_none(), "{after}");
}

#[test]
fn a_library_keeps_react_as_a_peer_and_a_dev_dependency() {
    let h = workspace();
    let mut pj = package_json(&h);
    pj["dependencies"] = json!({ "chai": "^4.3.0" });
    pj["peerDependencies"] = json!({ "react": "^19.0.0" });
    pj["devDependencies"] = json!({ "react": "^19.3.1", "typescript": "^5.4.0" });
    h.write("packages/button/package.json", &pj.to_string());
    h.bit("deps fix");
    let after = package_json(&h);
    assert_eq!(after["devDependencies"]["react"], "^19.3.1", "{after}");
    assert!(after["peerDependencies"]["react"].is_string(), "{after}");
    assert!(after["dependencies"].get("react").is_none(), "{after}");
}

#[test]
fn a_component_whose_env_isnt_installed_is_skipped() {
    let h = workspace();
    let mut pj = package_json(&h);
    pj["bit"]["env"] = json!("some-org.envs/not-installed@1.0.0");
    h.write("packages/button/package.json", &pj.to_string());
    let before = h.read("packages/button/package.json");
    let out = h.bit("deps fix");
    assert!(out.contains("skipped") && out.contains("bitx install"), "{out}");
    assert_eq!(h.read("packages/button/package.json"), before);
}

#[test]
fn dry_run_writes_nothing() {
    let h = workspace();
    let before = h.read("packages/button/package.json");
    let out = h.bit("deps fix --dry-run");
    assert!(out.contains("chai") && out.contains("(dev)") && out.contains("lodash"), "{out}");
    assert_eq!(h.read("packages/button/package.json"), before);
    h.bit("deps fix --dry-run --prune");
    assert_eq!(h.read("packages/button/package.json"), before);
}

#[test]
fn a_bit_field_exception_is_kept() {
    let h = workspace();
    let mut pj = package_json(&h);
    // lodash kept on purpose (a polyfill-like dependency nothing imports)
    pj["bit"]["dependencies"] = json!({ "lodash": "^4.17.21" });
    h.write("packages/button/package.json", &pj.to_string());
    h.bit("deps fix --prune");
    assert_eq!(package_json(&h)["dependencies"]["lodash"], "^4.17.21");
}

#[test]
fn a_bitmap_workspace_refuses() {
    let h = Helper::new();
    let out = h.fails("deps fix");
    assert!(out.contains("manifest mode"), "{out}");
}

#[test]
fn install_refuses_a_committed_node_modules() {
    let h = workspace();
    h.write("node_modules/left-pad/index.js", "module.exports = 1;\n");
    let git = |args: &[&str]| std::process::Command::new("git").current_dir(&h.ws).args(args).output().unwrap();
    git(&["init", "-q"]);
    git(&["add", "-f", "node_modules/left-pad/index.js"]);
    let out = h.fails("install");
    assert!(out.contains("node_modules is committed"), "{out}");
    assert!(h.ws.join("node_modules/left-pad/index.js").is_file());
}
