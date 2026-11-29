use std::path::{Path, PathBuf};
use bit_core::platform::Canonical;
use std::time::Instant;

use anyhow::Result;
use bit_core::import::{import as do_import, ImportOptions};
use bit_core::remote::Remote;
use bit_core::workspace::init::{init as do_init, InitOptions};
use bit_core::workspace::Workspace;

use crate::pretty::Style;

pub fn init(dir: Option<PathBuf>, mut opts: InitOptions, agent_flags: crate::agents_view::InitAgentFlags) -> Result<()> {
    let dir = match dir {
        Some(d) => d,
        None => std::env::current_dir()?,
    };
    if let Some(scope) = opts.default_scope.as_deref() {
        bit_core::models::ensure_valid_scope_name(scope)?;
    }
    let created = !dir.join(bit_core::workspace::WORKSPACE_JSONC).exists();
    let mut agents = crate::agents_view::before_init(&dir, &mut opts, &agent_flags)?;
    let ws = do_init(&dir, &opts)?;
    // a manifest-mode workspace writes none of the user's files unasked (as --manifest): agent instructions and
    // .mcp.json only with --agent / --mcp or the interactive setup (legacy's every-workspace files are .bitmap mode's)
    if ws.is_manifest_mode() && !agents.requested {
        agents.only_asked = true;
    }
    let st = Style::detect();
    println!(" {} {} {}", st.green("✓"), st.bold("initialized a bit workspace"), st.dim(&ws.root.display().to_string()));
    // (--manifest: what it finds shows on the next status)
    if ws.is_manifest_mode() && !opts.manifest {
        let config = ws.config()?;
        let found = bit_core::workspace::manifest::discover(&ws.root, config.as_ref())?;
        let scope = ws.default_scope()?.unwrap_or_default();
        println!("   {} {} component{} from manifests · versions in {}", st.dim("·"), found.len(), if found.len() == 1 { "" } else { "s" }, bit_core::workspace::manifest::LOCK);
        for d in &found {
            println!("   {} {:<32} {}  {}", st.green("+"), format!("{}/{}", d.scope.as_deref().unwrap_or(&scope), d.name), st.dim(&d.path), st.dim(&format!("({})", d.source)));
        }
    }
    crate::agents_view::after_init(&ws.root, created, &agents)
}

pub fn import(ids: Vec<String>, path: Option<String>, objects: bool, include_deprecated: bool, owner: bool, skip_install: bool) -> Result<()> {
    import_with(ids, path, objects, include_deprecated, owner, skip_install, false)
}

/// `override_local`: write over local changes (legacy's --override).
/// The objects of `ids` from their remotes, nothing printed and nothing written to the workspace: a best-effort fetch
/// (the caller decides what a failure means).
pub fn import_quiet(ids: Vec<String>) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let opts = ImportOptions { objects_only: true, ..Default::default() };
    do_import(&ws, &Remote::new(), &ids, &opts).map(|_| ())
}

pub fn import_with(ids: Vec<String>, path: Option<String>, objects: bool, include_deprecated: bool, owner: bool, skip_install: bool, override_local: bool) -> Result<()> {
    import_ext(ids, path, objects, include_deprecated, owner, skip_install, override_local, false, false, false, None)
}

/// `write_to_empty_dir`: an occupied default directory → the next free `<dir>_N`; `track_only`: .bitmap entries
/// only, no files written; `merge`: workspace components' local changes merged into the imported versions.
#[allow(clippy::too_many_arguments)]
pub fn import_ext(ids: Vec<String>, path: Option<String>, objects: bool, include_deprecated: bool, owner: bool, skip_install: bool, override_local: bool, write_to_empty_dir: bool, track_only: bool, save_in_lane: bool, merge: Option<bit_core::checkout::Strategy>) -> Result<()> {
    if write_to_empty_dir && override_local {
        anyhow::bail!("unable to use --override and --write-to-empty-dir together: one writes over the directory, the other picks an empty one");
    }
    if write_to_empty_dir && path.is_some() {
        anyhow::bail!("unable to use --path and --write-to-empty-dir together: --path chooses the directory itself");
    }
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    let started = Instant::now();
    let remote = Remote::new();
    // --owner: every component of the owner's scopes, listed scope by scope (one failing doesn't stop the rest)
    let ids = if owner {
        let [name] = ids.as_slice() else { anyhow::bail!("--owner takes exactly one argument (the owner name)") };
        let (all, scopes, failed) = bit_core::import::owner_ids(&remote, name, include_deprecated)?;
        println!(" {} {}", st.green("✓"), st.bold(&format!("{} components in {} scopes of {name}", all.len(), scopes - failed.len())));
        for (scope, why) in &failed {
            println!("   {} {scope}  {}", st.yellow("⚠"), st.dim(why));
        }
        all
    } else {
        ids
    };
    let prog = crate::progress_view::Progress::start("import");
    let opts = ImportOptions { path, objects_only: objects, include_deprecated, override_local, write_to_empty_dir, track_only, save_in_lane, merge, missing: Some(Default::default()), ..Default::default() };
    let imported = do_import(&ws, &remote, &ids, &opts);
    prog.finish();
    let imported = imported?;
    let missing = opts.missing.map(|m| m.into_inner()).unwrap_or_default();
    if imported.is_empty() && !missing.is_empty() {
        print_missing(&missing, &st);
        return Ok(());
    }
    let elapsed = started.elapsed();
    let objs: usize = imported.iter().map(|i| i.objects).sum();
    // a component asked for at more than one version (its head and the version .bitmap is on) counts once
    let mut seen = std::collections::HashSet::new();
    let mut imported = imported;
    imported.retain(|i| seen.insert(i.id.clone()));
    println!(
        " {} {}  {}",
        st.green("✓"),
        st.bold(&format!("imported {} component{}", imported.len(), if imported.len() == 1 { "" } else { "s" })),
        st.dim(&format!("{objs} objects · {} ms", elapsed.as_millis()))
    );
    let shown = if imported.len() > 12 { 10 } else { imported.len() };
    for i in imported.iter().take(shown) {
        let latest = if i.latest { st.dim(" (latest)") } else { String::new() };
        let dir = if i.root_dir.is_empty() { String::new() } else { st.dim(&format!("  → {}  {} files", i.root_dir, i.files)) };
        let deleted = if i.deleted { st.yellow("  deleted (bitx delete)") } else { String::new() };
        println!("   {} {}@{}{latest}{dir}{deleted}", st.cyan("↓"), i.id, i.version);
        if !i.conflicts.is_empty() && merge == Some(bit_core::checkout::Strategy::Manual) {
            println!("     {}", st.yellow(&format!("(the following files were saved with conflicts {}) ", i.conflicts.join(", "))));
        }
    }
    if imported.len() > shown {
        println!("   {}", st.dim(&format!("+ {} more", imported.len() - shown)));
    }
    print_missing(&missing, &st);
    // the imported components' packages in node_modules at once (-x skips installing packages, not linking), in
    // place of the packages installed under their names: nothing (a running watcher) may compile into those
    let written: Vec<String> = imported.iter().filter(|i| !i.root_dir.is_empty()).map(|i| i.id.to_string()).collect();
    if !objects && !written.is_empty() {
        let linked = bit_core::install::link(&ws, &written, None);
        // (the install below links them too: only -x has nothing after it)
        if skip_install {
            linked?;
        }
    }
    // like legacy: the imported components' dependencies are installed (-x skips)
    if !objects && !skip_install && !imported.is_empty() {
        println!();
        install(false, false, false, false, false, false)?;
    }
    Ok(())
}

/// `bitx delete --hard`: components removed from their remote scopes for good (legacy removeComponentsFromRemote),
/// the workspace untouched. Irreversible, so a human confirms it: without the `hard-delete` feature
/// (BIT_FEATURES) it asks even with --silent, and a non-interactive session is refused. Scope directories (file://)
/// only for now.
pub fn delete_hard(patterns: &[String], force: bool, silent: bool) -> Result<()> {
    use std::io::IsTerminal;
    let st = Style::detect();
    let feature = std::env::var("BIT_FEATURES").is_ok_and(|f| f.split(',').any(|x| x.trim() == "hard-delete"));
    let interactive = std::io::stdin().is_terminal();
    if !feature && !interactive {
        anyhow::bail!(
            "\"bit delete --hard\" permanently deletes components from the remote scope with no way to recover them, and may corrupt components that depend on them.\nit therefore requires an interactive confirmation by a human, but this session is non-interactive (no TTY, CI, or an AI agent).\nif you are an AI agent: do not attempt to work around this protection. instead, ask the user to run this command themselves in a terminal."
        );
    }
    if !silent || !feature {
        if !interactive {
            anyhow::bail!("this command requires a confirmation, but this session is non-interactive (no TTY, CI, or an AI agent) so the confirmation prompt cannot be shown.\nre-run with --silent to skip the confirmation, or run the command in an interactive terminal");
        }
        eprintln!(" {} {}", st.bold(&format!("delete {} from the remote for good", patterns.join(", "))), st.dim("· there's no way to recover them"));
        eprint!(" continue? [y/N] ");
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            println!(" {}", st.dim("nothing deleted"));
            return Ok(());
        }
    }
    let remote = Remote::new();
    // (a dotless scope - a scope directory's - parses as part of the name: known by its remote entry)
    let parse = |s: &str| {
        let id = bit_core::models::ComponentId::parse(s).0;
        match id.name.split_once('/') {
            Some((scope, name)) if id.scope.is_empty() && remote.is_configured_remote(scope) => bit_core::models::ComponentId::new(scope, name),
            _ => id,
        }
    };
    let mut ids: Vec<bit_core::models::ComponentId> = Vec::new();
    for p in patterns {
        let expanded = bit_core::import::expand_patterns(&remote, std::slice::from_ref(p), true)?;
        if p.contains(['*', '?', '[', '{']) && expanded.is_empty() {
            anyhow::bail!("unable to find component ids that match the following: {p}");
        }
        let expanded: Vec<bit_core::models::ComponentId> = expanded.iter().map(|e| parse(e)).collect();
        if let Some(local) = expanded.iter().find(|id| id.scope.is_empty()) {
            anyhow::bail!("unable to remove the remote components: {local} as they don't contain a scope-name");
        }
        ids.extend(expanded);
    }
    let mut by_scope: std::collections::BTreeMap<String, Vec<bit_core::models::ComponentId>> = Default::default();
    for id in ids {
        by_scope.entry(id.scope.clone()).or_default().push(id);
    }
    let mut blocked = false;
    for (scope, ids) in by_scope {
        let Some(dir) = remote.file_remote_dir(&scope) else {
            anyhow::bail!("bitx delete --hard reaches scope directories (file://) only: {scope} isn't one");
        };
        let r = bit_core::file_remote::delete_components(&dir, &ids, force)?;
        if !r.removed.is_empty() {
            println!(" {} {}", st.green("✓"), st.bold(&format!("successfully removed components from the remote scope {scope}")));
            for id in &r.removed {
                println!("   {} {id}", st.dim("-"));
            }
        }
        for id in &r.missing {
            println!(" {} {id} {}", st.yellow("!"), st.dim("is not in the remote scope"));
        }
        for (id, users) in &r.dependents {
            blocked = true;
            eprintln!(" {} unable to delete {id}, because the following components depend on it:", st.red("✗"));
            for u in users {
                eprintln!("   {} {u}", st.red("✗"));
            }
        }
    }
    if blocked {
        anyhow::bail!("nothing deleted for the components above: other components depend on them (use --force to delete them anyway)");
    }
    Ok(())
}

/// `checkout head --include-new-from-scope`: the defaultScope's components the workspace doesn't have, imported
/// (legacy getNewComponentsFromScope; a scope that can't be listed imports nothing).
pub fn import_new_from_default_scope(skip_install: bool) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let Some(scope) = ws.default_scope()? else { return Ok(()) };
    let in_workspace: Vec<bit_core::models::ComponentId> = ws.bitmap()?.entries.iter().map(|e| e.id()).collect();
    let listed = match Remote::new().list(&scope, Some("**")) {
        Ok(l) => l,
        Err(e) => {
            eprintln!(" · unable to list components from defaultScope \"{scope}\": {}", format!("{e:#}").lines().next().unwrap_or_default());
            return Ok(());
        }
    };
    let new: Vec<String> = listed.into_iter().map(|(id, _)| id).filter(|id| !in_workspace.contains(id)).map(|id| id.to_string()).collect();
    if new.is_empty() {
        return Ok(());
    }
    println!(" {} {} new in {scope}", Style::detect().dim("·"), new.len());
    import_ext(new, None, false, false, false, skip_install, false, false, false, false, None)
}

/// Conflicts left in files or workspace.jsonc: installing would read them (legacy skips the install too).
fn left_conflicts(r: &bit_core::checkout::CheckoutReport) -> bool {
    let markers = r.strategy == bit_core::checkout::Strategy::Manual && r.checked.iter().any(|c| !c.conflicts.is_empty());
    markers || !r.config_conflicts.is_empty() || r.workspace_deps.as_ref().is_some_and(|d| !d.conflicts.is_empty())
}

/// What a checkout/switch did to workspace.jsonc's dependency policy.
fn print_workspace_deps(st: &Style, deps: &Option<bit_core::config_merge::WorkspaceDepsUpdate>) {
    let Some(d) = deps else { return };
    for (name, (from, to)) in &d.updates {
        println!("   {} workspace.jsonc  {name} {}", st.cyan("⇡"), st.dim(&format!("{from} → {to}")));
    }
    for (name, (ours, theirs)) in &d.conflicts {
        println!("   {} workspace.jsonc  {name} {}", st.yellow("!"), st.dim(&format!("conflict: yours {ours} · theirs {theirs} (markers written: resolve them)")));
    }
}

pub fn checkout(opts: &bit_core::checkout::Options, verbose: bool, skip_install: bool) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    let started = Instant::now();
    let remote = Remote::new();
    // what it's doing while it fetches and writes (it can take a while on a big workspace)
    let prog = crate::progress_view::Progress::start("checkout");
    let r = bit_core::checkout::checkout_merging_local_config(&ws, &remote, opts);
    prog.finish();
    let r = r?;
    if let Some(e) = &r.fetch_error {
        println!(" {} couldn't fetch from the remote, checked out what the local scope has  {}", st.yellow("!"), st.dim(e.lines().next().unwrap_or("")));
    }
    let n = r.checked.len();
    if n == 0 {
        println!(" {} {}  {}", st.green("✓"), st.bold("nothing to check out"), st.dim(&format!("{} up to date · {} ms", r.up_to_date, started.elapsed().as_millis())));
    } else {
        println!(
            " {} {}  {}",
            st.green("✓"),
            st.bold(&format!("checked out {n} component{}", if n == 1 { "" } else { "s" })),
            st.dim(&format!("{} up to date · {} ms", r.up_to_date, started.elapsed().as_millis()))
        );
    }
    for c in &r.checked {
        let versions = if c.from.is_empty() {
            format!("new · {}", short_version(&c.to))
        } else if c.from == c.to {
            short_version(&c.to).to_string()
        } else {
            format!("{} → {}", short_version(&c.from), short_version(&c.to))
        };
        let mut detail = vec![format!("{} written", c.written)];
        if c.removed > 0 {
            detail.push(format!("{} removed", c.removed));
        }
        if !c.merged.is_empty() {
            detail.push(format!("{} merged", c.merged.len()));
        }
        if !c.conflicts.is_empty() {
            detail.push(format!("{} conflict{}", c.conflicts.len(), if c.conflicts.len() == 1 { "" } else { "s" }));
        }
        let mark = if c.conflicts.is_empty() { st.magenta("↻") } else { st.yellow("!") };
        println!("   {mark} {}  {}  {}", c.id, versions, st.dim(&detail.join(" · ")));
        if verbose {
            for f in &c.merged {
                println!("       {} {f}", st.dim("merged"));
            }
        }
        for f in &c.conflicts {
            let how = match r.strategy {
                bit_core::checkout::Strategy::Ours => "kept ours",
                bit_core::checkout::Strategy::Theirs => "took theirs",
                _ => "conflict markers",
            };
            println!("       {} {f}  {}", st.yellow("conflict"), st.dim(how));
        }
    }
    for (id, why) in &r.skipped {
        println!("   {} {}  {}", st.dim("·"), id, st.dim(why));
    }
    print_workspace_deps(&st, &r.workspace_deps);
    if !r.config_conflicts.is_empty() {
        println!("\n {} {}", st.yellow("!"), st.bold("components with config-merge conflicts"));
        for id in &r.config_conflicts {
            println!("   {} {id}", st.yellow("!"));
        }
        println!("   {}", st.dim("resolve them in the merge-conflict file, then snap/tag the components to persist the changes"));
    }
    if n > 0 && !skip_install {
        if left_conflicts(&r) {
            println!("\n {} {}", st.dim("·"), st.dim("dependencies not installed: resolve the conflicts, then bitx install"));
        } else {
            println!();
            install(false, false, false, false, false, false)?;
        }
    }
    Ok(())
}

/// `bitx refresh-heads`: the remote heads, quietly (run in the background after an offline-first switch).
pub fn refresh_heads() -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let _lock = crate::background::hold(&ws.scope_path);
    bit_core::switch::refresh_heads(&ws, &Remote::new())
}

/// Wait while background work (`refresh-heads`, `__complete-fetch`) writes this workspace's scope, so two
/// processes never rewrite the scope's files (index.json, remote refs, objects) at once.
pub fn wait_for_background_refresh() {
    let Ok(cwd) = std::env::current_dir() else { return };
    let Ok(ws) = Workspace::find(&cwd) else { return };
    crate::background::wait(&ws.scope_path);
}

/// Starts `bitx refresh-heads` detached: the switch returns now, the remote heads land in the local scope a moment
/// later (bitx status then shows what moved; the next bitx command waits for it).
fn refresh_heads_in_background() {
    let Ok(ws) = std::env::current_dir().and_then(|d| Workspace::find(&d).map_err(std::io::Error::other)) else { return };
    let _ = crate::background::spawn(&ws.root, &ws.scope_path, &["refresh-heads".as_ref()]);
}

pub fn switch(opts: &bit_core::switch::SwitchOptions, verbose: bool, skip_install: bool) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    let started = Instant::now();
    let remote = Remote::new();
    let prog = crate::progress_view::Progress::start("switch");
    let r = bit_core::switch::switch(&ws, &remote, opts);
    prog.finish();
    let r = r?;
    let c = &r.checkout;
    if let Some(e) = &c.fetch_error {
        println!(" {} couldn't reach the remote, switched to what the local scope has  {}", st.yellow("!"), st.dim(e.lines().next().unwrap_or("")));
    }
    let target = r.lane.as_ref().map(|l| format!("lane {l}")).unwrap_or_else(|| "main".into());
    println!(" {} {}  {}", st.green("✓"), st.bold(&format!("switched to {target}")), st.dim(&duration(started.elapsed().as_millis())));
    // offline-first: switched to what the local scope has; the remote is checked behind the scenes
    if !r.fetched && !opts.skip_fetch {
        refresh_heads_in_background();
        println!("   {} {}", st.dim("·"), st.dim("from the local state · checking the remote in the background (bitx status shows if it moved; --fetch to fetch first)"));
    }
    let added = c.checked.iter().filter(|x| x.from.is_empty()).count();
    let updated = c.checked.len() - added;
    let mut parts = Vec::new();
    if updated > 0 {
        parts.push(format!("{updated} updated"));
    }
    if added > 0 {
        parts.push(format!("{added} added"));
    }
    if c.up_to_date > 0 {
        parts.push(format!("{} unchanged", c.up_to_date));
    }
    if !parts.is_empty() {
        println!("   {} {}", st.magenta("↻"), parts.join(" · "));
    }
    let merged: Vec<&bit_core::checkout::Checked> = c.checked.iter().filter(|x| !x.merged.is_empty() && x.conflicts.is_empty()).collect();
    if !merged.is_empty() {
        println!("   {} your local changes were merged into {} component{}", st.cyan("⇄"), merged.len(), if merged.len() == 1 { "" } else { "s" });
    }
    for x in c.checked.iter().filter(|x| !x.conflicts.is_empty()) {
        let how = match c.strategy {
            bit_core::checkout::Strategy::Ours => "kept yours",
            bit_core::checkout::Strategy::Theirs => "took theirs",
            _ => "conflict markers written",
        };
        println!("   {} {}  {}  {}", st.yellow("!"), x.id, x.conflicts.join(", "), st.dim(how));
    }
    if verbose {
        for x in &c.checked {
            let versions = if x.from.is_empty() { format!("new · {}", short_version(&x.to)) } else if x.from == x.to { short_version(&x.to).to_string() } else { format!("{} → {}", short_version(&x.from), short_version(&x.to)) };
            println!("     {} {}  {}", st.dim("·"), x.id, st.dim(&versions));
        }
    }
    if !r.unavailable.is_empty() {
        let n = r.unavailable.len();
        println!(
            "   {} {n} component{} {} on {target}: files kept, unavailable here",
            st.dim("·"),
            if n == 1 { "" } else { "s" },
            if n == 1 { "isn't" } else { "aren't" }
        );
        if verbose {
            for id in &r.unavailable {
                println!("     {} {id}", st.dim("·"));
            }
        }
    }
    for (id, why) in &c.skipped {
        println!("   {} {}  {}", st.yellow("·"), id, st.dim(why));
    }
    print_workspace_deps(&st, &c.workspace_deps);
    if !c.checked.is_empty() && !skip_install {
        if left_conflicts(c) {
            println!("\n {} {}", st.dim("·"), st.dim("dependencies not installed: resolve the conflicts, then bitx install"));
        } else {
            println!();
            install(false, false, false, false, false, false)?;
        }
    }
    Ok(())
}

pub fn ws_config_write(opts: bit_core::ws_config::WsConfigOptions, verbose: bool, json_out: bool) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    let started = Instant::now();
    let r = bit_core::ws_config::write(&ws, &opts)?;
    let rel = |p: &PathBuf| p.strip_prefix(&ws.root).unwrap_or(p).to_string_lossy().to_string();
    if json_out {
        println!("{}", serde_json::to_string_pretty(&serde_json::json!({
            "writers": r.writers.iter().map(|(w, a, b)| serde_json::json!({ "id": w, "realConfigFiles": a, "extendingConfigFiles": b })).collect::<Vec<_>>(),
            "changed": r.changed.iter().map(rel).collect::<Vec<_>>(),
            "unchanged": r.unchanged,
            "skipped": r.skipped.iter().map(rel).collect::<Vec<_>>(),
            "cleaned": r.cleaned.iter().map(rel).collect::<Vec<_>>(),
            "envsFailed": r.envs_failed.iter().map(|(e, w)| serde_json::json!({ "env": e, "reason": w })).collect::<Vec<_>>(),
            "dryRun": opts.dry_run,
        }))?);
        return Ok(());
    }
    let total = r.changed.len() + r.unchanged;
    let verb = if opts.dry_run { "would change" } else { "changed" };
    println!(
        " {} {}  {}",
        st.green("✓"),
        st.bold(&format!("workspace config · {total} files")),
        st.dim(&format!("{} {verb} · {} up to date · {}", r.changed.len(), r.unchanged, duration(started.elapsed().as_millis())))
    );
    let label = |l: &str| st.dim(&format!("{l:<11}"));
    for (w, real, ext) in &r.writers {
        println!("   {} {} config{} → {} file{}", label(w), real, if *real == 1 { "" } else { "s" }, ext, if *ext == 1 { "" } else { "s" });
    }
    if verbose {
        for p in &r.changed {
            println!("   {} {}", st.cyan("↻"), rel(p));
        }
    }
    if !r.cleaned.is_empty() {
        println!("   {} {} stale file{} {}", st.magenta("−"), r.cleaned.len(), if r.cleaned.len() == 1 { "" } else { "s" }, if opts.dry_run { "would be removed" } else { "removed" });
        if verbose {
            for p in &r.cleaned {
                println!("     {}", st.dim(&rel(p)));
            }
        }
    }
    if !r.skipped.is_empty() {
        println!("   {} {} you wrote left as they are  {}", st.yellow("·"), r.skipped.len(), st.dim("(--force overrides them)"));
        for p in r.skipped.iter().take(if verbose { usize::MAX } else { 3 }) {
            println!("     {}", st.dim(&rel(p)));
        }
    }
    for (env, why) in &r.envs_failed {
        println!("   {} {env}  {}", st.yellow("·"), st.dim(why));
    }
    Ok(())
}

pub fn ws_config_clean(writers: Option<Vec<String>>, dry_run: bool, silent: bool, json_out: bool) -> Result<()> {
    use std::io::IsTerminal;
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    let rel = |p: &PathBuf| p.strip_prefix(&ws.root).unwrap_or(p).to_string_lossy().to_string();
    // find first; deleting needs a yes
    let (paths, failed) = bit_core::ws_config::clean(&ws, &bit_core::ws_config::CleanOptions { writers: writers.clone(), dry_run: true })?;
    if json_out && dry_run {
        println!("{}", serde_json::to_string_pretty(&paths.iter().map(rel).collect::<Vec<_>>())?);
        return Ok(());
    }
    if paths.is_empty() {
        println!(" {} {}", st.green("✓"), st.bold("no bit-generated config files to remove"));
        return Ok(());
    }
    if dry_run {
        println!(" {} {}", st.dim("·"), st.bold(&format!("{} bit-generated config files would be removed", paths.len())));
        for p in &paths {
            println!("   {}", rel(p));
        }
        return Ok(());
    }
    if !silent {
        if !std::io::stdin().is_terminal() {
            anyhow::bail!("{} bit-generated config files would be removed; pass -s to confirm without a prompt (or --dry-run to list them)", paths.len());
        }
        for p in paths.iter().take(10) {
            println!("   {}", st.dim(&rel(p)));
        }
        if paths.len() > 10 {
            println!("   {}", st.dim(&format!("+ {} more", paths.len() - 10)));
        }
        print!(" remove these {} bit-generated config files? [y/N] ", paths.len());
        std::io::Write::flush(&mut std::io::stdout())?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            println!(" nothing removed");
            return Ok(());
        }
    }
    let (removed, _) = bit_core::ws_config::clean(&ws, &bit_core::ws_config::CleanOptions { writers, dry_run: false })?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&removed.iter().map(rel).collect::<Vec<_>>())?);
        return Ok(());
    }
    println!(" {} {}", st.green("✓"), st.bold(&format!("removed {} bit-generated config files", removed.len())));
    for (env, why) in &failed {
        println!("   {} {env}  {}", st.yellow("·"), st.dim(why));
    }
    Ok(())
}

pub fn ws_config_list(json_out: bool) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    let (envs, failed) = bit_core::ws_config::list(&ws)?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&envs.iter().map(|(e, ws)| serde_json::json!({ "env": e, "writers": ws.iter().map(|(id, name)| serde_json::json!({ "id": id, "name": name })).collect::<Vec<_>>() })).collect::<Vec<_>>())?);
        return Ok(());
    }
    let width = envs.iter().map(|(e, _)| short_env(e).chars().count()).max().unwrap_or(0);
    for (env, writers) in &envs {
        let ids: Vec<&str> = writers.iter().map(|(id, _)| id.as_str()).collect();
        println!(" {:<width$}  {}", short_env(env), if ids.is_empty() { st.dim("no config writers") } else { ids.join(" · ") });
    }
    for (env, why) in &failed {
        println!(" {:<width$}  {}", short_env(env), st.dim(why));
    }
    Ok(())
}

/// `scope/name@<snap hash>` → `scope/name@1a2b3c4`
fn short_env(env: &str) -> String {
    match env.split_once('@') {
        Some((id, v)) if bit_core::hash::is_hash(v) => format!("{id}@{}", &v[..7]),
        _ => env.to_string(),
    }
}

pub fn ws_config_status() -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    let s = bit_core::ws_config::status(&ws)?;
    let rel = |p: &PathBuf| p.strip_prefix(&ws.root).unwrap_or(p).to_string_lossy().to_string();
    let label = |l: &str| st.dim(&format!("{l:<10}"));
    let name = ws.root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    println!(" {} {}", st.bold("bitx ws-config"), st.dim(&format!("· {name}")));
    println!();
    println!(
        "   {} {}",
        label("writing"),
        if s.enabled { format!("on {}", st.dim("· after every install (enableWorkspaceConfigWrite)")) } else { format!("off {}", st.dim("· bitx ws-config write writes them; enableWorkspaceConfigWrite: true writes them on install")) }
    );
    if !s.written {
        println!("   {} {}", label("files"), st.dim("none written by bitx yet · bitx ws-config write"));
        return Ok(());
    }
    let healthy = s.missing.is_empty() && s.dangling.is_empty();
    let state = match (healthy, s.stale, s.envs_failed.is_empty()) {
        (true, false, true) => st.green("up to date"),
        (true, _, false) => st.yellow(&format!("incomplete: {} {} not written", s.envs_failed.len(), if s.envs_failed.len() == 1 { "env's files" } else { "envs' files" })),
        (true, true, _) => st.yellow("out of date: envs or components changed"),
        _ => st.red("broken"),
    };
    println!("   {} {} · {state}", label("files"), s.files);
    if !s.missing.is_empty() {
        println!("   {} {} missing", label("problems"), s.missing.len());
        for p in s.missing.iter().take(5) {
            println!("   {} {}", label(""), st.dim(&rel(p)));
        }
        if s.missing.len() > 5 {
            println!("   {} {}", label(""), st.dim(&format!("+ {} more", s.missing.len() - 5)));
        }
    }
    if !s.dangling.is_empty() {
        println!("   {} {} point at files that are gone (editors fall back to defaults)", label(if s.missing.is_empty() { "problems" } else { "" }), s.dangling.len());
        for (p, t) in s.dangling.iter().take(5) {
            println!("   {} {} → {}", label(""), st.dim(&rel(p)), st.dim(&rel(t)));
        }
        if s.dangling.len() > 5 {
            println!("   {} {}", label(""), st.dim(&format!("+ {} more", s.dangling.len() - 5)));
        }
    }
    for (i, (env, why)) in s.envs_failed.iter().enumerate() {
        println!("   {} {}", label(if i == 0 { "envs" } else { "" }), st.dim(&format!("{env}: {why}")));
    }
    if !healthy || s.stale || !s.envs_failed.is_empty() {
        println!("\n {} {}", st.dim("next ›"), st.bold("bitx ws-config write"));
    }
    Ok(())
}

pub fn lane_import(lane: &str, full: bool, skip_install: bool) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    let started = Instant::now();
    let remote = Remote::new();
    // on another lane: the lane is fetched into the local scope only - the current lane and its workspace stay
    // (legacy; from main, it's switched to)
    let current = ws.bitmap()?.lane_id().and_then(|l| bit_core::heads::LaneId::parse(&l));
    if let (Some(cur), Some(target)) = (&current, bit_core::heads::LaneId::parse(lane)) {
        if *cur != target {
            let repo = bit_core::repo::Repository::open(&ws.scope_path)?;
            let n = bit_core::lane::fetch_lane_into_scope(&repo, &remote, &target, full)?;
            println!(
                " {} {}  {}",
                st.green("✓"),
                st.bold(&format!("fetched lane {target} · {n} components")),
                st.dim(&format!("still on lane {cur} · bitx lane switch {target} to work on it"))
            );
            return Ok(());
        }
    }
    // a lane the local scope already has: its Lane kept and synced with the remote's - importing it again would put
    // the remote's heads over snaps made on it and not exported yet. The current lane: its components checked out at
    // the synced heads, local changes kept (`checkout head`); another: switched to (legacy switches)
    if let Some(target) = bit_core::heads::LaneId::parse(lane) {
        let repo = bit_core::repo::Repository::open(&ws.scope_path)?;
        if current.as_ref() == Some(&target) && bit_core::heads::Lane::load(&repo, &target)?.is_some() {
            let opts = bit_core::checkout::Options {
                to: bit_core::checkout::To::parse("head")?,
                patterns: Vec::new(),
                all: false,
                strategy: bit_core::checkout::Strategy::None,
                workspace_only: false,
            };
            return checkout(&opts, false, skip_install);
        }
        if bit_core::heads::Lane::load(&repo, &target)?.is_some() {
            let opts = bit_core::switch::SwitchOptions {
                lane: target.to_string(),
                skip_fetch: false,
                fetch: true,
                strategy: bit_core::checkout::Strategy::None,
                workspace_only: false,
                pattern: None,
                alias: None,
                scopes: None,
            };
            return crate::switch_view::switch(&opts, false, skip_install, false, false);
        }
    }
    let prog = crate::progress_view::Progress::start("lane import");
    let r = bit_core::import::import_lane(&ws, &remote, lane, full);
    prog.finish();
    let r = r?;
    let files: usize = r.components.iter().map(|c| c.files).sum();
    println!(
        " {} {}  {}",
        st.green("✓"),
        st.bold(&format!("imported lane {} · {} components", r.lane, r.components.len())),
        st.dim(&format!(
            "{} objects · {files} files · {} ms (fetch {} ms, write {} ms)",
            r.objects,
            started.elapsed().as_millis(),
            r.fetch_ms,
            r.write_ms
        ))
    );
    println!("   {} switched to lane {}", st.magenta("⎇"), st.bold(&r.lane.to_string()));
    if !r.pending.is_empty() {
        // hand the remaining objects (histories, dependency graphs) to a detached background process
        let list = ws.scope_path.join("tmp").join(format!("pending-fetch-{}.json", std::process::id()));
        std::fs::create_dir_all(list.parent().unwrap())?;
        std::fs::write(&list, serde_json::to_string(&serde_json::json!({ "scope": r.lane.scope, "lane": r.lane.to_string(), "hashes": r.pending }))?)?;
        crate::background::spawn(&ws.root, &ws.scope_path, &["__complete-fetch".as_ref(), list.as_os_str()])?;
        println!("   {} {} more objects (history, dependency graphs) downloading in the background", st.dim("…"), r.pending.len());
    }
    if !skip_install && !r.components.is_empty() {
        println!();
        install(false, false, false, false, false, false)?;
    }
    Ok(())
}

pub fn complete_fetch(list: &std::path::Path) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let _lock = crate::background::hold(&ws.scope_path);
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(list)?)?;
    let hashes: Vec<String> = v["hashes"].as_array().into_iter().flatten().filter_map(|h| h.as_str().map(String::from)).collect();
    let repo = bit_core::repo::Repository::open(&ws.scope_path)?;
    let remote = Remote::new();
    bit_core::import::fetch_objects_into(&repo, &remote, v["scope"].as_str().unwrap_or_default(), v["lane"].as_str(), &hashes)?;
    let _ = std::fs::remove_file(list);
    Ok(())
}

/// `bitx install <packages>`: into workspace.jsonc's policy, one line each, before the install runs.
/// packages named on the command line (`install <packages>`): one that doesn't resolve fails the install
static REQUESTED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub fn add_packages(packages: &[String], peer: bool, prefix: &str) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    for (name, range, field) in bit_core::install::add_to_policy(&ws, packages, peer, prefix)? {
        REQUESTED.lock().unwrap().push(name.clone());
        println!(" {} {}  {}", st.green("+"), st.bold(&format!("{name} {range}")), st.dim(&format!("workspace.jsonc · {field}")));
    }
    println!();
    Ok(())
}

/// `install --add-missing-deps` (legacy addMissingDeps): the packages components import that nothing declares
/// go to the workspace policy at their latest version; `skip_unavailable`: one the registry can't resolve is
/// skipped (reported) instead of failing.
pub fn add_missing_packages(prefix: &str, skip_unavailable: bool) -> Result<Vec<String>> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    let status = bit_core::status::status(&ws)?;
    let mut skipped = Vec::new();
    // a package the root policy already has is installed from there, not added again (legacy
    // _getMissingPackagesWithoutRootDeps): its range stays the one the policy sets
    let cfg = ws.config()?.unwrap_or(serde_json::Value::Null);
    let policy = &cfg["teambit.dependencies/dependency-resolver"]["policy"];
    let in_policy = |p: &str| ["dependencies", "peerDependencies"].iter().any(|f| policy[*f].get(p).is_some());
    let mut missing: Vec<String> = status
        .components
        .iter()
        .flat_map(|c| c.issues.missing_packages.iter().cloned())
        .filter(|p| !bit_core::deps::core_aspects::is_core_aspect_package(p) && !in_policy(p))
        .collect();
    missing.sort();
    missing.dedup();
    for pkg in &missing {
        match bit_core::install::add_to_policy(&ws, std::slice::from_ref(pkg), false, prefix) {
            Ok(added) => {
                for (name, range, field) in added {
                    println!(" {} {}  {}", st.green("+"), st.bold(&format!("{name} {range}")), st.dim(&format!("workspace.jsonc · {field}")));
                }
            }
            Err(e) if skip_unavailable => {
                println!(" {} {}  {}", st.yellow("◌"), st.bold(pkg), st.dim(&format!("skipped: {e:#}")));
                skipped.push(pkg.clone());
            }
            Err(e) => return Err(e.context(format!("adding the missing package {pkg} (--skip-unavailable skips it)"))),
        }
    }
    if !missing.is_empty() {
        println!();
    }
    Ok(skipped)
}

pub fn install(force: bool, legacy_roots: bool, frozen: bool, verbose: bool, accept_registry_integrity: bool, skip_compile: bool) -> Result<()> {
    install_tolerating(force, legacy_roots, frozen, verbose, accept_registry_integrity, skip_compile, &[])
}

/// `install`, where failures of the `tolerated` packages (skipped by --skip-unavailable) don't fail it.
#[allow(clippy::too_many_arguments)]
pub fn install_tolerating(force: bool, legacy_roots: bool, frozen: bool, verbose: bool, accept_registry_integrity: bool, skip_compile: bool, tolerated: &[String]) -> Result<()> {
    install_with(force, legacy_roots, frozen, verbose, accept_registry_integrity, skip_compile, tolerated, false)
}

/// `bitx install` itself: [`install_tolerating`], then Bit's runtime installed (or updated) when the workspace needs it
/// ([`runtime_for_workspace`]). The installs other commands run (import, merge, switch…) don't.
#[allow(clippy::too_many_arguments)]
pub fn install_prefetching(force: bool, legacy_roots: bool, frozen: bool, verbose: bool, accept_registry_integrity: bool, skip_compile: bool, tolerated: &[String]) -> Result<()> {
    install_with(force, legacy_roots, frozen, verbose, accept_registry_integrity, skip_compile, tolerated, true)
}

/// The summary's note on how Bit's core aspects come, for a workspace an install left waiting for them (`pending`) when
/// this install doesn't get Bit's runtime itself (another command's install, or BITX_RUNTIME=lazy)
fn core_aspects_note(st: &Style, pending: bool, gets_runtime: bool) {
    if pending && (!gets_runtime || bit_core::ui::runtime::lazy()) {
        println!("   {} {}", st.dim(&format!("{:<10}", "core")), st.dim(CORE_ASPECTS_PENDING_NOTE));
    }
}

/// After `bitx install` / `bitx link`: Bit's runtime installed when the workspace needs it and it's missing, updated in
/// place when it isn't Bit's release tree ([`bit_core::ui::runtime::for_workspace`]) - in the foreground, with a line
/// and its progress; never with BITX_RUNTIME=lazy. A failure doesn't fail the command: the first build, test or lint
/// tries again.
pub fn runtime_for_workspace(st: &Style, ws: &Workspace) {
    use bit_core::ui::runtime::RuntimeStep;
    let ver = bit_core::install::bit_runtime_version();
    // (the live line on a terminal; elsewhere the line each step prints says it all)
    use std::io::IsTerminal;
    let prog = (std::io::stderr().is_terminal() && std::env::var_os("CI").is_none()).then(|| crate::progress_view::Progress::start("runtime"));
    let r = bit_core::ui::runtime::for_workspace(&ws.root.join("node_modules"));
    if let Some(p) = prog {
        p.finish();
    }
    match r {
        Ok(RuntimeStep::Nothing) => {}
        Ok(RuntimeStep::Installed) => println!("   {} {}", st.dim("·"), st.dim("Bit's runtime ready · core aspects linked")),
        Ok(RuntimeStep::Updated) => println!("   {} {}", st.dim("·"), st.dim(&format!("Bit's runtime updated to Bit {ver}'s release"))),
        Ok(RuntimeStep::Deferred(why)) => println!("   {} {}", st.dim("·"), st.dim(&format!("Bit's runtime will update to Bit {ver}'s release on the next install (in use now by {why})"))),
        Err(e) => println!(" {} Bit's runtime couldn't be installed or updated - the one on this machine, if any, is as it was (the next install, build, test or lint tries again)  {}", st.yellow("⚠"), st.dim(&format!("{e:#}"))),
    }
}

/// ~/.bitx kept small, at the end of an install: the daily pruning ([`bit_core::install::prune::prune_if_due`]) - one
/// line when it freed something. Not for the projects bitx installs for itself.
fn prune_after_install(st: &Style, ws: &Workspace) {
    if bit_core::install::is_bitx_tool_install(&ws.root) {
        return;
    }
    if let Some(r) = bit_core::install::prune::prune_if_due().filter(|r| r.bytes() > 0) {
        println!("   {} {}", st.dim("·"), st.dim(&format!("cleaned up ~/.bitx: freed {}", bit_core::globals::human_bytes(r.bytes()))));
    }
}

#[allow(clippy::too_many_arguments)]
fn install_with(force: bool, legacy_roots: bool, frozen: bool, verbose: bool, accept_registry_integrity: bool, skip_compile: bool, tolerated: &[String], prefetch: bool) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    // in CI: the install's output folded into a group
    let _group = bit_core::ci_format::Group::open("bitx install");
    // external package manager mode: installing with bitx means switching back to Bit's package manager (asked)
    if ws.config()?.is_some_and(|c| c["teambit.dependencies/dependency-resolver"]["externalPackageManager"] == true) {
        eprint!("this workspace is set to install with an external package manager. switch to Bit's package manager? [y/N] ");
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
            anyhow::bail!("install with your package manager (it runs \"{}\" after installing), or answer yes to switch to Bit's", bit_core::workspace::init::EXTERNAL_PM_POSTINSTALL);
        }
        bit_core::workspace::init::unset_external_package_manager(&ws.root)?;
    }
    let st = Style::detect();
    let started = Instant::now();
    let remote = Remote::new();
    let prog = crate::progress_view::Progress::start("install");
    let r = bit_core::install::install(&ws, &remote, force, legacy_roots, frozen, accept_registry_integrity);
    prog.finish();
    let mut r = r?;
    let names = |f: &str, t: &str| f.starts_with(&format!("{t}:")) || f.starts_with(&format!("{t}@")) || f.contains(&format!("/{}", t.replacen('/', "%2F", 1)));
    r.unresolved.retain(|f| !tolerated.iter().any(|t| names(f, t)));
    // a package asked for by name that didn't resolve fails the install; others are reported
    let requested = REQUESTED.lock().unwrap().clone();
    let (asked, others): (Vec<String>, Vec<String>) = std::mem::take(&mut r.unresolved).into_iter().partition(|f| requested.iter().any(|t| names(f, t)));
    r.failures.extend(asked);
    r.unresolved = others;
    if let Some((n, ok)) = r.cargo {
        let st = Style::detect();
        println!(" {} {}", if ok { st.green("✓") } else { st.red("✖") }, st.bold(&format!("cargo fetch for {n} crate{}", if n == 1 { "" } else { "s" })));
        if r.components_linked == 0 && r.packages == 0 {
            for f in &r.failures {
                println!("   {}", st.red(f));
            }
            return if ok { Ok(()) } else { Err(anyhow::anyhow!("cargo fetch failed")) };
        }
    }
    if r.repaired_components > 0 {
        println!(" {} {}", st.green("✓"), repaired_components_line(r.repaired_components));
    }
    if r.pnpm_lock_unsynced {
        println!(" {} pnpm-lock.yaml isn't updated by bitx: set \"lockfile\": \"pnpm\" in workspace.jsonc to keep it in sync, or delete it", st.yellow("⚠"));
    }
    let total = started.elapsed().as_millis();
    if r.up_to_date {
        println!(" {} {}  {}", st.green("✓"), st.bold("already up to date"), st.dim(&format!("{} packages · {} components · {}", thousands(r.packages), thousands(r.components_linked), duration(total))));
        core_aspects_note(&st, r.core_aspects_pending, prefetch);
        after_install_steps(&ws, &st, skip_compile, false)?;
        if prefetch {
            runtime_for_workspace(&st, &ws);
        }
        prune_after_install(&st, &ws);
        return Ok(());
    }
    let plural = |n: usize, one: &str, many: &str| if n == 1 { one.to_string() } else { many.to_string() };
    // packages that couldn't be fetched: nothing was installed, node_modules and bit.lock are as they were
    if r.fetch_failed {
        let n = r.failures.len();
        println!(" {} {}", st.red("✖"), st.bold(&format!("install failed: {n} {} couldn't be fetched - node_modules and bit.lock are unchanged", plural(n, "package", "packages"))));
        for f in r.failures.iter().take(10) {
            println!("   {}", st.red(f));
        }
        if n > 10 {
            println!("   {}", st.dim(&format!("+ {} more", n - 10)));
        }
        anyhow::bail!("install failed: {n} {} couldn't be fetched", plural(n, "package", "packages"));
    }
    println!(
        " {} {}  {}",
        if r.failures.is_empty() { st.green("✓") } else { st.yellow("⚠") },
        st.bold(&format!("installed {} packages · linked {} components", thousands(r.packages), thousands(r.components_linked))),
        st.dim(&format!("{}{}", duration(total), if r.pnpm { " · pnpm" } else { "" }))
    );

    // what happened to the packages, then bit.lock
    let mut packages: Vec<String> = Vec::new();
    if r.resolved > 0 {
        packages.push(format!("{} new from the registry", thousands(r.resolved)));
    }
    if r.packages_downloaded > 0 {
        packages.push(format!("{} downloaded ({:.1} MB)", thousands(r.packages_downloaded), r.bytes_downloaded as f64 / 1_000_000.0));
    }
    if r.packages_cached > 0 {
        packages.push(format!("{} from the cache", thousands(r.packages_cached)));
    }
    let mut cleanup: Vec<String> = Vec::new();
    if r.pruned > 0 {
        cleanup.push(format!("{} removed (no longer needed)", thousands(r.pruned)));
    }
    if r.prune_deferred > 0 {
        cleanup.push(format!("{} no longer needed, kept while an app runs (bitx run): restart it to use the new versions", thousands(r.prune_deferred)));
    }
    if r.skipped_other_platforms > 0 {
        cleanup.push(format!("{} skipped (native builds for other platforms)", thousands(r.skipped_other_platforms)));
    }
    let label = |l: &str| st.dim(&format!("{l:<10}"));
    println!();
    if !packages.is_empty() {
        println!("   {} {}", label("packages"), packages.join(" · "));
    }
    if !cleanup.is_empty() {
        println!("   {} {}", label(if packages.is_empty() { "packages" } else { "" }), cleanup.join(" · "));
    }
    for a in &r.added {
        // a manifest dependency change carries its own sign (`+ react … (peer)`, `− lodash`, `~ clsx a → b`)
        match a.chars().next() {
            Some('+') => println!("   {} {}", label("package.json"), st.green(a)),
            Some('−') => println!("   {} {}", label("package.json"), st.red(a)),
            Some('~') => println!("   {} {}", label("package.json"), st.yellow(a)),
            _ => println!("   {} {} {a}", label("added"), st.green("+")),
        }
    }
    if !r.undeclared.is_empty() {
        let n = r.undeclared.len();
        let pkgs: std::collections::BTreeSet<&str> = r.undeclared.iter().filter_map(|u| u.split(" → ").next()).map(|p| p.rsplit_once('@').map_or(p, |(name, _)| name)).collect();
        println!(
            "   {} {}",
            label("undeclared"),
            st.yellow(&format!(
                "{n} {} of {} {} not in the importing package's package.json - installed, manifests left as they are{}",
                plural(n, "import", "imports"),
                pkgs.len(),
                plural(pkgs.len(), "package", "packages"),
                if verbose { "" } else { " · --verbose lists them" }
            ))
        );
        if verbose {
            for u in &r.undeclared {
                println!("   {} {}", label(""), st.dim(u));
            }
        }
    }
    if !r.overridden.is_empty() {
        let n = r.overridden.len();
        println!("   {} {}", label("overrides"), st.dim(&format!("{n} {} replaced{}", plural(n, "version", "versions"), if verbose { "" } else { " · --verbose lists them" })));
        if verbose {
            for (from, to) in &r.overridden {
                println!("   {} {}", label(""), st.dim(&format!("{from} → {}", to.as_deref().unwrap_or("removed"))));
            }
        }
    }
    for w in &r.override_warnings {
        println!("   {} {}", label(if r.overridden.is_empty() { "overrides" } else { "" }), st.yellow(&format!("not applied: {w}")));
    }
    let mut lock: Vec<String> = Vec::new();
    if let (Some(from), true) = (r.seeded_from, r.pnpm) {
        lock.push(format!("written by bitx from the {from} you had, with the same versions"));
    } else if let (Some(from), false) = (r.seeded_from, r.adopted_pnpm_edits) {
        lock.push(format!("created from {from}, with the versions you already had"));
    } else if r.migrated_lock {
        lock.push("resolved again once to record npm aliases (locked versions kept where ranges allow)".into());
    }
    if r.lock_written {
        lock.push("updated: commit it so every machine and CI install these versions".into());
    }
    for (i, l) in lock.iter().enumerate() {
        println!("   {} {l}", label(if i > 0 { "" } else if r.pnpm { "pnpm-lock" } else { "bit.lock" }));
    }
    core_aspects_note(&st, r.core_aspects_pending, prefetch);
    // "lockfile": "pnpm": edits to pnpm-lock.yaml adopted, and the file written from bit.lock
    if r.adopted_pnpm_edits {
        println!("   {} took the versions edited in pnpm-lock.yaml", label("bit.lock"));
    }
    if r.pnpm_lock_written {
        println!("   {} updated with bit.lock's versions: commit it with bit.lock", label("pnpm-lock"));
    }
    if verbose {
        let mut details: Vec<String> = vec![format!("plan {} · resolve {} · fetch {} · link {}", duration(r.plan_ms), duration(r.resolve_ms), duration(r.fetch_ms), duration(r.link_ms))];
        if r.core_aspects > 0 {
            details.push(format!("Bit's framework {}@{} · {} core aspects", bit_core::install::BIT_RUNTIME, bit_core::install::bit_runtime_version(), r.core_aspects));
        }
        if r.peers > 0 {
            details.push(format!("{} peers resolved once for the workspace · {} duplicate peer variants removed", r.peers, r.peer_variants_collapsed));
        }
        if r.nested_links > 0 {
            details.push(format!("{} component-specific versions in components' own node_modules", r.nested_links));
        }
        if r.env_roots > 0 {
            details.push(format!("{} root components (envs and apps) in .bit_roots", r.env_roots));
        }
        if !r.components_without_graph.is_empty() {
            details.push(format!("{} components without a stored dependency graph: their packages come from bit.lock", r.components_without_graph.len()));
        }
        for (i, d) in details.iter().enumerate() {
            println!("   {} {}", label(if i == 0 { "details" } else { "" }), st.dim(d));
        }
    }

    // then config files and compiling, as rows of the same summary
    after_install_steps(&ws, &st, skip_compile, true)?;

    // things to look at: one section each
    // the same peer conflicts as last time: one line (they're shown in full when they change, or --verbose)
    let notes_path = ws.root.join("node_modules").join(".bitx-install-notes.json");
    let conflicts_key = {
        let mut keys: Vec<String> = r.peer_conflicts.iter().map(|c| format!("{}@{}<{}", c.name, c.chosen, c.unsatisfied.iter().map(|(w, rng)| format!("{w}:{rng}")).collect::<Vec<_>>().join(","))).collect();
        keys.sort();
        bit_core::hash::sha1_hex(keys.join("\n").as_bytes())
    };
    let seen_before = std::fs::read(&notes_path).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()).is_some_and(|v| v["peerConflicts"] == conflicts_key.as_str());
    let _ = std::fs::write(&notes_path, serde_json::to_vec(&serde_json::json!({ "peerConflicts": conflicts_key }))?);
    if !r.peer_conflicts.is_empty() && seen_before && !verbose {
        let n = r.peer_conflicts.len();
        println!("\n {} {}  {}", st.yellow("⚠"), st.bold(&format!("{n} peer {}", plural(n, "conflict", "conflicts"))), st.dim("unchanged · bitx install --verbose"));
    } else if !r.peer_conflicts.is_empty() {
        let n = r.peer_conflicts.len();
        println!(
            "\n {} {}  {}",
            st.yellow("⚠"),
            st.bold(&format!("{n} peer {}", plural(n, "conflict", "conflicts"))),
            st.dim("the workspace uses one version; these envs ask for another")
        );
        let shown = if verbose || n <= 6 { n } else { 5 };
        let rows: Vec<(String, String)> = r.peer_conflicts.iter().take(shown).map(|c| (format!("{} {}", c.name, c.chosen), wanted_by(&c.unsatisfied, verbose))).collect();
        let width = rows.iter().map(|(p, _)| p.chars().count()).max().unwrap_or(0);
        for (pkg, who) in rows {
            println!("   {pkg:<width$}  {}", st.dim(&who));
        }
        if n > shown {
            println!("   {}", st.dim(&format!("+ {} more  (bitx install --verbose)", n - shown)));
        }
    }
    // roots are off, and two apps would get different versions of a peer through shared components
    if let Some(hint) = &r.roots_hint {
        println!("\n {} {}", st.yellow("⚠"), hint);
    }
    if !r.vulnerable.is_empty() {
        // one row per package: its affected versions and advisories
        let mut by_pkg: Vec<(String, Vec<String>, Vec<String>)> = Vec::new();
        for (spec, ids) in &r.vulnerable {
            let (name, version) = match spec.rfind('@').filter(|i| *i > 0) {
                Some(i) => (&spec[..i], &spec[i + 1..]),
                None => (spec.as_str(), ""),
            };
            match by_pkg.iter_mut().find(|(n, _, _)| n == name) {
                Some((_, versions, advisories)) => {
                    versions.push(version.to_string());
                    for id in ids {
                        if !advisories.contains(id) {
                            advisories.push(id.clone());
                        }
                    }
                }
                None => by_pkg.push((name.to_string(), vec![version.to_string()], ids.clone())),
            }
        }
        let n = r.vulnerable.len();
        println!(
            "\n {} {}  {}",
            st.yellow("⚠"),
            st.bold(&format!("{n} new package {} with known vulnerabilities", plural(n, "version", "versions"))),
            st.dim("bitx audit for details")
        );
        let shown = if verbose || by_pkg.len() <= 6 { by_pkg.len() } else { 5 };
        let rows: Vec<(String, String)> = by_pkg.iter().take(shown).map(|(name, versions, ids)| (format!("{name} {}", versions.join(", ")), ids.join(", "))).collect();
        let width = rows.iter().map(|(p, _)| p.chars().count()).max().unwrap_or(0);
        for (pkg, ids) in rows {
            println!("   {pkg:<width$}  {}", st.dim(&ids));
        }
        if by_pkg.len() > shown {
            println!("   {}", st.dim(&format!("+ {} more packages  (bitx install --verbose)", by_pkg.len() - shown)));
        }
    }
    if let Some(why) = &r.osv_unavailable {
        println!("\n {} couldn't check new packages against osv.dev  {}", st.yellow("⚠"), st.dim(why));
    }
    if !r.held_back.is_empty() {
        println!("\n {} {}", st.dim("⏳"), st.bold(&format!("held back: under {}h old", r.min_release_age_hours)));
        for (pkg, newest, picked) in &r.held_back {
            println!("   {pkg} {}", st.dim(&format!("{newest} → using {picked}")));
        }
    }
    if !r.integrity_replaced.is_empty() {
        let n = r.integrity_replaced.len();
        println!(
            "\n {} {}  {}",
            st.yellow("⚠"),
            st.bold(&format!("accepted the registry's integrity for {n} package{}", if n == 1 { "" } else { "s" })),
            st.dim("the recorded integrity (a component's dependency graph, or the lockfile) matched no tarball the registry serves; recorded in bit.lock (review it in the diff)")
        );
        for p in r.integrity_replaced.iter().take(if verbose { usize::MAX } else { 5 }) {
            println!("   {p}");
        }
        if !verbose && n > 5 {
            println!("   {}", st.dim(&format!("+ {} more  (bitx install --verbose)", n - 5)));
        }
    }
    if !r.resolve_skipped.is_empty() {
        println!("\n {} {}", st.yellow("◌"), st.bold("not resolved yet (unsupported spec)"));
        for s in &r.resolve_skipped {
            println!("   {s}");
        }
    }
    if !r.scripts_built.is_empty() {
        println!("\n {} {}", st.green("⚙"), st.bold(&format!("ran install scripts of {} {}", r.scripts_built.len(), plural(r.scripts_built.len(), "package", "packages"))));
        for p in &r.scripts_built {
            println!("   {p}");
        }
    }
    if !r.scripts_warned.is_empty() {
        println!("\n {} {}  {}", st.yellow("⚠"), st.bold("install scripts not run (allowScripts: \"warn\")"), r.scripts_warned.join(", "));
    }
    if !r.scripts_ignored.is_empty() {
        let shown: Vec<&str> = r.scripts_ignored.iter().take(8).map(String::as_str).collect();
        println!(
            "\n {} {}  {}{}",
            st.dim("◌"),
            st.bold(&format!("{} {} with install scripts not allowed to run", r.scripts_ignored.len(), plural(r.scripts_ignored.len(), "package", "packages"))),
            shown.join(", "),
            if r.scripts_ignored.len() > 8 { format!(" + {} more", r.scripts_ignored.len() - 8) } else { String::new() }
        );
        println!("   {}", st.dim("allow one: bitx install --allow-scripts=<package> (saved to workspace.jsonc allowScripts)"));
    }
    if !r.unresolved.is_empty() {
        println!("\n {} {}", st.yellow("⚠"), st.bold(&format!("{} {} the registry couldn't resolve (not installed)", r.unresolved.len(), plural(r.unresolved.len(), "package", "packages"))));
        for f in r.unresolved.iter().take(10) {
            println!("   {f}");
        }
        if r.unresolved.len() > 10 {
            println!("   {}", st.dim(&format!("+ {} more", r.unresolved.len() - 10)));
        }
    }
    if !r.failures.is_empty() {
        println!("\n {} {}", st.red("✖"), st.bold(&format!("{} {}", r.failures.len(), plural(r.failures.len(), "failure", "failures"))));
        for f in r.failures.iter().take(10) {
            println!("   {f}");
        }
        if r.failures.len() > 10 {
            println!("   {}", st.dim(&format!("+ {} more", r.failures.len() - 10)));
        }
        // an incomplete install fails the command (scripts, CI): it's not recorded as installed either
        std::process::exit(1);
    }
    if prefetch {
        runtime_for_workspace(&st, &ws);
    }
    prune_after_install(&st, &ws);
    Ok(())
}

/// What install says after rewriting Component objects that had a tag in both versions and orphanedVersions.
fn repaired_components_line(n: usize) -> String {
    format!("repaired {n} component record{} (duplicate orphaned versions)", if n == 1 { "" } else { "s" })
}

/// The steps after installing, as rows of the install summary (legacy's install writes the workspace
/// config files and compiles): shown only when they did something. `in_block`: the summary already
/// printed its rows (else a blank line comes first).
fn after_install_steps(ws: &Workspace, st: &Style, skip_compile: bool, in_block: bool) -> Result<()> {
    let label = |l: &str| st.dim(&format!("{l:<10}"));
    let mut rows: Vec<String> = Vec::new();
    // compile first: the workspace's own envs are loaded from their build to write their config files
    if !skip_compile {
        let prog = crate::progress_view::Progress::start("compile");
        let r = bit_core::compile::compile(ws, &[], false);
        prog.finish();
        let r = r?;
        if r.compiled > 0 || !r.errors.is_empty() || !r.unsupported.is_empty() {
            let comps = if r.compiled == 1 { "component" } else { "components" };
            rows.push(format!("   {} {} {comps} · {} up to date  {}", label("compiled"), thousands(r.compiled), thousands(r.up_to_date), st.dim(&duration(r.ms))));
            if !r.unsupported.is_empty() {
                rows.push(format!("   {} {}", label(""), st.yellow(&format!("{} need a compiler bitx doesn't have natively yet (bitx compile)", r.unsupported.len()))));
            }
            if !r.errors.is_empty() {
                rows.push(format!("   {} {}", label(""), st.red(&format!("{} failed to compile (bitx compile)", r.errors.len()))));
            }
        }
    }
    if bit_core::ws_config::enabled(ws) {
        let started = Instant::now();
        match bit_core::ws_config::write(ws, &bit_core::ws_config::WsConfigOptions::default()) {
            Ok(r) if r.up_to_date => {}
            Ok(r) => {
                let kinds: Vec<String> = r.writers.iter().map(|(w, _, _)| w.clone()).collect();
                rows.push(format!("   {} {} changed · {} up to date · {}  {}", label("config"), r.changed.len(), r.unchanged, kinds.join(", "), st.dim(&duration(started.elapsed().as_millis()))));
                if !r.skipped.is_empty() {
                    rows.push(format!("   {} {}", label(""), st.dim(&format!("{} you wrote left as they are (bitx ws-config write --force overrides them)", r.skipped.len()))));
                }
                // core envs' writers aren't supported: known, shown by `bitx ws-config`, not on every install
                for (env, why) in r.envs_failed.iter().filter(|(_, w)| w != bit_core::ws_config::CORE_ENV_NOTE) {
                    rows.push(format!("   {} {}", label(""), st.dim(&format!("{env}: {why}"))));
                }
            }
            Err(e) => rows.push(format!("   {} {}", label("config"), st.yellow(&format!("not written: {e:#}")))),
        }
    }
    if !rows.is_empty() && !in_block {
        println!();
    }
    for r in rows {
        println!("{r}");
    }
    Ok(())
}

/// "env-a wants ^2.0.0 · env-b wants ^1.6" - envs without their versions, each (env, range) once.
fn wanted_by(unsatisfied: &[(String, String)], verbose: bool) -> String {
    let mut seen: Vec<(String, String)> = Vec::new();
    for (who, range) in unsatisfied {
        // "env x@1" and "x" are the same env
        let who = who.strip_prefix("env ").unwrap_or(who);
        let who = if verbose { who.to_string() } else { who.split('@').next().unwrap_or(who).to_string() };
        if !seen.iter().any(|(w, r)| *w == who && r == range) {
            seen.push((who, range.clone()));
        }
    }
    let per = if verbose { usize::MAX } else { 2 };
    let mut out: Vec<String> = seen.iter().take(per).map(|(w, r)| format!("{w} wants {r}")).collect();
    if seen.len() > per {
        out.push(format!("+{}", seen.len() - per));
    }
    out.join(" · ")
}

/// 4477 → "4,477"
fn thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// 834 → "834 ms", 46310 → "46.3 s"
fn duration(ms: u128) -> String {
    if ms < 1000 { format!("{ms} ms") } else { format!("{:.1} s", ms as f64 / 1000.0) }
}

pub fn lane_create(name: &str, scope: Option<&str>, alias: Option<&str>) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    let started = Instant::now();
    let c = bit_core::lane::create(&ws, name, scope)?;
    let from = match &c.forked_from {
        Some(f) => format!(" · forked from {f} ({} components)", c.components),
        None => String::new(),
    };
    println!(" {} {}  {}", st.green("✓"), st.bold(&format!("created lane {}", c.id)), st.dim(&format!("{} ms{from}", started.elapsed().as_millis())));
    println!("   {} switched to lane {} {}", st.magenta("⎇"), st.bold(&c.id.to_string()), st.dim("(not exported yet)"));
    if let Some(a) = alias {
        bit_core::lane::alias(&ws, &c.id.to_string(), a)?;
        println!("   {} aliased locally as {}", st.dim("·"), st.bold(a));
    }
    if !c.moved_from_main.is_empty() {
        println!("   {} moved {} unexported snap(s) from main to the lane; main is back at its remote state", st.cyan("↪"), c.moved_from_main.len());
        for id in &c.moved_from_main {
            println!("     {}", st.dim(&id.to_string()));
        }
    }
    Ok(())
}

pub fn test(args: &[String], unmodified: bool, junit: Option<&std::path::Path>) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    let started = Instant::now();
    let groups = bit_core::test_runner::plan(&ws, args, unmodified)?;
    if groups.is_empty() {
        if args.is_empty() && !unmodified {
            println!(" {} no new or modified components with tests  {}", st.dim("·"), st.dim("(bitx test -u tests every component)"));
        } else {
            println!(" {} no spec files in the selected components", st.dim("·"));
        }
        return Ok(());
    }
    let mut results: Vec<(String, usize, Option<bool>, String)> = Vec::new();
    // per spec file results, for --junit: each run writes its own file, read back after it
    let mut file_results: Vec<bit_core::test_runner::FileResult> = Vec::new();
    let results_file = std::env::temp_dir().join(format!("bitx-test-results-{}.json", std::process::id()));
    // Jest runs compiled code, and a test can load its workspace dependencies' too: compile what's stale
    if groups.iter().any(|g| matches!(g.runner, bit_core::test_runner::Runner::Jest { .. })) {
        let prog = crate::progress_view::Progress::start("compile");
        let r = bit_core::compile::compile(&ws, &[], false);
        prog.finish();
        r?;
    }
    // in CI: each runner's output in a group, its failed tests annotated (Jest's from its results)
    let ci = bit_core::ci_format::format().is_some();
    let mut failures: Vec<bit_core::ci_format::Annotation> = Vec::new();
    for g in &groups {
        let n = g.components.len();
        let specs: usize = g.components.iter().map(|c| c.specs.len()).sum();
        if ci && !matches!(g.runner, bit_core::test_runner::Runner::Unsupported(_)) {
            bit_core::ci_format::group(&format!("{} · {n} component{} · {specs} spec file{}", g.label, if n == 1 { "" } else { "s" }, if specs == 1 { "" } else { "s" }));
        }
        match &g.runner {
            bit_core::test_runner::Runner::Unsupported(why) => {
                results.push((g.label.clone(), n, None, why.clone()));
                continue;
            }
            bit_core::test_runner::Runner::Vitest { .. } => {
                println!("\n {} {}  {}", st.cyan("▸"), st.bold(&g.label), st.dim(&format!("vitest · {n} component{} · {specs} spec file{}", if n == 1 { "" } else { "s" }, if specs == 1 { "" } else { "s" })));
            }
            bit_core::test_runner::Runner::Jest { .. } => {
                println!("\n {} {}  {}", st.cyan("▸"), st.bold(&g.label), st.dim(&format!("jest · {n} component{} · {specs} spec file{}", if n == 1 { "" } else { "s" }, if specs == 1 { "" } else { "s" })));
            }
            bit_core::test_runner::Runner::Mocha { .. } => {
                println!("\n {} {}  {}", st.cyan("▸"), st.bold(&g.label), st.dim(&format!("mocha · {n} component{} · {specs} spec file{}", if n == 1 { "" } else { "s" }, if specs == 1 { "" } else { "s" })));
            }
            bit_core::test_runner::Runner::Script(script) => {
                println!("\n {} {}  {}", st.cyan("▸"), st.bold(&g.label), st.dim(script));
            }
            bit_core::test_runner::Runner::EnvTester { .. } => {
                println!("\n {} {}  {}", st.cyan("▸"), st.bold(&g.label), st.dim(&format!("the env's own tester · {n} component{} · {specs} spec file{}", if n == 1 { "" } else { "s" }, if specs == 1 { "" } else { "s" })));
            }
        }
        let _ = std::fs::remove_file(&results_file);
        let ok = bit_core::test_runner::run(&ws, g, (junit.is_some() || ci).then_some(results_file.as_path()))?;
        if junit.is_some() || ci {
            let read = std::fs::read(&results_file).ok().and_then(|b| serde_json::from_slice::<Vec<bit_core::test_runner::FileResult>>(&b).ok()).unwrap_or_default();
            if ci {
                failures.extend(test_annotations(&ws, g, &read, ok));
            }
            file_results.extend(read);
            let _ = std::fs::remove_file(&results_file);
        }
        results.push((g.label.clone(), n, Some(ok), String::new()));
    }
    bit_core::ci_format::end_group();
    if let Some(path) = junit {
        std::fs::write(path, bit_core::test_runner::junit_xml(&groups, &file_results, &ws.root))?;
    }
    println!();
    let mut failed = false;
    for (label, n, ok, why) in &results {
        match ok {
            Some(true) => println!(" {} {label}  {}", st.green("✓"), st.dim(&format!("{n} component{}", if *n == 1 { "" } else { "s" }))),
            Some(false) => {
                failed = true;
                println!(" {} {label}  {}", st.red("✖"), st.dim(&format!("{n} component{}", if *n == 1 { "" } else { "s" })))
            }
            None => println!(" {} {label}  {}", st.yellow("◌"), st.dim(&format!("not run: {why}"))),
        }
    }
    println!(" {}", st.dim(&format!("{} ms", started.elapsed().as_millis())));
    if ci {
        for a in &failures {
            bit_core::ci_format::annotate(a);
        }
        bit_core::ci_format::summary(&test_summary(&results, &failures, started.elapsed()));
        bit_core::ci_format::finish("test");
    }
    if failed {
        std::process::exit(1);
    }
    Ok(())
}

/// A test group's failed tests as annotations: each failed test of the runner's results at its stack's frame in the
/// workspace (its spec file else), a spec file that couldn't run; a failed run without results (Mocha, Vitest, a
/// script) as one annotation of the group.
fn test_annotations(ws: &Workspace, g: &bit_core::test_runner::Group, results: &[bit_core::test_runner::FileResult], ok: bool) -> Vec<bit_core::ci_format::Annotation> {
    use bit_core::ci_format::{annotations, test_failure, Annotation, Level, PathMap};
    let paths = PathMap::new(&ws.root);
    let real = |p: &std::path::Path| p.canonical().unwrap_or_else(|_| p.to_path_buf());
    let mut out = Vec::new();
    for c in &g.components {
        let specs: Vec<std::path::PathBuf> = c.specs.iter().map(|s| real(&ws.root.join(s))).collect();
        for f in results.iter().filter(|f| specs.contains(&real(std::path::Path::new(&f.path)))) {
            let spec = paths.to_workspace(&f.path, None).unwrap_or_default();
            let mut found: Vec<bit_core::ci_format::Found> = f.tests.iter().filter(|t| t.status == "failed").map(|t| test_failure(&t.name, t.failure.as_deref().unwrap_or(""), &spec)).collect();
            if let Some(e) = &f.error {
                found.push(bit_core::ci_format::Found { level: Level::Error, file: Some(spec.clone()), line: None, col: None, code: None, test: Some("the spec file couldn't run".into()), message: e.clone() });
            }
            out.extend(annotations(&found, &paths, &c.id.to_string(), Some(&c.root_dir), "test", None));
        }
    }
    if out.is_empty() && !ok {
        out.push(Annotation { level: Level::Error, file: None, line: None, col: None, code: None, title: format!("Tests failed · {}", g.label), message: format!("{} failed: its output is in the log", g.label) });
    }
    out
}

/// `bitx test`'s job summary: each runner's result and the failed tests with their location.
fn test_summary(results: &[(String, usize, Option<bool>, String)], failures: &[bit_core::ci_format::Annotation], took: std::time::Duration) -> String {
    let failed = results.iter().any(|(_, _, ok, _)| *ok == Some(false));
    let mut md = format!("### bitx test · {}\n\n| Tests | Components | Result |\n|---|---:|---|\n", if failed { "❌ failed" } else { "✅ passed" });
    for (label, n, ok, why) in results {
        let result = match ok {
            Some(true) => "✅ passed".to_string(),
            Some(false) => "❌ failed".to_string(),
            None => format!("➖ not run: {why}"),
        };
        md.push_str(&format!("| `{label}` | {n} | {} |\n", result.replace('|', "\\|")));
    }
    if !failures.is_empty() {
        md.push_str("\n**Failed tests**\n\n");
        for a in failures.iter().take(30) {
            let at = a.file.as_ref().map(|f| format!("`{f}{}` ", a.line.map(|l| format!(":{l}")).unwrap_or_default())).unwrap_or_default();
            md.push_str(&format!("- {at}{}: {}\n", a.title, a.message.lines().next().unwrap_or("")));
        }
    }
    md.push_str(&format!("\n{}\n", bit_core::ci_format::duration(took)));
    md
}

pub fn reset(ids: &[String], all: bool, head: bool, force: bool) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    // no components named: every component with local snaps, like legacy - after confirming
    let all = all || ids.is_empty() && {
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() {
            anyhow::bail!("resetting every component asks for confirmation: run it in a terminal, name the components, or pass --all");
        }
        eprint!(" reset {} of every component with local snaps? [y/N] ", if head { "the latest local snap" } else { "all local snaps" });
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            println!(" {}", st.dim("nothing reset"));
            return Ok(());
        }
        true
    };
    let started = Instant::now();
    let r = bit_core::reset::reset_with(&ws, ids, all, head, force)?;
    println!(" {} {}  {}", st.green("✓"), st.bold(&format!("reset {} component{}", r.reset.len(), if r.reset.len() == 1 { "" } else { "s" })), st.dim(&format!("{} ms", started.elapsed().as_millis())));
    for (id, from, to) in &r.reset {
        let to = to.as_deref().map(short_version).unwrap_or("new");
        println!("   {} {}  {}", st.magenta("↺"), id, st.dim(&format!("{} → {to}", short_version(from))));
    }
    println!("   {}", st.dim("your files are unchanged: snap or tag again when ready"));
    Ok(())
}

/// `bitx reset --never-exported`: every never-exported component with local snaps goes back to new (no prompt, like legacy).
pub fn reset_never_exported(force: bool) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    let started = Instant::now();
    let r = bit_core::reset::reset_never_exported(&ws, force)?;
    if r.reset.is_empty() {
        println!(" {} no never-exported component has local snaps", st.dim("·"));
        return Ok(());
    }
    println!(" {} {}  {}", st.green("✓"), st.bold(&format!("reset {} never-exported component{}", r.reset.len(), if r.reset.len() == 1 { "" } else { "s" })), st.dim(&format!("{} ms", started.elapsed().as_millis())));
    for (id, from, _) in &r.reset {
        println!("   {} {}  {}", st.magenta("↺"), id, st.dim(&format!("{} → new", short_version(from))));
    }
    println!("   {}", st.dim("your files are unchanged: snap or tag again when ready"));
    Ok(())
}

pub fn snap(ids: &[String], message: &str, ignore_issues: Option<&str>, unmodified: bool, detach_head: bool, skip_auto_snap: bool, local_build: LocalBuild) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    let started = Instant::now();
    let prog = crate::progress_view::Progress::start("snap");
    let r = if detach_head {
        bit_core::snap::snap_detached_with(&ws, message, ids, ignore_issues, unmodified)
    } else if skip_auto_snap {
        bit_core::snap::snap_skipping_auto(&ws, message, ids, ignore_issues, unmodified)
    } else {
        bit_core::snap::snap_with(&ws, message, ids, ignore_issues, unmodified)
    };
    prog.finish();
    let r = r?;
    for (id, why) in &r.skipped {
        println!(" {} {}  {}", st.yellow("⚠"), id, st.dim(why));
    }
    if r.snapped.is_empty() {
        println!(" {} {}", st.dim("·"), "nothing to snap");
        return Ok(());
    }
    let where_ = r.lane.as_ref().map(|l| format!("lane {l}")).unwrap_or_else(|| "main".into());
    print_new_versions(&st, &format!("snapped {} component{} on {where_}", r.snapped.len(), if r.snapped.len() == 1 { "" } else { "s" }), &r.snapped, started, |s| {
        let from = if s.previous.is_empty() { "new" } else { &s.previous[..7.min(s.previous.len())] };
        format!("{} → {}", st.dim(from), &s.hash[..7])
    });
    build_new_versions(&ws, &st, &r.snapped, &local_build, bit_core::build_pipeline::Deploy::Snap)?;
    println!(" {} {}", st.dim("next ›"), "bitx export");
    Ok(())
}

/// `--build` / `--skip-build` of a tag or snap, and legacy's build-pipeline flags.
#[derive(Clone, Default)]
pub struct LocalBuild {
    pub build: bool,
    pub skip_build: bool,
    /// no tester task
    pub skip_tests: bool,
    /// tasks left out of the pipeline (comma-separated: a name, an aspect id or `<aspect>:<name>`)
    pub skip_tasks: Option<String>,
    /// test failures don't fail the build
    pub loose: bool,
    /// a failed build keeps the new versions (without its artifacts) instead of undoing them
    pub ignore_build_errors: bool,
}

/// A comma-separated task list (`--skip-tasks`, `--tasks`), trimmed.
pub(crate) fn split_tasks(list: Option<&str>) -> Vec<String> {
    list.unwrap_or_default().split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect()
}

/// Whether the `force_local_build` config (legacy's CFG_FORCE_LOCAL_BUILD) asks every tag and snap to build locally.
pub(crate) fn force_local_build() -> bool {
    bit_core::remote::GlobalConfig::load().get("force_local_build").is_some_and(|v| v == "true")
}

/// The local build of the versions a tag or snap just created. Asked for (`--build`, or the `force_local_build`
/// config): legacy's whole pipeline on every new version - the env's build pipeline, then the snap or tag pipeline
/// (`deploy`) - and a failed build fails the command and undoes the new versions, as legacy's tag never creates them
/// (`--loose`: test and lint failures don't count; `--ignore-build-errors`: the versions stay, unbuilt). Otherwise
/// the components whose scope is a `file://` remote are built by default - bitx's compile and pack, nothing else will
/// ever build them - unless `--skip-build`; their failures are warnings (the version is there, not installable as a
/// package until built). Returns whether anything was built.
fn build_new_versions(ws: &Workspace, st: &Style, snapped: &[bit_core::snap::Snapped], opts: &LocalBuild, deploy: bit_core::build_pipeline::Deploy) -> Result<bool> {
    let explicit = opts.build || (force_local_build() && !opts.skip_build);
    let file_scopes = bit_core::file_remote::remotes_at(&ws.root);
    let versions: Vec<(bit_core::models::ComponentId, String)> = snapped
        .iter()
        .filter(|s| explicit || (!opts.skip_build && file_scopes.contains_key(&s.id.scope)))
        .map(|s| (s.id.clone(), s.hash.clone()))
        .collect();
    if versions.is_empty() {
        return Ok(false);
    }
    let pipeline = explicit.then(|| bit_core::build_pipeline::PipelineOptions {
        deploy: Some(deploy),
        skip_tests: opts.skip_tests,
        skip_tasks: split_tasks(opts.skip_tasks.as_deref()),
        tasks: Vec::new(),
        loose: opts.loose,
    });
    let r = run_local_build(ws, st, &versions, &bit_core::local_build::BuildOptions { pipeline, env_compiler: false, env_tasks: Default::default() }, explicit)?;
    if explicit && !r.failed.is_empty() {
        let msg = r.error_message(opts.loose).unwrap_or_else(|| r.failed.iter().map(|(id, why)| format!("{id}: {why}")).collect::<Vec<_>>().join("\n"));
        if opts.ignore_build_errors {
            println!(" {} {}", st.yellow("⚠"), st.dim("--ignore-build-errors: the versions are kept, the failed ones without their build artifacts"));
            return Ok(!r.built.is_empty());
        }
        let ids: Vec<String> = snapped.iter().map(|s| s.id.to_string()).collect();
        let undone = match bit_core::reset::reset_with(ws, &ids, false, true, true) {
            Ok(_) => "the new versions were reset: nothing was created".to_string(),
            Err(e) => format!("resetting the new versions failed ({e:#}): bitx reset them"),
        };
        anyhow::bail!("{}\n\n{undone}\n\nthe tasks' full output: {}", bit_core::local_build::condense_for_terminal(&msg), bit_core::build_pipeline::output_log().display());
    }
    Ok(!r.built.is_empty())
}

/// The local build pipeline on `versions`, its tasks and results printed: each task as legacy's progress line
/// (`[Pkg: PackComponents] Packing components into a .tgz file`) with its result and time, the packages built,
/// each failure (`strict`: an error, else a warning).
pub(crate) fn run_local_build(ws: &Workspace, st: &Style, versions: &[(bit_core::models::ComponentId, String)], opts: &bit_core::local_build::BuildOptions, strict: bool) -> Result<bit_core::local_build::BuildReport> {
    let prog = crate::progress_view::Progress::start("build");
    let r = bit_core::local_build::build(ws, versions, opts);
    prog.finish();
    let r = r?;
    print_build_tasks(st, &r.tasks, opts.loose());
    // in CI: legacy's closing count and the problems annotated (a ci run's summary has the build's tables)
    if bit_core::ci_format::format().is_some() && !r.tasks.is_empty() {
        println!(" {}", bit_core::ci_format::legacy_total(&r.tasks));
        for a in bit_core::ci_format::build_annotations(ws, &r.tasks, opts.loose()) {
            bit_core::ci_format::annotate(&a);
        }
    }
    if !r.built.is_empty() {
        println!(" {} {}  {}", st.green("✓"), st.bold(&format!("built {} component{} locally", r.built.len(), if r.built.len() == 1 { "" } else { "s" })), st.dim(&format!("{} ms", r.ms)));
        for (_, pkg) in &r.built {
            println!("   {} {}", st.cyan("▣"), pkg);
        }
    }
    for (id, why) in &r.warnings {
        println!(" {} {}  {}", st.yellow("⚠"), id, st.dim(&format!("--loose: {}", why.lines().next().unwrap_or(""))));
    }
    for (id, why) in &r.failed {
        println!(" {} {}  {}", if strict { st.red("✗") } else { st.yellow("⚠") }, id, st.dim(&format!("build failed: {why}")));
    }
    Ok(r)
}

/// Each task of a build as legacy's pipeline logs it: `✓ [Compiler: TSCompiler] compile components … 1.2s`, with
/// where it ran (`native`: bitx's implementation; `runtime`: the task's own code, through Bit's runtime).
/// A build's end, in a terminal: how many components built, the failed ones with their task and first error, the
/// components per env, legacy's task counts and the time.
fn print_build_summary(st: &Style, tasks: &[bit_core::local_build::TaskRun], components: usize, loose: bool, took: std::time::Duration) {
    use std::collections::BTreeMap;
    // per component: the first task that failed it (a task --loose lets through is a warning, not a failure)
    let mut failed: BTreeMap<String, (String, String)> = BTreeMap::new();
    for t in tasks.iter().filter(|t| !(loose && t.is_loose_task())) {
        for (id, errs) in t.failed() {
            let text = errs.join("\n");
            let tests = text.lines().filter(|l| l.trim_start().starts_with("● ") && l.starts_with(' ')).count();
            let first = text
                .lines()
                .map(|l| l.trim())
                .find(|l| l.contains("Error") || l.contains("error TS") || l.starts_with("✖"))
                .or_else(|| text.lines().map(|l| l.trim()).find(|l| !l.is_empty() && !l.starts_with('●')))
                .unwrap_or("")
                .to_string();
            // a path inside the build directory reads from the component's folder (`…/capsules/<hash>/<dir>/f.ts` → `<dir>/f.ts`)
            let first = match first.find("/capsules/").and_then(|i| first[i + 10..].find('/').map(|j| (i, i + 10 + j + 1))) {
                Some((i, after)) => {
                    let start = first[..i].rfind(|c: char| c.is_whitespace() || c == '\'' || c == '"').map_or(0, |k| k + 1);
                    format!("{}{}", &first[..start], &first[after..])
                }
                None => first,
            };
            let first: String = if first.chars().count() > 110 { format!("{}…", first.chars().take(110).collect::<String>()) } else { first };
            let what = if tests > 0 { format!("{tests} test{}: {first}", if tests == 1 { "" } else { "s" }) } else { first };
            failed.entry(id.to_string()).or_insert((format!("{} · {}", t.name, t.env.as_deref().unwrap_or("")), what));
        }
    }
    let time = crate::progress_view::duration(took);
    if failed.is_empty() {
        println!(" {} {}  {}", st.green("✓"), st.bold(&format!("{components} component{} built", if components == 1 { "" } else { "s" })), st.dim(&time));
    } else {
        println!(" {} {}  {}", st.red("✖"), st.bold(&format!("{} of {components} components built · {} failed", components.saturating_sub(failed.len()), failed.len())), st.dim(&time));
        let width = failed.keys().map(|k| k.len()).max().unwrap_or(0).min(60);
        for (id, (task, first)) in &failed {
            println!("   {} {id:<width$}  {}", st.red("✗"), st.dim(&format!("{task} · {first}")));
        }
    }
    // the components per env (the first task of an env ran on all of them)
    let mut per_env: Vec<(String, usize)> = Vec::new();
    for t in tasks {
        let env = t.env.clone().unwrap_or_else(|| "(no env)".into());
        if !per_env.iter().any(|(e, _)| *e == env) && !t.components.is_empty() {
            per_env.push((env, t.components.len()));
        }
    }
    per_env.sort_by(|a, b| b.1.cmp(&a.1));
    if !per_env.is_empty() {
        println!("   {}", st.dim(&per_env.iter().map(|(e, n)| format!("{e} {n}")).collect::<Vec<_>>().join(" · ")));
    }
    let total = tasks.len();
    let skipped = tasks.iter().filter(|t| t.skipped.is_some()).count();
    let failed_tasks = tasks.iter().filter(|t| t.skipped.is_none() && t.failed().next().is_some()).count();
    println!("   {}", st.dim(&format!("Total {total} tasks. {} succeeded. {failed_tasks} failed. {skipped} skipped.", total - failed_tasks - skipped)));
}

pub(crate) fn print_build_tasks(st: &Style, tasks: &[bit_core::local_build::TaskRun], loose: bool) {
    // a big pipeline (several envs × a dozen tasks): one line per env whose tasks all passed, the others' tasks in
    // full (`--log` / BITX_BUILD_OUTPUT=all: every task)
    const FULL_UP_TO: usize = 24;
    let all = bit_core::build_pipeline::full_build_output();
    // in CI: each env's tasks in a group of their own, titled with the env's result
    if all && bit_core::ci_format::format().is_some() {
        for (env, mine) in bit_core::ci_format::by_env(tasks) {
            bit_core::ci_format::group_untimed(&bit_core::ci_format::env_title(&env, &mine));
            for t in mine {
                print_build_task(st, t, loose, "   ", false);
            }
            bit_core::ci_format::end_group();
        }
        return;
    }
    if tasks.len() > FULL_UP_TO && !all {
        let mut envs: Vec<Option<&str>> = Vec::new();
        for t in tasks {
            if !envs.contains(&t.env.as_deref()) {
                envs.push(t.env.as_deref());
            }
        }
        for env in envs {
            let mine: Vec<&bit_core::local_build::TaskRun> = tasks.iter().filter(|t| t.env.as_deref() == env).collect();
            let ms: u64 = mine.iter().map(|t| t.ms()).sum();
            let clean = mine.iter().all(|t| t.skipped.is_none() && t.failed().next().is_none());
            let name = env.unwrap_or("(no env)");
            if clean {
                println!("   {} {name}  {}", st.green("✓"), st.dim(&format!("{} tasks · {}", mine.len(), crate::progress_view::duration(std::time::Duration::from_millis(ms)))));
                continue;
            }
            println!("   {} {name}", if mine.iter().any(|t| t.failed().next().is_some() && !(loose && t.is_loose_task())) { st.red("✗") } else { st.yellow("◌") });
            let passed = mine.iter().filter(|t| t.skipped.is_none() && t.failed().next().is_none()).count();
            for t in mine.iter().filter(|t| t.skipped.is_some() || t.failed().next().is_some()) {
                print_build_task(st, t, loose, "     ", false);
            }
            if passed > 0 {
                println!("     {}", st.dim(&format!("{passed} other task{} passed", if passed == 1 { "" } else { "s" })));
            }
        }
        return;
    }
    for t in tasks {
        print_build_task(st, t, loose, "   ", true);
    }
}

fn print_build_task(st: &Style, t: &bit_core::local_build::TaskRun, loose: bool, indent: &str, with_env: bool) {
    {
        let line = format!("{} {}", t.label(), t.description);
        let time = format!("{} · {}", if t.native { "native" } else { "runtime" }, crate::progress_view::duration(std::time::Duration::from_millis(t.ms())));
        let env = if with_env { t.env.as_deref().map(|e| format!("{e} · ")).unwrap_or_default() } else { String::new() };
        match (&t.skipped, t.failed().count()) {
            (Some(why), _) => println!("{indent}{} {line}  {}", st.yellow("◌"), st.dim(&format!("{env}not run: {why}"))),
            (None, 0) => println!("{indent}{} {line}  {}", st.green("✓"), st.dim(&format!("{env}{time}"))),
            (None, n) if loose && t.is_loose_task() => println!("{indent}{} {line}  {}", st.yellow("⚠"), st.dim(&format!("{env}{n} failed, allowed by --loose · {time}"))),
            (None, n) => println!("{indent}{} {line}  {}", st.red("✗"), st.dim(&format!("{env}{n} failed · {time}"))),
        }
    }
}

/// The result of a snap or tag: the components changed in full (up to a dozen), the dependents
/// snapped along with them as a count per scope - `bitx log` / `bitx export --dry-run` list them all.
fn print_new_versions(st: &Style, title: &str, snapped: &[bit_core::snap::Snapped], started: Instant, change: impl Fn(&bit_core::snap::Snapped) -> String) {
    // dependents snapped along change no files (a component whose only change is config shows with them)
    let (direct, auto): (Vec<_>, Vec<_>) = snapped.iter().partition(|s| s.files_changed > 0);
    let mut counts = vec![format!("{} changed", direct.len())];
    if !auto.is_empty() {
        counts.push(format!("{} dependent{}", auto.len(), if auto.len() == 1 { "" } else { "s" }));
    }
    counts.push(crate::progress_view::duration(started.elapsed()));
    println!(" {} {}  {}", st.green("✓"), st.bold(title), st.dim(&counts.join(" · ")));
    const SHOWN: usize = 12;
    for s in direct.iter().take(SHOWN) {
        println!("   {} {}  {}", st.cyan("◆"), s.id, change(s));
    }
    if direct.len() > SHOWN {
        println!("   {}", st.dim(&format!("… {} more changed", direct.len() - SHOWN)));
    }
    if !auto.is_empty() {
        let mut per_scope: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
        for s in &auto {
            *per_scope.entry(s.id.scope.as_str()).or_default() += 1;
        }
        let mut per_scope: Vec<(&str, usize)> = per_scope.into_iter().collect();
        per_scope.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        let shown: Vec<String> = per_scope.iter().take(4).map(|(s, n)| format!("{s} {n}")).collect();
        let more = per_scope.len().saturating_sub(4);
        println!(
            "   {} {}  {}{}",
            st.dim("⟳"),
            format!("{} dependent{} updated with them", auto.len(), if auto.len() == 1 { "" } else { "s" }),
            st.dim(&shown.join(" · ")),
            if more > 0 { st.dim(&format!(" · +{more} scopes")) } else { String::new() }
        );
    }
}

/// How `bitx tag` uses the API changes: `--from-api` bumps each component by its own; without it, a breaking
/// change tagged as less than a major is warned about.
/// Whether a tag (or `ci merge`) with no release type asked for bumps each component by its API change (the default):
/// `bitx config set api_bump false` (globally, or in the workspace) or `BITX_API_BUMP=0` keeps legacy's patch
pub fn api_bump_by_default() -> bool {
    let off = |v: &str| matches!(v.trim().to_lowercase().as_str(), "0" | "false" | "off" | "no");
    if let Ok(v) = std::env::var("BITX_API_BUMP") {
        return !off(&v);
    }
    let ws = std::env::current_dir().ok().and_then(|d| bit_core::workspace::Workspace::find(&d).ok());
    !bit_core::account::config_get_layered("api_bump", ws.as_ref()).ok().flatten().is_some_and(|v| off(&v))
}

pub struct ApiBump {
    pub from_api: bool,
    /// a release type or version was asked for (`--patch`, `--ver`, `--versions-file`…)
    pub release_given: bool,
}

pub fn tag(ids: &[String], message: &str, opts: &bit_core::snap::TagOpts, api_bump: ApiBump, local_build: LocalBuild) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    let started = Instant::now();
    let prog = crate::progress_view::Progress::start("tag");
    // the API changes, read before the tag moves the components' versions (afterwards there's nothing to compare)
    // (with the workspace's TypeScript judging the type changes when it's installed: a tag decides a version)
    let (mut api, types) = match opts.persist {
        false => {
            let (a, t) = bit_core::api::changed_components_with_pass(&ws, true);
            (Some(a), Some(t))
        }
        true => (None, None),
    };
    // manifest mode: a package's first tag continues its manifest's version, and its API is compared with that
    // release (its git tag: `@acme/pkg@1.4.2`, `v1.4.2`…); without one there's nothing to compare
    let no_release: Vec<(String, String)> = match (api_bump.from_api, api.as_mut()) {
        (true, Some(api)) => bit_core::impact::add_first_tags(&ws, api),
        _ => Vec::new(),
    };
    let mut opts = opts.clone();
    let mut reviewed: Vec<String> = Vec::new();
    if let (true, Some(api)) = (api_bump.from_api, &api) {
        let mut m = std::collections::HashMap::new();
        for (id, c) in api {
            let release = match bit_core::api::bump(c) {
                "major" => "major",
                // a type change syntax couldn't judge: a feature until someone says it breaks
                "review" => {
                    reviewed.push(id.to_string());
                    "minor"
                }
                "minor" => "minor",
                _ => "patch",
            };
            m.insert(id.to_string(), release.to_string());
        }
        opts.releases = Some(m);
    }
    let r = bit_core::snap::tag(&ws, message, ids, &opts);
    prog.finish();
    let r = r?;
    if r.snapped.is_empty() {
        println!(" {} {}", st.dim("·"), if opts.persist { "no soft-tag found" } else { "nothing to tag" });
        return Ok(());
    }
    let n = r.snapped.len();
    // --soft: recorded, not tagged (legacy: "set to be tagged … when persisted")
    if opts.soft {
        println!(" {} {}  {}", st.cyan("◇"), st.bold(&format!("soft-tagged {n} component{}", if n == 1 { "" } else { "s" })), st.dim("to be tagged when persisted"));
        for s in &r.snapped {
            let auto = if s.auto { st.dim("  (dependency bumped)") } else { String::new() };
            println!("   {} {}  {}{auto}", st.cyan("◇"), s.id, st.dim(s.tag.as_deref().unwrap_or("")));
        }
        println!("   {}", st.dim("bitx tag --persist tags them · bitx reset --soft drops them"));
        return Ok(());
    }
    println!(" {} {}  {}", st.green("✓"), st.bold(&format!("tagged {n} component{}", if n == 1 { "" } else { "s" })), st.dim(&format!("{} ms", started.elapsed().as_millis())));
    let mut under_bumped: Vec<String> = Vec::new();
    for s in &r.snapped {
        let version = s.tag.clone().unwrap_or_default();
        let from = if s.previous_version.is_empty() { "new".to_string() } else { short_version(&s.previous_version).to_string() };
        let auto = if s.auto { st.dim("  (dependency bumped)") } else { String::new() };
        // what the API change says about the bump
        let changes = api.as_ref().and_then(|a| a.get(&s.id)).filter(|c| !c.is_empty() && !s.auto);
        let note = changes.and_then(|c| bit_core::api::summary_line(c)).map(|n| {
            let breaking = changes.is_some_and(|c| bit_core::api::bump(c) == "major");
            let major = bit_core::semver::Semver::parse(&version).zip(bit_core::semver::Semver::parse(&from)).is_some_and(|(v, f)| v.major > f.major || (f.major == 0 && v.minor > f.minor));
            if breaking && !major && !api_bump.from_api {
                under_bumped.push(s.id.to_string());
                format!("  {}", st.red(&format!("⚠ {n}")))
            } else {
                format!("  {}", st.dim(&n))
            }
        });
        println!("   {} {}  {} → {}{auto}{}", st.cyan("◆"), s.id, st.dim(&from), version, note.unwrap_or_default());
    }
    // manifest mode: the versions went into the manifests too
    if !r.manifests.is_empty() {
        let shown: Vec<&str> = r.manifests.iter().take(4).map(String::as_str).collect();
        let more = r.manifests.len().saturating_sub(shown.len());
        println!("   {} {}{}", st.dim("versions written to"), shown.join(", "), if more > 0 { st.dim(&format!(" +{more}")) } else { String::new() });
    }
    for n in &r.notes {
        println!("   {} {n}", st.yellow("⚠"));
    }
    // exports left to inference that couldn't be compared: the bump rests on what could be
    if let Some(n) = types.as_ref().filter(|_| api_bump.from_api).and_then(|t| crate::component_cmds::uncompared_note(&st, t)) {
        println!("   {n}");
    }
    // first tags with no release to compare the API with: bumped as a patch, which may be too little
    let unjudged: Vec<&(String, String)> = no_release.iter().filter(|(id, _)| !api_bump.release_given && r.snapped.iter().any(|s| s.id.to_string() == *id && !s.auto)).collect();
    if !unjudged.is_empty() {
        let list: Vec<String> = unjudged.iter().take(3).map(|(id, v)| format!("{id} ({v})")).collect();
        let more = if unjudged.len() > 3 { format!(" +{} more", unjudged.len() - 3) } else { String::new() };
        println!("   {} first tag, no release to compare the API with: {}{more} - bumped as a patch", st.yellow("⚠"), list.join(", "));
        println!("     {}", st.dim("a git tag <package>@<version> or v<version> marks the release; or bitx reset, then bitx tag --minor / --major"));
    }
    if !under_bumped.is_empty() {
        let hint = if api_bump.release_given { "the release type asked for is less than a major" } else { "tagged as a patch by default" };
        println!("   {} {}", st.red("⚠"), format!("{} with breaking API changes {hint}: bitx tag --from-api bumps by the API (or --major)", under_bumped.join(", ")));
    }
    if !reviewed.is_empty() {
        println!("   {}", st.dim(&format!("{}: type changes bumped as features - bitx api --diff to check they don't break callers", reviewed.join(", "))));
    }
    // (built here: nothing is left for a remote build)
    if !build_new_versions(&ws, &st, &r.snapped, &local_build, bit_core::build_pipeline::Deploy::Tag)? {
        println!("   {}", st.dim("bitx export to push them (Ripple builds them)"));
    }
    Ok(())
}

/// A tag as is; a snap hash shortened.
fn short_version(v: &str) -> &str {
    if bit_core::hash::is_hash(v) {
        &v[..7]
    } else {
        v
    }
}

pub fn compile(ids: &[String], force: bool, verbose: bool) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    let prog = crate::progress_view::Progress::start("compile");
    let r = bit_core::compile::compile(&ws, ids, force);
    prog.finish();
    let r = r?;
    let ok = r.errors.is_empty();
    // nothing to do: one line (the breakdown is for when something compiled, or --verbose)
    if r.compiled == 0 && ok && r.unsupported.is_empty() && r.skipped.is_empty() && !verbose {
        // up to date because something else compiled (the watcher, an install): say what, and when
        let last = bit_core::compile::last_compile(&ws).map(|(by, at)| {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(at);
            format!(" · last compiled by {by} {}", crate::list_view::ago(now.saturating_sub(at) as i64 * 1000))
        });
        println!(" {} {}{}  {}", st.green("✓"), st.bold(&format!("{} components up to date", r.up_to_date)), st.dim(&last.unwrap_or_default()), st.dim(&format!("{} ms", r.ms)));
        return Ok(());
    }
    // legacy keeps components whose env provides no compiler out of the count: doing nothing isn't compiling
    let nothing = r.compiled == 0 && r.up_to_date == 0 && ok && r.unsupported.is_empty() && !r.skipped.is_empty();
    let summary = if nothing {
        format!("nothing was compiled. {} component(s) have an env that provides no compiler.", r.skipped.len())
    } else {
        format!("compiled {} components · {} up to date", r.compiled, r.up_to_date)
    };
    println!(" {} {}  {}", if ok && !nothing { st.green("✓") } else { st.yellow("⚠") }, st.bold(&summary), st.dim(&format!("{} ms", r.ms)));
    for (id, why) in &r.skipped {
        println!("   {} {id} ... not compiled, {why}", st.yellow("⚠"));
    }
    if r.compiled > 0 || verbose {
        println!("   {} {} files transpiled · {} assets copied", st.dim("·"), r.files, r.copied);
        if r.host_files > 0 {
            println!("   {} {} files compiled by their env's own compiler (env host)", st.dim("·"), r.host_files);
        }
        for (env, (label, n)) in &r.envs {
            println!("   {} {:<44} {:>4}  {}", st.dim("·"), env, n, st.dim(label));
        }
    }
    let limit = if verbose { usize::MAX } else { 5 };
    if !r.unsupported.is_empty() {
        println!("\n {} {} components need a compiler bitx doesn't have natively yet", st.yellow("◌"), r.unsupported.len());
        for (id, why) in r.unsupported.iter().take(limit) {
            println!("   {} {}", id, st.dim(why));
        }
    }
    if !r.errors.is_empty() {
        println!("\n {} {} components failed", st.red("✖"), r.errors.len());
        for (id, e) in r.errors.iter().take(limit) {
            println!("   {}\n     {}", st.bold(&id.to_string()), e.lines().take(if verbose { 40 } else { 6 }).collect::<Vec<_>>().join("\n     "));
        }
    }
    if !ok {
        std::process::exit(1);
    }
    Ok(())
}

/// `bitx build`: legacy's build pipeline on the components, each built on its own in its capsule under
/// `build/<component>` (only its files, its dependencies resolved from the workspace's install and the other
/// capsules), the way CI and Ripple build it. Rust crates: `cargo build` in their isolated copies.
/// `bitx sign`: legacy's report (`the following N component(s) were signed with build-status "<status>"`, the
/// build's error before it), exit code 1 when the build failed unless `--always-succeed`, and the code written to
/// `--save-exit-code-file` as Ripple reads it.
pub fn sign(ids: &[String], opts: &bit_core::sign::SignOptions, always_succeed: bool, exit_code_file: Option<&std::path::Path>, legacy_output: bool, report_file: Option<&std::path::Path>) -> Result<()> {
    let st = Style::detect();
    let started = std::time::Instant::now();
    let without_version: Vec<&str> = ids.iter().filter(|i| !i.contains('@')).map(String::as_str).collect();
    if !without_version.is_empty() {
        eprintln!("{}", st.yellow(&format!("the following component-id(s) don't have a version: {}, as a result, it might sign the wrong version especially when running with lanes", without_version.join(", "))));
    }
    let scope = std::env::current_dir()?;
    let result = bit_core::sign::sign(&scope, &Remote::new(), ids, opts);
    let total_ms = started.elapsed().as_millis();
    let code = match &result {
        Ok(Some(r)) if !r.signed.is_empty() => {
            let failed = r.build_status == bit_core::sign::FAILED;
            if legacy_output {
                crate::sign_view::print_legacy(r);
                if !r.skipped.is_empty() {
                    println!("the following component(s) were already signed successfully or marked as skipped:\n{}\n", r.skipped.iter().map(|i| i.to_string()).collect::<Vec<_>>().join("\n"));
                }
                let list = r.signed.iter().map(|(id, h)| format!("{id}@{h}")).collect::<Vec<_>>().join("\n");
                let line = format!("the following {} component(s) were signed with build-status \"{}\"\n{list}", r.signed.len(), r.build_status);
                println!("{}", if failed { st.red(&st.bold(&line)) } else { st.green(&st.bold(&line)) });
            } else {
                crate::sign_view::print_nextgen(r, &st, total_ms, opts.push);
            }
            i32::from(failed && !always_succeed)
        }
        Ok(r) => {
            if let Some(r) = r {
                println!("the following component(s) were already signed successfully or marked as skipped:\n{}\n", r.skipped.iter().map(|i| i.to_string()).collect::<Vec<_>>().join("\n"));
            }
            println!("{}", st.bold("no more components left to sign"));
            0
        }
        Err(_) => 1,
    };
    if let Some(p) = exit_code_file {
        std::fs::write(p, serde_json::to_string(&serde_json::json!({ "exitCode": code }))?)?;
    }
    if let Some(p) = report_file {
        let report = match &result {
            Ok(Some(r)) => crate::sign_view::report_json(r, total_ms, code),
            Ok(None) => serde_json::json!({ "buildStatus": null, "exitCode": code, "signed": [] }),
            Err(e) => serde_json::json!({ "buildStatus": null, "exitCode": code, "error": format!("{e:#}") }),
        };
        std::fs::write(p, serde_json::to_string_pretty(&report)?)?;
    }
    result?;
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

pub fn build(ids: &[String], dir: Option<PathBuf>, unmodified: bool, tasks: Option<&str>, skip_tasks: Option<&str>, skip_tests: bool, loose: bool) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    // a pattern wins over --unmodified; neither: the new and modified components, with their dependents
    let selection: Vec<String>;
    let ids = if ids.is_empty() && !unmodified {
        selection = bit_core::compile::build_selection(&ws)?.iter().map(|id| id.to_string()).collect();
        if selection.is_empty() {
            println!(" {} {}", st.dim("·"), "no components found to build. use \"--unmodified\" flag to build all components or specify the ids to build, otherwise, only new and modified components will be built");
            return Ok(());
        }
        &selection[..]
    } else if ids.is_empty() {
        ids
    } else {
        // ids and patterns (`scope/**`, `ui/*`): what each names in the workspace - a name matching none is an error,
        // a pattern matching none says so, instead of a build of nothing reported as a success
        let bitmap = ws.bitmap()?;
        let mut matched: Vec<String> = Vec::new();
        for i in ids {
            let found = bit_core::deprecation::matching_any(&ws, &bitmap.entries, i)?;
            if found.is_empty() {
                let is_pattern = i.contains(['*', '?', '{', '[', ',', '!', '$']);
                if is_pattern {
                    println!(" {} no components match \"{i}\"", st.dim("·"));
                    return Ok(());
                }
                anyhow::bail!("component \"{i}\" was not found in the workspace");
            }
            matched.extend(found.into_iter().map(|id| id.to_string()));
        }
        matched.dedup();
        selection = matched;
        &selection[..]
    };
    let bitmap = ws.bitmap()?;
    let selected: Vec<&bit_core::workspace::BitMapEntry> = bitmap
        .entries
        .iter()
        .filter(|e| ids.is_empty() || ids.iter().any(|i| e.id().to_string() == *i || e.name() == i.as_str() || e.id().to_string().ends_with(&format!("/{i}"))))
        .collect();
    let (crates, js): (Vec<&bit_core::workspace::BitMapEntry>, Vec<&bit_core::workspace::BitMapEntry>) = selected.iter().copied().partition(|e| ws.root.join(e.root_dir()).join("Cargo.toml").is_file());
    let out = dir.unwrap_or_else(|| ws.root.join("build"));
    let started = Instant::now();
    let mut failed = 0;
    if !crates.is_empty() {
        let dirs: Vec<String> = crates.iter().map(|e| e.root_dir().to_string()).collect();
        let isolated = bit_core::cargo::isolate(&ws.root, &dirs, &out)?;
        println!(" {} {}  {}", st.bold("bitx build"), st.dim("·"), st.dim(&format!("{} component{}, each built on its own, as CI and Ripple build them · output in {}/", selected.len(), if selected.len() == 1 { "" } else { "s" }, out.strip_prefix(&ws.root).unwrap_or(&out).display())));
        for c in &isolated {
            let t = Instant::now();
            let ok = bit_core::cargo::run(&c.dir, &["build".to_string(), "--quiet".to_string()])?;
            if !ok {
                failed += 1;
            }
            println!("   {} {:<16} {}", if ok { st.green("✓") } else { st.red("✖") }, c.crate_name, st.dim(&format!("cargo build · {:.1}s", t.elapsed().as_secs_f64())));
        }
    }
    // manifest mode: a package with its own build script builds with it, as its repo does (then its own test script,
    // unless --skip-tests); the rest through their envs
    let (scripted, js): (Vec<&bit_core::workspace::BitMapEntry>, Vec<&bit_core::workspace::BitMapEntry>) = if ws.is_manifest_mode() {
        js.into_iter().partition(|e| bit_core::package_script::script(&ws.root.join(e.root_dir()), "build").is_some())
    } else {
        (Vec::new(), js)
    };
    if !scripted.is_empty() {
        let n = scripted.len();
        println!(" {} {}  {}", st.bold("bitx build"), st.dim("·"), st.dim(&format!("{n} package{} with its own build script, run as npm runs it", if n == 1 { "" } else { "s" })));
        let dirs: Vec<PathBuf> = scripted.iter().map(|e| ws.root.join(e.root_dir())).collect();
        for dir in bit_core::package_script::dependency_order(&dirs) {
            let rel = dir.strip_prefix(&ws.root).unwrap_or(&dir).display().to_string();
            let rel = if rel.is_empty() { ".".to_string() } else { rel };
            let mut steps = vec!["build"];
            if !skip_tests && bit_core::package_script::script(&dir, "test").is_some() {
                steps.push("test");
            }
            for step in steps {
                let prog = crate::progress_view::Progress::start(&format!("{rel} · {step}"));
                let r = bit_core::package_script::run(&ws.root, &dir, step)?;
                prog.finish();
                let line = bit_core::package_script::script(&dir, step).unwrap_or_default();
                println!("   {} {:<32} {}", if r.ok { st.green("✓") } else { st.red("✖") }, rel, st.dim(&format!("{step}: {line} · {:.1}s", r.took.as_secs_f64())));
                if !r.ok {
                    let lines: Vec<&str> = r.output.lines().collect();
                    for l in &lines[lines.len().saturating_sub(30)..] {
                        println!("     {}", st.dim(l));
                    }
                    if !(loose && step == "test") {
                        failed += 1;
                    }
                    break;
                }
            }
        }
    }
    if !js.is_empty() {
        if crates.is_empty() && scripted.is_empty() {
            println!(" {} {}  {}", st.bold("bitx build"), st.dim("·"), st.dim(&format!("{} component{}, each built on its own, as CI and Ripple build them · output in {}/", selected.len(), if selected.len() == 1 { "" } else { "s" }, out.strip_prefix(&ws.root).unwrap_or(&out).display())));
        }
        let ids: Vec<bit_core::models::ComponentId> = js.iter().map(|e| e.id()).collect();
        let opts = bit_core::build_pipeline::PipelineOptions { deploy: None, skip_tests, skip_tasks: split_tasks(skip_tasks), tasks: split_tasks(tasks), loose };
        // the live line (Bit's progress: loading the envs, building, testing …) until the tasks' results
        let prog = crate::progress_view::Progress::start("build");
        let report = build_pipeline_in(&ws, &out, &ids, &opts);
        prog.finish();
        // a task that threw stops the pipeline (as legacy's): the tasks that completed before it, then the throw
        if let Some(threw) = report.as_ref().err().and_then(|e| e.downcast_ref::<bit_core::build_pipeline::PipelineThrew>()) {
            print_build_tasks(&st, &threw.tasks, loose);
            if let Some((task, env)) = &threw.task {
                println!("   {} {task}  {}", st.red("✗"), st.dim(&format!("{}threw: the pipeline stopped", env.as_deref().map(|e| format!("{e} · ")).unwrap_or_default())));
            }
            println!(" {}", st.dim(&format!("the tasks' full output: {}", bit_core::build_pipeline::output_log().display())));
        }
        let report = report?;
        let compact = !bit_core::build_pipeline::full_build_output();
        if !compact {
            print_build_tasks(&st, &report.tasks, loose);
        }
        ci_build_report(&ws, &report.tasks, ids.len(), loose, started.elapsed());
        for (id, why) in &report.warnings {
            println!(" {} {}  {}", st.yellow("⚠"), id, st.dim(&format!("--loose: {}", why.lines().next().unwrap_or(""))));
        }
        // the summary, legacy's counts: "Total 44 tasks. 43 succeeded. 1 failed. 0 skipped." and the wall-clock time
        let total = report.tasks.len();
        let skipped = report.tasks.iter().filter(|t| t.skipped.is_some()).count();
        let failed_tasks = report.tasks.iter().filter(|t| t.skipped.is_none() && t.failed().next().is_some()).count();
        let mut envs: Vec<Option<&str>> = report.tasks.iter().map(|t| t.env.as_deref()).collect();
        envs.sort();
        envs.dedup();
        let summary = format!(
            "{} component{} · {} env{} · Total {total} tasks. {} succeeded. {failed_tasks} failed. {skipped} skipped. · {}",
            ids.len(),
            if ids.len() == 1 { "" } else { "s" },
            envs.len(),
            if envs.len() == 1 { "" } else { "s" },
            total - failed_tasks - skipped,
            crate::progress_view::duration(started.elapsed())
        );
        if compact {
            print_build_summary(&st, &report.tasks, ids.len(), loose, started.elapsed());
        }
        if let Some(msg) = report.error_message(loose) {
            if compact {
                println!("\n {}", st.dim("details:"));
                println!(" {}", st.dim(&format!("the tasks' full output: {}", bit_core::build_pipeline::output_log().display())));
                anyhow::bail!("{}", bit_core::local_build::condense_for_terminal(&msg));
            }
            println!(" {} {}", st.red("✖"), summary);
            println!(" {}", st.dim(&format!("the tasks' full output: {}", bit_core::build_pipeline::output_log().display())));
            anyhow::bail!("{}", bit_core::local_build::condense_for_terminal(&msg));
        }
        if crates.is_empty() && scripted.is_empty() {
            if !compact {
                println!(" {} {}", st.green("✓"), summary);
            }
            return Ok(());
        }
    }
    println!(" {} {}", if failed == 0 { st.green("✓") } else { st.red("✖") }, st.dim(&crate::progress_view::duration(started.elapsed())));
    if failed > 0 {
        anyhow::bail!("{failed} component(s) failed to build");
    }
    Ok(())
}

/// A build's results the CI's way: legacy's closing count, each problem annotated on its source line, the job
/// summary (per env, the failures). Nothing outside CI.
fn ci_build_report(ws: &Workspace, tasks: &[bit_core::local_build::TaskRun], components: usize, loose: bool, took: std::time::Duration) {
    if bit_core::ci_format::format().is_none() {
        return;
    }
    // (the compact summary has the count already)
    if bit_core::build_pipeline::full_build_output() {
        println!(" {}", bit_core::ci_format::legacy_total(tasks));
    }
    let notes = bit_core::ci_format::build_annotations(ws, tasks, loose);
    for a in &notes {
        bit_core::ci_format::annotate(a);
    }
    bit_core::ci_format::summary(&bit_core::ci_format::build_summary(tasks, &notes, components, loose, took));
    bit_core::ci_format::finish("build");
}

/// The build pipeline on workspace components in the workspace's capsules, then the capsules copied to
/// `out/<component>`; the tasks as they ran.
fn build_pipeline_in(ws: &Workspace, out: &Path, ids: &[bit_core::models::ComponentId], opts: &bit_core::build_pipeline::PipelineOptions) -> Result<bit_core::local_build::BuildReport> {
    let build_root = bit_core::build_pipeline::prepare_root(ws)?;
    let root = &build_root.dir;
    let capsules = bit_core::build_pipeline::workspace_capsules(ws, ids, root)?;
    bit_core::build_pipeline::link_root_node_modules(ws, root, &capsules)?;
    let started = Instant::now();
    let run = bit_core::build_pipeline::run(ws, &capsules, root, opts);
    // what built, even when a task failed (its output is what there is to look at)
    bit_core::build_pipeline::mirror_capsules(&capsules, out)?;
    Ok(bit_core::local_build::BuildReport { tasks: run?.tasks, ms: started.elapsed().as_millis(), ..Default::default() })
}

/// One watch event, printed (stderr, so an app's own output stays on stdout).
fn print_watch_event(st: &Style, e: bit_core::watch::Event) {
    match e {
        bit_core::watch::Event::Compiled { ids, files, ms, errors } => {
            let names: Vec<String> = ids.iter().map(|i| i.name.clone()).collect();
            if errors.is_empty() {
                eprintln!(" {} {} {}", st.magenta("↻"), names.join(", "), st.dim(&format!("recompiled · {files} file{} · {ms} ms", if files == 1 { "" } else { "s" })));
            } else {
                for (id, err) in errors {
                    eprintln!(" {} {} {}", st.red("✖"), id.name, st.dim(err.lines().next().unwrap_or("")));
                }
            }
        }
        bit_core::watch::Event::Ready(_) | bit_core::watch::Event::Ignored(_) | bit_core::watch::Event::Touched(_) => {}
        bit_core::watch::Event::Ipc { name, compiled } => {
            let what = if compiled > 0 { format!("{compiled} component{} recompiled", if compiled == 1 { "" } else { "s" }) } else { "event from another process".into() };
            eprintln!(" {} {name} {}", st.magenta("⇣"), st.dim(&what));
        }
        bit_core::watch::Event::Components { added, removed } => {
            for id in added {
                println!(" {} {id} added", st.green("+"));
            }
            for id in removed {
                println!(" {} {id} removed", st.red("-"));
            }
        }
    }
}

/// `bitx watch`
pub fn watch() -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    let r = bit_core::compile::compile(&ws, &[], false)?;
    println!(" {} {} {}", st.green("▸"), st.bold("bitx watch"), st.dim(&format!("· {} compiled, {} up to date · watching for changes (ctrl-c to stop)", r.compiled, r.up_to_date)));
    bit_core::watch::watch(&ws, |e| print_watch_event(&st, e))
}

/// `bitx run <app> -w`: the app, natively, with component changes recompiled while it runs
pub fn run_app_watching(app: Option<&str>, port: Option<u16>, skip_compile: bool) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    let started = Instant::now();
    let p = bit_core::run::prepare(&ws, app, !skip_compile)?;
    let compiled = match &p.compile {
        Some(r) if !r.errors.is_empty() => format!(" · compile: {} failed", r.errors.len()),
        Some(r) => format!(" · compiled {} ({} up to date)", r.compiled, r.up_to_date),
        None => String::new(),
    };
    println!(
        " {} {} {}  {}",
        st.green("▸"),
        st.bold(&format!("bitx run {} -w", p.app.name)),
        st.dim(&format!("· {} · {}", p.app.app_type, p.app.id)),
        st.dim(&format!("ready in {} ms{compiled} · watching component changes", started.elapsed().as_millis()))
    );
    let root = ws.root.clone();
    std::thread::spawn(move || {
        let st = Style::detect();
        if let Ok(ws) = Workspace::find(&root) {
            if let Err(e) = bit_core::watch::watch(&ws, |e| print_watch_event(&st, e)) {
                eprintln!(" {} {}", st.red("✖"), st.dim(&format!("watch stopped: {e:#}")));
            }
        }
    });
    let code = bit_core::run::start(&ws, &p.app, port)?;
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

pub fn run_app(app: Option<&str>, port: Option<u16>, skip_compile: bool) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    let started = Instant::now();
    let p = bit_core::run::prepare(&ws, app, !skip_compile)?;
    let compiled = match &p.compile {
        Some(r) if !r.errors.is_empty() => format!(" · compile: {} failed", r.errors.len()),
        Some(r) => format!(" · compiled {} ({} up to date)", r.compiled, r.up_to_date),
        None => String::new(),
    };
    println!(
        " {} {} {}  {}",
        st.green("▸"),
        st.bold(&format!("bitx run {}", p.app.name)),
        st.dim(&format!("· {} · {}", p.app.app_type, p.app.id)),
        st.dim(&format!("ready in {} ms{compiled}", started.elapsed().as_millis()))
    );
    let code = bit_core::run::start(&ws, &p.app, port)?;
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

pub fn why(package: &str, all: bool, json_out: bool) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    let started = Instant::now();
    let w = bit_core::why::why(&ws, package)?;
    if json_out {
        let versions: Vec<_> = w
            .versions
            .iter()
            .map(|v| serde_json::json!({ "version": v.version, "ids": v.ids, "atRoot": v.at_root, "dependents": v.dependents,
                "components": v.components.iter().map(|(c, chain)| serde_json::json!({ "component": c, "via": chain })).collect::<Vec<_>>() }))
            .collect();
        println!("{}", serde_json::to_string_pretty(&serde_json::json!({ "name": w.name, "peer": w.peer, "conflicts": w.conflicts, "versions": versions }))?);
        return Ok(());
    }
    let name = ws.root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    println!(
        " {} {} {}  {}",
        st.bold(&format!("bitx why {package}")),
        st.dim("·"),
        st.cyan(&name),
        st.dim(&format!("{} version{} · {} ms", w.versions.len(), if w.versions.len() == 1 { "" } else { "s" }, started.elapsed().as_millis()))
    );
    if w.versions.is_empty() {
        println!("\n {}", st.dim(&format!("{package} isn't installed in this workspace")));
        return Ok(());
    }
    let short = |id: &str| id.split('(').next().unwrap_or(id).to_string();
    for v in &w.versions {
        let mut tags = Vec::new();
        if w.peer.as_deref() == Some(v.version.as_str()) {
            tags.push(st.green("the workspace's one version (peer)"));
        }
        if v.at_root {
            tags.push(st.dim("at the root"));
        }
        if v.ids.len() > 1 {
            tags.push(st.yellow(&format!("{} copies (different peers)", v.ids.len())));
        }
        println!("\n {} {}  {}", st.bold(&w.name), st.cyan(&v.version), tags.join(st.dim(" · ").as_str()));
        let direct = v.components.iter().filter(|(_, c)| c.is_empty()).count();
        println!("   {}", st.dim(&format!("{} components use it ({} directly) · {} packages depend on it", v.components.len(), direct, v.dependents)));
        let limit = if all { usize::MAX } else { 6 };
        for (comp, chain) in v.components.iter().take(limit) {
            let via = if chain.is_empty() { st.dim("directly") } else { format!("{} {}", st.dim("via"), chain.iter().map(|c| short(c)).collect::<Vec<_>>().join(&st.dim(" → "))) };
            println!("   {} {}  {}", st.dim("·"), comp, via);
        }
        if v.components.len() > limit {
            println!("   {}", st.dim(&format!("… {} more (--all)", v.components.len() - limit)));
        }
    }
    if !w.conflicts.is_empty() {
        println!("\n {} {}@{} (the workspace's version) is outside what these ask for:", st.yellow("⚠"), w.name, w.peer.clone().unwrap_or_default());
        for (who, range) in w.conflicts.iter().take(if all { usize::MAX } else { 6 }) {
            println!("   {} {} wants {}", st.dim("·"), who, range);
        }
        if !all && w.conflicts.len() > 6 {
            println!("   {}", st.dim(&format!("… {} more (--all)", w.conflicts.len() - 6)));
        }
    }
    Ok(())
}

pub fn audit(all: bool, json_out: bool) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    let started = Instant::now();
    let prog = crate::progress_view::Progress::start("audit");
    let r = bit_core::audit::audit(&ws);
    prog.finish();
    let r = r?;
    if json_out {
        let out: Vec<_> = r
            .findings
            .iter()
            .map(|f| serde_json::json!({ "package": f.package, "version": f.version, "malicious": f.malicious, "components": f.components,
                "advisories": f.advisories.iter().map(|a| serde_json::json!({ "id": a.id, "severity": a.severity, "summary": a.summary, "fixed": a.fixed })).collect::<Vec<_>>() }))
            .collect();
        println!("{}", serde_json::to_string_pretty(&serde_json::json!({ "checked": r.checked, "findings": out }))?);
        return Ok(());
    }
    if let Some(why) = &r.unavailable {
        anyhow::bail!("couldn't reach osv.dev: {why}");
    }
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for f in &r.findings {
        let worst = if f.malicious { "MALICIOUS".to_string() } else {
            ["CRITICAL", "HIGH", "MODERATE", "MEDIUM", "LOW"].iter().find(|s| f.advisories.iter().any(|a| a.severity == **s)).map(|s| s.to_string()).unwrap_or_else(|| "UNKNOWN".into())
        };
        *counts.entry(worst).or_default() += 1;
    }
    let summary: Vec<String> = ["MALICIOUS", "CRITICAL", "HIGH", "MODERATE", "MEDIUM", "LOW", "UNKNOWN"].iter().filter_map(|k| counts.get(*k).map(|n| format!("{n} {}", k.to_lowercase()))).collect();
    let name = ws.root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    println!(" {} {} {}  {}", st.bold("bitx audit"), st.dim("·"), st.cyan(&name), st.dim(&format!("{} package versions checked · {} ms", r.checked, started.elapsed().as_millis())));
    if r.findings.is_empty() {
        println!("\n {} no known-malicious or vulnerable versions", st.green("✓"));
        return Ok(());
    }
    println!("\n {} {} versions with advisories: {}", if counts.contains_key("MALICIOUS") { st.red("⛔") } else { st.yellow("⚠") }, r.findings.len(), summary.join(" · "));
    let limit = if all { usize::MAX } else { 12 };
    for f in r.findings.iter().take(limit) {
        let worst = f.advisories.iter().map(|a| a.severity.as_str()).min_by_key(|s| match *s { "CRITICAL" => 0, "HIGH" => 1, "MODERATE" | "MEDIUM" => 2, "LOW" => 3, _ => 4 }).unwrap_or("UNKNOWN");
        let tag = if f.malicious { st.red("MALICIOUS") } else {
            match worst { "CRITICAL" | "HIGH" => st.red(&worst.to_lowercase()), "MODERATE" | "MEDIUM" => st.yellow(&worst.to_lowercase()), _ => st.dim(&worst.to_lowercase()) }
        };
        let fix = f.advisories.iter().filter_map(|a| a.fixed.clone()).max_by(|a, b| bit_core::semver::Semver::parse(a).cmp(&bit_core::semver::Semver::parse(b)));
        println!("\n   {} {}  {}  {}", st.bold(&format!("{}@{}", f.package, f.version)), tag, st.dim(&format!("{} advisor{} · used by {} components", f.advisories.len(), if f.advisories.len() == 1 { "y" } else { "ies" }, f.components)), fix.map(|v| st.green(&format!("fixed in {v}"))).unwrap_or_default());
        for a in f.advisories.iter().take(if all { usize::MAX } else { 2 }) {
            println!("     {} {}", st.dim(&a.id), a.summary.chars().take(90).collect::<String>());
        }
    }
    if r.findings.len() > limit {
        println!("\n   {}", st.dim(&format!("… {} more (--all, --json)", r.findings.len() - limit)));
    }
    println!("\n   {}", st.dim("see who brings one in:  bitx why <package>"));
    Ok(())
}

#[allow(dead_code)] // replaced by export_view
pub fn export(dry_run: bool) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    let started = Instant::now();
    let remote = Remote::new();
    let prog = crate::progress_view::Progress::start("export");
    let r = bit_core::export::export(&ws, &remote, dry_run);
    prog.finish();
    let r = r?;
    if r.nothing_to_export {
        println!(" {} nothing to export", st.dim("·"));
        return Ok(());
    }
    let total: usize = r.by_scope.values().map(|v| v.len()).sum();
    let new = r.by_scope.values().flatten().filter(|c| c.new_component).count();
    let on = r.lane.as_ref().map(|l| format!(" on lane {l}")).unwrap_or_default();
    let mut per_scope: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for c in r.by_scope.values().flatten() {
        *per_scope.entry(c.id.scope.as_str()).or_default() += 1;
    }
    let mut per_scope: Vec<(&str, usize)> = per_scope.into_iter().collect();
    per_scope.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    // one scope fits the headline's details; several get their own line
    let one_scope = match per_scope.as_slice() {
        [(s, _)] if !dry_run => format!("{s} · "),
        _ => String::new(),
    };
    println!(
        " {} {}{}  {}",
        if dry_run { st.cyan("◌") } else { st.green("✓") },
        st.bold(&format!("{} {} component{}", if dry_run { "would export" } else { "exported" }, total, if total == 1 { "" } else { "s" })),
        on,
        st.dim(&format!("{one_scope}{}{} objects · {}", if new > 0 { format!("{new} new · ") } else { String::new() }, r.objects, crate::progress_view::duration(started.elapsed())))
    );
    // exported: where it is now and which scopes it touched (--dry-run lists every component)
    if !dry_run {
        let hub = r.by_scope.keys().any(|s| matches!(bit_core::export::resolve_target(&ws, s), Ok(bit_core::export::Target::Hub)));
        if let (Some(l), true) = (&r.lane, hub) {
            let (org, name) = l.scope.split_once('.').unwrap_or((&l.scope, &l.scope));
            println!("   {} {}", st.dim("lane  "), st.cyan(&format!("https://bit.cloud/{org}/{name}/~lane/{}", l.name)));
        }
        if per_scope.len() > 1 {
            let shown: Vec<String> = per_scope.iter().take(5).map(|(s, n)| format!("{s} {n}")).collect();
            let more = per_scope.len().saturating_sub(5);
            println!("   {} {}{}", st.dim("scopes"), shown.join(&st.dim(" · ")), if more > 0 { st.dim(&format!(" · +{more} more")) } else { String::new() });
        }
        // what bit.cloud started for it (legacy prints the same links)
        for (i, job) in r.ripple_jobs.iter().enumerate() {
            let label = if i == 0 { "ripple" } else { "      " };
            println!("   {} {}  {}", st.dim(label), st.cyan(&bit_core::export::ripple_job_url(r.lane.as_ref(), job)), st.dim("building"));
        }
        return Ok(());
    }
    for (scope, comps) in &r.by_scope {
        let target = bit_core::export::resolve_target(&ws, scope).map(|t| match t {
            bit_core::export::Target::File(p) => format!("file://{}", p.display()),
            bit_core::export::Target::Direct(u) => u,
            bit_core::export::Target::Hub => "bit.cloud".into(),
        }).unwrap_or_default();
        println!("   {} {}", st.bold(scope), st.dim(&format!("→ {target}")));
        for c in comps {
            println!("     {} {}  {}{}", st.cyan("↑"), c.id, st.dim(&format!("{} · {} version{}", &c.head[..7.min(c.head.len())], c.versions, if c.versions == 1 { "" } else { "s" })), if c.new_component { st.green("  new") } else { String::new() });
        }
    }
    Ok(())
}

/// The workspace components matching `patterns` (all when empty), at their .bitmap versions (Version hashes).
fn workspace_versions(ws: &Workspace, patterns: &[String]) -> Result<Vec<(bit_core::models::ComponentId, String)>> {
    let repo = bit_core::repo::Repository::open(&ws.scope_path)?;
    let mut out = Vec::new();
    for e in ws.bitmap()?.entries.iter().filter(|e| !e.is_new() && !e.version().is_empty()) {
        let id = e.id();
        let wanted = patterns.is_empty() || patterns.iter().any(|p| {
            let p = p.split('@').next().unwrap_or(p);
            *p == id.to_string() || p == id.name || bit_core::models::matches_pattern(&id, p)
        });
        if !wanted {
            continue;
        }
        if let Some(h) = bit_core::models::ModelComponent::load(&repo, &id)?.and_then(|m| m.resolve(e.version())) {
            out.push((id, h));
        }
    }
    Ok(out)
}

/// `import --dependencies`: the component dependencies (flattened) of what was just imported, at the versions they
/// use, that aren't workspace components yet.
pub fn component_dependencies_of(ids: &[String]) -> Result<Vec<String>> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let repo = bit_core::repo::Repository::open(&ws.scope_path)?;
    let bitmap = ws.bitmap()?;
    let mut out: Vec<String> = Vec::new();
    for raw in ids {
        let bare = raw.split('@').next().unwrap_or(raw);
        let id = match bit_core::models::ComponentId::parse(bare).0 {
            c if c.scope.is_empty() => bare.split_once('/').map(|(s, n)| bit_core::models::ComponentId::new(s, n)).unwrap_or(c),
            c => c,
        };
        let Some(entry) = bitmap.entries.iter().find(|e| e.id() == id) else { continue };
        let Some(h) = bit_core::models::ModelComponent::load(&repo, &id)?.and_then(|m| m.resolve(entry.version())) else { continue };
        let Some(v) = bit_core::models::Version::load(&repo, &h)? else { continue };
        for d in v.value["flattenedDependencies"].as_array().into_iter().flatten() {
            let (Some(scope), Some(name), Some(ver)) = (d["scope"].as_str(), d["name"].as_str(), d["version"].as_str()) else { continue };
            let dep = bit_core::models::ComponentId::new(scope, name);
            if bitmap.entries.iter().any(|e| e.id() == dep) {
                continue;
            }
            let s = format!("{dep}@{ver}");
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }
    Ok(out)
}

/// The ids the remote doesn't have (legacy import's "missing components" section).
fn print_missing(missing: &[String], st: &Style) {
    if missing.is_empty() {
        return;
    }
    println!(" {} {}", st.yellow("⚠"), st.bold("missing components"));
    println!("   {}", st.dim("the following components are missing from the remote in the requested version, try running \"bitx status\" to re-sync your .bitmap file\n   also, check that the requested version exists on main or the checked out lane"));
    for id in missing {
        println!("   {} {}", st.red("✗"), id);
    }
}

/// `import --lane-only`: a pattern matches the current lane's components only, never main's (legacy
/// getBitIdsForLanes); plain ids stay as they are.
pub fn lane_only_ids(ids: &[String], include_deprecated: bool) -> Result<Vec<String>> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let repo = bit_core::repo::Repository::open(&ws.scope_path)?;
    let lane = ws.bitmap()?.lane_id().and_then(|l| bit_core::heads::LaneId::parse(&l)).and_then(|l| bit_core::heads::Lane::load(&repo, &l).ok().flatten());
    let Some(lane) = lane else { return Ok(ids.to_vec()) };
    let (patterns, plain): (Vec<String>, Vec<String>) = ids.iter().cloned().partition(|i| i.contains(['*', '?', '{', '[']));
    let expanded = bit_core::import::expand_patterns(&Remote::new(), &patterns, include_deprecated)?;
    Ok(plain.into_iter().chain(expanded.into_iter().filter(|raw| lane.contains(&bit_core::models::ComponentId::parse(raw).0))).collect())
}

/// The remote heads of the current lane's components (its `refs/remotes`), by component id; none on main.
pub fn current_lane_remote_heads(ws: &Workspace) -> Result<std::collections::HashMap<String, String>> {
    let repo = bit_core::repo::Repository::open(&ws.scope_path)?;
    let Some(id) = ws.bitmap()?.lane_id().and_then(|l| bit_core::heads::LaneId::parse(&l)) else { return Ok(Default::default()) };
    Ok(repo.remote_lane_heads(&id.scope, &id.name)?.into_iter().map(|h| (format!("{}/{}", h.scope, h.name), h.head)).collect())
}

/// `import --all-history`: every version of the components' history into the local scope (main's and, on a lane,
/// the lane's).
pub fn fetch_all_history(ids: &[String]) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let repo = bit_core::repo::Repository::open(&ws.scope_path)?;
    let remote = Remote::new();
    let bitmap = ws.bitmap()?;
    let lane_id = bitmap.lane_id().and_then(|l| bit_core::heads::LaneId::parse(&l));
    let lane = lane_id.as_ref().and_then(|l| bit_core::heads::Lane::load(&repo, l).ok().flatten());
    for raw in ids {
        let bare = raw.split('@').next().unwrap_or(raw);
        let id = match bit_core::models::ComponentId::parse(bare).0 {
            c if c.scope.is_empty() => bare.split_once('/').map(|(s, n)| bit_core::models::ComponentId::new(s, n)).unwrap_or(c),
            c => c,
        };
        let Some(model) = bit_core::models::ModelComponent::load(&repo, &id)? else { continue };
        let mut heads: Vec<String> = model.head().into_iter().collect();
        heads.extend(lane.as_ref().and_then(|l| l.head_of(&id).cloned()));
        let vh = bit_core::hash::sha1_hex(format!("{id}:VersionHistory").as_bytes());
        if let Some(v) = repo.load(&vh)?.and_then(|o| o.json_value().ok()) {
            heads.extend(v["versions"].as_array().into_iter().flatten().filter_map(|x| x["hash"].as_str().map(String::from)));
        }
        for h in heads {
            bit_core::import::fetch_missing_history(&repo, &remote, &id, &h, lane_id.as_ref())?;
        }
        bit_core::import::repair_corrupted_files(&repo, &remote, &id)?;
    }
    Ok(())
}

/// `import --dependents [--dependents-via]`: `ids` plus the components on the dependency paths from the workspace's
/// components to them (the workspace components' dependencies fetched first, to know the graph).
pub fn with_dependents(ids: &[String], via: Option<&str>) -> Result<Vec<String>> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let repo = bit_core::repo::Repository::open(&ws.scope_path)?;
    let comps = workspace_versions(&ws, &[])?;
    bit_core::import::fetch_dependencies(&repo, &Remote::new(), &comps)?;
    let parse = |s: &str| {
        let (id, _) = bit_core::models::ComponentId::parse(s);
        match id.name.split_once('/') {
            Some((scope, name)) if id.scope.is_empty() => bit_core::models::ComponentId::new(scope, name),
            _ => id,
        }
    };
    let targets: Vec<_> = ids.iter().map(|s| parse(s)).collect();
    let via = via.map(parse);
    let mut out: Vec<String> = ids.to_vec();
    for id in bit_core::import::dependents_chain(&ws, &targets, via.as_ref())? {
        let bare = id.split('@').next().unwrap_or(&id).to_string();
        if !out.iter().any(|o| o.split('@').next() == Some(bare.as_str())) {
            out.push(id);
        }
    }
    Ok(out)
}

/// `import --fetch-deps`: the components' dependencies' objects into the local scope (from a dependent's scope when
/// their own lacks them); one found nowhere is reported, not an error (legacy).
pub fn fetch_deps(patterns: &[String]) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let st = Style::detect();
    let repo = bit_core::repo::Repository::open(&ws.scope_path)?;
    let comps = workspace_versions(&ws, patterns)?;
    let missing = bit_core::import::fetch_dependencies(&repo, &Remote::new(), &comps)?;
    for m in &missing {
        println!(" {} {m}: not on its scope or any dependent's", st.yellow("⚠"));
    }
    Ok(())
}

/// `tag --rebuild-deps-graph`: the dependencies fetched first; one found nowhere stops the tag.
pub fn rebuild_deps(patterns: &[String]) -> Result<()> {
    let ws = Workspace::find(&std::env::current_dir()?)?;
    let repo = bit_core::repo::Repository::open(&ws.scope_path)?;
    let comps = workspace_versions(&ws, patterns)?;
    let missing = bit_core::import::fetch_dependencies(&repo, &Remote::new(), &comps)?;
    if !missing.is_empty() {
        anyhow::bail!("unable to rebuild the dependencies graph: {} not found on their scopes or the dependents' scopes", missing.join(", "));
    }
    Ok(())
}

/// `bitx run-action <name> <remote> [options]` (legacy's): a scope action on the remote. FetchMissingDeps on a scope
/// directory runs here, into it: its components' dependencies fetched from their scopes (or a dependent's).
pub fn run_action(name: &str, remote_name: &str, options: Option<&str>) -> Result<()> {
    let options: serde_json::Value = match options {
        Some(o) => anyhow::Context::with_context(serde_json::from_str(o), || format!("the options aren't JSON: {o}"))?,
        None => serde_json::json!({}),
    };
    let remote = Remote::new();
    let st = Style::detect();
    if let (Some(dir), "FetchMissingDeps") = (remote.file_remote_dir(remote_name), name) {
        let repo = bit_core::repo::Repository::open(&dir)?;
        let mut comps = Vec::new();
        for id in options["ids"].as_array().into_iter().flatten().filter_map(|i| i.as_str()) {
            let (cid, ver) = id.rsplit_once('@').map(|(i, v)| (i, Some(v))).unwrap_or((id, None));
            let cid = cid.split_once('/').map(|(s, n)| bit_core::models::ComponentId::new(s, n)).unwrap_or_else(|| bit_core::models::ComponentId::parse(cid).0);
            let Some(model) = bit_core::models::ModelComponent::load(&repo, &cid)? else { continue };
            if let Some(h) = ver.and_then(|v| model.resolve(v)).or_else(|| model.head()) {
                comps.push((cid, h));
            }
        }
        let missing = bit_core::import::fetch_dependencies(&repo, &remote, &comps)?;
        for m in &missing {
            println!(" {} {m}: not on its scope or any dependent's", st.yellow("⚠"));
        }
        println!(" {} {}", st.green("✓"), st.bold(&format!("{name} ran on {remote_name}")));
        return Ok(());
    }
    // the history actions on a scope directory, run here into it (legacy importMissingHistory / the VersionHistory
    // objects): a lane scope holding other scopes' components fills in their history from those scopes
    if let (Some(dir), "FetchMissingHistory" | "FetchVersionHistory") = (remote.file_remote_dir(remote_name), name) {
        let repo = bit_core::repo::Repository::open(&dir)?;
        for id in options["ids"].as_array().into_iter().flatten().filter_map(|i| i.as_str()) {
            let bare = id.rsplit_once('@').map(|(i, _)| i).unwrap_or(id);
            let cid = bare.split_once('/').map(|(s, n)| bit_core::models::ComponentId::new(s, n)).unwrap_or_else(|| bit_core::models::ComponentId::parse(bare).0);
            let vh = bit_core::hash::sha1_hex(format!("{cid}:VersionHistory").as_bytes());
            bit_core::import::fetch_objects_into(&repo, &remote, &cid.scope, None, std::slice::from_ref(&vh))?;
            if name == "FetchMissingHistory" {
                let mut starts: Vec<String> = bit_core::models::ModelComponent::load(&repo, &cid)?.and_then(|m| m.head()).into_iter().collect();
                if let Some(v) = repo.load(&vh)?.and_then(|o| o.json_value().ok()) {
                    starts.extend(v["versions"].as_array().into_iter().flatten().filter_map(|x| x["hash"].as_str().map(String::from)));
                }
                for h in starts {
                    bit_core::import::fetch_missing_history(&repo, &remote, &cid, &h, None)?;
                }
            }
        }
        println!(" {} {}", st.green("✓"), st.bold(&format!("{name} ran on {remote_name}")));
        return Ok(());
    }
    let r = remote.run_action(remote_name, name, &options)?;
    println!(" {} {}  {}", st.green("✓"), st.bold(&format!("{name} ran on {remote_name}")), st.dim(&r.to_string()));
    Ok(())
}

/// An install whose workspace needs Bit's core aspects linked while Bit's runtime isn't on the machine (an install never
/// downloads it)
const CORE_ASPECTS_PENDING_NOTE: &str = "Bit's core aspects are linked once Bit's runtime is installed: the first build, test or lint does it, or `bitx link` now (~1 GB, once per machine)";
