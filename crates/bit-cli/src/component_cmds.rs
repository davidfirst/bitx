//! Commands that change workspace components' configuration: deprecate, undeprecate.

use anyhow::Result;
use bit_core::models::ComponentId;
use bit_core::workspace::Workspace;

use crate::pretty::Style;

fn workspace() -> Result<Workspace> {
    Workspace::find(&std::env::current_dir()?)
}

pub fn deprecate(pattern: &str, new_id: Option<&str>, range: Option<&str>) -> Result<()> {
    let r = bit_core::deprecation::deprecate(&workspace()?, pattern, new_id, range)?;
    let what = match (new_id, range) {
        (_, Some(range)) => format!("deprecated (versions {range})"),
        (Some(n), None) => format!("deprecated · replaced by {n}"),
        _ => "deprecated".into(),
    };
    report(&r.changed, &r.unchanged, &what, "already deprecated");
    Ok(())
}

pub fn eject_conf(pattern: &str, propagate: bool, override_: bool) -> Result<()> {
    let paths = bit_core::eject_conf::eject_conf(&workspace()?, pattern, &bit_core::eject_conf::EjectConfOptions { propagate, override_ })?;
    let st = Style::detect();
    println!(" {} {}", st.green("✓"), st.bold("ejected config to the following path(s)"));
    for p in paths {
        println!("   {}", p.display());
    }
    Ok(())
}

pub fn aspect_set(pattern: &str, aspect: &str, config: Option<&str>, merge: bool) -> Result<()> {
    let config = bit_core::aspect_cmd::parse_config(config)?;
    let ids = bit_core::aspect_cmd::set(&workspace()?, pattern, aspect, config, merge)?;
    aspect_report(pattern, &ids.iter().map(|i| i.to_string()).collect::<Vec<_>>());
    Ok(())
}

pub fn aspect_unset(pattern: &str, aspect: &str) -> Result<()> {
    let ids = bit_core::aspect_cmd::unset(&workspace()?, pattern, aspect)?;
    aspect_report(pattern, &ids.iter().map(|i| i.to_string()).collect::<Vec<_>>());
    Ok(())
}

/// `bitx use <aspect>`
pub fn use_aspect(aspect: &str) -> Result<()> {
    let added = bit_core::aspect_cmd::use_aspect(&workspace()?, &bit_core::remote::Remote::new(), aspect)?;
    let st = Style::detect();
    println!("{} {}", st.green("✔"), st.green(&format!("workspace.jsonc updated! features and extensions from \"{added}\" are now available.")));
    Ok(())
}

pub fn aspect_update(aspect: &str, pattern: Option<&str>) -> Result<()> {
    let r = bit_core::aspect_cmd::update(&workspace()?, &bit_core::remote::Remote::new(), aspect, pattern)?;
    let st = Style::detect();
    if !r.updated.is_empty() {
        aspect_report("", &r.updated);
    } else if !r.already_up_to_date.is_empty() {
        println!(" {} {}", st.green("✓"), st.bold(&format!("all {} component(s) that use this aspect are already up to date. nothing to update", r.already_up_to_date.len())));
    } else {
        println!(" {} {}", st.dim("·"), st.dim(&format!("unable to find any components in this workspace that use {aspect}")));
    }
    Ok(())
}

/// legacy's aspect set/unset/update report: the updated components, else a hint that nothing matched.
fn aspect_report(pattern: &str, ids: &[String]) {
    let st = Style::detect();
    if ids.is_empty() {
        println!(" {} {}", st.dim("·"), st.dim(&format!("unable to find any matching components for {pattern} pattern")));
        return;
    }
    println!(" {} {}", st.green("✓"), st.bold("the following component(s) have been updated"));
    for id in ids {
        println!("   {id}");
    }
}

pub fn internalize(pattern: Option<&str>, revert: bool, list: bool, json: bool) -> Result<()> {
    let ws = workspace()?;
    let st = Style::detect();
    if list {
        let ids = bit_core::internalize::list(&ws)?;
        if json {
            println!("{}", serde_json::to_string_pretty(&ids)?);
        } else if ids.is_empty() {
            println!(" {} {}", st.dim("·"), st.dim("no internal components found in the workspace"));
        } else {
            println!(" {}", st.bold("internal components"));
            for id in ids {
                println!("   {id}");
            }
        }
        return Ok(());
    }
    let Some(pattern) = pattern else { anyhow::bail!("please specify a component-pattern, or use --list to show the internal components") };
    let changed: Vec<String> = bit_core::internalize::set_by_pattern(&ws, pattern, revert)?.iter().map(|i| i.to_string()).collect();
    if json {
        println!("{}", serde_json::to_string_pretty(&changed)?);
    } else if changed.is_empty() {
        let why = if revert { "no matching components are currently internal. no changes have been made" } else { "the matching components are already internal. no changes have been made" };
        println!(" {} {}", st.dim("·"), st.dim(why));
    } else {
        println!(" {} {}", st.green("✓"), st.bold(&format!("{} component(s) have been {} successfully", changed.len(), if revert { "uninternalized" } else { "internalized" })));
        for id in changed {
            println!("   {id}");
        }
    }
    Ok(())
}

pub fn deps_write(target: Option<&str>) -> Result<()> {
    let to_package_json = match target {
        None | Some("workspace.jsonc") => false,
        Some("package.json") => true,
        Some(t) => anyhow::bail!("--target is workspace.jsonc or package.json, got \"{t}\""),
    };
    let deps = bit_core::deps_cmd::write_deps(&workspace()?, to_package_json)?;
    let st = Style::detect();
    println!(" {} {}", st.green("✓"), st.bold(&format!("{} dependencies written to {}", deps.len(), if to_package_json { "package.json" } else { "workspace.jsonc" })));
    Ok(())
}

pub fn undeprecate(pattern: &str) -> Result<()> {
    let r = bit_core::deprecation::undeprecate(&workspace()?, pattern)?;
    report(&r.changed, &r.unchanged, "undeprecated", "not deprecated");
    Ok(())
}

fn report(changed: &[ComponentId], unchanged: &[ComponentId], verb: &str, unchanged_state: &str) {
    let st = Style::detect();
    if changed.is_empty() {
        println!(" {} {}", st.dim("·"), st.dim(&format!("nothing to change: {} {unchanged_state}", if unchanged.len() == 1 { unchanged[0].to_string() } else { format!("all {} components are", unchanged.len()) })));
        return;
    }
    let n = changed.len();
    println!(" {} {}", st.green("✓"), st.bold(&format!("{} {verb}", if n == 1 { changed[0].to_string() } else { format!("{n} components") })));
    if n > 1 {
        for id in changed {
            println!("   {id}");
        }
    }
    if !unchanged.is_empty() {
        println!("   {}", st.dim(&format!("{} {unchanged_state}", unchanged.len())));
    }
    println!("\n {} {}", st.dim("next ›"), st.dim("bitx snap (or bitx tag), then bitx export to publish it"));
}

pub fn remove(patterns: &[String], force: bool, track: bool, keep_files: bool, silent: bool) -> Result<()> {
    use std::io::IsTerminal;
    let ws = workspace()?;
    let st = Style::detect();
    let opts = bit_core::remove::RemoveOptions { patterns: patterns.to_vec(), force, track, keep_files };
    let plan = bit_core::remove::plan(&ws, &opts)?;
    for id in &plan.modified {
        println!(" {} {} {}", st.yellow("!"), id, st.dim("is modified: kept (snap or reset it first, or --force)"));
    }
    for (id, users) in &plan.used {
        let names: Vec<String> = users.iter().take(3).map(|u| u.to_string()).collect();
        println!(" {} {} {}", st.yellow("!"), id, st.dim(&format!("is new and {} {} it (no package to install instead): kept (--force removes it anyway)", names.join(", "), if users.len() == 1 { "imports" } else { "import" })));
    }
    if plan.remove.is_empty() {
        println!(" {} {}", st.dim("·"), st.dim("nothing removed"));
        return Ok(());
    }
    let n = plan.remove.len();
    if !silent {
        if !std::io::stdin().is_terminal() {
            anyhow::bail!("removing components asks for confirmation: run it in a terminal, or pass --silent");
        }
        println!(" {} {}", st.bold(&format!("remove {n} {}", if n == 1 { "component" } else { "components" })), st.dim(if keep_files { "· files kept" } else { "· their files are deleted" }));
        for p in plan.remove.iter().take(10) {
            println!("   {} {}", p.id, st.dim(&p.root_dir));
        }
        if n > 10 {
            println!("   {}", st.dim(&format!("+ {} more", n - 10)));
        }
        eprint!(" continue? [y/N] ");
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            println!(" {}", st.dim("nothing removed"));
            return Ok(());
        }
    }
    let r = bit_core::remove::apply(&ws, &plan, &opts)?;
    let what = if r.removed.len() == 1 { r.removed[0].to_string() } else { format!("{} components", r.removed.len()) };
    let mut notes = Vec::new();
    if r.files_deleted > 0 {
        notes.push(format!("{} files deleted", r.files_deleted));
    }
    if !r.removed_from_lane.is_empty() {
        notes.push("removed from the lane".into());
    }
    if track {
        notes.push("still tracked, as new".into());
    }
    println!(" {} {} {}", st.green("✓"), st.bold(&format!("removed {what}")), st.dim(&notes.join(" · ")));
    println!(" {}", st.dim("the remote scope is unchanged · bitx delete removes components there"));
    Ok(())
}

fn lifecycle(dev: bool, peer: bool) -> bit_core::deps_cmd::Lifecycle {
    if dev {
        bit_core::deps_cmd::Lifecycle::Dev
    } else if peer {
        bit_core::deps_cmd::Lifecycle::Peer
    } else {
        bit_core::deps_cmd::Lifecycle::Runtime
    }
}

fn which(ids: &[ComponentId]) -> String {
    if ids.len() == 1 { ids[0].to_string() } else { format!("{} components", ids.len()) }
}

fn next_snap(st: &Style) {
    println!("\n {} {}", st.dim("next ›"), st.dim("bitx install, then bitx snap (or bitx tag) to record it"));
}

pub fn deps_set(pattern: &str, packages: &[String], dev: bool, peer: bool, optional: bool) -> Result<()> {
    let st = Style::detect();
    let r = bit_core::deps_cmd::set(&workspace()?, pattern, packages, lifecycle(dev, peer), optional)?;
    let kind = if dev { "dev " } else if peer { "peer " } else { "" };
    for (name, version) in &r.packages {
        println!(" {} {} {}", st.green("+"), st.bold(&format!("{name} {version}")), st.dim(&format!("{kind}{}{}", if optional { "optional · " } else { "" }, which(&r.components))));
    }
    next_snap(&st);
    Ok(())
}

pub fn deps_remove(pattern: &str, packages: &[String], dev: bool, peer: bool, only_set: bool) -> Result<()> {
    let st = Style::detect();
    let r = bit_core::deps_cmd::remove(&workspace()?, pattern, packages, lifecycle(dev, peer), only_set)?;
    if r.is_empty() {
        println!(" {} {}", st.dim("·"), st.dim(if only_set { "nothing to unset: no component sets these in its config" } else { "nothing to remove: no matching component has these dependencies" }));
        return Ok(());
    }
    for (id, removed) in &r {
        println!(" {} {} {}", st.red("−"), st.bold(&removed.join(", ")), st.dim(&id.to_string()));
    }
    next_snap(&st);
    Ok(())
}

pub fn deps_fix(pattern: Option<&str>, dry_run: bool, prune: bool) -> Result<()> {
    let st = Style::detect();
    let ws = workspace()?;
    let fixed = bit_core::deps_cmd::fix(&ws, pattern, dry_run, prune)?;
    let skipped: Vec<_> = fixed.iter().filter(|f| f.env_missing.is_some()).collect();
    let changed: Vec<_> = fixed.iter().filter(|f| !f.changes.is_empty()).collect();
    let unused: Vec<_> = fixed.iter().filter(|f| !f.unused.is_empty()).collect();
    for f in &changed {
        let n = f.changes.len();
        println!(" {} {}", st.bold(&format!("{}/package.json", f.dir)), st.dim(&format!("· {n} change{}", if n == 1 { "" } else { "s" })));
        for c in &f.changes {
            let line = bit_core::workspace::manifest_deps::describe(c);
            match line.chars().next() {
                Some('+') => println!("   {}", st.green(&line)),
                Some('−') => println!("   {}", st.red(&line)),
                _ => println!("   {}", st.yellow(&line)),
            }
        }
    }
    if !unused.is_empty() {
        if !changed.is_empty() {
            println!();
        }
        println!(" {} {}", st.yellow("!"), st.dim("dependencies nothing imports (kept: a polyfill or a CLI may need one) · --prune removes them"));
        for f in &unused {
            println!("   {} {}", st.bold(&format!("{}/package.json", f.dir)), st.dim(&f.unused.join(", ")));
        }
    }
    let peers: Vec<_> = fixed.iter().filter(|f| !f.peer_expected.is_empty()).collect();
    if !peers.is_empty() {
        println!("\n {} {}", st.yellow("!"), st.dim("dependencies the env expects as peers (kept: moving one changes what your consumers install)"));
        for f in &peers {
            println!("   {} {}", st.bold(&format!("{}/package.json", f.dir)), st.dim(&f.peer_expected.join(", ")));
        }
    }
    if !skipped.is_empty() {
        println!("\n {} {}", st.yellow("!"), st.dim("skipped - their env isn't installed, so its peers and test files aren't known yet:"));
        for f in &skipped {
            println!("   {} {}", st.bold(&f.dir), st.dim(f.env_missing.as_deref().unwrap_or("")));
        }
        println!("   {} {}", st.dim("next ›"), "bitx install   (then bitx deps fix again)");
    }
    if changed.is_empty() {
        if unused.is_empty() && skipped.is_empty() && peers.is_empty() {
            println!(" {} {}", st.green("✓"), st.dim("package.json dependencies match the imports and envs - nothing to fix"));
        }
        return Ok(());
    }
    if dry_run {
        println!("\n {} {}", st.dim("·"), st.dim("nothing written (--dry-run) · bitx deps fix writes them"));
    } else {
        println!("\n {} {}", st.dim("next ›"), "bitx install   (installs what changed)");
    }
    Ok(())
}

pub fn deps_reset(pattern: &str, eject: bool) -> Result<()> {
    let st = Style::detect();
    let ws = workspace()?;
    let ids = if eject { bit_core::deps_cmd::eject(&ws, pattern)? } else { bit_core::deps_cmd::reset(&ws, pattern)? };
    let what = if eject { "dependency policy written into .bitmap" } else { "dependency policy reset to the defaults" };
    println!(" {} {} {}", st.green("✓"), st.bold(&which(&ids)), st.dim(what));
    next_snap(&st);
    Ok(())
}

pub fn deps_peer(id: &str, range: Option<&str>, unset: bool) -> Result<()> {
    let st = Style::detect();
    let ws = workspace()?;
    let id = if unset { bit_core::deps_cmd::unset_peer(&ws, id)? } else { bit_core::deps_cmd::set_peer(&ws, id, range)? };
    let what = if unset { "no longer always a peer".to_string() } else { format!("always installed as a peer{}", range.map(|r| format!(" ({r})")).unwrap_or_default()) };
    println!(" {} {} {}", st.green("✓"), st.bold(&id.to_string()), st.dim(&what));
    next_snap(&st);
    Ok(())
}

pub fn deps_usage(dep: &str, json_out: bool) -> Result<()> {
    let st = Style::detect();
    let rows = bit_core::deps_cmd::usage(&workspace()?, dep)?;
    if json_out {
        let v: Vec<_> = rows.iter().map(|(id, name, ver, lc)| serde_json::json!({ "component": id.to_string(), "dependency": name, "version": ver, "lifecycle": lc })).collect();
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    if rows.is_empty() {
        println!(" {} {}", st.dim("·"), st.dim(&format!("no component uses {dep}")));
        return Ok(());
    }
    let mut versions: Vec<&str> = rows.iter().map(|r| r.2.as_str()).collect();
    versions.sort();
    versions.dedup();
    let n = rows.iter().map(|r| &r.0).collect::<std::collections::BTreeSet<_>>().len();
    println!(" {} {}", st.bold(dep), st.dim(&format!("used by {n} {} · {} {}", if n == 1 { "component" } else { "components" }, versions.len(), if versions.len() == 1 { "version" } else { "versions" })));
    let width = rows.iter().map(|r| r.0.to_string().len()).max().unwrap_or(0);
    let mut last = "";
    for (id, name, ver, lc) in &rows {
        if name != last && rows.iter().any(|r| r.1 != *name) {
            println!("\n   {}", st.cyan(name));
            last = name;
        }
        let s = id.to_string();
        let lc = if lc == "runtime" { String::new() } else { lc.clone() };
        let line = format!("   {s}{}  {ver}  {}", " ".repeat(width - s.len()), st.dim(&lc));
        println!("{}", line.trim_end());
    }
    Ok(())
}

pub fn env_set(pattern: &str, env: &str) -> Result<()> {
    let st = Style::detect();
    let r = bit_core::env_cmd::set(&workspace()?, &bit_core::remote::Remote::new(), pattern, env)?;
    env_report(&st, &r, &format!("now on {}", r.env), "already on it");
    Ok(())
}

pub fn env_unset(pattern: &str) -> Result<()> {
    let st = Style::detect();
    let r = bit_core::env_cmd::unset(&workspace()?, pattern)?;
    env_report(&st, &r, "env unset (variants decide it now)", "no env set in .bitmap");
    Ok(())
}

pub fn env_replace(current: &str, new: &str) -> Result<()> {
    let st = Style::detect();
    let r = bit_core::env_cmd::replace(&workspace()?, &bit_core::remote::Remote::new(), current, new)?;
    env_report(&st, &r, &format!("moved from {current} to {}", r.env), "already on it");
    Ok(())
}

fn env_report(st: &Style, r: &bit_core::env_cmd::EnvReport, did: &str, unchanged: &str) {
    if r.changed.is_empty() {
        println!(" {} {}", st.dim("·"), st.dim(&format!("nothing to change: {unchanged}")));
        return;
    }
    println!(" {} {} {}", st.green("✓"), st.bold(&which(&r.changed)), st.dim(did));
    if r.changed.len() > 1 {
        for id in &r.changed {
            println!("   {id}");
        }
    }
    if !r.unchanged.is_empty() {
        println!("   {}", st.dim(&format!("{} {unchanged}", r.unchanged.len())));
    }
    // where it went: .bitmap, or (manifest mode) the packages' package.json and workspace.jsonc's version pin
    if !r.written.is_empty() {
        let shown: Vec<&str> = r.written.iter().take(4).map(|s| s.as_str()).collect();
        let more = r.written.len().saturating_sub(4);
        println!("   {} {}{}", st.dim("written"), shown.join(", "), if more > 0 { st.dim(&format!(" +{more} more")) } else { String::new() });
    }
    println!("\n {} {}", st.dim("next ›"), st.dim("bitx install (the env's dependencies), then bitx snap (or bitx tag)"));
}

pub fn envs(json_out: bool) -> Result<()> {
    let st = Style::detect();
    let rows = bit_core::env_cmd::list(&workspace()?)?;
    if json_out {
        let v: Vec<_> = rows.iter().map(|(env, ids)| serde_json::json!({ "env": env, "components": ids.iter().map(|i| i.to_string()).collect::<Vec<_>>() })).collect();
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    let total: usize = rows.iter().map(|r| r.1.len()).sum();
    println!(" {} {}\n", st.bold("envs"), st.dim(&format!("{} in use · {total} components", rows.len())));
    // a snap hash as git's short form
    let short = |e: &str| match e.rsplit_once('@') {
        Some((b, v)) if v.len() == 40 && v.chars().all(|c| c.is_ascii_hexdigit()) => format!("{b}@{}", &v[..7]),
        _ => e.to_string(),
    };
    let width = rows.iter().map(|r| short(&r.0).len()).max().unwrap_or(0);
    let most = rows.first().map(|r| r.1.len()).unwrap_or(1).max(1);
    for (env, ids) in &rows {
        let shown = short(env);
        let bar = "█".repeat((ids.len() * 24).div_ceil(most));
        println!("   {shown}{}  {} {}", " ".repeat(width.saturating_sub(shown.chars().count())), st.cyan(&bar), ids.len());
    }
    println!("\n {} {}", st.dim("next ›"), st.dim("bitx env set <pattern> <env> · bitx env replace <current> <new>"));
    Ok(())
}

pub fn delete(patterns: &[String], update_main: bool, lane: bool, range: Option<String>, snaps: Vec<String>, silent: bool) -> Result<()> {
    use std::io::IsTerminal;
    let st = Style::detect();
    let ws = workspace()?;
    if !silent {
        if !std::io::stdin().is_terminal() {
            anyhow::bail!("deleting components asks for confirmation: run it in a terminal, or pass --silent");
        }
        let scope = if range.is_some() { "versions matching the range" } else if !snaps.is_empty() { "the given snaps" } else { "every version" };
        eprintln!(" {} {}", st.bold(&format!("delete {}", patterns.join(", "))), st.dim(&format!("· {scope}, on the remote after export (bitx recover undoes it)")));
        eprint!(" continue? [y/N] ");
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            println!(" {}", st.dim("nothing deleted"));
            return Ok(());
        }
    }
    let opts = bit_core::remove::DeleteOptions { patterns: patterns.to_vec(), update_main, lane, range, snaps };
    let r = bit_core::remove::delete(&ws, &opts)?;
    let mut notes = Vec::new();
    if r.files_deleted > 0 {
        notes.push(format!("{} files deleted", r.files_deleted));
    }
    println!(" {} {} {}", st.green("✓"), st.bold(&format!("deleted {}", which(&r.deleted))), st.dim(&notes.join(" · ")));
    for (pkg, ver) in &r.pinned {
        println!("   {} {}", st.dim("pinned"), st.dim(&format!("{pkg}@{ver} in workspace.jsonc (dependents install it from main)")));
    }
    println!("\n {} {}", st.dim("next ›"), st.dim("bitx snap (or bitx tag), then bitx export to delete it on the remote"));
    Ok(())
}

pub fn recover(pattern: &str, skip_install: bool) -> Result<()> {
    let st = Style::detect();
    let r = bit_core::remove::recover(&workspace()?, pattern)?;
    if !r.restored.is_empty() {
        println!(" {} {} {}", st.green("✓"), st.bold(&format!("recovered {}", which(&r.restored))), st.dim("files written back from the local scope"));
    }
    if !r.undeleted.is_empty() {
        println!(" {} {} {}", st.green("✓"), st.bold(&format!("recovered {}", which(&r.undeleted))), st.dim("not deleted on the next snap or tag"));
    }
    if !r.not_deleted.is_empty() {
        println!(" {} {}", st.dim("·"), st.dim(&format!("{} wasn't deleted", which(&r.not_deleted))));
    }
    if !r.to_import.is_empty() {
        crate::remote_cmds::import_with(r.to_import.clone(), None, false, true, false, skip_install, true)?;
        // back in .bitmap at their deleted head: marked recovered (`removed: false`) so the next snap undoes the deletion
        let ws = workspace()?;
        let mut again = Vec::new();
        for id in &r.to_import {
            if let Ok(rr) = bit_core::remove::recover(&ws, id) {
                again.extend(rr.undeleted);
            }
        }
        if !again.is_empty() {
            println!(" {} {} {}", st.green("✓"), st.bold(&format!("recovered {}", which(&again))), st.dim("not deleted on the next snap or tag"));
        }
    }
    if !r.restored.is_empty() || !r.undeleted.is_empty() {
        println!("\n {} {}", st.dim("next ›"), st.dim("bitx snap (or bitx tag), then bitx export"));
    }
    Ok(())
}

pub fn rename(source: &str, new_name: &str, opts: bit_core::rename::RenameOptions) -> Result<()> {
    let st = Style::detect();
    let deprecate = opts.deprecate;
    let r = bit_core::rename::rename(&workspace()?, source, new_name, &opts)?;
    println!(" {} {} {} {}", st.green("✓"), st.bold(&r.source.to_string()), st.dim("→"), st.bold(&r.target.to_string()));
    let label = |l: &str| st.dim(&format!("{l:<11}"));
    if r.exported {
        let what = if deprecate { "deprecated, pointing at the new one" } else { "deleted (on main too, after export)" };
        println!("   {} {} {}", label("new"), r.target_dir, st.dim("· renamedFrom recorded"));
        println!("   {} {}", label("original"), st.dim(what));
    } else {
        println!("   {} {}", label("in place"), st.dim(&r.target_dir));
    }
    if !r.files_renamed.is_empty() {
        let shown: Vec<String> = r.files_renamed.iter().take(4).map(|(a, b)| format!("{a} → {b}")).collect();
        println!("   {} {}{}", label("files"), st.dim(&shown.join(" · ")), st.dim(&if r.files_renamed.len() > 4 { format!(" · +{} more", r.files_renamed.len() - 4) } else { String::new() }));
    }
    if r.files_changed > 0 {
        println!("   {} {}", label("code"), st.dim(&format!("names replaced in {} {}", r.files_changed, if r.files_changed == 1 { "file" } else { "files" })));
    }
    if !r.env_users.is_empty() {
        println!("   {} {}", label("env of"), st.dim(&format!("{} now use the new id", which(&r.env_users))));
    }
    if r.workspace_config {
        println!("   {} {}", label("config"), st.dim("workspace.jsonc updated"));
    }
    if !r.refactored.is_empty() {
        println!("   {} {}", label("imports"), st.dim(&format!("updated in {}", which(&r.refactored))));
    }
    let hint = if r.refactored.is_empty() { "bitx install · bitx rename --refactor also updates the workspace's imports" } else { "bitx install, then bitx snap (or bitx tag)" };
    println!("\n {} {}", st.dim("next ›"), st.dim(hint));
    Ok(())
}

/// `bitx scope rename <current> <new>` (legacy ScopeRenameCmd): the components renamed, then (like legacy's
/// renameScope) the workspace's dependencies installed unless `skip_install`, the new packages linked and compiled.
pub fn scope_rename(old: &str, new: &str, opts: &bit_core::rename::RenameOptions, skip_install: bool) -> Result<()> {
    let ws = workspace()?;
    let reports = bit_core::rename::rename_scope(&ws, old, new, opts)?;
    if !skip_install && !reports.is_empty() {
        if let Err(e) = crate::remote_cmds::install(false, false, false, false, false, true) {
            eprintln!("failed installing dependencies. error: {e:#}. run \"bitx install\" to retry.");
        }
    }
    link_and_compile_renamed(&ws, &reports);
    print_scope_renamed(&format!("replaced \"{old}\" scope with \"{new}\""), &reports, opts.deprecate);
    Ok(())
}

/// `bitx scope rename-owner <current> <new>` (legacy ScopeRenameOwnerCmd)
pub fn scope_rename_owner(old: &str, new: &str, refactor: bool) -> Result<()> {
    let ws = workspace()?;
    let reports = bit_core::rename::rename_owner(&ws, old, new, refactor)?;
    link_and_compile_renamed(&ws, &reports);
    print_scope_renamed(&format!("replaced \"{old}\" owner with \"{new}\""), &reports, false);
    Ok(())
}

/// The renamed components' packages linked to node_modules and compiled; a failed compile is reported, the rename
/// stands (legacy's compileGracefully).
fn link_and_compile_renamed(ws: &bit_core::workspace::Workspace, reports: &[bit_core::rename::RenameReport]) {
    let targets: Vec<String> = reports.iter().map(|r| r.target.to_string()).collect();
    if targets.is_empty() {
        return;
    }
    if let Err(e) = bit_core::install::link(ws, &targets, None) {
        eprintln!("linking the renamed components: {e:#}");
    }
    if let Err(e) = bit_core::compile::compile(ws, &targets, false) {
        eprintln!("failed compiling the component(s) {}. error: {e:#}", targets.join(", "));
    }
}

/// legacy's renameScopeOutput: the summary, the affected components and the refactored ones
fn print_scope_renamed(summary: &str, reports: &[bit_core::rename::RenameReport], deprecate: bool) {
    let st = Style::detect();
    println!("{} {}", st.green("✔"), st.green(summary));
    if !reports.is_empty() {
        println!("\n{}", st.bold(&format!("affected components ({})", reports.len())));
        for r in reports {
            let note = if r.exported && deprecate { "(deprecated) " } else { "" };
            println!("   {} {} {note}-> {}", st.dim("›"), r.source, r.target);
        }
    }
    let mut refactored: Vec<String> = reports.iter().flat_map(|r| r.refactored.iter().map(|i| i.to_string())).collect();
    refactored.sort();
    refactored.dedup();
    if !refactored.is_empty() {
        println!("\n{}", st.bold(&format!("refactored components ({})", refactored.len())));
        for id in &refactored {
            println!("   {} {id}", st.dim("›"));
        }
    }
}

/// `bitx scope fork <original-scope> [new-scope] [pattern]` (legacy ScopeForkCmd): the forks linked, their
/// dependencies installed unless `skip_install`.
pub fn scope_fork(original: &str, new_scope: Option<&str>, pattern: Option<&str>, skip_install: bool) -> Result<()> {
    let st = Style::detect();
    let ws = workspace()?;
    let reports = bit_core::fork::fork_scope(&ws, &bit_core::remote::Remote::new(), original, new_scope, pattern)?;
    let targets: Vec<String> = reports.iter().map(|r| r.target.to_string()).collect();
    if let Err(e) = bit_core::install::link(&ws, &targets, None) {
        eprintln!("linking the new components: {e:#}");
    }
    let into = new_scope.map(String::from).or_else(|| reports.first().map(|r| r.target.scope.clone())).unwrap_or_default();
    println!("{} {}", st.green("✔"), st.green(&format!("forked {} into {}", st.bold(original), st.bold(&into))));
    for r in &reports {
        println!("   {} {}", st.dim("›"), r.target);
    }
    if !skip_install {
        println!();
        crate::remote_cmds::install(false, false, false, false, false, false)?;
    }
    Ok(())
}

/// `bitx debug-rebuild`: snap fidelity against the versions already stored.
#[cfg(feature = "dev-tools")]
pub fn debug_rebuild(pattern: Option<&str>, details: bool, json_out: bool) -> Result<()> {
    let st = Style::detect();
    let started = std::time::Instant::now();
    let mut r = bit_core::show::rebuild_check(&workspace()?, pattern)?;
    r.sort_by_key(|d| d.id.to_string());
    if json_out {
        let v: Vec<_> = r.iter().filter(|d| !d.modified).map(|d| serde_json::json!({ "id": d.id.to_string(), "fields": d.fields.iter().map(|(f, a, b)| serde_json::json!({ "field": f, "stored": a, "built": b })).collect::<Vec<_>>() })).collect();
        println!("{}", serde_json::to_string(&v)?);
        return Ok(());
    }
    let unmodified: Vec<_> = r.iter().filter(|d| !d.modified).collect();
    let same = unmodified.iter().filter(|d| d.fields.is_empty()).count();
    println!(" {} {}", st.bold("rebuild check"), st.dim(&format!("{} components rebuilt · {} unmodified · {} identical to their stored Version · {} ms", r.len(), unmodified.len(), same, started.elapsed().as_millis())));
    let mut by_field: std::collections::BTreeMap<&str, Vec<String>> = std::collections::BTreeMap::new();
    for d in &unmodified {
        for (f, _, _) in &d.fields {
            by_field.entry(f.as_str()).or_default().push(d.id.to_string());
        }
    }
    for (f, ids) in &by_field {
        println!("   {} {} {}", st.yellow(&format!("{f:<24}")), ids.len(), st.dim(&ids.iter().take(3).cloned().collect::<Vec<_>>().join(", ")));
    }
    if details {
        for d in unmodified.iter().filter(|d| !d.fields.is_empty()).take(5) {
            println!("\n {}", st.bold(&d.id.to_string()));
            for (f, stored, built) in &d.fields {
                println!("   {f}\n     stored {}\n     built  {}", serde_json::to_string(stored).unwrap_or_default().chars().take(400).collect::<String>(), serde_json::to_string(built).unwrap_or_default().chars().take(400).collect::<String>());
            }
        }
    }
    Ok(())
}

pub fn fork(source: &str, target: Option<&str>, opts: bit_core::fork::ForkOptions, skip_install: bool) -> Result<()> {
    let st = Style::detect();
    let ws = workspace()?;
    let reports = bit_core::fork::fork_many(&ws, &bit_core::remote::Remote::new(), source, target, &opts)?;
    let any_remote = reports.iter().any(|r| r.remote);
    // like legacy: the new components' packages in node_modules (installing their dependencies is separate)
    let targets: Vec<String> = reports.iter().map(|r| r.target.to_string()).collect();
    if let Err(e) = bit_core::install::link(&ws, &targets, None) {
        eprintln!("linking the new components: {e:#}");
    }
    for r in &reports {
        fork_report(&st, r, &opts);
    }
    if any_remote && !skip_install {
        println!();
        crate::remote_cmds::install(false, false, false, false, false, false)?;
    } else {
        println!("\n {} {}", st.dim("next ›"), st.dim("bitx install, then bitx snap (or bitx tag)"));
    }
    Ok(())
}

fn fork_report(st: &Style, r: &bit_core::fork::ForkReport, opts: &bit_core::fork::ForkOptions) {
    println!(" {} {} {} {}", st.green("✓"), st.bold(&r.source), st.dim("forked →"), st.bold(&r.target.to_string()));
    let label = |l: &str| st.dim(&format!("{l:<11}"));
    println!("   {} {} {}", label("new"), r.dir, st.dim(&format!("· {} files{}", r.files, if opts.no_link { "" } else { " · forkedFrom recorded" })));
    if r.policy_added > 0 {
        println!("   {} {}", label("deps"), st.dim(&format!("{} added to workspace.jsonc's policy", r.policy_added)));
    }
    if !r.refactored.is_empty() {
        println!("   {} {}", label("imports"), st.dim(&format!("updated in {}", which(&r.refactored))));
    }
}

#[allow(clippy::too_many_arguments)]
pub fn merge(pattern: Option<&str>, strategy: Option<&str>, manual: bool, abort: bool, resolve: bool, no_snap: bool, message: Option<&str>) -> Result<()> {
    let st = Style::detect();
    let ws = workspace()?;
    let remote = bit_core::remote::Remote::new();
    if abort && resolve {
        anyhow::bail!("unable to use \"abort\" and \"resolve\" flags together");
    }
    if no_snap && message.is_some() {
        anyhow::bail!("unable to use \"noSnap\" and \"message\" flags together");
    }
    if abort {
        let ids = bit_core::merge::abort(&ws, &remote, pattern)?;
        println!(" {} {} {}", st.green("✓"), st.bold(&format!("merge aborted for {}", which(&ids))), st.dim("files back to their version"));
        return Ok(());
    }
    if resolve {
        // like the merge itself: dependencies installed before the merge snaps, so they record what the merge
        // brought in (a bumped workspace.jsonc policy) and not node_modules from before it
        bit_core::merge::resolving(&ws, pattern)?;
        crate::remote_cmds::install(false, false, false, false, false, false)?;
        println!();
        let snapped = bit_core::merge::resolve(&ws, pattern, message)?;
        for (id, h, is_merge) in &snapped {
            let what = if *is_merge { "merge snap" } else { "snap (dependency updated)" };
            println!(" {} {} {}", st.green("◆"), st.bold(&id.to_string()), st.dim(&format!("{what} {}", &h[..7.min(h.len())])));
        }
        println!("\n {} {}", st.dim("next ›"), st.dim("bitx export"));
        return Ok(());
    }
    let strategy = match (strategy, manual) {
        (Some(s), _) => Some(bit_core::merge::Strategy::parse(s)?),
        (None, true) => Some(bit_core::merge::Strategy::Manual),
        _ => None,
    };
    let opts = bit_core::merge::MergeOptions { pattern: pattern.map(String::from), strategy, no_snap, message: message.map(String::from) };
    let r = bit_core::merge::merge(&ws, &remote, &opts)?;
    if r.components.is_empty() {
        println!(" {} {}", st.green("✓"), st.bold("nothing to merge: no component's history diverged from the remote"));
        return Ok(());
    }
    print_workspace_deps(&st, &r.workspace_deps);
    print_merge(&st, &r.components, &r.snapped, r.snap_skipped.as_deref(), strategy);
    Ok(())
}

/// Each component's merge outcome, then the snaps (or why nothing was snapped).
pub(crate) fn print_merge(st: &Style, components: &[bit_core::merge::ComponentMerge], snapped: &[(bit_core::models::ComponentId, String, bool)], snap_skipped: Option<&str>, strategy: Option<bit_core::merge::Strategy>) {
    // merges where no file changed on both sides are one line (more than a couple of them); the ones that merged
    // files, fast-forwards and conflicts are listed
    let quiet = |c: &bit_core::merge::ComponentMerge| matches!(c.outcome, bit_core::merge::Outcome::Merged) && c.merged.is_empty() && c.conflicts.is_empty();
    let n_quiet = components.iter().filter(|c| quiet(c)).count();
    let collapse = n_quiet > 2;
    for c in components.iter().filter(|c| !(collapse && quiet(c))) {
        let short = |h: &str| if h.len() == 40 { h[..7].to_string() } else { h.to_string() };
        match &c.outcome {
            bit_core::merge::Outcome::AlreadyMerged => println!(" {} {} {}", st.dim("·"), c.id, st.dim("already merged")),
            bit_core::merge::Outcome::FastForward { to } => println!(" {} {} {}", st.green("⇉"), st.bold(&c.id.to_string()), st.dim(&format!("fast-forwarded to {}", short(to)))),
            bit_core::merge::Outcome::Merged => println!(" {} {} {}", st.green("✓"), st.bold(&c.id.to_string()), st.dim(&format!("merged · {}{}", if c.merged.is_empty() { "no file changed on both sides".to_string() } else { format!("{} {} from both sides", c.merged.len(), if c.merged.len() == 1 { "file" } else { "files" }) }, if c.conflicts.is_empty() { String::new() } else { format!(" · {} conflicts resolved ({})", c.conflicts.len(), strategy.map(|s| format!("{s:?}").to_lowercase()).unwrap_or_default()) }))),
            bit_core::merge::Outcome::Conflicts => {
                println!(" {} {} {}", st.yellow("!"), st.bold(&c.id.to_string()), st.dim("conflicts"));
                for f in &c.conflicts {
                    println!("     {} {}", st.yellow("~"), f);
                }
                for a in &c.config_conflicts {
                    println!("     {} {} {}", st.yellow("~"), a, st.dim("(configuration · merge-conflict file)"));
                }
            }
        }
    }
    if collapse {
        println!(" {} {}", st.green("✓"), st.dim(&format!("{n_quiet} more merged · no file changed on both sides")));
    }
    if !snapped.is_empty() {
        println!();
        for (id, h, is_merge) in snapped {
            let what = if *is_merge { "merge snap" } else { "snap (dependency updated)" };
            println!(" {} {} {}", st.green("◆"), id, st.dim(&format!("{what} {}", &h[..7.min(h.len())])));
        }
        println!("\n {} {}", st.dim("next ›"), st.dim("bitx export"));
    } else if let Some(why) = snap_skipped {
        println!("\n {} {}", st.dim("next ›"), st.dim(why));
    }
}

/// workspace.jsonc dependency policy changes a merge made (updated versions, conflicts left in the file).
pub(crate) fn print_workspace_deps(st: &Style, d: &bit_core::config_merge::WorkspaceDepsUpdate) {
    for (name, (from, to)) in &d.updates {
        println!(" {} {} {}", st.green("↑"), st.bold(name), st.dim(&format!("{from} → {to} in workspace.jsonc (the merged version)")));
    }
    for (name, (ours, theirs)) in &d.conflicts {
        println!(" {} {} {}", st.yellow("!"), st.bold(name), st.dim(&format!("workspace.jsonc conflict: ours {ours}, theirs {theirs} - resolve it in the file")));
    }
    for (name, why) in &d.unchanged {
        println!(" {} {} {}", st.dim("·"), name, st.dim(&format!("workspace.jsonc not updated: {why}")));
    }
}

/// `bitx deps get <component> [--tree] [--scope]`
pub fn deps_get(pattern: &str, tree: bool, from_scope: bool) -> Result<()> {
    let st = Style::detect();
    let ws = workspace()?;
    let g = bit_core::comp_graph::DepsGraph::build(&ws, &bit_core::remote::Remote::new(), pattern, from_scope)?;
    let info = g.dependencies_info();
    if info.is_empty() {
        println!(" {} {}", st.green("✓"), st.bold(&format!("{} has no component dependencies", g.root)));
        return Ok(());
    }
    if tree {
        fn walk(st: &Style, info: &[bit_core::comp_graph::DepInfo], parent: &str, prefix: &str) {
            let children: Vec<&bit_core::comp_graph::DepInfo> = info.iter().filter(|d| d.parent == parent).collect();
            for (i, c) in children.iter().enumerate() {
                let last = i + 1 == children.len();
                let kind = if c.kind == "prod" { String::new() } else { format!(" {}", st.dim(&format!("({})", c.kind))) };
                println!("{prefix}{} {}{kind}", if last { "└─" } else { "├─" }, c.id);
                walk(st, info, &c.id, &format!("{prefix}{}", if last { "   " } else { "│  " }));
            }
        }
        println!("{}", st.bold(&g.root));
        walk(&st, &info, &g.root, "");
        return Ok(());
    }
    let max_depth = info.iter().map(|d| d.depth).max().unwrap_or(0);
    println!(" {} {}", st.bold(&g.root), st.dim(&format!("{} component dependencies · {} direct · depth {max_depth}", info.len(), info.iter().filter(|d| d.depth == 1).count())));
    let w = info.iter().map(|d| d.id.len()).max().unwrap_or(0).min(80);
    for d in &info {
        let via = if d.depth == 1 { String::new() } else { format!("via {}", d.parent) };
        println!("   {:<w$}  {}  {:<4}  {}", d.id, st.dim(&d.depth.to_string()), d.kind, st.dim(&via), w = w);
    }
    Ok(())
}

/// `bitx deps blame <component> <dependency>`
pub fn deps_blame(pattern: &str, dep: &str) -> Result<()> {
    let st = Style::detect();
    let rows = bit_core::deps_cmd::blame(&workspace()?, pattern, dep)?;
    if rows.is_empty() {
        println!(" {} {}", st.yellow("!"), st.bold(&format!("the specified component {pattern} does not use the entered dependency {dep}")));
        return Ok(());
    }
    for r in &rows {
        let date = r.date_ms.map(|d| crate::workspace_cmds::fmt_date(d as i64)).unwrap_or_else(|| "<N/A>".into());
        println!(" {}  {:<10}  {}  {}  {}  {}", st.yellow(&r.snap[..7.min(r.snap.len())]), r.tag.clone().unwrap_or_default(), st.dim(&date), r.author, st.bold(&r.version), st.dim(r.message.lines().next().unwrap_or("")));
    }
    Ok(())
}

/// `bitx lint [pattern] [--changed] [--fix] [--fix-type t]` / `bitx format [pattern] [--changed] [--check]`
/// `bit lint --json`'s shape: `{ duration, lintResults: { results, total…, isClean, errors }, componentsIdsToLint }`,
/// each result the linter's own (files, messages, raw) with legacy's serialized ComponentID.
/// A component id as legacy's JSON serializes a ComponentID (`{ _legacy: { scope: null, name, version }, _scope }`)
fn legacy_component_id(bitmap: &bit_core::workspace::bitmap::BitMap, id: &str) -> serde_json::Value {
    let version = bitmap.entries.iter().find(|e| e.id().to_string() == id).map(|e| e.version().to_string()).filter(|v| !v.is_empty()).unwrap_or_else(|| "latest".into());
    let (scope, name) = id.split_once('/').unwrap_or(("", id));
    serde_json::json!({ "_legacy": { "scope": null, "name": name, "version": version }, "_scope": scope })
}

/// `bit format --json`'s shape: `{ results: [{ componentId, results: [{ filePath, hasIssues, newContent? }] }], errors }`
fn format_json(ws: &bit_core::workspace::Workspace, r: &bit_core::defender::DefenderReport) -> Result<serde_json::Value> {
    use serde_json::{json, Value};
    let bitmap = ws.bitmap()?;
    let results: Vec<Value> = r.results.iter().map(|c| json!({ "componentId": legacy_component_id(&bitmap, &c.id), "results": c.legacy["results"].clone() })).collect();
    let mut errors = r.errors.clone();
    errors.extend(r.unsupported.iter().map(|(id, env, why)| json!({ "componentId": id.to_string(), "env": env, "message": why })));
    Ok(json!({ "results": results, "errors": errors }))
}

fn lint_json(ws: &bit_core::workspace::Workspace, r: &bit_core::defender::DefenderReport, ids: &[ComponentId], elapsed: std::time::Duration) -> Result<serde_json::Value> {
    use serde_json::{json, Map, Value};
    let bitmap = ws.bitmap()?;
    let results: Vec<Value> = r
        .results
        .iter()
        .map(|c| {
            let mut m = Map::new();
            m.insert("componentId".into(), legacy_component_id(&bitmap, &c.id));
            if let Some(o) = c.legacy.as_object() {
                m.extend(o.clone());
            }
            Value::Object(m)
        })
        .collect();
    let mut totals: Map<String, Value> = Map::new();
    for key in [
        "totalErrorCount", "totalFatalErrorCount", "totalFixableErrorCount", "totalFixableWarningCount", "totalWarningCount",
        "totalComponentsWithErrorCount", "totalComponentsWithFatalErrorCount", "totalComponentsWithFixableErrorCount",
        "totalComponentsWithFixableWarningCount", "totalComponentsWithWarningCount",
    ] {
        totals.insert(key.into(), json!(r.env_totals.iter().map(|t| t[key].as_u64().unwrap_or(0)).sum::<u64>()));
    }
    let n = |k: &str| totals[k].as_u64().unwrap_or(0);
    let is_clean = n("totalComponentsWithErrorCount") == 0 && n("totalComponentsWithWarningCount") == 0 && n("totalComponentsWithFatalErrorCount") == 0;
    let mut lint_results = Map::new();
    lint_results.insert("results".into(), Value::Array(results));
    lint_results.extend(totals);
    lint_results.insert("isClean".into(), json!(is_clean));
    let mut errors = r.errors.clone();
    errors.extend(r.unsupported.iter().map(|(id, env, why)| json!({ "componentId": id.to_string(), "env": env, "message": why })));
    lint_results.insert("errors".into(), Value::Array(errors));
    Ok(json!({
        "duration": { "elapsed": elapsed.as_millis() as u64 },
        "lintResults": Value::Object(lint_results),
        "componentsIdsToLint": ids.iter().map(|i| i.to_string()).collect::<Vec<_>>(),
    }))
}

pub fn defender(lint: bool, pattern: Option<&str>, changed: bool, fix: bool, fix_types: Option<&str>, check: bool, json_out: bool) -> Result<()> {
    let st = Style::detect();
    let ws = workspace()?;
    let started = std::time::Instant::now();
    let ids = bit_core::defender::select(&ws, pattern, changed)?;
    if ids.is_empty() {
        println!(" {} {}", st.green("✓"), st.bold(if changed { "no new or modified components" } else { "no components" }));
        return Ok(());
    }
    let tool = if lint {
        bit_core::defender::Tool::Lint { fix, fix_types: fix_types.map(|t| t.split(',').map(|s| s.trim().to_string()).collect()) }
    } else {
        bit_core::defender::Tool::Format { check }
    };
    let prog = crate::progress_view::Progress::start(if lint { "lint" } else { "format" });
    let r = bit_core::defender::run(&ws, &tool, &ids);
    prog.finish();
    let r = r?;
    if lint {
        if json_out {
            bit_core::ci_format::to_stderr();
        }
        ci_lint_report(&ws, &r);
    }
    if json_out && lint {
        // legacy's `bit lint --json`: the linters' results as they are, totals summed over the envs; exit code 1 on errors
        let out = lint_json(&ws, &r, &ids, started.elapsed())?;
        println!("{}", serde_json::to_string_pretty(&out)?);
        let errors = out["lintResults"]["totalErrorCount"].as_u64().unwrap_or(0) + out["lintResults"]["totalFatalErrorCount"].as_u64().unwrap_or(0);
        if errors > 0 {
            std::process::exit(1);
        }
    } else if json_out {
        // legacy's `bit format --json`; with --check, exit code 1 when a file isn't formatted
        println!("{}", serde_json::to_string_pretty(&format_json(&ws, &r)?)?);
        if !r.errors.is_empty() || (check && r.results.iter().any(|c| !c.unformatted.is_empty())) {
            std::process::exit(1);
        }
    } else if lint {
        // a component whose env's build pipeline has no lint task: legacy's `bit lint` reports it all the same, but a
        // build (Ripple CI) never lints it - said, so the verdict reads like the build's
        let env_at = |c: &bit_core::defender::ComponentResult| if c.env_version.is_empty() { c.env.clone() } else { format!("{}@{}", c.env, c.env_version) };
        for c in r.results.iter().filter(|c| c.errors + c.warnings > 0) {
            if c.build_lints == Some(false) {
                println!(" {}  {}", st.bold(&c.id), st.dim(&format!("not linted by its build: {}'s pipeline has no lint task", env_at(c))));
            } else {
                println!(" {}", st.bold(&c.id));
            }
            println!("{}", c.output.trim_end());
        }
        let (e, w, f) = r.results.iter().fold((0, 0, 0), |a, c| (a.0 + c.errors, a.1 + c.warnings, a.2 + c.fixable));
        let dirty = r.results.iter().filter(|c| c.errors + c.warnings > 0).count();
        let mark = if e > 0 { st.red("✖") } else if w > 0 { st.yellow("!") } else { st.green("✓") };
        let mut parts = vec![format!("{} linted", r.results.len()), format!("{e} errors"), format!("{w} warnings")];
        if dirty > 0 {
            parts.push(format!("in {dirty} component{}", if dirty == 1 { "" } else { "s" }));
        }
        println!("\n {mark} {}  {}", st.bold(&parts.join(" · ")), st.dim(&format!("{:.1}s", started.elapsed().as_secs_f32())));
        let unbuilt: Vec<&bit_core::defender::ComponentResult> = r.results.iter().filter(|c| c.errors > 0 && c.build_lints == Some(false)).collect();
        if !unbuilt.is_empty() {
            let n: usize = unbuilt.iter().map(|c| c.errors).sum();
            let mut envs: Vec<String> = unbuilt.iter().map(|c| env_at(c)).collect();
            envs.sort();
            envs.dedup();
            let failing = r.results.iter().filter(|c| c.errors > 0).count() - unbuilt.len();
            println!(
                "   {}",
                st.dim(&format!(
                    "{n} of the errors are in {} component{} their build doesn't lint (no lint task in the pipeline of {}); {failing} component{} with errors would fail a build",
                    unbuilt.len(),
                    if unbuilt.len() == 1 { "" } else { "s" },
                    envs.join(", "),
                    if failing == 1 { "" } else { "s" }
                ))
            );
        }
        if f > 0 && !fix {
            println!(" {} {}", st.dim("next ›"), st.dim(&format!("bitx lint --fix fixes {f} of them")));
        }
    } else {
        let files: usize = r.results.iter().map(|c| c.unformatted.len()).sum();
        for c in r.results.iter().filter(|c| !c.unformatted.is_empty()) {
            println!(" {} {}", if check { st.yellow("!") } else { st.green("✓") }, st.bold(&c.id));
            for f in &c.unformatted {
                println!("     {} {f}", st.dim(if check { "unformatted" } else { "formatted" }));
            }
        }
        let summary = if check {
            if files == 0 { format!("{} checked · all formatted", r.results.len()) } else { format!("{} checked · {files} file{} not formatted", r.results.len(), if files == 1 { "" } else { "s" }) }
        } else {
            format!("{} formatted · {files} file{} changed", r.results.len(), if files == 1 { "" } else { "s" })
        };
        let mark = if check && files > 0 { st.yellow("!") } else { st.green("✓") };
        // a batch that failed outright has nothing to summarize: its error follows
        if !(r.results.is_empty() && !r.errors.is_empty()) {
            println!("\n {mark} {}  {}", st.bold(&summary), st.dim(&format!("{:.1}s", started.elapsed().as_secs_f32())));
        }
        if check && files > 0 {
            println!(" {} {}", st.dim("next ›"), st.dim("bitx format"));
        }
    }
    // a tool that failed an env's batch (a file it can't parse): its error, like legacy's
    if !json_out {
        for (env, m) in &r.error_messages {
            println!("\n {} {}  {}", st.red("✖"), st.bold(&format!("{} failed", if lint { "linting" } else { "formatting" })), st.dim(env));
            println!("   {m}");
        }
    }
    // envs the host can't load (not installed, not built): each with why, and a failed run - never another tool
    if !r.unsupported.is_empty() && !json_out {
        let mut whys: Vec<(&str, &str)> = r.unsupported.iter().map(|(_, e, w)| (e.as_str(), w.as_str())).collect();
        whys.sort();
        whys.dedup();
        for (env, why) in whys {
            let n = r.unsupported.iter().filter(|(_, e, w)| e == env && w == why).count();
            println!("\n {} {}  {}", st.red("✖"), st.bold(&format!("{n} component{} not {}", if n == 1 { "" } else { "s" }, if lint { "linted" } else { "formatted" })), st.dim(env));
            println!("   {why}");
        }
    }
    if !r.unsupported.is_empty() {
        std::process::exit(1);
    }
    let failed = !r.errors.is_empty() || if lint { r.results.iter().any(|c| c.errors > 0) } else { check && r.results.iter().any(|c| !c.unformatted.is_empty()) };
    if failed {
        std::process::exit(1);
    }
    Ok(())
}

/// check-types in CI: each diagnostic annotated on its line (the paths are workspace-relative already) and the job
/// summary. Nothing outside CI.
fn ci_check_types_report(r: &bit_core::check_types::CheckReport) {
    use bit_core::ci_format::{Annotation, Level};
    if bit_core::ci_format::format().is_none() {
        return;
    }
    for d in &r.diagnostics {
        let level = if d.category == "error" { Level::Error } else { Level::Warning };
        let code = format!("TS{}", d.code);
        bit_core::ci_format::annotate(&Annotation { level, file: Some(d.file.clone()), line: Some(d.line), col: Some(d.col), title: format!("{code} · check-types"), code: Some(code), message: d.text.clone() });
    }
    let errors = r.diagnostics.iter().filter(|d| d.category == "error").count();
    let mut md = format!(
        "### bitx check-types · {}\n\n{} component{} · {} file{} · TypeScript {} · {errors} error{}, {} warning{}\n",
        if errors > 0 { "❌ type errors" } else { "✅ no type errors" },
        r.components.len(),
        if r.components.len() == 1 { "" } else { "s" },
        r.files,
        if r.files == 1 { "" } else { "s" },
        r.ts_version,
        if errors == 1 { "" } else { "s" },
        r.diagnostics.len() - errors,
        if r.diagnostics.len() - errors == 1 { "" } else { "s" }
    );
    if !r.diagnostics.is_empty() {
        md.push_str("\n| Location | Code | Message |\n|---|---|---|\n");
        for d in r.diagnostics.iter().take(50) {
            md.push_str(&format!("| `{}:{}:{}` | TS{} | {} |\n", d.file, d.line, d.col, d.code, d.text.lines().next().unwrap_or("").replace('|', "\\|")));
        }
        if r.diagnostics.len() > 50 {
            md.push_str(&format!("\n… and {} more\n", r.diagnostics.len() - 50));
        }
    }
    bit_core::ci_format::summary(&md);
    bit_core::ci_format::finish("check-types");
}

/// lint in CI: each ESLint (or oxlint) problem annotated on its line, workspace-relative, and the job summary.
/// Nothing outside CI.
fn ci_lint_report(ws: &bit_core::workspace::Workspace, r: &bit_core::defender::DefenderReport) {
    use bit_core::ci_format::{annotate, annotations, eslint_json, parse_eslint, PathMap};
    if bit_core::ci_format::format().is_none() {
        return;
    }
    let bitmap = ws.bitmap().ok();
    let paths = PathMap::new(&ws.root);
    for c in r.results.iter().filter(|c| c.errors + c.warnings > 0) {
        let root = bitmap.as_ref().and_then(|b| b.entries.iter().find(|e| e.id().to_string() == c.id)).map(|e| e.root_dir().to_string());
        let mut found = eslint_json(&c.legacy["results"]);
        if found.is_empty() {
            found = parse_eslint(&c.output);
        }
        for a in annotations(&found, &paths, &c.id, root.as_deref(), "lint", None) {
            annotate(&a);
        }
    }
    let (e, w) = r.results.iter().fold((0, 0), |a, c| (a.0 + c.errors, a.1 + c.warnings));
    let mut md = format!("### bitx lint · {}\n\n{} component{} linted · {e} error{} · {w} warning{}\n", if e > 0 { "❌ errors" } else if w > 0 { "⚠️ warnings" } else { "✅ clean" }, r.results.len(), if r.results.len() == 1 { "" } else { "s" }, if e == 1 { "" } else { "s" }, if w == 1 { "" } else { "s" });
    let dirty: Vec<&bit_core::defender::ComponentResult> = r.results.iter().filter(|c| c.errors + c.warnings > 0).collect();
    if !dirty.is_empty() {
        md.push_str("\n| Component | Errors | Warnings |\n|---|---:|---:|\n");
        for c in dirty {
            md.push_str(&format!("| `{}` | {} | {} |\n", c.id, c.errors, c.warnings));
        }
    }
    for (env, m) in &r.error_messages {
        md.push_str(&format!("\n❌ linting failed in `{env}`: {}\n", m.lines().next().unwrap_or("").replace('|', "\\|")));
    }
    bit_core::ci_format::summary(&md);
    bit_core::ci_format::finish("lint");
}

/// `bitx check-types [pattern] [--unmodified] [--strict] [--json]`
pub fn check_types(pattern: Option<&str>, unmodified: bool, strict: bool, json_out: bool) -> Result<()> {
    let st = Style::detect();
    let ws = workspace()?;
    let started = std::time::Instant::now();
    let ids = bit_core::check_types::select(&ws, pattern, unmodified)?;
    if ids.is_empty() {
        println!(" {} {}", st.dim("·"), st.dim("no new or modified components to check (bitx check-types -u checks all, or name them)"));
        return Ok(());
    }
    let prog = crate::progress_view::Progress::start("check-types");
    let r = bit_core::check_types::check(&ws, &ids);
    prog.finish();
    let r = r?;
    if json_out {
        bit_core::ci_format::to_stderr();
    }
    ci_check_types_report(&r);
    if json_out {
        let v: Vec<serde_json::Value> = r.diagnostics.iter().map(|d| serde_json::json!({ "file": d.file, "line": d.line, "column": d.col, "category": d.category, "code": d.code, "message": d.text })).collect();
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else {
        for d in &r.diagnostics {
            let cat = if d.category == "error" { st.red(&d.category) } else { st.yellow(&d.category) };
            println!("{}{} {} {}: {}", st.cyan(&d.file), st.dim(&format!("({},{}):", d.line, d.col)), cat, st.dim(&format!("TS{}", d.code)), d.text);
        }
        let mut files: Vec<&str> = r.diagnostics.iter().map(|d| d.file.as_str()).collect();
        files.dedup();
        let secs = started.elapsed().as_secs_f32();
        let what = format!("{} component{} · {} file{} · TypeScript {}", r.components.len(), if r.components.len() == 1 { "" } else { "s" }, r.files, if r.files == 1 { "" } else { "s" }, r.ts_version);
        if r.diagnostics.is_empty() {
            println!(" {} {}  {}", st.green("✓"), st.bold("no type errors"), st.dim(&format!("{what} · {secs:.1}s")));
        } else {
            println!("\n {} {}  {}", st.red("✖"), st.bold(&format!("{} type error{} in {} file{}", r.diagnostics.len(), if r.diagnostics.len() == 1 { "" } else { "s" }, files.len(), if files.len() == 1 { "" } else { "s" })), st.dim(&format!("{what} · {secs:.1}s")));
        }
    }
    if strict && !r.diagnostics.is_empty() {
        std::process::exit(1);
    }
    Ok(())
}

/// `bitx api [pattern]` (alias `schema`): each package's public API, natively from its source. One line
/// per export (and per class or interface member) by default; `full`: the complete signatures.
pub fn api(pattern: Option<&str>, unmodified: bool, full: bool, diff: bool, syntax: bool, base: Option<&str>, json_out: bool) -> Result<()> {
    let st = Style::detect();
    let ws = workspace()?;
    let started = std::time::Instant::now();
    // --diff against git: an explicit --base, or where the branch left main while no component has a version
    // (impact's default), so a repository never versioned with bitx still gets its API changes
    if diff {
        let since = match base {
            Some(b) => Some((b.to_string(), b.to_string())),
            None => default_base(&ws),
        };
        if let Some((rev, label)) = since {
            let prog = (!json_out).then(|| crate::progress_view::Progress::start("api"));
            let r = bit_core::impact::api_changes_since(&ws, &rev, pattern, !syntax);
            if let Some(p) = prog {
                p.finish();
            }
            let r = r?;
            let changes: Vec<(bit_core::models::ComponentId, Option<Vec<bit_core::api::ApiChange>>)> =
                r.seeds.iter().map(|id| (id.clone(), Some(r.api_changes.get(&id.to_string()).cloned().unwrap_or_default()))).collect();
            if changes.is_empty() {
                if json_out {
                    println!("[]");
                } else {
                    println!(" {} {}", st.dim("·"), st.dim(&format!("no component changed since {label}")));
                }
                return Ok(());
            }
            if !json_out {
                println!(" {}", st.dim(&format!("since {label}")));
            }
            return print_api_diff(changes, r.types, json_out, started);
        }
    }
    let ids = bit_core::api::select(&ws, pattern, unmodified)?;
    if ids.is_empty() {
        // --json is for machines: an empty list, never a sentence
        if json_out {
            println!("[]");
        } else {
            println!(" {} {}", st.dim("·"), st.dim("no new or modified components (bitx api -u shows all, or name them)"));
        }
        return Ok(());
    }
    if diff {
        return api_diff(&ws, &ids, syntax, json_out, started);
    }
    let apis = bit_core::api::workspace_api(&ws, &ids)?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&apis)?);
        return Ok(());
    }
    let width = terminal_size::terminal_size().map(|(w, _)| w.0 as usize).unwrap_or(100).clamp(60, 200);
    let fit = |s: &str, indent: usize| -> String {
        let max = width.saturating_sub(indent + 1);
        if s.chars().count() <= max { s.to_string() } else { format!("{}…", s.chars().take(max.saturating_sub(1)).collect::<String>()) }
    };
    let plural = |n: usize, w: &str| format!("{n} {w}{}", if n == 1 { "" } else { "s" });
    let section = |kind: &str| match kind {
        "function" => "Functions",
        "class" => "Classes",
        "variable" => "Constants & variables",
        "interface" => "Interfaces",
        "type" => "Types",
        "enum" => "Enums",
        "namespace" => "Namespaces",
        "asset" => "Assets",
        _ => "Re-exports",
    };
    for a in &apis {
        println!("\n {}  {}", st.bold(&a.id), st.dim(&format!("{} · {}", a.main_file, plural(a.items.len(), "public API"))));
        let mut last_kind = "";
        for item in &a.items {
            if item.kind != last_kind {
                println!("\n   {}", st.bold(section(&item.kind)));
                last_kind = &item.kind;
            }
            // a type or an interface is type-only by nature
            let tag = if item.type_only && !matches!(item.kind.as_str(), "type" | "interface") { st.dim("  type-only") } else { String::new() };
            if full {
                let mut lines = item.signature.lines();
                println!("     {}{tag}", st.cyan(lines.next().unwrap_or_default()));
                for l in lines {
                    println!("     {}", st.dim(l));
                }
                continue;
            }
            match item.kind.as_str() {
                "class" | "interface" if !item.members.is_empty() => {
                    // (inherited members are the class's API too - compared as such - but listed by their base, not here)
                    let inherited = item.members.iter().filter(|m| !m.internal && m.from.is_some()).count();
                    let public: Vec<&bit_core::api::ApiMember> = item.members.iter().filter(|m| !m.internal && m.from.is_none()).collect();
                    let internal = item.members.iter().filter(|m| m.internal && m.from.is_none()).count();
                    let count = |k: &str| public.iter().filter(|m| m.kind == k).count();
                    let mut stats = Vec::new();
                    for (k, w) in [("method", "method"), ("property", "property"), ("getter", "getter")] {
                        let n = count(k);
                        if n > 0 {
                            stats.push(if w == "property" && n != 1 { format!("{n} properties") } else { plural(n, w) });
                        }
                    }
                    if internal > 0 {
                        stats.push(format!("{internal} internal"));
                    }
                    if inherited > 0 {
                        stats.push(format!("{inherited} inherited"));
                    }
                    let head = item.summary.split_once(' ').map(|(_, rest)| rest).unwrap_or(&item.summary);
                    println!("     {}{tag}  {}", st.cyan(&fit(head, 6 + stats.join(" · ").len())), st.dim(&stats.join(" · ")));
                    for m in public {
                        let sig = match m.kind.as_str() {
                            "constructor" => {
                                let n = m.signature.matches(':').count();
                                if n > 3 { format!("constructor({n} params)") } else { m.signature.clone() }
                            }
                            _ => m.signature.clone(),
                        };
                        let sig = fit(&if m.is_static { format!("static {sig}") } else { sig }, 7);
                        // the name stands out, the rest of the signature recedes
                        let split = sig.find(|c: char| c == '(' || c == ':' || c == '<' || c == '?').unwrap_or(sig.len());
                        println!("       {}{}", st.bold(&sig[..split]), st.dim(&sig[split..]));
                    }
                }
                _ => {
                    // the section names the kind
                    let summary = ["type ", "interface ", "enum ", "class "].iter().find_map(|k| item.summary.strip_prefix(k)).unwrap_or(&item.summary);
                    // exported under another name (`export default X`, `export { X as Y }`): that name first
                    let summary = if item.name == "default" {
                        format!("default: {summary}")
                    } else if !summary.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '$').any(|w| w == item.name) {
                        format!("{}: {summary}", item.name)
                    } else {
                        summary.to_string()
                    };
                    let sig = fit(&summary, 5);
                    let split = sig.find(|c: char| c == '(' || c == ':' || c == '<' || c == '=' || c == '{').unwrap_or(sig.len());
                    println!("     {}{}{tag}", st.cyan(&sig[..split]), st.dim(&sig[split..]));
                }
            }
        }
        for (f, why) in &a.problems {
            println!("   {} {} {}", st.yellow("!"), f, st.dim(why));
        }
    }
    let exports: usize = apis.iter().map(|a| a.items.len()).sum();
    println!("\n {} {}  {}", st.green("✓"), st.bold(&plural(exports, "public API")), st.dim(&format!("{} · {:.0} ms", plural(apis.len(), "component"), started.elapsed().as_secs_f64() * 1000.0)));
    Ok(())
}

/// A directory removed when dropped (`bitx impact`'s temporary scope outside a workspace).
struct TempDir(std::path::PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `bitx impact [pattern]`: who uses what you're changing, by your scope, the rest of your organization,
/// other organizations, and per change (bit.cloud's lane impact panel, from the command line).
/// Printed width of a styled string (escape sequences don't take room).
fn visible_len(s: &str) -> usize {
    let mut n = 0;
    let mut esc = false;
    for c in s.chars() {
        match (esc, c) {
            (false, '\x1b') => esc = true,
            (true, 'm') => esc = false,
            (true, _) => {}
            (false, _) => n += 1,
        }
    }
    n
}

pub fn impact(pattern: Option<&str>, offline: bool, details: bool, json_out: bool, base: Option<&str>, repos: &[String], packages: &[String]) -> Result<()> {
    let st = Style::detect();
    // a repository that isn't a Bit workspace but has packages: measured as `bitx init` would see it, with nothing
    // written to the repository (its scope is a temporary one, removed after)
    let (ws, _unmanaged) = match workspace() {
        Ok(ws) => (ws, None),
        Err(e) => {
            let cwd = std::env::current_dir()?;
            let scope = TempDir(std::env::temp_dir().join(format!("bitx-impact-{}", std::process::id())));
            match Workspace::unmanaged(&cwd, &scope.0)? {
                Some(ws) => (ws, Some(scope)),
                None => return Err(e),
            }
        }
    };
    let started = std::time::Instant::now();
    let prog = crate::progress_view::Progress::start("impact");
    // a workspace from manifests whose packages were never versioned has no last version to compare with: its
    // changes are measured from where the branch left the default branch
    let default_base = base.is_none().then(|| default_base(&ws)).flatten();
    let r = match (base, &default_base) {
        (Some(b), _) => bit_core::impact::impact_base(&ws, b, pattern, offline),
        (None, Some((commit, label))) => bit_core::impact::impact_base(&ws, commit, pattern, offline).map(|mut r| {
            r.base = Some(label.clone());
            r
        }),
        (None, None) => bit_core::impact::impact(&ws, pattern, offline),
    };
    let r = match r {
        // --details: how each dependent reaches the change, from its own dependency graph
        Ok(mut r) if details && !offline => bit_core::impact::paths(&ws, &mut r).map(|_| r),
        other => other,
    };
    prog.finish();
    let mut r = r?;
    // --repo: what the changes do to each repository named (read, not installed)
    // --package: the same on a published package's tarball
    if !repos.is_empty() || !packages.is_empty() {
        let targets = bit_core::consumers::targets(&ws, &r.api_changes);
        r.consumers = repos.iter().map(|p| bit_core::consumers::check_repo(p, &targets)).collect();
        r.consumers.extend(packages.iter().map(|p| bit_core::consumers::check_package(&ws.root, p, &targets)));
    }
    if json_out {
        println!("{}", serde_json::to_string_pretty(&r)?);
        return Ok(());
    }
    if r.seeds.is_empty() {
        println!(" {} {}", st.dim("·"), st.dim("nothing changed (name components: bitx impact <pattern>)"));
        return Ok(());
    }
    let term = terminal_size::terminal_size().map(|(w, _)| w.0 as usize).unwrap_or(100).clamp(60, 160);
    let plural = |n: usize, w: &str| format!("{n} {w}{}", if n == 1 { "" } else { "s" });
    let top = if details { usize::MAX } else { 8 };
    let org = r.lane_scope.split_once('.').map(|(o, _)| o.to_string()).unwrap_or_else(|| r.lane_scope.clone());
    // `teambit.dot-cloud/bit-cloud` → `dot-cloud/bit-cloud`: the organization is in the section title
    let in_org = |id: &str| id.split('@').next().unwrap_or(id).strip_prefix(&format!("{org}.")).map(String::from).unwrap_or_else(|| id.split('@').next().unwrap_or(id).to_string());
    let in_scope = |id: &str| id.split('@').next().unwrap_or(id).split_once('/').map(|(_, n)| n.to_string()).unwrap_or_else(|| id.to_string());
    // like status's sections: TITLE count  hint
    let section = |title: &str, count: String, hint: String| {
        println!("\n {} {}{}", st.bold(&title.to_uppercase()), st.dim(&count), if hint.is_empty() { String::new() } else { format!("  {}", st.dim(&hint)) });
    };
    // status's bars: dim blocks, the section's biggest count fills 24
    let bar = |n: usize, max: usize| st.dim(&"█".repeat(((n * 24) / max.max(1)).max(1)));
    let name_w = |names: &mut dyn Iterator<Item = usize>| names.max().unwrap_or(10).min(term / 2);
    let fit = |s: &str, w: usize| if s.chars().count() <= w { format!("{s}{}", " ".repeat(w - s.chars().count())) } else { format!("{}…", s.chars().take(w - 1).collect::<String>()) };

    // header, like status
    let what = if r.seeds.len() == 1 { in_org(&r.seeds[0]) } else { plural(r.seeds.len(), "change") };
    let source = if r.remote && r.remote_error.is_none() { "bit.cloud + workspace" } else { "workspace only" };
    let head = format!(" {} {} {}", st.bold("bitx impact"), st.dim("·"), what);
    let right = format!("{source} · {:.1}s", started.elapsed().as_secs_f32());
    println!("{head}{}{}", " ".repeat(term.saturating_sub(visible_len(&head) + right.len() + 1)), st.dim(&right));
    // the summary line: total, then where
    let others: usize = r.accounts.iter().map(|a| a.count).sum();
    let across: usize = r.scopes.iter().map(|s| s.count).sum();
    let mut chips = vec![format!("{} {}", st.bold(&r.total.to_string()), if r.total == 1 { "component uses it" } else if r.seeds.len() == 1 { "components use it" } else { "components use them" })];
    if !r.components.is_empty() {
        chips.push(format!("{} in {}", st.bold(&r.components.len().to_string()), r.lane_scope));
    }
    if across > 0 {
        chips.push(format!("{} across {org} ({})", st.bold(&across.to_string()), plural(r.scopes.len(), "scope")));
    }
    if others > 0 {
        chips.push(format!("{} in {}", st.bold(&others.to_string()), plural(r.accounts.len(), "other organization")));
    }
    println!("\n {}", chips.join(&st.dim("   ·   ")));
    // the changes' own dependents among themselves: changing together, so checked together
    let within_n: usize = r.within.values().map(|v| v.len()).sum();
    if r.total == 0 {
        println!("\n {}", st.dim(if within_n > 0 { "nothing outside these changes uses them, but they use each other (below)" } else { "nothing outside these changes uses them" }));
    }

    // --base: what changed in each component's public API since the revision (removed first: what can break callers)
    // (without --base: the modified components' changes since their own last versions)
    if r.base.is_some() || !r.api_changes.is_empty() {
        let n: usize = r.api_changes.values().map(Vec::len).sum();
        // (one with exports left to inference that weren't compared isn't known to be unchanged)
        let uncompared = r.types.as_ref().map(|t| &t.uncompared);
        let unchanged = r.seeds.iter().filter(|s| !r.api_changes.contains_key(*s) && !uncompared.is_some_and(|u| u.contains_key(*s))).count();
        let since = r.base.clone().unwrap_or_else(|| "the last version".into());
        let unchanged_note = if unchanged > 0 && r.base.is_some() { format!(" · {} with no public API change", plural(unchanged, "component")) } else { String::new() };
        section("api changes", n.to_string(), format!("since {since}{unchanged_note}"));
        for (id, changes) in &r.api_changes {
            // the component's verdict: its worst change and the version bump it calls for
            let verdict = match bit_core::api::bump(changes) {
                "major" => st.red("breaking · major"),
                "review" => st.yellow("review · major if it breaks callers, else minor"),
                "minor" => st.green("feature · minor"),
                _ => st.dim("compatible · patch"),
            };
            println!("   {}  {}", st.cyan(&in_org(id)), verdict);
            // what can break consumers first
            let mut sorted: Vec<&bit_core::api::ApiChange> = changes.iter().collect();
            sorted.sort_by(|a, b| bit_core::api::verdict_rank(&b.verdict).cmp(&bit_core::api::verdict_rank(&a.verdict)).then(a.name.cmp(&b.name)));
            let tag = |c: &bit_core::api::ApiChange| {
                let reason = c.reason.as_deref().map(|r| format!(" · {r}")).unwrap_or_default();
                match c.verdict.as_str() {
                    bit_core::api::BREAKING => format!("{}{}", st.red("breaking"), st.dim(&reason)),
                    bit_core::api::REVIEW => format!("{}{}", st.yellow("review"), st.dim(&reason)),
                    bit_core::api::FEATURE => format!("{}{}", st.green("feature"), st.dim(&reason)),
                    bit_core::api::INTERNAL => format!("{}{}", st.dim("internal"), st.dim(&reason)),
                    _ => format!("{}{}", st.dim("compatible"), st.dim(&reason)),
                }
            };
            for c in sorted.iter().take(if details { usize::MAX } else { 12 }) {
                let line = |s: &Option<String>| fit(&s.as_deref().unwrap_or_default().replace('\n', " "), (term / 2).max(30));
                match c.change.as_str() {
                    "removed" => println!("     {} {}  {}  {}", st.red("−"), c.name, tag(c), st.dim(&line(&c.before))),
                    "changed" => println!("     {} {}  {}\n         {}\n         {}", st.yellow("~"), c.name, tag(c), st.dim(&line(&c.before)), line(&c.after)),
                    _ => println!("     {} {}  {}", st.green("+"), c.name, tag(c)),
                }
            }
            if !details && changes.len() > 12 {
                println!("     {}", st.dim(&format!("+{} more · bitx impact{} --details", changes.len() - 12, r.base.as_ref().map(|b| format!(" --base {b}")).unwrap_or_default())));
            }
        }
        // what the verdicts rest on
        let reviews = r.api_changes.values().flatten().filter(|c| c.verdict == bit_core::api::REVIEW).count();
        match &r.types {
            Some(t) if t.ran && t.refined == 0 && reviews == 0 => println!("   {}", st.dim(&format!("types checked by the workspace's TypeScript {}", t.version))),
            Some(t) if t.ran => println!("   {}", st.dim(&format!("type changes judged by the workspace's TypeScript {} · {}{}", t.version, plural(t.refined, "verdict"), if reviews > 0 { format!(" · {reviews} left to review") } else { String::new() }))),
            Some(t) if reviews > 0 => println!("   {}", st.dim(&format!("{} left to review: syntax only{}", plural(reviews, "type change"), t.skipped.as_deref().map(|w| format!(" ({})", typescript_why(w))).unwrap_or_default()))),
            _ => {}
        }
    }
    if let Some(n) = r.types.as_ref().and_then(|t| uncompared_note(&st, t)) {
        println!("\n {n}");
    }
    for (id, why) in r.types.iter().flat_map(|t| t.partial.iter()) {
        println!("\n {} {}", st.yellow("⚠"), format!("{id}: API {} - {why}", bit_core::api::NOT_FULLY_ANALYSED));
    }
    // --repo: each repository named, and where the changes reach its code
    for c in &r.consumers {
        let breaks: Vec<&bit_core::consumers::Use> = c.uses.iter().filter(|u| u.verdict == "breaks").collect();
        let reviews = c.uses.iter().filter(|u| u.verdict == "review").count();
        let files_of = |v: &str| c.uses.iter().filter(|u| u.verdict == v).map(|u| u.file.as_str()).collect::<std::collections::BTreeSet<_>>().len();
        let to_review = if reviews > 0 { format!(" · {} to review", plural(reviews, "use")) } else { String::new() };
        let verdict = match c.verdict() {
            "breaks" => st.red(&format!("breaks · {} of what changed, in {}{to_review}", plural(breaks.len(), "use"), plural(files_of("breaks"), "file"))),
            "review" => st.yellow(&format!("review · {} to check, in {}", plural(reviews, "use"), plural(files_of("review"), "file"))),
            "unknown" => st.yellow("unknown"),
            _ if c.files_using == 0 => st.dim("doesn't import what changed"),
            _ => st.green("safe"),
        };
        let safe = if c.files_safe > 0 { st.dim(&format!(" · {} {} the packages safely", if c.uses.is_empty() { plural(c.files_safe, "file") } else { format!("{} other file{}", c.files_safe, if c.files_safe == 1 { "" } else { "s" }) }, if c.files_safe == 1 { "uses" } else { "use" })) } else { String::new() };
        section(&c.kind, String::new(), c.target.clone());
        println!("   {verdict}{safe}");
        if let Some(e) = &c.error {
            println!("   {} {e}", st.yellow("⚠"));
        }
        // one line per file and change, with every line it's on (`pay.ts:1,3`; a long list cut short)
        let mut grouped: Vec<(Vec<usize>, &bit_core::consumers::Use)> = Vec::new();
        for u in &c.uses {
            match grouped.iter_mut().find(|(_, g)| g.file == u.file && g.export == u.export && g.verdict == u.verdict && g.note == u.note) {
                Some(g) => g.0.push(u.line),
                None => grouped.push((vec![u.line], u)),
            }
        }
        let at = |lines: &[usize], file: &str| {
            let shown: Vec<String> = lines.iter().take(4).map(|l| l.to_string()).collect();
            let more = if lines.len() > 4 && !details { format!(" +{}", lines.len() - 4) } else { String::new() };
            let all: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
            format!("{file}:{}{more}", if details { all.join(",") } else { shown.join(",") })
        };
        let shown = if details { usize::MAX } else { 12 };
        let w = grouped.iter().take(shown).map(|(l, u)| at(l, &u.file).len()).max().unwrap_or(0);
        for (lines, u) in grouped.iter().take(shown) {
            let mark = if u.verdict == "breaks" { st.red("✖") } else { st.yellow("?") };
            println!("   {mark} {}  {}  {}", fit(&at(lines, &u.file), w), u.export, st.dim(&u.note));
        }
        if grouped.len() > shown {
            println!("   {}", st.dim(&format!("+{} more · --details", grouped.len() - shown)));
        }
        if !c.unreadable.is_empty() {
            println!("   {}", st.dim(&format!("{} couldn't be parsed: {}", plural(c.unreadable.len(), "file"), c.unreadable.iter().take(3).cloned().collect::<Vec<_>>().join(", "))));
        }
    }

    // your scope
    if !r.components.is_empty() {
        section(&format!("in {}", r.lane_scope), r.components.len().to_string(), "your scope".into());
        for c in r.components.iter().take(top) {
            println!("   {}", st.cyan(&in_scope(c)));
        }
        if r.components.len() > top {
            println!("   {}", st.dim(&format!("+{} more", r.components.len() - top)));
        }
    }
    // the rest of the organization, by scope
    if !r.scopes.is_empty() {
        section(&format!("across {org}"), across.to_string(), format!("in {}", plural(r.scopes.len(), "scope")));
        let max = r.scopes.first().map(|s| s.count).unwrap_or(1);
        let w = name_w(&mut r.scopes.iter().take(top).map(|s| in_org(&s.id).len()));
        for s in r.scopes.iter().take(top) {
            println!("   {} {} {}", fit(&in_org(&s.id), w), bar(s.count, max), s.count);
            if details {
                let mut names: Vec<String> = s.component_ids.iter().map(|i| in_scope(i)).collect();
                names.sort();
                for n in names {
                    println!("     {}", st.dim(&n));
                }
            }
        }
        if r.scopes.len() > top {
            println!("   {}", st.dim(&format!("+{} more scopes · bitx impact --details", r.scopes.len() - top)));
        }
    }
    // other organizations
    if !r.accounts.is_empty() {
        section("other organizations", others.to_string(), plural(r.accounts.len(), "organization"));
        let max = r.accounts.first().map(|a| a.count).unwrap_or(1);
        let w = name_w(&mut r.accounts.iter().take(top).map(|a| a.id.len()));
        for a in r.accounts.iter().take(top) {
            println!("   {} {} {}", fit(&a.id, w), bar(a.count, max), a.count);
            if details {
                let mut names: Vec<String> = a.component_ids.iter().map(|i| i.split('@').next().unwrap_or(i).to_string()).collect();
                names.sort();
                for n in names {
                    println!("     {}", st.dim(&n));
                }
            }
        }
    }

    // each dependent and how it reaches `change`: dependent → … → change, direct users first
    let paths_to = |c: &bit_core::impact::ChangeImpact, indent: &str| {
        let mut lines: Vec<(usize, String)> = c
            .component_ids
            .iter()
            .map(|id| {
                let bare = id.split('@').next().unwrap_or(id).to_string();
                match r.paths.get(&bare) {
                    Some(p) if p.last() == Some(&c.component_id) => {
                        let hops: Vec<String> = p.iter().map(|n| in_org(n)).collect();
                        (p.len(), format!("{}{}", hops[0], st.dim(&format!(" → {}", hops[1..].join(" → ")))))
                    }
                    Some(p) => (usize::MAX, format!("{}{}", in_org(&bare), st.dim(&format!("  (through {})", in_org(p.last().unwrap()))))),
                    None => (usize::MAX - 1, in_org(&bare)),
                }
            })
            .collect();
        lines.sort();
        for (_, l) in lines {
            println!("{indent}{l}");
        }
    };
    if r.seeds.len() == 1 {
        if details && !r.changes.is_empty() {
            section("how they depend on it", String::new(), "→ depends on".into());
            paths_to(&r.changes[0], "   ");
        }
    } else if !r.changes.is_empty() || !r.seeds.is_empty() {
        let quiet = r.seeds.len().saturating_sub(r.changes.len());
        section("your changes", r.seeds.len().to_string(), format!("components using each{}", if quiet > 0 { format!(" · {quiet} not used outside these changes") } else { String::new() }));
        let max = r.changes.first().map(|c| c.count).unwrap_or(1);
        let w = name_w(&mut r.changes.iter().take(top).map(|c| in_org(&c.component_id).len()));
        for c in r.changes.iter().take(top) {
            println!("   {} {} {} {}", fit(&in_org(&c.component_id), w), bar(c.count, max), c.count, st.dim(&format!("in {}", plural(c.scope_count, "scope"))));
            if details {
                paths_to(c, "     ");
            }
        }
        if r.changes.len() > top {
            println!("   {}", st.dim(&format!("+{} more · bitx impact --details", r.changes.len() - top)));
        }
    }
    if within_n > 0 {
        section("within your changes", within_n.to_string(), "changing together · check them together".into());
        let w = name_w(&mut r.within.keys().take(top).map(|c| in_org(c).len()));
        for (c, users) in r.within.iter().take(top) {
            let mut names: Vec<String> = users.iter().map(|u| in_org(u)).collect();
            names.sort();
            println!("   {} {}", fit(&in_org(c), w), st.dim(&format!("used by {}", names.join(", "))));
        }
        if r.within.len() > top {
            println!("   {}", st.dim(&format!("+{} more · bitx impact --json", r.within.len() - top)));
        }
    }
    if r.public_only && r.remote_error.is_none() {
        println!("\n {} {}", st.yellow("!"), st.dim("not logged in to bit.cloud: private scopes aren't included (bit login)"));
    }
    if let Some(e) = &r.remote_error {
        println!("\n {} {}", st.yellow("!"), st.dim(&format!("bit.cloud wasn't reached ({e}): workspace dependents only")));
    }
    println!();
    Ok(())
}

/// `bitx api --diff`: each component's API changes since its current version.
fn api_diff(ws: &Workspace, ids: &[ComponentId], syntax: bool, json_out: bool, started: std::time::Instant) -> Result<()> {
    // (the TypeScript pass takes seconds on a large workspace: a spinner and its phase, not a silent wait)
    let prog = (!json_out).then(|| crate::progress_view::Progress::start("api"));
    let mut changes = bit_core::api::workspace_changes(ws, ids)?;
    // the type changes syntax can't judge, judged by the workspace's own TypeScript
    let types = if syntax { bit_core::api::TypesPass { skipped: Some("--syntax".into()), ..Default::default() } } else { bit_core::api::refine_with_typescript(ws, &mut changes) };
    if let Some(p) = prog {
        p.finish();
    }
    print_api_diff(changes, types, json_out, started)
}

/// `api --diff`'s output: each component's changes and verdict, what the verdicts rest on, and the totals
fn print_api_diff(changes: Vec<(ComponentId, Option<Vec<bit_core::api::ApiChange>>)>, types: bit_core::api::TypesPass, json_out: bool, started: std::time::Instant) -> Result<()> {
    let st = Style::detect();
    if json_out {
        let v: Vec<serde_json::Value> = changes.iter().map(|(id, c)| serde_json::json!({ "id": id.to_string(), "new": c.is_none(), "bump": c.as_deref().map(bit_core::api::bump), "changes": c })).collect();
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    let width = terminal_size::terminal_size().map(|(w, _)| w.0 as usize).unwrap_or(100).clamp(60, 200);
    let fit = |s: &str, indent: usize| {
        let s = bit_core::api::one_line(s);
        let max = width.saturating_sub(indent + 1);
        if s.chars().count() <= max { s } else { format!("{}…", s.chars().take(max.saturating_sub(1)).collect::<String>()) }
    };
    let plural = |n: usize, w: &str| format!("{n} {w}{}", if n == 1 { "" } else { "s" });
    let (mut with, mut total) = (0, 0);
    for (id, c) in &changes {
        match c {
            None => println!("\n {}  {}", st.bold(&id.to_string()), st.dim("new component · bitx api for its exports")),
            Some(c) if c.is_empty() => {}
            Some(c) => {
                with += 1;
                total += c.len();
                // the component's verdict: its worst change, and the version bump it calls for
                let verdict = match bit_core::api::bump(c) {
                    "major" => st.red("breaking · major"),
                    "review" => st.yellow("review · major if it breaks callers, else minor"),
                    "minor" => st.green("feature · minor"),
                    _ => st.dim("compatible · patch"),
                };
                println!("\n {}  {} {}", st.bold(&id.to_string()), st.dim(&format!("{} ·", plural(c.len(), "api change"))), verdict);
                for ch in c {
                    // the reason, where the symbol doesn't say it: a signature change, or an addition that isn't a plain feature
                    let note = || {
                        let obvious = matches!((ch.change.as_str(), ch.verdict.as_str()), ("added", bit_core::api::FEATURE) | ("removed", bit_core::api::BREAKING));
                        if let (false, Some(r)) = (obvious, &ch.reason) {
                            let tag = match ch.verdict.as_str() {
                                bit_core::api::BREAKING => st.red("breaking"),
                                bit_core::api::REVIEW => st.yellow("review"),
                                bit_core::api::FEATURE => st.green("feature"),
                                bit_core::api::INTERNAL => st.dim("internal"),
                                _ => st.dim("compatible"),
                            };
                            println!("     {} {}", tag, st.dim(&format!("· {r}")));
                        }
                    };
                    match ch.change.as_str() {
                        "added" => println!("   {} {}", st.green("+"), st.green(&fit(&member_text(&ch.name, ch.after.as_deref()), 5))),
                        "removed" => println!("   {} {}", st.red("−"), st.red(&fit(&member_text(&ch.name, ch.before.as_deref()), 5))),
                        _ => {
                            // what differs: the parameters/fields added and removed, else the two signatures
                            let (before, after) = (ch.before.as_deref().unwrap_or(""), ch.after.as_deref().unwrap_or(""));
                            let (added, removed) = signature_delta(before, after);
                            if !added.is_empty() || !removed.is_empty() {
                                // as many pieces as fit on the line, then a count
                                let pieces: Vec<(bool, &String)> = added.iter().map(|a| (true, a)).chain(removed.iter().map(|r| (false, r))).collect();
                                let mut used = 6 + ch.name.chars().count();
                                let mut shown = Vec::new();
                                for (i, (is_add, p)) in pieces.iter().enumerate() {
                                    let text = format!("{} {p}", if *is_add { "+" } else { "−" });
                                    let rest = pieces.len() - i;
                                    if used + text.chars().count() + 2 > width.saturating_sub(if rest > 1 { 10 } else { 0 }) && !shown.is_empty() {
                                        shown.push(st.dim(&format!("+{rest} more")));
                                        break;
                                    }
                                    used += text.chars().count() + 2;
                                    shown.push(if *is_add { st.green(&text) } else { st.red(&text) });
                                }
                                println!("   {} {}  {}", st.yellow("~"), st.bold(&ch.name), shown.join("  "));
                            } else {
                                println!("   {} {}", st.yellow("~"), fit(after, 5));
                                println!("     {}", st.dim(&format!("was {}", fit(before, 9))));
                            }
                        }
                    }
                    note();
                }
            }
        }
    }
    let unchanged = changes.iter().filter(|(_, c)| c.as_ref().is_some_and(|c| c.is_empty())).count();
    let tail = if unchanged > 0 { format!(" · {} with no api change", plural(unchanged, "component")) } else { String::new() };
    // what the verdicts rest on
    let reviews = changes.iter().filter_map(|(_, c)| c.as_ref()).flatten().filter(|c| c.verdict == bit_core::api::REVIEW).count();
    if types.ran && types.refined == 0 && reviews == 0 {
        println!("\n {}", st.dim(&format!("types checked by the workspace's TypeScript {}", types.version)));
    } else if types.ran {
        println!("\n {}", st.dim(&format!("type changes judged by the workspace's TypeScript {} · {}{}", types.version, plural(types.refined, "verdict"), if reviews > 0 { format!(" · {reviews} left to review") } else { String::new() })));
    } else if let (Some(why), true) = (&types.skipped, reviews > 0) {
        println!("\n {}", st.dim(&format!("{} left to review: syntax only ({})", if reviews == 1 { "1 type change".to_string() } else { format!("{reviews} type changes") }, typescript_why(why))));
    }
    if let Some(n) = uncompared_note(&st, &types) {
        println!("\n {n}");
    }
    if total == 0 {
        println!(" {} {}  {}", st.green("✓"), st.bold("no api changes"), st.dim(&format!("{}{tail} · {:.0} ms", plural(changes.len(), "component"), started.elapsed().as_secs_f64() * 1000.0)));
    } else {
        println!("\n {} {}  {}", st.yellow("◇"), st.bold(&format!("{} in {}", plural(total, "api change"), plural(with, "component"))), st.dim(&format!("{tail} · {:.0} ms", started.elapsed().as_secs_f64() * 1000.0).trim_start_matches(" · ")));
    }
    Ok(())
}

/// An added or removed export or member as a line: a member with its owner (`Options.legacyMode?: boolean`), so
/// the line says where it was.
fn member_text(name: &str, signature: Option<&str>) -> String {
    let sig = signature.unwrap_or(name);
    match name.split_once('.') {
        Some((owner, _)) if !sig.starts_with(owner) => format!("{owner}.{}", sig.trim_start_matches("readonly ")),
        _ => sig.to_string(),
    }
}

/// The parts of a signature (parameters, fields, members) added and removed between two versions:
/// `f(a: A, b: B)` → `f(a: A, c: C)` is `+ c: C`, `− b: B`. Empty when the change isn't in a list.
fn signature_delta(before: &str, after: &str) -> (Vec<String>, Vec<String>) {
    // the smallest pieces: split at every bracket, comma, semicolon, union and intersection, at any depth
    let parts = |s: &str| -> Vec<String> {
        let s = bit_core::api::one_line(s).replace(" & ", "\u{0}");
        s.split(|c: char| matches!(c, '(' | ')' | '{' | '}' | '[' | ']' | '<' | '>' | ',' | ';' | '\u{0}'))
            .map(|p| p.trim().trim_start_matches(':').trim_start_matches("=>").trim().to_string())
            .filter(|p| !p.is_empty() && p != "..." && p != "=")
            .collect()
    };
    let (b, a) = (parts(before), parts(after));
    let added: Vec<String> = a.iter().filter(|p| !b.contains(p)).cloned().collect();
    let removed: Vec<String> = b.iter().filter(|p| !a.contains(p)).cloned().collect();
    (added, removed)
}

/// The exports left to inference that weren't compared: a change behind them can't be seen, so it's said
/// (`⚠ 2 exports with inferred types not compared: acme/lib (total, sum) · the workspace isn't installed`)
pub(crate) fn uncompared_note(st: &Style, t: &bit_core::api::TypesPass) -> Option<String> {
    let n: usize = t.uncompared.values().map(Vec::len).sum();
    if n == 0 {
        return None;
    }
    let list: Vec<String> = t
        .uncompared
        .iter()
        .take(3)
        .map(|(id, names)| {
            let shown: Vec<&str> = names.iter().take(4).map(String::as_str).collect();
            let more = if names.len() > shown.len() { format!(" +{}", names.len() - shown.len()) } else { String::new() };
            format!("{id} ({}{more})", shown.join(", "))
        })
        .collect();
    let more = if t.uncompared.len() > 3 { format!(" +{} more", t.uncompared.len() - 3) } else { String::new() };
    let why = match (&t.skipped, t.ran) {
        (_, true) => "TypeScript couldn't resolve them".to_string(),
        (Some(w), _) => typescript_why(w),
        (None, _) => "TypeScript didn't run".into(),
    };
    Some(format!(
        "{} {}  {}",
        st.yellow("⚠"),
        format!("{n} export{} with inferred types not compared: {}{more}", if n == 1 { "" } else { "s" }, list.join(", ")),
        st.dim(&format!("{why} · annotate their types, or install the workspace for TypeScript to compare them"))
    ))
}

/// `bitx impact` without `--base` in a manifest workspace none of whose packages has a version yet: the merge-base
/// with the default branch (`origin/HEAD`, else `origin/main`, `main`, `origin/master`, `master`), and how to say it
fn default_base(ws: &bit_core::workspace::Workspace) -> Option<(String, String)> {
    if !ws.is_manifest_mode() {
        return None;
    }
    let bitmap = ws.bitmap().ok()?;
    if bitmap.entries.iter().any(|e| !e.is_new()) {
        return None;
    }
    let git = |args: &[&str]| -> Option<String> {
        let o = std::process::Command::new("git").arg("-C").arg(&ws.root).args(args).output().ok()?;
        o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string()).filter(|s| !s.is_empty())
    };
    let head_ref = git(&["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"]);
    let branch = head_ref.into_iter().chain(["origin/main", "main", "origin/master", "master"].map(String::from)).find(|b| git(&["rev-parse", "--verify", "--quiet", &format!("{b}^{{commit}}")]).is_some())?;
    let commit = git(&["merge-base", "HEAD", &branch])?;
    Some((commit, branch))
}

/// Why the TypeScript pass didn't run, in a reader's terms: the worker's own error (a Node stack, `ENOENT … lstat`)
/// says the workspace has no TypeScript, which is all that needs saying
pub(crate) fn typescript_why(w: &str) -> String {
    let lower = w.to_lowercase();
    if lower.contains("typescript isn't installed") || lower.contains("cannot find module 'typescript'") {
        "TypeScript isn't installed in the workspace".into()
    } else if lower.contains("node isn't installed") {
        "Node.js isn't installed".into()
    } else {
        w.lines().next().unwrap_or(w).to_string()
    }
}
