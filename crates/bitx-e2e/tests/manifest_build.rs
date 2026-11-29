//! Manifest mode builds a package with its own build script, as `npm run build` runs it: `prebuild` and `postbuild`
//! around it, in the package's folder, workspace dependencies first, then its test script (unless --skip-tests). A
//! workspace package's own `bin` (a repo's build tool kept as a package) is on PATH for the others' scripts.

mod common;

use common::Helper;
use serde_json::json;

fn workspace() -> Helper {
    let h = Helper::new();
    h.remove(".bitmap");
    h.write("package.json", &json!({ "name": "root", "private": true, "workspaces": ["packages/*"] }).to_string());
    // a build tool kept as a workspace package, its bin run by the others' build scripts
    h.write("packages/builder/package.json", &json!({ "name": "@my-scope/builder", "main": "index.js", "bin": { "my-build": "./bin.js" } }).to_string());
    h.write("packages/builder/index.js", "module.exports = {};\n");
    h.write("packages/builder/bin.js", "#!/usr/bin/env node\nrequire('fs').appendFileSync(require('path').join(process.cwd(), '..', '..', 'order.txt'), require(process.cwd() + '/package.json').name + '\\n');\n");
    h.write(
        "packages/core/package.json",
        &json!({ "name": "@my-scope/core", "main": "index.js", "scripts": { "prebuild": "node -e \"require('fs').writeFileSync('pre.txt','')\"", "build": "my-build" }, "devDependencies": { "@my-scope/builder": "workspace:*" } }).to_string(),
    );
    h.write("packages/core/index.js", "module.exports = 1;\n");
    h.write(
        "packages/ui/package.json",
        &json!({ "name": "@my-scope/ui", "main": "index.js", "scripts": { "build": "my-build", "test": "node -e \"require('fs').writeFileSync('tested.txt','')\"" }, "dependencies": { "@my-scope/core": "workspace:*" }, "devDependencies": { "@my-scope/builder": "workspace:*" } }).to_string(),
    );
    h.write("packages/ui/index.js", "module.exports = require('@my-scope/core');\n");
    h
}

#[test]
fn build_runs_each_packages_own_script_dependencies_first() {
    let h = workspace();
    h.bit("install");
    let out = h.bit("build -u");
    assert!(out.contains("its own build script"), "{out}");
    // core before ui (ui depends on it), each through the workspace builder's bin
    assert_eq!(h.read("order.txt"), "@my-scope/core\n@my-scope/ui\n", "{out}");
    // prebuild ran; ui's test script ran after its build
    assert!(h.ws.join("packages/core/pre.txt").is_file(), "{out}");
    assert!(h.ws.join("packages/ui/tested.txt").is_file(), "{out}");
}

#[test]
fn skip_tests_skips_the_test_script() {
    let h = workspace();
    h.bit("install");
    h.bit("build -u --skip-tests");
    assert!(!h.ws.join("packages/ui/tested.txt").exists());
}

#[test]
fn a_failing_script_fails_the_build_with_its_output() {
    let h = workspace();
    let mut pj: serde_json::Value = serde_json::from_str(&h.read("packages/core/package.json")).unwrap();
    pj["scripts"]["build"] = json!("node -e \"console.error('tsc found 3 errors'); process.exit(2)\"");
    h.write("packages/core/package.json", &pj.to_string());
    h.bit("install");
    let out = h.fails("build -u");
    assert!(out.contains("tsc found 3 errors") && out.contains("failed to build"), "{out}");
}
