use std::ffi::OsString;
use bit_core::platform::Canonical;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{bail, Context, Result};
use bit_core::models::{ComponentId, ModelComponent};
use bit_core::repo::Repository;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "bitx", version, about = "Software is a graph. Build it that way.", allow_external_subcommands = true)]
pub struct Cli {
    #[command(subcommand)]
    command: Cmd,
    /// legacy's log level switch: accepted (bitx logs to ~/.bitx/logs/bitx.log)
    #[arg(long, global = true, hide = true, num_args = 0..=1, default_missing_value = "info")]
    log: Option<String>,
    /// legacy's recovery switch: accepted (bitx doesn't load aspects to skip)
    #[arg(long, global = true, hide = true)]
    safe_mode: bool,
    /// the bit.cloud token for this command, instead of the logged-in one (as BIT_CONFIG_USER_TOKEN)
    #[arg(long, global = true, hide = true)]
    token: Option<String>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print a component's source files (or its config) at a version: `bitx cat <id>[@version]`
    Cat {
        /// the component, optionally with @version (scope/name@1.0.0)
        id: String,
        /// only this file (relative to the component's root), raw
        #[arg(short, long)]
        file: Option<String>,
        /// the component's config (env, dependencies) instead of its files
        #[arg(short, long)]
        config: bool,
        /// both the files and the config
        #[arg(short, long)]
        all: bool,
        #[arg(short, long)]
        json: bool,
    },
    /// Find workspace components by keyword (case-insensitive; several queries are unioned)
    Search {
        #[arg(required = true)]
        queries: Vec<String>,
        /// search the workspace (bitx's search is local only)
        #[arg(short, long)]
        local_only: bool,
        /// search bit.cloud only (not in bitx yet)
        #[arg(short, long)]
        remote_only: bool,
        /// (remote search's owners filter: accepted, bitx searches locally)
        #[arg(short, long, hide = true)]
        owners: Option<String>,
        /// (remote search's: accepted, bitx searches locally)
        #[arg(long, hide = true)]
        skip_auto_owner: bool,
        #[arg(short, long)]
        json: bool,
    },
    /// Type-check, lint and test in sequence (by default new and modified components)
    Validate {
        pattern: Option<String>,
        /// DEPRECATED (use --unmodified)
        #[arg(short, long)]
        all: bool,
        /// every component, not only the new and modified ones
        #[arg(short, long)]
        unmodified: bool,
        /// stop at the first failing check
        #[arg(long)]
        fail_fast: bool,
        /// DEPRECATED: every check runs by default
        #[arg(short, long)]
        continue_on_error: bool,
        /// checks to skip, comma-separated: check-types, lint, test
        #[arg(long)]
        skip_tasks: Option<String>,
    },
    /// Pack a workspace component's package into an npm tarball (.tgz)
    Pack {
        /// the component (optionally @<its workspace version>)
        component_id: String,
        /// the directory to write the tarball to (default: the current directory)
        #[arg(short = 'd', long)]
        out_dir: Option<PathBuf>,
        /// replace an existing tarball
        #[arg(short, long = "override")]
        override_existing: bool,
        /// (legacy's capsule options: accepted, bitx packs the linked package)
        #[arg(short, long, hide = true)]
        keep: bool,
        #[arg(short, long, hide = true)]
        prefix: bool,
        #[arg(short, long)]
        json: bool,
    },
    /// Refactor components' source code
    #[command(subcommand)]
    Refactor(RefactorCmd),
    /// Component scope names and assignments
    #[command(subcommand)]
    Scope(ScopeCmd),
    /// Print a scope object (debug)
    CatObject {
        hash: String,
        /// print the raw body instead of pretty JSON
        #[arg(long)]
        raw: bool,
        /// scope directory (defaults to the workspace's local scope)
        #[arg(long)]
        scope: Option<PathBuf>,
    },
    /// Print a component's model object (debug)
    #[command(alias = "cmp")]
    CatComponent {
        /// `id` for the model object; `id@version` (or `@latest`) for that Version object
        id: String,
        #[arg(long)]
        scope: Option<PathBuf>,
        /// (the output is always JSON)
        #[arg(short, long, hide = true)]
        json: bool,
    },
    /// Print a component's VersionHistory object (debug)
    #[command(alias = "cvh")]
    CatVersionHistory {
        id: String,
        #[arg(long)]
        scope: Option<PathBuf>,
        /// (the output is always JSON)
        #[arg(short, long, hide = true)]
        json: bool,
    },
    /// Print a lane object (debug)
    #[command(alias = "cl")]
    CatLane {
        lane: String,
        #[arg(long)]
        scope: Option<PathBuf>,
        /// (the output is always JSON)
        #[arg(long, hide = true)]
        json: bool,
    },
    /// Test a component pattern: print the ids it matches
    ///
    /// e.g. `'**'`, `'ui/*, !ui/button'`, `'$modified AND ui/**'`
    Pattern {
        pattern: String,
        /// match a remote scope's components (every pattern starts with its scope: `scope/**`)
        #[arg(short, long)]
        remote: bool,
        #[arg(short, long)]
        json: bool,
    },
    /// Verify every object in a scope round-trips byte-for-byte (debug)
    VerifyScope { path: PathBuf },
    /// Create a bit workspace in the current (or given) directory
    Init {
        dir: Option<PathBuf>,
        /// default scope for new components
        #[arg(long)]
        default_scope: Option<String>,
        /// write a legacy .bitmap (teams mixing bit and bitx) instead of discovering components from manifests
        #[arg(long)]
        bitmap: bool,
        /// manifest mode even with no packages yet - packages created later show on the next status; no interactive
        /// setup, and none of your files written (no package.json, postinstall or .gitignore change)
        #[arg(long, conflicts_with = "bitmap")]
        manifest: bool,
        /// keep the local scope in .bit, not inside .git
        #[arg(short = 'T', long)]
        standalone: bool,
        /// write an invalid .bitmap anew (a valid one is kept)
        #[arg(short, long)]
        reset: bool,
        /// write .bitmap and the local scope anew, keeping your files
        #[arg(long)]
        reset_hard: bool,
        /// reset .bitmap as if the components were newly added and remove all model data (objects)
        #[arg(long)]
        reset_new: bool,
        /// another package manager installs; bitx links and compiles after it (a postinstall script)
        #[arg(long)]
        external_package_manager: bool,
        /// initialize even though the local scope has objects and .bitmap is gone (a fresh .bitmap; the objects kept)
        #[arg(short, long)]
        force: bool,
        /// no interactive setup (in a Git repository on a terminal it asks for an env, a package manager and an AI
        /// agent to connect to Bit Cloud MCP)
        #[arg(long)]
        skip_interactive: bool,
        /// a new workspace gets AI agent instructions and Bit Cloud MCP's .mcp.json: claude (CLAUDE.md), cursor
        /// (.cursor/rules/bit.mdc), copilot (.github/copilot-instructions.md), none: AGENTS.md (not in a Git
        /// repository, which gets them from the interactive setup or --mcp)
        #[arg(long, value_name = "TYPE", num_args = 0..=1, default_missing_value = "")]
        agent: Option<String>,
        /// connect an AI agent to Bit Cloud MCP without the interactive setup (bitx's own): claude-code, codex,
        /// cursor, windsurf, copilot - its config, and the agent instructions it loads
        #[arg(long, value_name = "EDITOR")]
        mcp: Option<String>,
        /// an empty bare scope here (a remote to export to and import from: `bitx remote add file://<dir>`), named
        /// as given or after the directory
        #[arg(short = 'b', long, value_name = "NAME", num_args = 0..=1, default_missing_value = "")]
        bare: Option<String>,
        /// with --bare: a group whose members share the scope (exports give it the group's ownership)
        #[arg(short = 's', long, value_name = "GROUP", requires = "bare")]
        shared: Option<String>,
    },
    /// Connect AI agents to Bit Cloud's hosted MCP server: setup, rules
    ///
    /// bitx runs no local MCP server; legacy's `mcp-server` name works too.
    #[command(alias = "mcp-server")]
    Mcp {
        #[command(subcommand)]
        cmd: Option<McpServerCmd>,
    },
    /// Import components from their remote scopes into the workspace
    Import {
        /// component ids (teambit.react/ui/button, teambit.react/ui/button@1.0.0) or patterns: `scope/*`
        /// one level, `scope/**` every component of the scope. None: the latest objects of every exported
        /// workspace component (files untouched)
        ids: Vec<String>,
        /// directory to write the component to (single component)
        #[arg(short, long)]
        path: Option<String>,
        /// only fetch the objects into the local scope
        #[arg(short, long)]
        objects: bool,
        /// patterns (`scope/**`) also import deprecated components
        #[arg(long)]
        include_deprecated: bool,
        /// the argument is an owner: import every component of all its scopes
        #[arg(long)]
        owner: bool,
        /// don't install the imported components' dependencies
        #[arg(short = 'x', long)]
        skip_dependency_installation: bool,
        /// write over local changes, a local component with the same id, or a non-empty directory
        #[arg(short = 'O', long = "override")]
        override_local: bool,
        /// also fetch the components' dependencies' objects (from a dependent's scope when their own lacks them)
        #[arg(long)]
        fetch_deps: bool,
        /// a default directory that's taken or not empty: import into the next free `<dir>_N` instead
        #[arg(long)]
        write_to_empty_dir: bool,
        /// only add the components to .bitmap (their files are already there); nothing is written
        #[arg(long)]
        track_only: bool,
        /// on a lane: make the imported components part of the lane (at the imported version)
        #[arg(long)]
        save_in_lane: bool,
        /// also import every component on the dependency paths from the workspace's components to these
        #[arg(long)]
        dependents: bool,
        /// like --dependents, only the paths that go through this component
        #[arg(long, value_name = "ID")]
        dependents_via: Option<String>,
        /// (accepted for legacy scripts: bitx prints no prompts)
        #[arg(long, hide = true)]
        silent: bool,
        /// fetch every version of the components' history, not only what's needed
        #[arg(long)]
        all_history: bool,
        /// on a lane: only the lane's components among the ids/patterns, not main's
        #[arg(long)]
        lane_only: bool,
        /// also import the components' component dependencies into the workspace (at the versions they use)
        #[arg(long)]
        dependencies: bool,
        /// afterwards, write the workspace components' dependencies into workspace.jsonc or package.json
        #[arg(long, value_name = "workspace.jsonc|package.json")]
        write_deps: Option<String>,
        /// merge local changes into the imported version; conflicts resolved by the strategy: theirs, ours or manual
        #[arg(short = 'm', long, value_name = "STRATEGY", num_args = 0..=1, default_missing_value = "", require_equals = true)]
        merge: Option<String>,
    },
    /// Track directories as components (in .bitmap workspaces; elsewhere it's git add)
    #[command(alias = "a")]
    Add {
        /// the directories (relative to the current directory)
        paths: Vec<String>,
        /// the component's name (one directory)
        #[arg(short, long)]
        id: Option<String>,
        /// its entry point (default: the only file, index.*, <dir>.*)
        #[arg(short, long)]
        main: Option<String>,
        /// a namespace in front of the name
        #[arg(short, long)]
        namespace: Option<String>,
        /// its scope (default: workspace.jsonc's defaultScope)
        #[arg(short, long)]
        scope: Option<String>,
        /// its env (over what variants set)
        #[arg(short, long)]
        env: Option<String>,
        #[arg(short, long)]
        json: bool,
        /// track the workspace root itself (`bitx add . --root -i <name>`): the workspace-root component owns every
        /// file no other component claims - workspace.jsonc, .bitmap, configs - and a workspace is cloned from it
        #[arg(long)]
        root: bool,
    },
    /// Move a component's directory (or a directory of components)
    ///
    /// .bitmap and node_modules follow.
    #[command(name = "move", alias = "mv")]
    Move {
        /// the current directory (relative to the current directory)
        from: String,
        /// the new directory
        to: String,
    },
    /// The workspace UI: components, docs, compositions and previews
    #[command(alias = "c")]
    Start {
        /// (legacy bit start's component pattern: every component is served)
        #[arg(hide = true)]
        pattern: Option<String>,
        /// the UI server's port
        #[arg(short, long)]
        port: Option<u16>,
        /// don't open a browser when ready
        #[arg(short, long)]
        no_browser: bool,
        /// don't compile changed components first
        #[arg(long)]
        skip_compilation: bool,
        // legacy bit start's options, accepted for scripts that pass them (the prebuilt UI needs none)
        #[arg(short, long, hide = true)]
        dev: bool,
        #[arg(short, long, hide = true)]
        rebuild: bool,
        #[arg(long, hide = true)]
        skip_ui_build: bool,
        #[arg(short, long = "ui-root-name", hide = true)]
        ui_root_name: Option<String>,
        #[arg(long, hide = true)]
        native: bool,
        #[arg(short, long, hide = true)]
        verbose: bool,
    },
    /// The bit.cloud user this machine is logged in as
    Whoami,
    /// Log in to bit.cloud (in the browser; the token is saved to Bit's global config)
    Login {
        /// the local port bit.cloud redirects back to (default 8888, or the next free one)
        #[arg(short, long)]
        port: Option<u16>,
        /// print the login URL instead of opening a browser
        #[arg(long, alias = "suppress-browser-launch")]
        no_browser: bool,
        /// don't add bit.cloud's registry to ~/.npmrc
        #[arg(long)]
        skip_config_update: bool,
        /// the name this machine shows as on bit.cloud
        #[arg(long)]
        machine_name: Option<String>,
        /// log in again even when logged in already (a new token; ~/.npmrc updated)
        #[arg(long)]
        refresh_token: bool,
    },
    /// Log out of bit.cloud (the token is removed from Bit's global config)
    Logout,
    /// Print bitx's version
    Version {
        #[arg(short, long)]
        json: bool,
    },
    /// Bit's global config (shared with the classic bit CLI): list, get, set, del
    Config {
        #[command(subcommand)]
        action: Option<ConfigCmd>,
        #[arg(short, long)]
        json: bool,
    },
    /// Lanes: create, list, show, merge, remove, import… (`switch` moves the workspace to one)
    #[command(subcommand)]
    Lane(LaneCmd),
    /// Components' aspects: set, unset, update
    #[command(subcommand)]
    Aspect(AspectCmd),
    /// Components' dependencies: set, remove, unset, reset, eject, set-peer, unset-peer, usage
    #[command(subcommand)]
    Deps(DepsCmd),
    /// Components' envs: set, unset, replace, list (alone: the envs components use)
    #[command(visible_alias = "envs", args_conflicts_with_subcommands = true)]
    Env {
        #[command(subcommand)]
        cmd: Option<EnvCmd>,
        #[arg(short, long)]
        json: bool,
    },
    /// Make a component always installed as a peer by its dependents (= deps set-peer)
    SetPeer { id: String, range: Option<String> },
    /// Undo set-peer (= deps unset-peer)
    UnsetPeer { id: String },
    /// Install packages and link components into node_modules
    #[command(alias = "i")]
    Install {
        /// reinstall even when nothing changed
        #[arg(long)]
        force: bool,
        /// also write legacy's root components (node_modules/.bit_roots): a root per env and app with injected
        /// copies of the components it uses, each resolving their peers its own way (or set legacyRoots)
        #[arg(long)]
        legacy_roots: bool,
        /// fail instead of resolving anything new or changing bit.lock (for CI)
        #[arg(long)]
        frozen: bool,
        /// list every peer conflict
        #[arg(short, long)]
        verbose: bool,
        /// a package whose recorded integrity matches no tarball the registry serves: verify it against the
        /// registry's published integrity instead, and record that in bit.lock
        #[arg(long)]
        accept_registry_integrity: bool,
        /// don't compile the components afterwards
        #[arg(long)]
        skip_compile: bool,
        /// packages to add to the workspace policy first (`name`, `name@range`), then install
        packages: Vec<String>,
        /// "runtime" (default) or "peer": the policy field the packages go to
        #[arg(short = 't', long = "type", value_name = "LIFECYCLE", default_value = "runtime", value_parser = ["runtime", "peer"])]
        lifecycle: String,
        /// the prefix of an added package's version (default ^)
        #[arg(long, default_value = "^")]
        save_prefix: String,
        /// add the packages components use but nothing declares to the workspace policy, then install
        #[arg(short = 'a', long)]
        add_missing_deps: bool,
        /// with --add-missing-deps: skip packages the registry doesn't have instead of failing
        #[arg(long)]
        skip_unavailable: bool,
        /// resolve and write bit.lock only: node_modules is left as it is
        #[arg(long)]
        lockfile_only: bool,
        /// packages allowed to run their install scripts (comma separated): saved to workspace.jsonc's allowScripts
        #[arg(long, value_delimiter = ',')]
        allow_scripts: Vec<String>,
        /// packages never allowed to run their install scripts (comma separated): saved to allowScripts as false
        #[arg(long, value_delimiter = ',')]
        disallow_scripts: Vec<String>,
        /// DEPRECATED in legacy (it's the default): accepted
        #[arg(long, hide = true)]
        update_existing: bool,
    },
    /// Remove packages from the workspace policy (workspace.jsonc), then install
    #[command(alias = "un")]
    Uninstall {
        /// the packages (`name` or `name@range`)
        #[arg(required = true)]
        packages: Vec<String>,
    },
    /// Remove exported components from the workspace and use them as packages instead
    #[command(alias = "E")]
    Eject {
        #[arg(value_name = "COMPONENT-PATTERN")]
        pattern: String,
        /// eject even with local changes or unexported versions (they're lost)
        #[arg(short, long)]
        force: bool,
        /// don't add the packages or install them
        #[arg(short = 'x', long)]
        skip_dependency_installation: bool,
        #[arg(short, long)]
        json: bool,
        /// keep the components' files in the workspace
        #[arg(long)]
        keep_files: bool,
    },
    /// List (or save, --out-dir) the build artifacts recorded for components' versions
    Artifacts {
        #[arg(value_name = "COMPONENT-PATTERN")]
        pattern: String,
        /// only artifacts generated by this aspect id
        #[arg(long)]
        aspect: Option<String>,
        /// only artifacts generated by this task
        #[arg(long)]
        task: Option<String>,
        /// only files matching this glob
        #[arg(long)]
        files: Option<String>,
        /// save the files under this directory
        #[arg(long, value_name = "DIR")]
        out_dir: Option<String>,
    },
    /// Replace components' files with another version's, keeping their version
    ///
    /// (checkout changes the version)
    Revert {
        /// component name, id or pattern
        #[arg(value_name = "COMPONENT-PATTERN")]
        pattern: String,
        /// `main` (the head on main) or a version
        to: String,
        #[arg(short, long, hide = true)]
        verbose: bool,
        /// don't install packages afterwards
        #[arg(short = 'x', long)]
        skip_dependency_installation: bool,
    },
    /// Set modified components' changes aside without snapping: save, load, list
    Stash {
        #[command(subcommand)]
        cmd: StashCmd,
    },
    /// Re-link workspace components' packages into node_modules, without installing
    ///
    /// Bit's core aspects are linked too.
    Link {
        /// component names or ids (all when none)
        #[arg(value_name = "COMPONENT-NAMES")]
        names: Vec<String>,
        #[arg(short, long)]
        json: bool,
        /// link into another project's node_modules (like npm link), so it can use these components
        #[arg(long, value_name = "DIR")]
        target: Option<String>,
        /// only the summary, not every component
        #[arg(long)]
        comp_summary: bool,
        /// replace relative paths with module paths in code (not in bitx yet)
        #[arg(short, long, hide = true)]
        rewire: bool,
        /// with --target: link the components' peer dependencies too
        #[arg(long)]
        peers: bool,
        #[arg(long, hide = true)]
        verbose: bool,
        #[arg(long, hide = true)]
        skip_fetching_objects: bool,
    },
    /// Update dependencies to newer versions (pick which, or --yes for all), then install
    ///
    /// The new ranges go where they're set: workspace.jsonc, variants, env.jsonc, component config.
    #[command(alias = "up")]
    Update {
        /// package names or globs, separated by spaces or commas (e.g. "@teambit/**,@my-org/ui.**"); all when none
        #[arg(value_name = "PACKAGE-PATTERNS")]
        patterns: Vec<String>,
        /// update everything outdated (matching the patterns) without asking - majors included, use carefully
        #[arg(short, long)]
        yes: bool,
        /// the latest patch version (semver ranges ignored)
        #[arg(long, conflicts_with_all = ["minor", "major", "semver"])]
        patch: bool,
        /// the latest minor version (semver ranges ignored)
        #[arg(long, conflicts_with_all = ["major", "semver"])]
        minor: bool,
        /// the latest major version (the default)
        #[arg(long, conflicts_with = "semver")]
        major: bool,
        /// the newest version the current range allows
        #[arg(long)]
        semver: bool,
    },
    /// Workspace config files (tsconfig, eslint, prettier…) from the envs' config writers
    ///
    /// Without a sub-command, their status.
    #[command(name = "ws-config", alias = "workspace-config")]
    WsConfig {
        #[command(subcommand)]
        cmd: Option<WsConfigCmd>,
    },
    /// Snap modified components (on the current lane, or main)
    Snap {
        /// components to snap (default: all modified)
        ids: Vec<String>,
        #[arg(short, long, default_value = "")]
        message: String,
        /// snap despite these component issues (names as `bitx status --json` shows them, comma separated; "*" for all)
        #[arg(short = 'i', long = "ignore-issues")]
        ignore_issues: Option<String>,
        /// snap the components even when unchanged
        #[arg(short, long)]
        unmodified: bool,
        /// snap on the version the workspace has, not the head (the head stays; legacy detachedHeads)
        #[arg(long)]
        detach_head: bool,
        /// don't snap the snapped components' dependents along
        #[arg(long)]
        skip_auto_snap: bool,
        /// run the env's whole build pipeline locally (then the snap/tag pipeline) and store its artifacts in the new versions
        #[arg(short = 'b', long)]
        build: bool,
        /// don't build the components of file:// scopes (built by default: nothing else builds them)
        #[arg(long)]
        skip_build: bool,
        /// with the build: tasks to skip, comma-separated: a task name, an aspect id or `<aspect-id>:<task-name>`
        #[arg(long)]
        skip_tasks: Option<String>,
        /// with the build: don't run the components' tests (the env's tester task)
        #[arg(long)]
        skip_tests: bool,
        /// with the build: test failures don't fail it
        #[arg(long)]
        loose: bool,
        /// with the build: keep the new versions when it fails (unbuilt)
        #[arg(long)]
        ignore_build_errors: bool,
    },
    /// Tag new and modified components with semver versions (on main)
    ///
    /// Like `bit tag`. A file:// scope's components are built locally (compile, pack); bit.cloud's build on Ripple
    /// after export.
    #[command(alias = "t")]
    Tag {
        /// components to tag (ids, names or patterns, optionally with a version: `ui/button@2.0.0`);
        /// default: new, modified and snapped components
        ids: Vec<String>,
        #[arg(short, long, default_value = "")]
        message: String,
        /// tag with this version
        #[arg(short = 'v', long = "ver")]
        ver: Option<String>,
        /// major, premajor, minor, preminor, patch, prepatch or prerelease (default patch)
        #[arg(short = 'l', long)]
        increment: Option<String>,
        /// pre-release identifier ("dev" gives 1.0.1-dev.0)
        #[arg(long)]
        prerelease_id: Option<String>,
        #[arg(short, long)]
        patch: bool,
        #[arg(long)]
        minor: bool,
        #[arg(long)]
        major: bool,
        /// --increment prerelease, with an optional identifier
        #[arg(long, num_args = 0..=1, default_missing_value = "")]
        pre_release: Option<String>,
        /// release type of auto-tagged dependents
        #[arg(long)]
        auto_tag_increment: Option<String>,
        /// bump this many times
        #[arg(long, default_value_t = 1)]
        increment_by: u32,
        /// bump each component by its API change: breaking → major, new API → minor, else patch - the default when
        /// no release type or version is given (--patch, --minor, --major, --ver, --versions-file choose one instead)
        #[arg(long, conflicts_with_all = ["patch", "minor", "major", "pre_release", "ver", "increment", "versions_file"])]
        from_api: bool,
        /// include unmodified components
        #[arg(short = 'u', long)]
        unmodified: bool,
        /// only components whose head is a snap
        #[arg(long)]
        snapped: bool,
        /// don't tag dependents
        #[arg(long)]
        skip_auto_tag: bool,
        /// tag despite these component issues (names as `bitx status --json` shows them, comma separated; "*" for all)
        #[arg(short = 'i', long = "ignore-issues")]
        ignore_issues: Option<String>,
        /// only record what would be tagged (.bitmap), no versions: `bitx tag --persist` tags them
        #[arg(long)]
        soft: bool,
        /// tag what `--soft` recorded (`--persist=skip-build`: without the local build)
        #[arg(long, num_args = 0..=1, default_missing_value = "", value_name = "skip-build")]
        persist: Option<String>,
        /// a file of `component-id: version` lines: those components, with those versions
        #[arg(long, value_name = "FILE")]
        versions_file: Option<String>,
        /// tag even when the workspace isn't at the component's head (a hotfix on an older version)
        #[arg(short = 'I', long)]
        ignore_newest_version: bool,
        /// with the build: don't run the components' tests (the env's tester task)
        #[arg(long)]
        skip_tests: bool,
        /// with the build: tasks to skip, comma-separated: a task name, an aspect id or `<aspect-id>:<task-name>`
        #[arg(long)]
        skip_tasks: Option<String>,
        #[arg(long, hide = true)]
        disable_tag_pipeline: bool,
        /// with the build: keep the new versions when it fails (unbuilt)
        #[arg(long)]
        ignore_build_errors: bool,
        /// fetch the components' dependencies first (from a dependent's scope when their own lacks them): fails when
        /// one is found nowhere
        #[arg(long)]
        rebuild_deps_graph: bool,
        #[arg(long, hide = true)]
        no_lock_deps: bool,
        #[arg(long, hide = true)]
        skip_published_versions: bool,
        #[arg(long, hide = true)]
        fail_fast: bool,
        /// with the build: test failures don't fail it
        #[arg(long)]
        loose: bool,
        /// run the env's whole build pipeline locally (then the snap/tag pipeline) and store its artifacts in the new versions
        #[arg(short = 'b', long)]
        build: bool,
        /// don't build the components of file:// scopes (built by default: nothing else builds them)
        #[arg(long)]
        skip_build: bool,
        #[arg(long, hide = true, num_args = 0..=1, default_missing_value = "vim")]
        editor: Option<String>,
        #[arg(long, hide = true)]
        unmerged: bool,
        #[arg(long, hide = true)]
        detach_head: bool,
    },
    /// Undo local snaps that weren't exported (back to where the remote has them)
    Reset {
        /// components to reset (ids, names or patterns: `scope/*` one level, `scope/**` any depth)
        ids: Vec<String>,
        /// every component with local snaps
        #[arg(short, long)]
        all: bool,
        /// only the latest local snap of each component
        #[arg(long)]
        head: bool,
        /// drop what `bitx tag --soft` recorded (no versions are touched)
        #[arg(long)]
        soft: bool,
        /// reset even when another component's local version depends on a version being dropped
        #[arg(short, long)]
        force: bool,
        /// no confirmation: without ids, every component with local snaps (legacy's non-interactive reset)
        #[arg(short, long)]
        silent: bool,
        /// only the components that were never exported: every one with local snaps goes back to new
        #[arg(long, conflicts_with_all = ["ids", "head", "soft", "all"])]
        never_exported: bool,
    },
    /// Move components to another version (head, head~N, latest, x.y.z) or drop local changes
    ///
    /// `reset` drops local changes; otherwise local changes are merged into the version checked out.
    #[command(alias = "U")]
    Checkout {
        /// head (after fetching the remote) · head~N · latest (semver) · reset · a specific version
        to: String,
        /// component patterns (ids, names, `scope/*` one level, `scope/**` any depth; default: all)
        patterns: Vec<String>,
        /// all components (the default when no pattern is given)
        #[arg(short = 'a', long)]
        all: bool,
        /// how to resolve merge conflicts: manual (conflict markers), ours or theirs
        #[arg(short = 'r', long, value_name = "STRATEGY")]
        auto_merge_resolve: Option<String>,
        /// same as --auto-merge-resolve manual
        #[arg(long)]
        manual: bool,
        /// don't merge: keep the workspace files as they are
        #[arg(long, conflicts_with = "force_theirs")]
        force_ours: bool,
        /// don't merge: overwrite with the incoming files
        #[arg(long)]
        force_theirs: bool,
        /// `head` on a lane: don't bring in lane components that aren't in the workspace
        #[arg(short = 'e', long)]
        workspace_only: bool,
        /// don't install dependencies after the checkout
        #[arg(short = 'x', long)]
        skip_dependency_installation: bool,
        /// list every file written, merged or removed
        #[arg(short = 'v', long)]
        verbose: bool,
        #[arg(short = 'i', long, hide = true)]
        interactive_merge: bool,
        #[arg(long, hide = true)]
        include_new_from_scope: bool,
    },
    /// Switch the workspace to another lane (or main), local changes merged
    ///
    /// Every component moves to its head there.
    Switch {
        /// main, a lane id (scope/name) or a local lane's name
        lane: String,
        /// use the lane / main state already in the local scope (no fetch)
        #[arg(long)]
        skip_fetch: bool,
        /// how to resolve merge conflicts: manual (conflict markers), ours or theirs
        #[arg(short = 'r', long, value_name = "STRATEGY")]
        auto_merge_resolve: Option<String>,
        /// same as --auto-merge-resolve manual
        #[arg(long)]
        manual: bool,
        /// don't merge: keep the workspace files as they are
        #[arg(long, conflicts_with = "force_theirs")]
        force_ours: bool,
        /// don't merge: overwrite with the incoming files
        #[arg(long)]
        force_theirs: bool,
        /// only the components already in the workspace
        #[arg(long)]
        workspace_only: bool,
        /// don't install dependencies afterwards
        #[arg(short = 'x', long)]
        skip_dependency_installation: bool,
        /// list every component and file
        #[arg(short = 'v', long)]
        verbose: bool,
        /// the target's latest head on the remote (legacy's flag, which always fetched first): same as --fetch
        #[arg(long = "head", hide = true)]
        head: bool,
        #[arg(short = 'a', long = "get-all", hide = true)]
        _get_all: bool,
        /// fetch the target's latest heads before switching (by default a lane or main the workspace has is
        /// switched to as it is, and the remote is checked in the background - unless a component would go back to
        /// an older version or a merge conflicts, which fetches first too)
        #[arg(long)]
        fetch: bool,
        /// only the lane's components matching this pattern (into an empty workspace)
        #[arg(short = 'p', long)]
        pattern: Option<String>,
        /// a local name for a remote lane (doesn't change its name on the remote)
        #[arg(short = 'n', long)]
        alias: Option<String>,
        #[arg(short = 'j', long)]
        json: bool,
        /// create and check out a git branch named after the lane
        #[arg(long)]
        branch: bool,
    },
    /// The current lane's and main's remote heads, fetched (what an offline-first switch does in the background)
    #[command(name = "refresh-heads", hide = true)]
    RefreshHeads,
    /// TypeScript type errors in components (by default new and modified ones)
    ///
    /// Each file is checked in its tsconfig's project.
    CheckTypes {
        pattern: Option<String>,
        /// all components, not only new and modified
        #[arg(short, long, alias = "all", short_alias = 'a')]
        unmodified: bool,
        /// exit with code 1 when errors are found
        #[arg(long)]
        strict: bool,
        #[arg(short, long)]
        json: bool,
    },
    /// Components' public API from source: every export and its signature (default: changed ones)
    ///
    /// Native; by default the new and modified components.
    #[command(alias = "schema")]
    Api {
        pattern: Option<String>,
        /// all components, not only new and modified
        #[arg(short, long, alias = "all", short_alias = 'a')]
        unmodified: bool,
        /// complete signatures (classes and interfaces in full)
        #[arg(long)]
        full: bool,
        /// what changed in the API since each component's current version (or a git revision: --base)
        #[arg(short, long)]
        diff: bool,
        /// with --diff: syntax verdicts only, without the workspace's TypeScript judging the type changes
        #[arg(long)]
        syntax: bool,
        /// with --diff: compare with a git revision (a branch, tag or sha) instead of each component's version - the
        /// default, at where the branch left main, when no component has a version yet
        #[arg(long, value_name = "REV")]
        base: Option<String>,
        #[arg(short, long)]
        json: bool,
    },
    /// Who uses what you're changing: your scope, your organization, other organizations
    ///
    /// Per change, from bit.cloud and the workspace.
    Impact {
        pattern: Option<String>,
        /// the workspace's dependents only, without asking bit.cloud
        #[arg(long)]
        offline: bool,
        /// every scope and change, with the components behind each count
        #[arg(short, long)]
        details: bool,
        #[arg(short, long)]
        json: bool,
        /// measure from a git revision (a PR's base branch, a release tag): the components whose files differ from it,
        /// what changed in their public API, and who uses them - no snap, no export
        #[arg(long, value_name = "REV")]
        base: Option<String>,
        /// another repository that uses these packages (a path or a git URL; repeatable): what the API changes do
        /// to its code, file by file - read only, nothing installed or built there (a URL is cloned shallow)
        #[arg(long, value_name = "PATH|URL")]
        repo: Vec<String>,
        /// a published npm package that uses these packages (`name`, `name@version`; repeatable): the same, on
        /// its tarball from the registry
        #[arg(long, value_name = "NAME")]
        package: Vec<String>,
    },
    /// Lint components with their env's linter (ESLint and its config)
    ///
    /// By default all components.
    Lint {
        pattern: Option<String>,
        /// only new and modified components
        #[arg(short, long)]
        changed: bool,
        /// fix what can be fixed
        #[arg(short, long)]
        fix: bool,
        /// the kinds of fixes: problem, suggestion, layout (comma separated)
        #[arg(long)]
        fix_type: Option<String>,
        #[arg(short, long)]
        json: bool,
    },
    /// Format components with their env's formatter (Prettier and its config)
    ///
    /// By default all components.
    Format {
        pattern: Option<String>,
        /// only new and modified components
        #[arg(short, long)]
        changed: bool,
        /// only report unformatted files
        #[arg(long)]
        check: bool,
        #[arg(short, long)]
        json: bool,
    },
    /// Recompile components as their files change (only the components a change touches)
    Watch,
    /// Show the global directories Bit and bitx use (cache, logs, config, package store)
    Globals {
        #[arg(short, long)]
        json: bool,
    },
    /// bitx's package store and runtimes in ~/.bitx
    #[command(subcommand)]
    Store(StoreCmd),
    /// Remove cached data (status, compile, install state); the next commands rebuild it
    #[command(name = "clear-cache", visible_alias = "cc")]
    ClearCache {
        /// clear a remote scope's memory cache (not supported yet)
        #[arg(short, long)]
        remote: Option<String>,
    },
    /// Run components' tests (by default new and modified components)
    ///
    /// Each component's package test script, else its env's tester.
    #[command(alias = "at")]
    Test {
        /// component patterns (ids, names, `scope/*` one level, `scope/**` any depth) or spec file paths
        args: Vec<String>,
        /// test every component, not only new and modified ones
        #[arg(short = 'u', long)]
        unmodified: bool,
        /// DEPRECATED (use --unmodified)
        #[arg(short, long, hide = true)]
        all: bool,
        /// write the results as JUnit XML into this file
        #[arg(long, value_name = "FILEPATH")]
        junit: Option<PathBuf>,
    },
    /// Stop tracking components in the workspace (their files deleted; the remote is unchanged)
    #[command(alias = "rm")]
    Remove {
        /// component names, ids, directories or patterns
        #[arg(required = true)]
        patterns: Vec<String>,
        /// remove modified components, and new ones other components import
        #[arg(short, long)]
        force: bool,
        /// keep tracking them in .bitmap, as new components
        #[arg(short, long)]
        track: bool,
        /// keep their files
        #[arg(long)]
        keep_files: bool,
        /// don't ask for confirmation
        #[arg(short, long)]
        silent: bool,
    },
    /// Soft-delete components (removed from the remote on the next snap and export)
    ///
    /// `recover` undoes it.
    Delete {
        #[arg(required = true)]
        patterns: Vec<String>,
        /// on a lane: delete them from main too, once the lane is merged
        #[arg(long)]
        update_main: bool,
        /// only versions in this semver range
        #[arg(long)]
        range: Option<String>,
        /// only these snaps (comma-separated)
        #[arg(long, value_delimiter = ',')]
        snaps: Vec<String>,
        /// don't ask for confirmation
        #[arg(short, long)]
        silent: bool,
        /// delete them from the remote scope for good (irreversible; a human confirms it)
        #[arg(long)]
        hard: bool,
        /// with --hard: delete them even when other components depend on them
        #[arg(short, long)]
        force: bool,
        /// on a lane: delete them from this lane only
        #[arg(long)]
        lane: bool,
    },
    /// Rename a component (an exported one: a new component, the original deleted or deprecated)
    Rename {
        current: String,
        new_name: String,
        /// the new component's scope
        #[arg(short, long)]
        scope: Option<String>,
        /// update the imports of it in every workspace component
        #[arg(short, long)]
        refactor: bool,
        /// keep file names and identifiers
        #[arg(long)]
        preserve: bool,
        /// deprecate the original instead of deleting it
        #[arg(long)]
        deprecate: bool,
        /// where the new component goes
        #[arg(short, long)]
        path: Option<String>,
        #[arg(long, hide = true)]
        ast: bool,
        #[arg(long, hide = true)]
        delete: bool,
    },
    /// Rebuild snapped components' Versions and compare them with the stored ones (debug)
    #[cfg(feature = "dev-tools")]
    #[command(name = "debug-rebuild", hide = true)]
    DebugRebuild {
        pattern: Option<String>,
        #[arg(long)]
        details: bool,
        #[arg(long)]
        json: bool,
    },
    /// Compare bit.cloud's importer with the scope servers, exhaustively (debug)
    #[cfg(feature = "dev-tools")]
    #[command(hide = true)]
    ImporterCheck {
        /// components (default: the workspace's exported ones)
        ids: Vec<String>,
        /// lanes to compare too (scope/name)
        #[arg(long = "lane")]
        lanes: Vec<String>,
        /// scopes at a time
        #[arg(short, long, default_value_t = 8)]
        jobs: usize,
    },
    /// List component templates (the generator envs' in workspace.jsonc, else Bit's core ones)
    Templates {
        /// show hidden templates too
        #[arg(short = 's', long)]
        show_all: bool,
        /// only the templates of this aspect (env)
        #[arg(short, long)]
        aspect: Option<String>,
        #[arg(short, long)]
        json: bool,
    },
    /// Create a new workspace from a starter (bitx templates outside a workspace lists them)
    New {
        template: String,
        name: String,
        /// the aspect (env) that registers the starter
        #[arg(short, long, visible_short_alias = 't', alias = "template", alias = "env")]
        aspect: Option<String>,
        /// the workspace's defaultScope (in workspace.jsonc)
        #[arg(short, long)]
        default_scope: Option<String>,
        /// no Git repository
        #[arg(short, long, alias = "standalone")]
        skip_git: bool,
        /// none of the starter's components
        #[arg(short, long)]
        empty: bool,
        /// in the current directory instead of a new one
        #[arg(short, long)]
        current_dir: bool,
        /// the AI agent instructions file: claude, cursor, copilot (default AGENTS.md)
        #[arg(long)]
        agent: Option<String>,
        /// load the starter from the --aspect of the workspace at this path
        #[arg(long, value_name = "WORKSPACE-PATH")]
        load_from: Option<PathBuf>,
    },
    /// Create components from a template (bitx templates lists them)
    Create {
        template: String,
        #[arg(required = true)]
        names: Vec<String>,
        /// the components' namespace (nested dirs inside the scope)
        #[arg(short, long)]
        namespace: Option<String>,
        /// the components' scope (default: the workspace's defaultScope)
        #[arg(short, long)]
        scope: Option<String>,
        /// the aspect (env) of the template, when names repeat
        #[arg(short, long, visible_short_alias = 't', alias = "template")]
        aspect: Option<String>,
        /// where in the workspace (default: defaultDirectory, `<scope>/<namespace>/<name>`)
        #[arg(short, long)]
        path: Option<String>,
        /// the components' env, over the template's and the variants'
        #[arg(short, long)]
        env: Option<String>,
        /// replace existing files at the target location
        #[arg(short, long)]
        force: bool,
    },
    /// A new component from an existing one (in the workspace or on its scope)
    Fork {
        /// the component to fork: a workspace component, or scope/name[@version] on bit.cloud
        source: String,
        /// the new component's name (default: the original's)
        target_name: Option<String>,
        /// the new component's scope (default: the workspace's)
        #[arg(short, long)]
        scope: Option<String>,
        /// where it goes
        #[arg(short, long)]
        path: Option<String>,
        /// update the imports of the original in the workspace
        #[arg(short, long)]
        refactor: bool,
        /// don't install packages afterwards
        #[arg(short = 'x', long)]
        skip_dependency_installation: bool,
        /// the new component's env
        #[arg(short, long)]
        env: Option<String>,
        /// keep file names and identifiers
        #[arg(long)]
        preserve: bool,
        /// don't record the original (forkedFrom)
        #[arg(long)]
        no_link: bool,
        /// none of the original's configuration
        #[arg(long)]
        skip_config: bool,
        #[arg(long, hide = true)]
        ast: bool,
    },
    /// Merge diverged component history (local and remote moved) into a merge snap
    ///
    /// Files are 3-way merged.
    Merge {
        pattern: Option<String>,
        /// how conflicts resolve: ours, theirs or manual (conflict markers)
        #[arg(short = 'r', long, value_name = "STRATEGY")]
        auto_merge_resolve: Option<String>,
        /// leave conflict markers
        #[arg(long)]
        manual: bool,
        /// revert an unresolved merge
        #[arg(long)]
        abort: bool,
        /// snap a resolved merge (both heads as parents)
        #[arg(long)]
        resolve: bool,
        /// don't snap the merges
        #[arg(long)]
        no_snap: bool,
        /// the merge snap's message
        #[arg(short, long)]
        message: Option<String>,
        #[arg(short = 'x', long, hide = true)]
        skip_dependency_installation: bool,
        #[arg(long, hide = true)]
        verbose: bool,
        #[arg(long, hide = true)]
        ours: bool,
        #[arg(long, hide = true)]
        theirs: bool,
        #[arg(long, hide = true)]
        build: bool,
    },
    /// Undo `delete`
    Recover {
        pattern: String,
        /// don't install packages when importing
        #[arg(short = 'x', long)]
        skip_dependency_installation: bool,
        #[arg(long, hide = true)]
        skip_write_config_files: bool,
    },
    /// Deprecate components (recorded on the next snap or tag)
    #[command(alias = "d")]
    Deprecate {
        /// component name, id, directory or pattern
        pattern: String,
        /// the component that replaces it (one component only)
        #[arg(long)]
        new_id: Option<String>,
        /// deprecate only versions in this semver range
        #[arg(long)]
        range: Option<String>,
    },
    /// Write components' config into a component.json in their directories (instead of .bitmap)
    #[command(name = "eject-conf")]
    EjectConf {
        /// component name, id, directory or pattern
        pattern: String,
        /// mark propagate true, so the workspace variants still apply on top of component.json
        #[arg(short, long)]
        propagate: bool,
        /// override the file if it exists
        #[arg(short, long = "override")]
        override_: bool,
    },
    /// Mark components internal, hidden by default in the UI (recorded on the next snap or tag)
    Internalize {
        /// component name, id, directory or pattern
        pattern: Option<String>,
        /// remove the internal mark from the matching components
        #[arg(short, long)]
        revert: bool,
        /// list the components currently marked as internal
        #[arg(short, long)]
        list: bool,
        #[arg(short, long)]
        json: bool,
    },
    /// Remove components' deprecation (recorded on the next snap or tag)
    Undeprecate {
        /// component name, id, directory or pattern
        pattern: String,
    },
    /// What changed in components: files, dependencies, env, configuration
    Diff {
        /// component names, ids or patterns (default: every changed component)
        pattern: Option<String>,
        /// compare from this version (default: the version the workspace is at)
        version: Option<String>,
        /// compare to this version (default: the workspace)
        to_version: Option<String>,
        /// what a version (or the current one) changed: against its parent
        #[arg(short, long)]
        parent: bool,
        /// only file diffs of these component-relative paths (comma-separated)
        #[arg(long, value_delimiter = ',')]
        file: Vec<String>,
        /// only file diffs
        #[arg(long)]
        files_only: bool,
        /// only dependency, env and configuration changes
        #[arg(long)]
        configs_only: bool,
        /// changed files (A/M/D) and changed config categories
        #[arg(long)]
        name_only: bool,
        /// like --name-only, with line counts
        #[arg(long)]
        stat: bool,
        /// legacy's JSON
        #[arg(short, long)]
        json: bool,
        /// don't page long output
        #[arg(long)]
        no_pager: bool,
        /// accepted for compatibility (bitx's output is always detailed)
        #[arg(short, long, hide = true)]
        verbose: bool,
        /// accepted for compatibility
        #[arg(short, long, hide = true)]
        table: bool,
    },
    /// A component's metadata, files, aspects and dependencies
    Show {
        /// component name or id (`scope/name[@version]`)
        id: String,
        /// legacy's JSON (show fragments)
        #[arg(short, long)]
        json: bool,
        /// the component's head on its remote scope
        #[arg(short, long)]
        remote: bool,
        /// legacy's table
        #[arg(long)]
        classic: bool,
        /// with --json: legacy's ConsumerComponent JSON (manuallyRemovedDependencies, manuallyAddedDependencies)
        #[arg(short, long)]
        legacy: bool,
    },
    /// Run a scope action on a remote (legacy `bit run-action`)
    ///
    /// e.g. FetchMissingDeps `{"ids": ["scope/name@version"]}`
    #[command(name = "run-action")]
    RunAction {
        name: String,
        remote: String,
        /// the action's options, as JSON
        options: Option<String>,
    },
    /// Continuous-integration commands: verify, pr, merge
    #[command(subcommand)]
    Ci(CiCmd),
    /// Manage Ripple CI jobs on bit.cloud: list, log, errors, retry, stop, simulate
    Ripple {
        #[command(subcommand)]
        cmd: Option<RippleCmd>,
    },
    /// Show workspace component status
    #[command(alias = "s")]
    Status {
        /// output JSON
        #[arg(short, long)]
        json: bool,
        /// list the changed files and reasons of each modified component
        #[arg(short, long)]
        verbose: bool,
        /// list every component (no truncated sections)
        #[arg(long, visible_alias = "all")]
        expand: bool,
        /// show non-blocking issues
        #[arg(short, long)]
        warnings: bool,
        /// legacy Bit output format
        #[arg(long)]
        classic: bool,
        /// also what main has that the current lane doesn't (fetches main's heads)
        #[arg(short = 'l', long, visible_alias = "lanes")]
        updates: bool,
        /// exit with code 1 if any component has issues, warnings included (CI)
        #[arg(long)]
        strict: bool,
        /// exit with code 1 only for issues that block snap/tag (CI)
        #[arg(long)]
        fail_on_error: bool,
        /// legacy's speed switches: accepted (bitx's status is already fast, and always checks everything)
        #[arg(short = 'c', long, hide = true)]
        ignore_circular_dependencies: bool,
        #[arg(long, hide = true)]
        quick: bool,
    },
    /// List workspace components
    #[command(alias = "ls")]
    List {
        /// name patterns, e.g. 'ui/*' or 'ui' (matches the namespace)
        patterns: Vec<String>,
        /// only components using an env (substring match)
        #[arg(long)]
        env: Option<String>,
        /// only components of a scope (substring match)
        #[arg(short, long)]
        scope: Option<String>,
        /// only modified components (changed or dependency updates)
        #[arg(long)]
        changed: bool,
        /// only components behind the latest version (their remote's too)
        #[arg(short = 'o', long)]
        outdated: bool,
        /// only new components
        #[arg(long)]
        new: bool,
        /// flat list sorted by: date | dependents | uses | name
        #[arg(long)]
        sort: Option<String>,
        #[arg(short, long)]
        json: bool,
        /// every component stored in the local scope (imported dependencies too)
        #[arg(short, long)]
        local_scope: bool,
        /// only a namespace's components (`ui`, or with wildcards `*/ui`)
        #[arg(short, long)]
        namespace: Option<String>,
        /// only the component ids, one per line, unformatted
        #[arg(short, long)]
        ids: bool,
    },
    /// Complete the build of snapped or tagged components, from a bare scope
    ///
    /// Native; what Ripple CI runs.
    Sign {
        /// components to sign (`scope/name@version`; default: every component of the scope)
        ids: Vec<String>,
        /// DEPRECATED: this is now the default (sign components from multiple scopes)
        #[arg(long, hide = true)]
        multiple: bool,
        /// exit with code 0 even though the build failed
        #[arg(long)]
        always_succeed: bool,
        /// export the updated objects to the original scopes once done
        #[arg(long)]
        push: bool,
        /// fetch the components from the lane scope
        #[arg(long, value_name = "LANE_ID")]
        lane: Option<String>,
        /// allow signing components whose buildStatus is successful (for testing)
        #[arg(long)]
        rebuild: bool,
        /// sign components from the original scope (all components from the same scope)
        #[arg(long)]
        original_scope: bool,
        /// save the signed components locally on the bare-scope (for debugging)
        #[arg(long)]
        save_locally: bool,
        /// accepted for legacy's command line (bitx's build directory is its own)
        #[arg(long, hide = true)]
        reuse_capsules: bool,
        /// build the specified task(s) only (comma separated): a task's name or its aspect id
        #[arg(long)]
        tasks: Option<String>,
        /// write the exit code to this file as `{"exitCode": N}` (Ripple reads it)
        #[arg(long, value_name = "PATH")]
        save_exit_code_file: Option<PathBuf>,
        /// keep the build's workspace (`<scope>/tmp/sign-<id>`) for debugging
        #[arg(long, hide = true)]
        keep_workspace: bool,
        /// run only the tasks bitx supports natively, the rest skipped and the build recorded as failed (local
        /// benchmarking and tests; never pushed to bit.cloud)
        #[arg(long, hide = true)]
        partial: bool,
        /// print legacy's lines (task progress, error block, tsc-style errors): what Ripple's build summary parses
        #[arg(long)]
        legacy_output: bool,
        /// write the sign's report (every step and task per env and component, errors, timings) as JSON
        #[arg(long, value_name = "PATH")]
        save_report_file: Option<PathBuf>,
    },
    /// (dev) the schema artifact bitx's build records for each component (`<out>/<id>/artifacts/schema.json`, the
    /// layout of `bitx artifacts --out-dir`): a parity check against legacy's
    #[command(hide = true)]
    SchemaArtifacts {
        /// components (default: all)
        pattern: Option<String>,
        #[arg(long, value_name = "DIR")]
        out_dir: PathBuf,
        /// each component's version as legacy's schema there records it (`bitx artifacts --out-dir` layout): the
        /// version its build saw (a tag made from a built snap keeps the snap's build)
        #[arg(long, value_name = "DIR")]
        versions_from: Option<PathBuf>,
        /// with legacy's extractor (bundled, no Bit runtime) instead of bitx's own
        #[arg(long)]
        port: bool,
    },
    /// Compile workspace components with their envs' compilers (native)
    Compile {
        /// components to compile (default: all)
        ids: Vec<String>,
        /// recompile even when unchanged
        #[arg(long)]
        force: bool,
        /// list every error and unsupported component
        #[arg(short, long)]
        verbose: bool,
    },
    /// Build each component on its own, the way CI builds it, into the build directory
    ///
    /// Manifest mode: a package with its own build script builds with it (and its test script), as npm runs them.
    Build {
        /// components to build (default: the new and modified ones, their dependents and dependencies)
        ids: Vec<String>,
        /// build directory (default: build/)
        #[arg(long)]
        dir: Option<PathBuf>,
        /// include unmodified components (by default, only new and modified components are built)
        #[arg(short = 'u', long)]
        unmodified: bool,
        /// only these tasks, comma-separated: a task name, an aspect id or `<aspect-id>:<task-name>`
        #[arg(long)]
        tasks: Option<String>,
        /// tasks to skip, comma-separated: a task name, an aspect id or `<aspect-id>:<task-name>`
        #[arg(long)]
        skip_tasks: Option<String>,
        /// skip running component tests (the env's tester task)
        #[arg(long)]
        skip_tests: bool,
        /// allow the build to succeed even if tasks like tests fail
        #[arg(long)]
        loose: bool,
    },
    /// Run an app: found and compiled natively, loading only that app
    ///
    /// The rest of the workspace isn't loaded.
    Run {
        /// app name (or its component id); optional when there's one app
        app: Option<String>,
        #[arg(short, long)]
        port: Option<u16>,
        /// don't compile first
        #[arg(long)]
        skip_compile: bool,
        /// recompile component changes while the app runs
        #[arg(short, long)]
        watch: bool,
        /// accepted like legacy's (which ignores it: the env decides dev mode)
        #[arg(short, long, hide = true)]
        dev: bool,
        /// don't open the browser when the app is ready
        #[arg(short, long)]
        no_browser: bool,
        /// arguments for the app, e.g. --args="--a=1 --b"
        #[arg(short, long, allow_hyphen_values = true)]
        args: Option<String>,
        #[arg(short, long, hide = true)]
        verbose: bool,
    },
    /// The components that depend on a component, directly or not
    ///
    /// From the workspace and from the scope.
    Dependents {
        /// component name or component id
        component_name: String,
        /// return the dependents in JSON format
        #[arg(short, long)]
        json: bool,
    },
    /// Component dependencies as a graph image (SVG; --json for nodes and edges)
    ///
    /// The SVG is written to the temp dir.
    Graph {
        id: Option<String>,
        /// remote name (not in bitx yet)
        #[arg(short, long, num_args = 0..=1, default_missing_value = "")]
        remote: Option<String>,
        /// Graphviz layout: bitx lays graphs out as "dot" (the default) only
        #[arg(long)]
        layout: Option<String>,
        /// save the graph as a png file instead of svg
        #[arg(long)]
        png: bool,
        /// generate a graph of cycles only
        #[arg(long)]
        cycles: bool,
        /// DEPRECATED: only the workspace's components, now the default
        #[arg(long, hide = true)]
        include_local_only: bool,
        /// every dependency, not only the workspace's components
        #[arg(long)]
        include_dependencies: bool,
        #[arg(short, long)]
        json: bool,
    },
    /// Diagnose and troubleshoot workspace issues (all diagnoses, or one by name)
    Doctor {
        diagnosis_name: Option<String>,
        /// return diagnoses in json format
        #[arg(short, long)]
        json: bool,
        /// list all available diagnoses
        #[arg(long)]
        list: bool,
        /// save diagnoses to a file
        #[arg(short, long, value_name = "filePath", num_args = 0..=1, default_missing_value = "")]
        save: Option<String>,
        /// archive the workspace including diagnosis info (by default exclude node-modules and include .bit)
        #[arg(short, long, value_name = "filePath", num_args = 0..=1, default_missing_value = "")]
        archive: Option<String>,
        /// relevant for --archive. include node_modules in the archive file
        #[arg(short = 'n', long)]
        include_node_modules: bool,
        /// relevant for --archive. include public folder in the archive file
        #[arg(short = 'p', long)]
        include_public: bool,
        /// relevant for --archive. exclude .bit or .git/bit from the archive file
        #[arg(short = 'e', long)]
        exclude_local_scope: bool,
        /// run doctor checks on a remote scope
        #[arg(short, long, value_name = "remoteName")]
        remote: Option<String>,
    },
    /// Add an aspect to workspace.jsonc so the workspace loads it
    Use {
        /// the component ID of the aspect
        component_id: String,
    },
    /// Run a script the env defines (env.scripts())
    ///
    /// For the envs teambit.workspace/scripts allows.
    Script {
        /// the name of the script to run
        script_name: Option<String>,
        /// list all available scripts from all environments
        #[arg(short, long)]
        list: bool,
    },
    /// EXPERIMENTAL. Explain how a workspace component loads
    ///
    /// Stages, extension sources, env, issues.
    DebugLoad {
        /// the component id to load
        component_id: String,
        /// return the load trace in json format
        #[arg(short, long)]
        json: bool,
    },
    /// Why a package is installed: its versions, which components bring it in and through what
    Why {
        package: String,
        /// list every component (not just the first few per version)
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Check installed packages against osv.dev for malicious versions and vulnerabilities
    Audit {
        /// list every finding
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Apps defined by workspace components
    #[command(subcommand, alias = "apps")]
    App(AppCmd),
    /// Export snapped components to their remote scopes (bit.cloud, or remotes in scope.json)
    #[command(alias = "e")]
    Export {
        /// only these components (names, ids or patterns; on a lane only with --all / --all-versions, to re-send these
        /// lane components - else a lane is exported as a whole)
        #[arg(value_name = "COMPONENT-PATTERNS")]
        patterns: Vec<String>,
        /// show what would be exported without sending anything
        #[arg(long)]
        dry_run: bool,
        /// every component and every version, even what the remote has (to repair a remote missing or corrupting them)
        #[arg(short = 'a', long)]
        all: bool,
        /// same as --all (legacy has both)
        #[arg(long)]
        all_versions: bool,
        /// after exporting, remove the components from the workspace and install them as packages
        #[arg(short = 'e', long)]
        eject: bool,
        /// open the Ripple CI job in the browser once bit.cloud started it
        #[arg(long)]
        open_browser: bool,
        /// per component, the versions sent
        #[arg(long)]
        verbose: bool,
        #[arg(short = 'j', long)]
        json: bool,
        /// finish an export the scopes hold as pending under this id (a direct export that failed to persist)
        #[arg(long, value_name = "EXPORT-ID")]
        resume: Option<String>,
        /// every component's head only, staged or not (a previous export failed but shows as exported locally)
        #[arg(long)]
        head_only: bool,
        /// to each scope's server directly, not bit.cloud's exporter (not recommended)
        #[arg(long)]
        origin_directly: bool,
        /// accepted like legacy's: bitx sends the artifacts it has and never fails on missing ones
        #[arg(long)]
        ignore_missing_artifacts: bool,
        /// allow exporting a lane forked from another scope's lane into its own scope
        #[arg(long)]
        fork_lane_new_scope: bool,
    },
    /// Show a component's version history
    Log {
        id: String,
        /// max entries
        #[arg(short = 'n', long)]
        limit: Option<usize>,
        /// the entries as JSON (legacy's log --json)
        #[arg(short, long)]
        json: bool,
        /// one line per version with its parents
        #[arg(long)]
        parents: bool,
        /// one line per version: hash, tag, author, date, message
        #[arg(short = 'o', long)]
        one_line: bool,
        /// with --one-line / --parents: the full hash (default: its first 9 characters)
        #[arg(short = 'f', long)]
        full_hash: bool,
        /// with --one-line / --parents: the full message (default: its first line)
        #[arg(short = 'm', long)]
        full_message: bool,
        /// (legacy's: bitx's log lists hidden snaps too)
        #[arg(long, hide = true)]
        show_hidden: bool,
    },
    /// Show which version last changed each line of a component file
    ///
    /// git's blame: bitx git blame
    Blame {
        /// the file, relative to the current directory
        filepath: String,
        /// show the first line of the version's message
        #[arg(short = 'm', long)]
        include_message: bool,
    },
    /// Compare detected imports with each component's stored auto-detected dependencies (debug)
    DebugDeps {
        /// show per-component differences
        #[arg(short, long)]
        verbose: bool,
    },
    /// How status sees one component: stored vs filesystem fields, import classes (debug)
    DebugComponent { id: String },
    /// (internal) complete a lean import in the background
    #[command(hide = true, name = "__complete-fetch")]
    InternalCompleteFetch { list: PathBuf },
    /// An IDE's request (the VS Code extension's): one call of legacy's bit-server API, without a server. Prints the
    /// JSON the server responds with; what the call prints along the way goes to stderr
    #[command(hide = true)]
    Ide {
        /// `ide/<method>` (legacy APIForIDE) or `cli/<command>`
        endpoint: String,
        /// the request body, `{"args": [...], "options": {...}}` (default: read from stdin)
        #[arg(long)]
        body: Option<String>,
    },
    #[command(external_subcommand)]
    External(Vec<OsString>),
}

#[derive(Subcommand)]
enum McpServerCmd {
    /// Connect an AI agent to Bit Cloud MCP: the bit-cloud server in its config (merged, other servers kept) and
    /// the agent instructions it loads
    Setup {
        /// claude-code (.mcp.json), codex (~/.codex/config.toml), cursor (.cursor/mcp.json), windsurf
        /// (.windsurf/mcp.json), copilot or vscode (.vscode/mcp.json)
        #[arg(default_value = "vscode")]
        editor: String,
    },
    /// Write the agent instructions an editor connected to Bit Cloud MCP loads (claude-code: .claude/rules/bit.md,
    /// cursor: .cursor/rules/bit.rules.mdc, copilot/vscode: .github/instructions/bit.instructions.md, codex and
    /// windsurf: AGENTS.md)
    Rules {
        #[arg(default_value = "vscode")]
        editor: String,
        /// print the instructions instead of writing them
        #[arg(short, long)]
        print: bool,
    },
    /// legacy's local stdio MCP server: bitx doesn't run one (use setup)
    Start {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, hide = true)]
        args: Vec<String>,
    },
}

#[derive(Subcommand)]
enum StoreCmd {
    /// reclaim space in ~/.bitx: store packages no install used for 30 days (unless a current runtime needs them),
    /// earlier runtime generations, and what interrupted downloads and installs left behind
    Prune {
        /// remove store packages unused for this many days (default 30, or BITX_STORE_MAX_AGE_DAYS)
        #[arg(long)]
        max_age_days: Option<u64>,
        /// report what would be removed, remove nothing
        #[arg(long)]
        dry_run: bool,
        #[arg(short, long)]
        json: bool,
        /// the daily background pruning: earlier runtimes only once unused for a week, nothing printed
        #[arg(long, hide = true)]
        auto: bool,
    },
}

#[derive(Subcommand)]
enum ScopeCmd {
    /// set the workspace's default scope, or with a pattern the default scope of those new components
    Set { scope_name: String, pattern: Option<String> },
    /// rename the scope of every component on <current-scope-name> (and the workspace's default scope when it is
    /// it); exported ones become new components and the originals are deleted (or deprecated)
    Rename {
        current_scope_name: String,
        new_scope_name: String,
        /// keep file names and variables/classes as they are
        #[arg(long)]
        preserve: bool,
        /// update the import statements in all dependent components to the new package names
        #[arg(short, long)]
        refactor: bool,
        /// for exported components, deprecate the originals instead of deleting them
        #[arg(long)]
        deprecate: bool,
        /// do not install dependencies after the rename
        #[arg(short = 'x', long)]
        skip_dependency_installation: bool,
    },
    /// rename the owner part of the scope name of every component (and the workspace's default scope) on
    /// <current-owner-name>
    RenameOwner {
        current_owner_name: String,
        new_owner_name: String,
        /// update the import statements in all dependent components to the new package names
        #[arg(short, long)]
        refactor: bool,
        /// use ast to transform files instead of regex (accepted; bitx transforms by package-name boundaries)
        #[arg(long)]
        ast: bool,
    },
    /// fork every component of <original-scope> (or those [pattern] names) into [new-scope] (default: the
    /// workspace's default scope), the forks' code pointed at each other's new packages
    Fork {
        original_scope: String,
        new_scope: Option<String>,
        pattern: Option<String>,
        /// use ast to transform files instead of regex (accepted; bitx transforms by package-name boundaries)
        #[arg(long)]
        ast: bool,
        /// do not install packages of the imported components
        #[arg(short = 'x', long)]
        skip_dependency_installation: bool,
    },
    /// serve a bare scope over HTTP: Bit's scope protocol (export to it, import from it: `bitx remote add <url>`)
    /// and an npm registry of its components at <url>/npm. No authentication: for a local machine, CI or a
    /// trusted network
    Serve {
        /// the bare scope directory (default: the current directory)
        dir: Option<PathBuf>,
        /// the port (0: any free one)
        #[arg(short, long, default_value_t = 3000)]
        port: u16,
        /// the address to listen on; anything but a loopback address exposes the scope to the network
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// let the npm registry accept `npm publish` (stored in the scope directory, under npm-packages/)
        #[arg(long)]
        allow_publish: bool,
        /// a registry the npm API redirects the packages it doesn't hold to (e.g. https://registry.npmjs.org)
        #[arg(long)]
        uplink: Option<String>,
        /// answer only requests with `Authorization: Bearer <token>` (401 otherwise), as a private registry does
        #[arg(long, value_name = "TOKEN")]
        require_token: Option<String>,
    },
}

#[derive(Subcommand)]
enum RefactorCmd {
    /// replace a dependency's package name with a new one in the workspace components' code (each a component id
    /// or a package name)
    DependencyName { old_id: String, new_id: String },
}

#[derive(Subcommand)]
enum AppCmd {
    /// List the workspace's apps
    #[command(alias = "ls")]
    List {
        #[arg(short, long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum StashCmd {
    /// stash the modified components, then reset them to their versions
    #[command(alias = "s")]
    Save {
        /// only the components matching this pattern
        #[arg(short, long)]
        pattern: Option<String>,
        /// a message for the stash
        #[arg(short, long)]
        message: Option<String>,
        /// stash the new components too (they leave the workspace until the stash is loaded)
        #[arg(long)]
        include_new: bool,
    },
    /// bring a stash back (the latest when none is named) and drop it
    #[command(alias = "pop")]
    Load {
        stash_id: Option<String>,
        /// conflicts with changes made since: manual (markers), ours or theirs
        #[arg(short = 'r', long, value_name = "STRATEGY")]
        auto_merge_resolve: Option<String>,
        /// same as --auto-merge-resolve manual
        #[arg(long)]
        manual: bool,
        /// don't merge: keep the workspace files as they are
        #[arg(long, conflicts_with = "force_theirs")]
        force_ours: bool,
        /// don't merge: overwrite them with the stashed files
        #[arg(long)]
        force_theirs: bool,
    },
    /// list the stashes
    List,
}

#[derive(Subcommand)]
enum WsConfigCmd {
    /// Write the config files (also after every install when enableWorkspaceConfigWrite is on)
    Write {
        /// afterwards, delete bit-generated config files this write didn't produce
        #[arg(short, long)]
        clean: bool,
        /// only these writers, comma separated (bitx ws-config list)
        #[arg(short, long, value_name = "WRITERS")]
        writers: Option<String>,
        /// override config files you wrote yourself
        #[arg(short, long)]
        force: bool,
        /// a file in each component's dir instead of the fewest shared dirs
        #[arg(long)]
        no_dedupe: bool,
        /// show what would change, write nothing
        #[arg(long)]
        dry_run: bool,
        /// list the files written
        #[arg(short, long)]
        verbose: bool,
        #[arg(short, long)]
        json: bool,
        /// accepted for compatibility (bitx doesn't prompt when writing)
        #[arg(short, long, hide = true)]
        silent: bool,
    },
    /// Delete the bit-generated config files (never ones you wrote)
    Clean {
        /// only these writers, comma separated
        #[arg(short, long, value_name = "WRITERS")]
        writers: Option<String>,
        /// show what would be deleted
        #[arg(long)]
        dry_run: bool,
        /// don't ask before deleting
        #[arg(short, long)]
        silent: bool,
        #[arg(short, long)]
        json: bool,
    },
    /// The config writers of each env
    List {
        #[arg(short, long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum EnvCmd {
    /// Set the env of components
    Set { pattern: String, env: String },
    /// Unset the env set in components' config (variants decide it again)
    Unset { pattern: String },
    /// Move every component from one env to another
    Replace { current: String, new: String },
    /// The envs workspace components use
    List {
        #[arg(short, long)]
        json: bool,
    },
    /// Show config information from a component's env (each env service's section)
    Get {
        /// the 'component name' or 'component id' of the component whose env you'd like to inspect
        component_name: String,
        /// show information about the specific services only (comma-separated)
        #[arg(long)]
        services: Option<String>,
    },
    /// Any other env command (update, …): not in bitx yet
    #[command(external_subcommand)]
    Other(Vec<OsString>),
}

#[derive(Subcommand)]
enum AspectCmd {
    /// Set an aspect on components, with its config (a JSON object; default {})
    Set {
        pattern: String,
        aspect_id: String,
        config: Option<String>,
        /// merge with an existing config instead of replacing it
        #[arg(short, long)]
        merge: bool,
    },
    /// Unset an aspect from components
    Unset { pattern: String, aspect_id: String },
    /// Move the components using an aspect to a version of it (id@version; default: its latest on the remote)
    Update { aspect_id: String, pattern: Option<String> },
    /// Any other aspect command (list, get, list-core): not in bitx yet
    #[command(external_subcommand)]
    Other(Vec<OsString>),
}

#[derive(Subcommand)]
enum DepsCmd {
    /// A component's component dependencies, direct and indirect, with depth and through which dependent
    Get {
        component: String,
        /// as a tree
        #[arg(short, long)]
        tree: bool,
        /// from the component's last snap instead of the workspace
        #[arg(long)]
        scope: bool,
    },
    /// The snaps/tags where a dependency's version changed
    Blame {
        component: String,
        /// a package name, or a component's id or package name
        dependency: String,
    },
    /// Set dependencies of components (version: as given, else the registry's latest)
    Set {
        pattern: String,
        #[arg(required = true)]
        packages: Vec<String>,
        /// as dev dependencies
        #[arg(short, long)]
        dev: bool,
        /// as peer dependencies
        #[arg(short, long)]
        peer: bool,
        /// as optional dependencies
        #[arg(short, long)]
        optional: bool,
    },
    /// Remove dependencies from components (even ones their code imports)
    Remove {
        pattern: String,
        #[arg(required = true)]
        packages: Vec<String>,
        #[arg(short, long)]
        dev: bool,
        #[arg(short, long)]
        peer: bool,
    },
    /// Unset dependencies that were set in the components' config (deps set, variants)
    Unset {
        pattern: String,
        #[arg(required = true)]
        packages: Vec<String>,
        #[arg(short, long)]
        dev: bool,
        #[arg(short, long)]
        peer: bool,
    },
    /// Manifest mode: bring components' package.json dependencies to what their imports and envs say - missing ones
    /// added, misplaced ones moved (the env's peers, test-only imports as dev), versions aligned; unused runtime
    /// dependencies listed (removed with --prune)
    Fix {
        /// components to fix (ids, names or patterns); all when omitted
        pattern: Option<String>,
        /// show the changes without writing them
        #[arg(long)]
        dry_run: bool,
        /// also remove the runtime dependencies nothing imports (devDependencies are never removed: scripts and config
        /// files use tooling the code doesn't import)
        #[arg(long)]
        prune: bool,
    },
    /// Reset components' dependency policy to the defaults
    Reset { pattern: String },
    /// Write the dependency policy set elsewhere (variants, earlier versions) into .bitmap
    Eject { pattern: String },
    /// Make a component always installed as a peer by its dependents
    SetPeer {
        id: String,
        /// its default peer range
        range: Option<String>,
    },
    /// Undo set-peer
    UnsetPeer { id: String },
    /// The components that use a dependency (name or glob), and the versions
    Usage {
        dependency: String,
        #[arg(short, long)]
        json: bool,
    },
    /// Write every workspace component's dependencies into workspace.jsonc's policy (or the root package.json)
    Write {
        /// where to write them: workspace.jsonc (default) or package.json
        #[arg(long, value_name = "workspace.jsonc|package.json")]
        target: Option<String>,
    },
    /// Any other deps command (get, debug, blame, diagnose, circular, …): an error, bitx doesn't have it yet
    #[command(external_subcommand)]
    Other(Vec<OsString>),
}

#[derive(Subcommand)]
enum LaneCmd {
    /// Create a new lane (forked from the current one) and switch to it
    Create {
        name: String,
        /// scope the lane will be exported to (default: the workspace defaultScope)
        #[arg(short, long, visible_alias = "remote-scope")]
        scope: Option<String>,
        /// forking from a lane, put the new lane in another scope than that lane's (bitx allows it either way; the
        /// export of such a lane asks for --fork-lane-new-scope)
        #[arg(long)]
        fork_lane_new_scope: bool,
        /// a local name for the lane (when the workspace already tracks a lane of this name from another scope)
        #[arg(long)]
        alias: Option<String>,
    },
    /// Import a remote lane into the workspace and switch to it
    Import {
        lane: String,
        /// fetch every object before returning (default: workspace first, the rest in the background)
        #[arg(long)]
        full: bool,
        /// don't install the lane components' dependencies
        #[arg(short = 'x', long)]
        skip_dependency_installation: bool,
        /// only the lane's components matching this pattern (comma separated, `!` excludes)
        #[arg(short, long)]
        pattern: Option<String>,
        /// create and check out a git branch named after the lane
        #[arg(long)]
        branch: bool,
    },
    /// The local lanes (or a remote scope's), the current one marked
    #[command(alias = "ls")]
    List {
        /// each lane's components
        #[arg(short, long)]
        details: bool,
        /// legacy's JSON
        #[arg(short, long)]
        json: bool,
        /// a remote scope's lanes
        #[arg(short, long, value_name = "SCOPE")]
        remote: Option<String>,
        /// only lanes fully merged into main
        #[arg(long)]
        merged: bool,
        /// only lanes not merged into main
        #[arg(long)]
        not_merged: bool,
    },
    /// A lane's details (default: the current lane)
    Show {
        lane: Option<String>,
        /// legacy's JSON
        #[arg(short, long)]
        json: bool,
        /// the lane on its remote scope
        #[arg(short, long)]
        remote: bool,
    },
    /// The current lane's name
    Current {
        #[arg(short, long)]
        json: bool,
    },
    /// Remove local lanes (the remote lanes stay), or with --remote delete (archive) lanes on their remote
    Remove {
        #[arg(required = true)]
        lanes: Vec<String>,
        /// remove even if main doesn't have the lane's changes
        #[arg(short, long)]
        force: bool,
        /// don't ask for confirmation
        #[arg(short, long)]
        silent: bool,
        /// delete the lanes on their remote (`scope/name`), not the local ones
        #[arg(short, long)]
        remote: bool,
    },
    /// Merge another lane (or main) into the current lane (or main)
    Merge {
        /// the lane to merge: `main`, `scope/name` or a local lane's name
        lane: String,
        /// only these components (a pattern)
        pattern: Option<String>,
        /// how conflicts resolve: ours, theirs or manual (conflict markers)
        #[arg(short = 'r', long, value_name = "STRATEGY")]
        auto_merge_resolve: Option<String>,
        /// leave conflict markers
        #[arg(long)]
        manual: bool,
        /// only components already in the workspace
        #[arg(long)]
        workspace: bool,
        /// deprecated (legacy accepts it and ignores it: components that aren't on the lane are always included)
        #[arg(long, hide = true)]
        include_non_lane_comps: bool,
        /// don't snap the merges
        #[arg(long)]
        no_snap: bool,
        /// snap only the components that had conflicts; the rest stay merged unsnapped (legacy --no-auto-snap)
        #[arg(long)]
        no_auto_snap: bool,
        /// the merge snaps' message
        #[arg(short, long)]
        message: Option<String>,
        /// use the local copy of the lane, don't fetch it
        #[arg(long)]
        skip_fetch: bool,
        /// merge components whose config changed since their last snap
        #[arg(long)]
        ignore_config_changes: bool,
        /// squash the other lane's snaps (default: only into main)
        #[arg(long, conflicts_with = "no_squash")]
        squash: bool,
        /// keep the other lane's snaps history when merging into main
        #[arg(long)]
        no_squash: bool,
        #[arg(short = 'x', long, hide = true)]
        skip_dependency_installation: bool,
        #[arg(long, hide = true)]
        verbose: bool,
        /// on main: the merge versions are tags (patch), not snaps
        #[arg(long)]
        tag: bool,
        /// flags bitx doesn't have yet (each errors clearly)
        #[arg(long, hide = true)]
        build: bool,
        /// a partial merge (with a pattern) brings the picked components' dependencies the lane changed too
        #[arg(long)]
        include_deps: bool,
        /// merge components whose histories share no snap: keep "ours" (default) or "theirs" files; the snap records
        /// the other history as unrelated
        #[arg(long, value_name = "ours|theirs", num_args = 0..=1, default_missing_value = "ours")]
        resolve_unrelated: Option<String>,
        /// merging main into a lane: only the lane's components, not the workspace's main ones
        #[arg(long)]
        exclude_non_lane_comps: bool,
        #[arg(long, hide = true)]
        detach_head: bool,
        #[arg(long, hide = true)]
        keep_readme: bool,
        #[arg(long, hide = true)]
        fetch_current: bool,
        /// deprecated in legacy, which refuses them: use --auto-merge-resolve
        #[arg(long, hide = true)]
        ours: bool,
        #[arg(long, hide = true)]
        theirs: bool,
        /// with --build (not in bitx yet): a build whose tests or lint fail still succeeds
        #[arg(long, hide = true)]
        loose: bool,
    },
    /// Each component's changes between two lanes (default: main → the current lane, from the fork point)
    Diff {
        /// [from] [to]: one lane compares it to the current lane; none compares main to the current lane
        values: Vec<String>,
        /// only components matching this pattern
        #[arg(long)]
        pattern: Option<String>,
        /// files changed and +/- counts only
        #[arg(long)]
        stat: bool,
        /// print without a pager
        #[arg(long)]
        no_pager: bool,
    },
    /// A local alias for a lane (never exported), e.g. for two lanes with the same name in different scopes
    Alias {
        lane: String,
        alias: String,
    },
    /// The lane's history (default: the current lane), oldest first
    History {
        lane: Option<String>,
        /// one history entry, with its components
        #[arg(long)]
        id: Option<String>,
        /// legacy's JSON
        #[arg(short, long)]
        json: bool,
    },
    /// Check out the current lane's components at a history entry (versions move; see lane history)
    Checkout {
        history_id: String,
        /// how local changes merge: ours, theirs or manual
        #[arg(short = 'r', long, value_name = "STRATEGY")]
        auto_merge_resolve: Option<String>,
        #[arg(short = 'x', long)]
        skip_dependency_installation: bool,
    },
    /// Revert the current lane's code to a history entry (versions stay; the components show as modified)
    Revert {
        history_id: String,
        /// bring back components removed since
        #[arg(long)]
        restore_deleted_components: bool,
        /// how local changes merge: ours, theirs or manual
        #[arg(short = 'r', long, value_name = "STRATEGY")]
        auto_merge_resolve: Option<String>,
        #[arg(short = 'x', long)]
        skip_dependency_installation: bool,
    },
    /// The scope a new (not yet exported) lane will be exported to
    ChangeScope {
        scope: String,
        /// the lane to change (default: the current lane)
        #[arg(short, long, value_name = "LANE")]
        lane_name: Option<String>,
    },
    /// Changes between two history entries of a lane (default: the latest against the one before it)
    HistoryDiff {
        /// [history-id] [to-history-id]
        ids: Vec<String>,
        /// the lane (default: the current lane)
        #[arg(short, long)]
        lane: Option<String>,
        #[arg(long)]
        pattern: Option<String>,
        #[arg(long)]
        stat: bool,
        #[arg(long)]
        no_pager: bool,
    },
    /// Fetch a lane's component objects and remote heads (default: the current lane); the local lane stays
    Fetch {
        lane: Option<String>,
        /// every exported lane
        #[arg(short, long)]
        all: bool,
    },
    /// The dependents Ripple CI cascaded onto a lane (default: the current lane)
    Updates {
        lane: Option<String>,
        /// remove them from the lane, on the remote and locally
        #[arg(long)]
        undo: bool,
        #[arg(short, long)]
        json: bool,
    },
    /// Rename a local lane (the remote lane is renamed by the next export)
    Rename {
        new_name: String,
        /// the lane to rename (default: the current lane)
        #[arg(short, long, value_name = "LANE")]
        lane_name: Option<String>,
    },
    /// Undo the last lane merge: the workspace, .bitmap and lane back to before it
    MergeAbort {
        #[arg(short, long, hide = true)]
        silent: bool,
        /// (legacy's: bitx's merge-abort doesn't install packages)
        #[arg(short = 'x', long, hide = true)]
        skip_dependency_installation: bool,
    },
    /// Move the current merge state into a new lane (forked from this one); the current lane goes back to what it
    /// was before the last lane merge (experimental, as in legacy)
    MergeMove {
        new_lane_name: String,
        /// scope of the new lane (default: the current lane's)
        #[arg(short, long)]
        scope: Option<String>,
    },
    /// Any other lane command: `lane switch` is `switch`; anything else is an error, bitx doesn't have it yet
    #[command(external_subcommand)]
    Other(Vec<OsString>),
}

impl Cli {
    pub fn run(self) -> Result<()> {
        if let Some(t) = &self.token {
            std::env::set_var("BIT_CONFIG_USER_TOKEN", t);
        }
        // --log: the command's log lines on the console too, starting with legacy's first line
        if self.log.is_some() {
            bit_core::progress::log_to_console();
            let name = std::env::args().skip(1).find(|a| !a.starts_with('-')).unwrap_or_default();
            bit_core::progress::log(&format!("[*] started a new command: \"{name}\""));
        }
        // background work (a refresh after a switch, the rest of a lean import) writes the local scope: the next
        // command waits for it to finish (the background work itself already holds the lock)
        if !matches!(self.command, Cmd::RefreshHeads | Cmd::InternalCompleteFetch { .. }) {
            crate::remote_cmds::wait_for_background_refresh();
        }
        if self.command.loads_workspace() {
            bitmap_auto_sync();
        }
        match self.command {
            Cmd::Validate { pattern, all, unmodified, fail_fast, continue_on_error, skip_tasks } => crate::validate_view::validate(crate::validate_view::Options {
                pattern: pattern.as_deref(),
                all,
                unmodified,
                fail_fast,
                continue_on_error,
                skip_tasks: skip_tasks.as_deref(),
            }),
            Cmd::Pack { component_id, out_dir, override_existing, json, .. } => {
                let ws = bit_core::workspace::Workspace::find(&std::env::current_dir()?)?;
                let p = bit_core::pack::pack(&ws, &component_id, out_dir.as_deref(), override_existing)?;
                if json {
                    let tar_name = p.tar_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let out = serde_json::json!({ "id": p.id, "metadata": { "pkgJson": p.package_json, "tarPath": p.tar_path, "tarName": tar_name }, "errors": [], "warnings": [] });
                    println!("{}", serde_json::to_string_pretty(&out)?);
                } else {
                    println!("tar path for component {}: {}", p.id, p.tar_path.display());
                }
                Ok(())
            }
            Cmd::Scope(ScopeCmd::Serve { dir, port, host, allow_publish, uplink, require_token }) => {
                let dir = bit_core::scope_server::scope_dir(dir.as_deref())?;
                let opts = bit_core::scope_server::ServeOptions { dir, host, port, allow_publish, uplink, require_token };
                bit_core::scope_server::serve(&opts, |s| {
                    use std::io::Write;
                    let st = crate::pretty::Style::detect();
                    // (the first line is the URL: scripts and test harnesses read it). Written without println!: a
                    // reader that closed the pipe after the URL mustn't take the server down
                    let mut out = std::io::stdout().lock();
                    let _ = writeln!(out, "serving scope {} at {}", s.name, s.url);
                    let _ = out.flush();
                    let _ = writeln!(out, "   {} {}/npm{}", st.dim("npm registry"), s.url, if opts.allow_publish { " (accepts npm publish)" } else { " (read-only)" });
                    let _ = writeln!(out, "   {} bitx remote add {}", st.dim("connect a workspace:"), s.url);
                    if !is_loopback_host(&opts.host) && opts.require_token.is_none() {
                        let _ = writeln!(out, " {} no authentication: anyone who reaches {} can read and export to this scope", st.yellow("⚠"), opts.host);
                    }
                    let _ = out.flush();
                })
            }
            Cmd::Scope(ScopeCmd::Set { scope_name, pattern }) => {
                let ws = bit_core::workspace::Workspace::find(&std::env::current_dir()?)?;
                let st = crate::pretty::Style::detect();
                match pattern {
                    Some(p) => {
                        let ids = bit_core::scope_set::set_components_scope(&ws, &scope_name, &p)?;
                        println!(" {} set {} as the default-scope for the following component(s)", st.green("✓"), st.bold(&scope_name));
                        for id in &ids {
                            println!("   {id}");
                        }
                    }
                    None => {
                        let old = bit_core::scope_set::set_default_scope(&ws, &scope_name)?;
                        println!(" {} set the workspace's default-scope to {}. (previous scope was \"{old}\")", st.green("✓"), st.bold(&scope_name));
                    }
                }
                Ok(())
            }
            Cmd::Scope(ScopeCmd::Rename { current_scope_name, new_scope_name, preserve, refactor, deprecate, skip_dependency_installation }) => {
                let opts = bit_core::rename::RenameOptions { scope: None, refactor, preserve, deprecate, path: None };
                crate::component_cmds::scope_rename(&current_scope_name, &new_scope_name, &opts, skip_dependency_installation)
            }
            Cmd::Scope(ScopeCmd::RenameOwner { current_owner_name, new_owner_name, refactor, ast: _ }) => crate::component_cmds::scope_rename_owner(&current_owner_name, &new_owner_name, refactor),
            Cmd::Scope(ScopeCmd::Fork { original_scope, new_scope, pattern, ast: _, skip_dependency_installation }) => {
                crate::component_cmds::scope_fork(&original_scope, new_scope.as_deref(), pattern.as_deref(), skip_dependency_installation)
            }
            Cmd::Refactor(RefactorCmd::DependencyName { old_id, new_id }) => {
                let ws = bit_core::workspace::Workspace::find(&std::env::current_dir()?)?;
                let (old_pkg, new_pkg, changed) = bit_core::rename::refactor_dependency_name(&ws, &old_id, &new_id)?;
                println!("the following components have been changed ({old_pkg} => {new_pkg}):");
                for id in &changed {
                    println!("{id}");
                }
                Ok(())
            }
            Cmd::Cat { id, file, config, all, json } => crate::info_view::cat(&id, file.as_deref(), config, all, json),
            Cmd::Search { queries, local_only, remote_only, json, .. } => crate::info_view::search(&queries, local_only, remote_only, json),
            Cmd::CatObject { hash, raw, scope } => cat_object(&open_scope(scope)?, &hash, raw),
            Cmd::Pattern { pattern, remote, json } => {
                let ids = if remote {
                    bit_core::deprecation::remote_pattern_ids(&bit_core::remote::Remote::new(), &pattern)?
                } else {
                    bit_core::deprecation::pattern_ids(&bit_core::workspace::Workspace::find(&std::env::current_dir()?)?, &pattern)?
                };
                if json {
                    println!("{}", serde_json::to_string_pretty(&ids)?);
                } else {
                    println!(" ✓ found {} components matching the pattern", ids.len());
                    for id in &ids {
                        println!("   {id}");
                    }
                }
                Ok(())
            }
            Cmd::CatLane { lane, scope, .. } => crate::clone_cmds::cat_lane(&open_scope(scope)?, &lane),
            Cmd::CatComponent { id, scope, .. } => cat_component(&open_scope(scope)?, &id),
            Cmd::CatVersionHistory { id, scope, .. } => cat_version_history(&open_scope(scope)?, &id),
            Cmd::VerifyScope { path } => verify_scope(path),
            Cmd::Diff { pattern, version, to_version, parent, file, files_only, configs_only, name_only, stat, json, no_pager, .. } => {
                let opts = bit_core::diff::DiffOptions { patterns: pattern.into_iter().collect(), version, to_version, parent, files: file.clone() };
                crate::diff_view::diff(opts, crate::diff_view::Flags { name_only, stat, files_only: files_only || !file.is_empty(), configs_only, json, no_pager })
            }
            Cmd::Delete { patterns, update_main, range, snaps, silent, hard, force, lane } => {
                if hard {
                    if range.is_some() {
                        bail!("--range is not supported with --hard flag");
                    }
                    return crate::remote_cmds::delete_hard(&patterns, force, silent);
                }
                crate::component_cmds::delete(&patterns, update_main, lane, range, snaps, silent)
            }
            Cmd::Rename { current, new_name, scope, refactor, preserve, deprecate, path, .. } => crate::component_cmds::rename(&current, &new_name, bit_core::rename::RenameOptions { scope, refactor, preserve, deprecate, path }),
            #[cfg(feature = "dev-tools")]
            Cmd::DebugRebuild { pattern, details, json } => crate::component_cmds::debug_rebuild(pattern.as_deref(), details, json),
            Cmd::New { template, name, aspect, default_scope, skip_git, empty, current_dir, agent, load_from } => {
                crate::generator_cmds::new(&template, &name, bit_core::generator::NewOptions { aspect, default_scope, skip_git, empty, current_dir, agent, load_from })
            }
            #[cfg(feature = "dev-tools")]
            Cmd::ImporterCheck { ids, lanes, jobs } => crate::importer_cmds::importer_check(&ids, &lanes, jobs),
            Cmd::Templates { show_all, aspect, json } => crate::generator_cmds::templates(aspect.as_deref(), show_all, json),
            Cmd::Create { template, names, namespace, scope, aspect, path, env, force } => {
                crate::generator_cmds::create(&template, &names, bit_core::generator::CreateOptions { namespace, scope, aspect, path, env, force })
            }
            Cmd::Fork { source, target_name, scope, path, refactor, skip_dependency_installation, env, preserve, no_link, skip_config, .. } => crate::component_cmds::fork(&source, target_name.as_deref(), bit_core::fork::ForkOptions { scope, path, refactor, preserve, no_link, env, skip_config }, skip_dependency_installation),
            Cmd::Merge { pattern, auto_merge_resolve, manual, abort, resolve, no_snap, message, ours, theirs, build, .. } => {
                if ours || theirs {
                    bail!("the \"--ours\" and \"--theirs\" flags are deprecated. use \"--auto-merge-resolve\" instead");
                }
                if build {
                    bail!("bitx merge --build isn't in bitx yet: merge, then bitx build");
                }
                crate::component_cmds::merge(pattern.as_deref(), auto_merge_resolve.as_deref(), manual, abort, resolve, no_snap, message.as_deref())
            }
            Cmd::Recover { pattern, skip_dependency_installation, .. } => crate::component_cmds::recover(&pattern, skip_dependency_installation),
            Cmd::Remove { patterns, force, track, keep_files, silent } => crate::component_cmds::remove(&patterns, force, track, keep_files, silent),
            Cmd::Deprecate { pattern, new_id, range } => crate::component_cmds::deprecate(&pattern, new_id.as_deref(), range.as_deref()),
            Cmd::EjectConf { pattern, propagate, override_ } => crate::component_cmds::eject_conf(&pattern, propagate, override_),
            Cmd::Internalize { pattern, revert, list, json } => crate::component_cmds::internalize(pattern.as_deref(), revert, list, json),
            Cmd::Undeprecate { pattern } => crate::component_cmds::undeprecate(&pattern),
            Cmd::Show { id, json, remote, classic, legacy } => crate::show_view::show(&id, json, remote, classic, legacy),
            Cmd::Ripple { cmd } => match cmd {
                None => crate::ripple_view::no_subcommand(),
                Some(RippleCmd::List { all, owner, scope, lane, user, status, limit, json }) => crate::ripple_view::list(crate::ripple_view::ListFlags { all, owner, scope, lane, user, status, limit, json }),
                Some(RippleCmd::Log { job_id, lane, component, json }) => crate::ripple_view::log(job_id.as_deref(), lane.as_deref(), component.as_deref(), json),
                Some(RippleCmd::Errors { job_id, lane, full_log, json }) => crate::ripple_view::errors(job_id.as_deref(), lane.as_deref(), full_log, json),
                Some(RippleCmd::Retry { job_id, lane, json }) => crate::ripple_view::retry(job_id.as_deref(), lane.as_deref(), json),
                Some(RippleCmd::Stop { job_id, lane, json }) => crate::ripple_view::stop(job_id.as_deref(), lane.as_deref(), json),
                Some(RippleCmd::Simulate { lane, scopes, owners, exclude_scopes, json }) => crate::ripple_view::simulate(bit_core::ripple::SimulateFlags { lane, scopes, owners, exclude_scopes }, json),
            },
            Cmd::Ci(CiCmd::Verify) => crate::ci_cmds::verify(),
            Cmd::Ci(CiCmd::Pr { message, lane, build, skip_tests, loose, ignore_build_errors, strict, dry_run, keep_lane, skip_cleanup, skip_tasks, json, change_request, wait, wait_timeout, wait_interval, simulate }) => {
                let build = crate::ci_cmds::CiBuild { build, skip_tests, loose, ignore_build_errors };
                crate::ci_cmds::pr(crate::ci_cmds::PrOptions { message, lane, build, strict, dry_run, keep_lane, skip_cleanup, skip_tasks, json, change_request, wait, wait_timeout, wait_interval, simulate })
            }
            Cmd::Ci(CiCmd::Run { lane, dry_run, json, no_verify, wait, wait_timeout, wait_interval, simulate, build, skip_tests, loose, ignore_build_errors }) => {
                let build = crate::ci_cmds::CiBuild { build, skip_tests, loose, ignore_build_errors };
                crate::ci_cmds::run(crate::ci_cmds::RunOptions { lane, dry_run, json, no_verify, wait, wait_timeout, wait_interval, simulate, build })
            }
            Cmd::Ci(CiCmd::Init { github, gitlab, azure, bitbucket, force, dry_run, check, migrate, keep_existing }) => {
                use crate::ci_cmds::CiProvider as P;
                let provider = [(github, P::GitHub), (gitlab, P::GitLab), (azure, P::Azure), (bitbucket, P::Bitbucket)].into_iter().find(|(on, _)| *on).map(|(_, p)| p);
                crate::ci_cmds::init(crate::ci_cmds::InitOptions { provider, force, dry_run, check, migrate, keep_existing })
            }
            Cmd::Ci(CiCmd::Merge { message, build, skip_tests, loose, ignore_build_errors, strict, increment, prerelease_id, patch, minor, major, pre_release, auto_tag_increment, increment_by, versions_file, verbose, auto_merge_resolve, force_theirs, lane_name, skip_push, no_bitmap_commit, json, .. }) => {
                if [patch, minor, major, pre_release.is_some()].iter().filter(|x| **x).count() > 1 {
                    bail!("you can use only one of the following - patch, minor, major, pre-release");
                }
                let release = increment.or_else(|| {
                    if major {
                        Some("major".into())
                    } else if minor {
                        Some("minor".into())
                    } else if patch {
                        Some("patch".into())
                    } else if pre_release.is_some() {
                        Some("prerelease".into())
                    } else {
                        None
                    }
                });
                let pre_id = prerelease_id.or(pre_release.filter(|p| !p.is_empty()));
                let versions = match &versions_file {
                    Some(f) => {
                        let text = std::fs::read_to_string(f).with_context(|| format!("reading {f}"))?;
                        let mut m = std::collections::HashMap::new();
                        for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
                            let (id, v) = line.split_once(':').ok_or_else(|| anyhow::anyhow!("{f}: \"{line}\" isn't `component-id: version`"))?;
                            m.insert(id.trim().to_string(), v.trim().to_string());
                        }
                        Some(m)
                    }
                    None => None,
                };
                crate::ci_cmds::merge(crate::ci_cmds::MergeOptions {
                    message,
                    build: crate::ci_cmds::CiBuild { build, skip_tests, loose, ignore_build_errors },
                    strict,
                    release,
                    pre_id,
                    auto_release: auto_tag_increment,
                    increment_by,
                    versions,
                    verbose,
                    auto_merge_resolve,
                    force_theirs,
                    lane_name,
                    skip_push,
                    no_bitmap_commit,
                    json,
                    change_request: false,
                })
            }
            Cmd::Ci(CiCmd::Sync { lane, branch, all, main, dry_run, init }) => {
                let summary = bit_core::ci_sync::sync(&std::env::current_dir()?, &bit_core::ci_sync::SyncOptions { lane, branch, all, main, dry_run, init })?;
                println!("{summary}");
                Ok(())
            }
            Cmd::Status { json, verbose, expand, warnings, classic, updates, strict, fail_on_error, .. } => crate::workspace_cmds::status(json, verbose, expand, warnings, classic, updates, strict, fail_on_error),
            Cmd::List { patterns, env, scope, changed, outdated, new, sort, json, local_scope, namespace, ids } => {
                crate::list_view::list(crate::list_view::ListOptions { patterns, env, scope, changed, outdated, new, sort, json, local_scope, namespace, ids })
            }
            Cmd::Compile { ids, force, verbose } => crate::remote_cmds::compile(&ids, force, verbose),
            Cmd::SchemaArtifacts { pattern, out_dir, versions_from, port } => crate::pkg_view::schema_artifacts(pattern.as_deref(), &out_dir, versions_from.as_deref(), port),
            Cmd::Sign { ids, multiple: _, always_succeed, push, lane, rebuild, original_scope, save_locally, reuse_capsules: _, tasks, save_exit_code_file, keep_workspace, partial, legacy_output, save_report_file } => {
                let opts = bit_core::sign::SignOptions {
                    lane,
                    push,
                    rebuild,
                    save_locally,
                    original_scope,
                    tasks: tasks.map(|t| t.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()).unwrap_or_default(),
                    keep_workspace,
                    partial,
                };
                crate::remote_cmds::sign(&ids, &opts, always_succeed, save_exit_code_file.as_deref(), legacy_output, save_report_file.as_deref())
            }
            Cmd::Build { ids, dir, unmodified, tasks, skip_tasks, skip_tests, loose } => warn_dangling_global_bit_links().and_then(|_| crate::remote_cmds::build(&ids, dir, unmodified, tasks.as_deref(), skip_tasks.as_deref(), skip_tests, loose)),
            Cmd::Run { app, port, skip_compile, watch, no_browser, args, .. } if watch => {
                run_env(no_browser, args.as_deref());
                crate::remote_cmds::run_app_watching(app.as_deref(), port, skip_compile)
            }
            Cmd::Run { app, port, skip_compile, no_browser, args, .. } => {
                run_env(no_browser, args.as_deref());
                crate::remote_cmds::run_app(app.as_deref(), port, skip_compile)
            }
            Cmd::Dependents { component_name, json } => crate::graph_view::dependents(&component_name, json),
            Cmd::Graph { id, remote, layout, png, cycles, include_dependencies, json, .. } => crate::graph_view::graph(id.as_deref(), remote.as_deref(), &crate::graph_view::GraphOpts { layout, png, cycles, include_dependencies, json }),
            Cmd::Doctor { diagnosis_name, json, list, save, archive, include_node_modules, include_public, exclude_local_scope, remote } => {
                let flags = crate::doctor_view::DoctorFlags { json, list, save, archive, include_node_modules, include_public, exclude_local_scope, remote };
                crate::doctor_view::doctor(diagnosis_name.as_deref(), flags)
            }
            Cmd::Use { component_id } => crate::component_cmds::use_aspect(&component_id),
            Cmd::Script { script_name, list } => crate::script_view::script(script_name.as_deref(), list),
            Cmd::DebugLoad { component_id, json } => crate::debug_load_view::debug_load(&component_id, json),
            Cmd::Why { package, all, json } => crate::remote_cmds::why(&package, all, json),
            Cmd::Audit { all, json } => crate::remote_cmds::audit(all, json),
            Cmd::App(AppCmd::List { json }) => crate::app_view::list(json),
            Cmd::Export { patterns, dry_run, all, all_versions, eject, open_browser, verbose, json, resume, head_only, origin_directly, fork_lane_new_scope, .. } => crate::export_view::export(
                &bit_core::export::ExportOptions {
                    dry_run,
                    patterns: patterns.iter().flat_map(|p| p.split(',')).map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect(),
                    all_versions: all || all_versions,
                    head_only,
                    fork_lane_new_scope,
                    origin_directly,
                    resume,
                    git: None,
                },
                &crate::export_view::Flags { verbose, json, open_browser, eject },
            ),
            Cmd::Log { id, limit, json, parents, one_line, full_hash, full_message, .. } => crate::workspace_cmds::log(&id, limit, json, parents, one_line, full_hash, full_message),
            Cmd::Blame { filepath, include_message } => crate::ide::blame_cmd(&filepath, include_message),
            Cmd::DebugDeps { verbose } => crate::workspace_cmds::debug_deps(verbose),
            Cmd::DebugComponent { id } => crate::workspace_cmds::debug_component(&id),
            Cmd::Init { dir, bare: Some(name), shared, .. } => {
                let dir = match dir {
                    Some(d) => d,
                    None => std::env::current_dir()?,
                };
                bit_core::workspace::init::init_bare(&dir, Some(name.as_str()), shared.as_deref())?;
                println!(" ✓ initialized an empty bare bit scope {}", dir.display());
                println!("   next › in a workspace: bitx remote add file://{}", dir.canonical().unwrap_or(dir.clone()).display());
                Ok(())
            }
            Cmd::Init { dir, default_scope, bitmap, manifest, standalone, reset, reset_hard, reset_new, external_package_manager, force, skip_interactive, agent, mcp, .. } => crate::remote_cmds::init(
                dir,
                bit_core::workspace::init::InitOptions { default_scope, name: None, bitmap, manifest, standalone, reset, reset_hard, reset_new, external_package_manager, force },
                crate::agents_view::InitAgentFlags { agent, mcp, skip_interactive },
            ),
            Cmd::Mcp { cmd: None } => {
                println!("{}", crate::agents_view::NO_LOCAL_SERVER);
                Ok(())
            }
            Cmd::Mcp { cmd: Some(McpServerCmd::Start { .. }) } => bail!("{}", crate::agents_view::NO_LOCAL_SERVER),
            Cmd::Mcp { cmd: Some(McpServerCmd::Setup { editor }) } => crate::agents_view::setup(&editor),
            Cmd::Mcp { cmd: Some(McpServerCmd::Rules { editor, print }) } => crate::agents_view::rules(&editor, print),
            // no ids (legacy's importAllComponents): every exported workspace component's latest objects, nothing written
            Cmd::Import { ids, path: None, owner: false, fetch_deps, merge, override_local, all_history, .. } if ids.is_empty() => {
                let ws = bit_core::workspace::Workspace::find(&std::env::current_dir()?)?;
                // (exported ones only: a snap never exported has no remote to come from - legacy's hasScope)
                let all: Vec<String> = ws.bitmap()?.entries.iter().filter(|e| !e.is_new() && !e.scope().is_empty()).map(|e| e.id().to_string()).collect();
                // writing every component as its remote has it is checkout's job (legacy importAccordingToBitMap)
                if (merge.is_some() || override_local) && !all.is_empty() {
                    bail!(
                        "bitx import with no ids and {} flag is not supported.\nto write the components from .bitmap file according to their remote, please use \"bitx checkout reset --all\"",
                        if merge.is_some() { "--merge" } else { "--override" }
                    );
                }
                // on an exported lane: the remote lane merged into the local one first (legacy merges the lane object)
                let moved = bit_core::checkout::sync_current_lane(&ws, &bit_core::remote::Remote::new())?;
                if all.is_empty() {
                    println!(" · nothing to import: the workspace has no exported components");
                } else {
                    // the lane's components at their remote lane heads: only the lane's history, not main's head
                    // (legacy getBitIdsForLanes) - and the version the workspace is on, when it's another one;
                    // main's at their remote head
                    let lane_heads = crate::remote_cmds::current_lane_remote_heads(&ws)?;
                    let bitmap = ws.bitmap()?;
                    let bitmap_version = |id: &str| bitmap.entries.iter().find(|e| e.id().to_string() == id).map(|e| e.version().to_string()).filter(|v| !v.is_empty());
                    let wanted: Vec<String> = all
                        .iter()
                        .flat_map(|id| match lane_heads.get(id) {
                            None => vec![id.clone()],
                            Some(h) => {
                                let at = bitmap_version(id).filter(|v| v != h);
                                std::iter::once(format!("{id}@{h}")).chain(at.map(|v| format!("{id}@{v}"))).collect()
                            }
                        })
                        .collect();
                    crate::remote_cmds::import_with(wanted, None, true, false, false, true, false)?;
                    // main's components at the version the workspace is on too, when it isn't here after the head's
                    // (a .bitmap behind the remote head - a git pull of CI's tags - else has the head's Version
                    // only, not its own; legacy imports the .bitmap ids with their versions). Best effort, each on
                    // its own: a .bitmap claiming a version the remote doesn't have (out of sync) isn't an error
                    let repo = bit_core::repo::Repository::open(&ws.scope_path)?;
                    let have = |id: &str, v: &str| {
                        let cid = bit_core::models::ComponentId::parse(id).0;
                        bit_core::models::ModelComponent::load(&repo, &cid).ok().flatten().and_then(|m| m.resolve(v)).is_some_and(|h| repo.has(&h))
                    };
                    for id in all.iter().filter(|id| !lane_heads.contains_key(*id)) {
                        if let Some(v) = bitmap_version(id).filter(|v| !have(id, v)) {
                            let _ = crate::remote_cmds::import_quiet(vec![format!("{id}@{v}")]);
                        }
                    }
                    if all_history {
                        crate::remote_cmds::fetch_all_history(&all)?;
                    }
                }
                if !moved.is_empty() {
                    println!(" ✓ {} component{} updated from the remote lane (bitx checkout head to write them)", moved.len(), if moved.len() == 1 { "" } else { "s" });
                }
                if fetch_deps {
                    crate::remote_cmds::fetch_deps(&all)?;
                }
                Ok(())
            }
            Cmd::Import { ids, .. } if ids.is_empty() => bail!("the components to import (--path and --owner need them)"),
            Cmd::Import { ids, path, objects, include_deprecated, owner, skip_dependency_installation, override_local, fetch_deps, write_to_empty_dir, track_only, save_in_lane, dependents, dependents_via, all_history, dependencies, merge, write_deps, lane_only, .. } => {
                let merge = match merge.as_deref() {
                    None => None,
                    Some("") => Some(bit_core::checkout::Strategy::None),
                    Some(s @ ("theirs" | "ours" | "manual")) => Some(bit_core::checkout::Strategy::parse(s)?),
                    Some(s) => bail!("merge must be one of the following: theirs, ours, manual (got \"{s}\")"),
                };
                // --dependents / --dependents-via: the components on the paths from the workspace's to these, too
                let ids = if dependents || dependents_via.is_some() { crate::remote_cmds::with_dependents(&ids, dependents_via.as_deref())? } else { ids };
                let ids = if lane_only { crate::remote_cmds::lane_only_ids(&ids, include_deprecated)? } else { ids };
                crate::remote_cmds::import_ext(ids.clone(), path, objects, include_deprecated, owner, skip_dependency_installation, override_local, write_to_empty_dir, track_only, save_in_lane, merge)?;
                if let Some(target) = write_deps.as_deref() {
                    crate::component_cmds::deps_write(Some(target))?;
                }
                if all_history {
                    crate::remote_cmds::fetch_all_history(&ids)?;
                }
                if dependencies {
                    let deps = crate::remote_cmds::component_dependencies_of(&ids)?;
                    if !deps.is_empty() {
                        crate::remote_cmds::import_ext(deps, None, objects, include_deprecated, false, skip_dependency_installation, override_local, false, false, false, None)?;
                    }
                }
                if fetch_deps {
                    crate::remote_cmds::fetch_deps(&ids)?;
                }
                Ok(())
            }
            Cmd::RunAction { name, remote, options } => crate::remote_cmds::run_action(&name, &remote, options.as_deref()),
            Cmd::Lane(LaneCmd::Create { name, scope, alias, .. }) => crate::remote_cmds::lane_create(&name, scope.as_deref(), alias.as_deref()),
            // --pattern: the lane's matching components only - a switch into this (empty) workspace with that pattern
            Cmd::Lane(LaneCmd::Import { lane, skip_dependency_installation, pattern: Some(pattern), branch, .. }) => {
                if branch {
                    crate::switch_view::git_branch_for_lane(&lane, false)?;
                }
                let opts = bit_core::switch::SwitchOptions { lane, skip_fetch: false, fetch: false, strategy: Default::default(), workspace_only: false, pattern: Some(pattern), alias: None, scopes: None };
                crate::switch_view::switch(&opts, false, skip_dependency_installation, false, false)
            }
            Cmd::Lane(LaneCmd::Import { lane, full, skip_dependency_installation, branch, .. }) => {
                // (legacy createGitBranchForLane, before the lane is imported)
                if branch {
                    crate::switch_view::git_branch_for_lane(&lane, false)?;
                }
                crate::remote_cmds::lane_import(&lane, full, skip_dependency_installation)
            }
            Cmd::Lane(LaneCmd::List { details, json, remote, merged, not_merged }) => crate::lane_view::list(details, json, remote.as_deref(), merged, not_merged),
            Cmd::Lane(LaneCmd::Show { lane, json, remote }) => crate::lane_view::show(lane.as_deref(), json, remote),
            Cmd::Lane(LaneCmd::Current { json }) => crate::lane_view::current(json),
            Cmd::Lane(LaneCmd::Remove { lanes, force, silent, remote }) => crate::lane_view::remove(&lanes, force, silent, remote),
            Cmd::Env { cmd: None, json } => crate::component_cmds::envs(json),
            Cmd::Env { cmd: Some(e), .. } => match e {
                EnvCmd::Set { pattern, env } => crate::component_cmds::env_set(&pattern, &env),
                EnvCmd::Unset { pattern } => crate::component_cmds::env_unset(&pattern),
                EnvCmd::Replace { current, new } => crate::component_cmds::env_replace(&current, &new),
                EnvCmd::List { json } => crate::component_cmds::envs(json),
                EnvCmd::Get { component_name, services } => crate::script_view::env_get(&component_name, services.as_deref()),
                EnvCmd::Other(args) => bail!("bitx doesn't have \"env {}\" yet", args.first().map(|a| a.to_string_lossy().into_owned()).unwrap_or_default()),
            },
            Cmd::SetPeer { id, range } => crate::component_cmds::deps_peer(&id, range.as_deref(), false),
            Cmd::UnsetPeer { id } => crate::component_cmds::deps_peer(&id, None, true),
            Cmd::Deps(d) => match d {
                DepsCmd::Get { component, tree, scope } => crate::component_cmds::deps_get(&component, tree, scope),
                DepsCmd::Blame { component, dependency } => crate::component_cmds::deps_blame(&component, &dependency),
                DepsCmd::Set { pattern, packages, dev, peer, optional } => crate::component_cmds::deps_set(&pattern, &packages, dev, peer, optional),
                DepsCmd::Remove { pattern, packages, dev, peer } => crate::component_cmds::deps_remove(&pattern, &packages, dev, peer, false),
                DepsCmd::Unset { pattern, packages, dev, peer } => crate::component_cmds::deps_remove(&pattern, &packages, dev, peer, true),
                DepsCmd::Fix { pattern, dry_run, prune } => crate::component_cmds::deps_fix(pattern.as_deref(), dry_run, prune),
                DepsCmd::Reset { pattern } => crate::component_cmds::deps_reset(&pattern, false),
                DepsCmd::Eject { pattern } => crate::component_cmds::deps_reset(&pattern, true),
                DepsCmd::SetPeer { id, range } => crate::component_cmds::deps_peer(&id, range.as_deref(), false),
                DepsCmd::UnsetPeer { id } => crate::component_cmds::deps_peer(&id, None, true),
                DepsCmd::Usage { dependency, json } => crate::component_cmds::deps_usage(&dependency, json),
                DepsCmd::Write { target } => crate::component_cmds::deps_write(target.as_deref()),
                DepsCmd::Other(args) => bail!("bitx doesn't have \"deps {}\" yet", args.first().map(|a| a.to_string_lossy().into_owned()).unwrap_or_default()),
            },
            Cmd::Aspect(cmd) => match cmd {
                AspectCmd::Set { pattern, aspect_id, config, merge } => crate::component_cmds::aspect_set(&pattern, &aspect_id, config.as_deref(), merge),
                AspectCmd::Unset { pattern, aspect_id } => crate::component_cmds::aspect_unset(&pattern, &aspect_id),
                AspectCmd::Update { aspect_id, pattern } => crate::component_cmds::aspect_update(&aspect_id, pattern.as_deref()),
                AspectCmd::Other(args) => bail!("bitx doesn't have \"aspect {}\" yet", args.first().map(|a| a.to_string_lossy().into_owned()).unwrap_or_default()),
            },
            Cmd::Lane(LaneCmd::Merge { ours, theirs, .. }) if ours || theirs => {
                bail!("the \"--ours\" and \"--theirs\" flags are deprecated. use \"--auto-merge-resolve\" instead. see \"bit lane merge --help\" for more information")
            }
            Cmd::Lane(LaneCmd::Merge { build, keep_readme, fetch_current, .. })
                if build || keep_readme || fetch_current =>
            {
                let flags: Vec<&str> = [(build, "--build"), (keep_readme, "--keep-readme"), (fetch_current, "--fetch-current")]
                    .into_iter()
                    .filter(|(on, _)| *on)
                    .map(|(_, f)| f)
                    .collect();
                bail!("bitx lane merge {} isn't in bitx yet", flags.join(" "))
            }
            Cmd::Lane(LaneCmd::Merge { lane, pattern, auto_merge_resolve, manual, workspace, no_snap, no_auto_snap, message, skip_fetch, squash, no_squash, ignore_config_changes, skip_dependency_installation, detach_head, resolve_unrelated, tag, include_deps, exclude_non_lane_comps, .. }) => {
                let resolve_unrelated = match resolve_unrelated.as_deref() {
                    None => None,
                    Some("ours") | Some("") => Some(bit_core::merge::Strategy::Ours),
                    Some("theirs") => Some(bit_core::merge::Strategy::Theirs),
                    Some(other) => bail!("--resolve-unrelated takes ours or theirs, got \"{other}\""),
                };
                crate::lane_view::merge(&lane, pattern.as_deref(), auto_merge_resolve.as_deref(), manual, workspace, no_snap, no_auto_snap, message.as_deref(), skip_fetch, squash.then_some(true).or(no_squash.then_some(false)), ignore_config_changes, skip_dependency_installation, detach_head, resolve_unrelated, tag, include_deps, exclude_non_lane_comps)
            }
            Cmd::Lane(LaneCmd::Diff { values, pattern, stat, no_pager }) => crate::lane_view::diff(&values, pattern.as_deref(), stat, no_pager),
            Cmd::Lane(LaneCmd::Alias { lane, alias }) => crate::lane_view::alias(&lane, &alias),
            Cmd::Lane(LaneCmd::History { lane, id, json }) => crate::lane_view::history(lane.as_deref(), id.as_deref(), json),
            Cmd::Lane(LaneCmd::Checkout { history_id, auto_merge_resolve, skip_dependency_installation }) => {
                crate::lane_view::checkout_history(&history_id, false, false, auto_merge_resolve.as_deref(), skip_dependency_installation)
            }
            Cmd::Lane(LaneCmd::Revert { history_id, restore_deleted_components, auto_merge_resolve, skip_dependency_installation }) => {
                crate::lane_view::checkout_history(&history_id, true, restore_deleted_components, auto_merge_resolve.as_deref(), skip_dependency_installation)
            }
            Cmd::Lane(LaneCmd::ChangeScope { scope, lane_name }) => crate::lane_view::change_scope(&scope, lane_name.as_deref()),
            Cmd::Lane(LaneCmd::HistoryDiff { ids, lane, pattern, stat, no_pager }) => crate::lane_view::history_diff(&ids, lane.as_deref(), pattern.as_deref(), stat, no_pager),
            Cmd::Lane(LaneCmd::Fetch { lane, all }) => crate::lane_view::fetch(lane.as_deref(), all),
            Cmd::Lane(LaneCmd::Updates { lane, undo: true, json }) => crate::lane_view::undo_updates(lane.as_deref(), json),
            Cmd::Lane(LaneCmd::Updates { lane, json, .. }) => crate::lane_view::updates(lane.as_deref(), json),
            Cmd::Lane(LaneCmd::Rename { new_name, lane_name }) => crate::lane_view::rename(&new_name, lane_name.as_deref()),
            Cmd::Lane(LaneCmd::MergeAbort { .. }) => crate::lane_view::merge_abort(),
            Cmd::Lane(LaneCmd::MergeMove { new_lane_name, scope }) => {
                let ws = bit_core::workspace::Workspace::find(&std::env::current_dir()?)?;
                let c = bit_core::lane_merge::merge_move(&ws, &new_lane_name, scope.as_deref())?;
                println!(" ✓ moved the merge state to lane {} ({} components); the previous lane is back to before its merge", c.id, c.components);
                Ok(())
            }
            // `lane switch` is `switch`
            Cmd::Lane(LaneCmd::Other(args)) if args.first().is_some_and(|a| a == "switch") => {
                use clap::Parser;
                Cli::parse_from(std::iter::once(OsString::from("bit")).chain(args)).run()
            }
            Cmd::Lane(LaneCmd::Other(args)) => bail!("bitx doesn't have \"lane {}\" yet", args.first().map(|a| a.to_string_lossy().into_owned()).unwrap_or_default()),
            Cmd::InternalCompleteFetch { list } => crate::remote_cmds::complete_fetch(&list),
            Cmd::Install { force, legacy_roots, frozen, verbose, accept_registry_integrity, skip_compile, packages, lifecycle, save_prefix, add_missing_deps, skip_unavailable, lockfile_only, allow_scripts, disallow_scripts, .. } => {
                if !allow_scripts.is_empty() || !disallow_scripts.is_empty() {
                    let ws = bit_core::workspace::Workspace::find(&std::env::current_dir()?)?;
                    bit_core::deps_cmd::set_allow_scripts(&ws, &allow_scripts, &disallow_scripts)?;
                }
                if !packages.is_empty() {
                    crate::remote_cmds::add_packages(&packages, lifecycle == "peer", &save_prefix)?;
                }
                if lockfile_only {
                    let ws = bit_core::workspace::Workspace::find(&std::env::current_dir()?)?;
                    let r = bit_core::install::install_lockfile_only(&ws, &bit_core::remote::Remote::new())?;
                    println!(" ✓ resolved {} packages · bit.lock {}", r.packages, if r.lock_written { "written" } else { "up to date" });
                    return Ok(());
                }
                let skipped = if add_missing_deps { crate::remote_cmds::add_missing_packages(&save_prefix, skip_unavailable)? } else { Vec::new() };
                crate::remote_cmds::install_prefetching(force, legacy_roots, frozen, verbose, accept_registry_integrity, skip_compile, &skipped)
            }
            Cmd::Uninstall { packages } => {
                let ws = bit_core::workspace::Workspace::find(&std::env::current_dir()?)?;
                let removed = bit_core::deps_cmd::remove_from_root_policy(&ws, &packages)?;
                for name in &removed {
                    println!(" - {name}  workspace.jsonc");
                }
                if removed.is_empty() {
                    println!(" · none of these is in the workspace policy");
                }
                crate::remote_cmds::install(false, false, false, false, false, true)
            }
            Cmd::Eject { pattern, force, skip_dependency_installation, json, keep_files } => crate::pkg_view::eject(&pattern, force, keep_files, skip_dependency_installation, json),
            Cmd::Artifacts { pattern, aspect, task, files, out_dir } => crate::pkg_view::artifacts(&pattern, aspect.as_deref(), task.as_deref(), files.as_deref(), out_dir.as_deref()),
            Cmd::Revert { pattern, to, skip_dependency_installation, .. } => crate::stash_view::revert(&pattern, &to, skip_dependency_installation),
            Cmd::Stash { cmd } => match cmd {
                StashCmd::Save { pattern, message, include_new } => crate::stash_view::save(pattern.as_deref(), message.as_deref(), include_new),
                StashCmd::Load { stash_id, auto_merge_resolve, manual, force_ours, force_theirs } => {
                    let strategy = match (auto_merge_resolve, manual, force_ours, force_theirs) {
                        (_, _, true, _) => bit_core::checkout::Strategy::ForceOurs,
                        (_, _, _, true) => bit_core::checkout::Strategy::ForceTheirs,
                        (Some(s), _, _, _) => bit_core::checkout::Strategy::parse(&s)?,
                        (None, true, _, _) => bit_core::checkout::Strategy::Manual,
                        _ => bit_core::checkout::Strategy::None,
                    };
                    crate::stash_view::load(stash_id.as_deref(), strategy)
                }
                StashCmd::List => crate::stash_view::list(),
            },
            Cmd::Link { names, json, target, comp_summary, rewire, peers, .. } => {
                if rewire {
                    crate::link_view::rewire(&names, json)?;
                }
                crate::link_view::link(&names, json, target.as_deref(), comp_summary, peers)
            }
            Cmd::Update { patterns, yes, patch, minor, major: _, semver } => {
                use bit_core::update::Bump;
                let bump = if patch { Bump::Patch } else if minor { Bump::Minor } else if semver { Bump::Semver } else { Bump::Latest };
                crate::update_view::update(&patterns, yes, bump)
            }
            Cmd::WsConfig { cmd } => match cmd {
                None => crate::remote_cmds::ws_config_status(),
                Some(WsConfigCmd::Write { clean, writers, force, no_dedupe, dry_run, verbose, json, .. }) => {
                    let writers = writers.map(|w| w.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect());
                    crate::remote_cmds::ws_config_write(bit_core::ws_config::WsConfigOptions { force, dry_run, always: true, writers, no_dedupe, clean }, verbose, json)
                }
                Some(WsConfigCmd::Clean { writers, dry_run, silent, json }) => {
                    let writers = writers.map(|w| w.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect());
                    crate::remote_cmds::ws_config_clean(writers, dry_run, silent, json)
                }
                Some(WsConfigCmd::List { json }) => crate::remote_cmds::ws_config_list(json),
            },
            Cmd::Snap { ids, message, ignore_issues, unmodified, detach_head, skip_auto_snap, build, skip_build, skip_tests, skip_tasks, loose, ignore_build_errors, .. } => {
                crate::remote_cmds::snap(&ids, &message, ignore_issues.as_deref(), unmodified, detach_head, skip_auto_snap, crate::remote_cmds::LocalBuild { build, skip_build, skip_tests, skip_tasks, loose, ignore_build_errors })
            }
            Cmd::Tag { editor: Some(_), .. } => bail!("bitx tag --editor isn't in bitx yet: use -m, or --soft then --persist"),
            Cmd::Tag { unmerged: true, .. } => bail!("bitx tag --unmerged isn't in bitx yet: complete the merge with bitx merge --resolve, then tag"),
            Cmd::Tag { ids, message, ver, increment, prerelease_id, patch, minor, major, pre_release, auto_tag_increment, increment_by, from_api, unmodified, snapped, skip_auto_tag, ignore_issues, soft, persist, versions_file, ignore_newest_version, detach_head, rebuild_deps_graph, build, skip_build, skip_tests, skip_tasks, loose, ignore_build_errors, .. } => {
                if rebuild_deps_graph {
                    crate::remote_cmds::rebuild_deps(&ids)?;
                }
                // --versions-file: `id: version` per line - the version of every component tagged (it doesn't
                // pick them; like legacy, one tagged that isn't listed stops the tag)
                let versions = match &versions_file {
                    Some(f) => {
                        let text = std::fs::read_to_string(f).with_context(|| format!("reading {f}"))?;
                        let mut m = std::collections::HashMap::new();
                        for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
                            let (id, v) = line.split_once(':').ok_or_else(|| anyhow::anyhow!("{f}: \"{line}\" isn't `component-id: version`"))?;
                            m.insert(id.trim().to_string(), v.trim().to_string());
                        }
                        Some(m)
                    }
                    None => None,
                };
                if persist.as_deref().is_some_and(|p| !p.is_empty() && p != "skip-build") {
                    bail!("unknown value for --persist, use either --persist or --persist=skip-build");
                }
                // a release type that wasn't asked for: the API change can say what it should be
                let release_given = ver.is_some() || increment.is_some() || patch || minor || major || pre_release.is_some() || versions.is_some();
                if [patch, minor, major, pre_release.is_some()].iter().filter(|x| **x).count() > 1 {
                    bail!("you can use only one of the following - patch, minor, major, pre-release");
                }
                let release = increment.unwrap_or_else(|| {
                    if major {
                        "major"
                    } else if minor {
                        "minor"
                    } else if pre_release.is_some() {
                        "prerelease"
                    } else {
                        "patch"
                    }
                    .into()
                });
                let pre_id = prerelease_id.or(pre_release.filter(|p| !p.is_empty()));
                let opts = bit_core::snap::TagOpts { release, exact: ver, pre_id, auto_release: auto_tag_increment, increment_by, unmodified, snapped, skip_auto_tag, ignore_issues, soft, persist: persist.is_some(), ignore_newest: ignore_newest_version, detach_head, versions, releases: None };
                // (`--persist=skip-build`: tagged without the build)
                let skip_build = skip_build || persist.as_deref() == Some("skip-build");
                // no release type asked for: each component's API change picks its own (unless `api_bump` is off)
                let from_api = from_api || (!release_given && crate::remote_cmds::api_bump_by_default());
                crate::remote_cmds::tag(&ids, &message, &opts, crate::remote_cmds::ApiBump { from_api, release_given }, crate::remote_cmds::LocalBuild { build, skip_build, skip_tests, skip_tasks, loose, ignore_build_errors })
            }
            Cmd::Reset { never_exported: true, force, .. } => crate::remote_cmds::reset_never_exported(force),
            Cmd::Reset { ids, soft: true, .. } => {
                let ws = bit_core::workspace::Workspace::find(&std::env::current_dir()?)?;
                let dropped = bit_core::reset::reset_soft(&ws, &ids)?;
                let st = crate::pretty::Style::detect();
                if dropped.is_empty() {
                    println!(" {} no soft-tags to reset", st.dim("·"));
                } else {
                    println!(" {} {}", st.green("✓"), st.bold(&format!("dropped the soft-tag of {} component{}", dropped.len(), if dropped.len() == 1 { "" } else { "s" })));
                    for id in &dropped {
                        println!("   {} {id}", st.dim("·"));
                    }
                }
                Ok(())
            }
            Cmd::Reset { ids, all, head, force, silent, .. } => crate::remote_cmds::reset(&ids, all || (silent && ids.is_empty()), head, force),
            Cmd::Checkout { interactive_merge: true, .. } => bail!("bitx checkout --interactive-merge isn't in bitx yet: use --auto-merge-resolve <manual|ours|theirs>"),
            Cmd::Checkout { include_new_from_scope: true, to, .. } if to != "head" => bail!("--include-new-from-scope is only relevant when running \"bit checkout head\""),
            Cmd::Checkout { to, patterns, all, auto_merge_resolve, manual, force_ours, force_theirs, workspace_only, skip_dependency_installation, verbose, include_new_from_scope, .. } => {
                let strategy = match (auto_merge_resolve, manual, force_ours, force_theirs) {
                    (_, _, true, _) => bit_core::checkout::Strategy::ForceOurs,
                    (_, _, _, true) => bit_core::checkout::Strategy::ForceTheirs,
                    (Some(s), _, _, _) => bit_core::checkout::Strategy::parse(&s)?,
                    (None, true, _, _) => bit_core::checkout::Strategy::Manual,
                    _ => bit_core::checkout::Strategy::None,
                };
                let opts = bit_core::checkout::Options { to: bit_core::checkout::To::parse(&to)?, patterns, all, strategy, workspace_only };
                crate::remote_cmds::checkout(&opts, verbose, skip_dependency_installation)?;
                if include_new_from_scope {
                    crate::remote_cmds::import_new_from_default_scope(skip_dependency_installation)?;
                }
                Ok(())
            }
            Cmd::RefreshHeads => crate::remote_cmds::refresh_heads(),
            Cmd::Add { paths, id, main, namespace, scope, env, json, root } => crate::workspace_cmds::add(paths, id, main, namespace, scope, env, json, root),
            Cmd::Move { from, to } => crate::workspace_cmds::move_component(&from, &to),
            Cmd::Start { port, no_browser, skip_compilation, .. } => crate::workspace_cmds::start_native(port, no_browser, skip_compilation),
            Cmd::Whoami => crate::account_cmds::whoami(),
            Cmd::Login { port, no_browser, skip_config_update, machine_name, refresh_token } => {
                crate::account_cmds::login(&bit_core::account::LoginOptions { port, no_browser, skip_config_update, machine_name, refresh_token })
            }
            Cmd::Logout => crate::account_cmds::logout(),
            Cmd::Version { json } => crate::account_cmds::version(json),
            Cmd::Config { action, json } => match action {
                None => crate::account_cmds::config_list(None, json),
                Some(ConfigCmd::List { origin, json: list_json }) => crate::account_cmds::config_list(origin.as_deref(), json || list_json),
                Some(ConfigCmd::Get { key }) => crate::account_cmds::config_get(&key),
                Some(ConfigCmd::Set { key, value, local, local_track }) => crate::account_cmds::config_set(&key, &value, local, local_track),
                Some(ConfigCmd::Del { key, origin }) => crate::account_cmds::config_del(&key, origin.as_deref()),
            },
            Cmd::Switch { lane, skip_fetch, auto_merge_resolve, manual, force_ours, force_theirs, workspace_only, skip_dependency_installation, verbose, fetch, head, pattern, alias, json, branch, .. } => {
                let fetch = fetch || head;
                let strategy = match (auto_merge_resolve, manual, force_ours, force_theirs) {
                    (_, _, true, _) => bit_core::checkout::Strategy::ForceOurs,
                    (_, _, _, true) => bit_core::checkout::Strategy::ForceTheirs,
                    (Some(s), _, _, _) => bit_core::checkout::Strategy::parse(&s)?,
                    (None, true, _, _) => bit_core::checkout::Strategy::Manual,
                    _ => bit_core::checkout::Strategy::None,
                };
                let opts = bit_core::switch::SwitchOptions { lane, skip_fetch, fetch, strategy, workspace_only, pattern, alias, scopes: None };
                crate::switch_view::switch(&opts, verbose, skip_dependency_installation, json, branch)
            }
            Cmd::CheckTypes { pattern, unmodified, strict, json } => crate::component_cmds::check_types(pattern.as_deref(), unmodified, strict, json),
            Cmd::Api { pattern, unmodified, full, diff, syntax, base, json } => crate::component_cmds::api(pattern.as_deref(), unmodified, full, diff, syntax, base.as_deref(), json),
            Cmd::Impact { pattern, offline, details, json, base, repo, package } => crate::component_cmds::impact(pattern.as_deref(), offline, details, json, base.as_deref(), &repo, &package),
            Cmd::Lint { pattern, changed, fix, fix_type, json } => warn_dangling_global_bit_links().and_then(|_| crate::component_cmds::defender(true, pattern.as_deref(), changed, fix, fix_type.as_deref(), false, json)),
            Cmd::Format { pattern, changed, check, json } => crate::component_cmds::defender(false, pattern.as_deref(), changed, false, None, check, json),
            Cmd::Watch => crate::remote_cmds::watch(),
            Cmd::Globals { json } => crate::system_cmds::globals(json),
            Cmd::ClearCache { remote } => crate::system_cmds::clear_cache(remote.as_deref()),
            Cmd::Store(StoreCmd::Prune { auto: true, .. }) => {
                bit_core::install::prune::prune_and_log();
                Ok(())
            }
            Cmd::Store(StoreCmd::Prune { max_age_days, dry_run, json, .. }) => crate::system_cmds::store_prune(max_age_days, dry_run, json),
            Cmd::Test { args, unmodified, all, junit } => warn_dangling_global_bit_links().and_then(|_| crate::remote_cmds::test(&args, unmodified || all, junit.as_deref())),
            Cmd::Ide { endpoint, body } => crate::ide::run(&endpoint, body),
            Cmd::External(args) => passthrough(args),
        }
    }
}

/// `localhost`, `127.x.x.x` or `::1`: an address only this machine reaches.
fn is_loopback_host(host: &str) -> bool {
    host == "localhost" || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

impl Cmd {
    /// Whether the command works on the workspace (legacy's `loadAspects`): the debug, account, global-config and
    /// internal commands don't, and run no workspace start-up step.
    fn loads_workspace(&self) -> bool {
        !matches!(
            self,
            Cmd::CatObject { .. }
                | Cmd::CatComponent { .. }
                | Cmd::CatLane { .. }
                | Cmd::VerifyScope { .. }
                | Cmd::Init { .. }
                | Cmd::Mcp { .. }
                | Cmd::Whoami
                | Cmd::Login { .. }
                | Cmd::Logout
                | Cmd::Version { .. }
                | Cmd::Config { .. }
                | Cmd::RefreshHeads
                | Cmd::Globals { .. }
                | Cmd::ClearCache { .. }
                | Cmd::Store(_)
                | Cmd::RunAction { .. }
                | Cmd::Scope(ScopeCmd::Serve { .. })
                | Cmd::InternalCompleteFetch { .. }
                | Cmd::External(_)
        )
    }
}

/// `bitmapAutoSync`'s start-up step (bit_core::bitmap_sync): never fails the command it runs before, and says
/// nothing to a `--json` run (its output is the JSON alone).
fn bitmap_auto_sync() {
    let Ok(cwd) = std::env::current_dir() else { return };
    let quiet = std::env::args().any(|a| a == "--json" || a == "-j");
    match bit_core::bitmap_sync::reconcile_if_needed(&cwd, &bit_core::remote::Remote::new()) {
        Ok(Some(n)) if n > 0 && !quiet => eprintln!("bitmapAutoSync: synced {n} component(s) to scope HEAD"),
        Ok(_) => {}
        Err(e) => bit_core::progress::log(&format!("bitmapAutoSync: {e:#}")),
    }
}

fn open_scope(explicit: Option<PathBuf>) -> Result<Repository> {
    if let Some(p) = explicit {
        return Repository::open(p);
    }
    let cwd = std::env::current_dir()?;
    // inside a bare scope (a scope directory, no workspace): that scope
    if cwd.join("scope.json").is_file() && bit_core::workspace::Workspace::find(&cwd).is_err() {
        return Repository::open(cwd);
    }
    let ws = bit_core::workspace::Workspace::find(&cwd)?;
    Repository::open(ws.scope_path)
}

/// `bitx cat-version-history <id>` (debug): the component's VersionHistory object, as stored.
fn cat_version_history(repo: &Repository, id: &str) -> Result<()> {
    let (cid, _) = ComponentId::parse(id);
    let hash = bit_core::hash::sha1_hex(format!("{cid}:VersionHistory").as_bytes());
    let obj = repo.load(&hash)?.with_context(|| format!("{cid} has no VersionHistory in this scope"))?;
    println!("{}", bit_core::json::stringify_indent(&obj.json_value()?, 2)?);
    Ok(())
}

fn cat_object(repo: &Repository, hash: &str, raw: bool) -> Result<()> {
    let full = repo.resolve_hash(hash)?.with_context(|| format!("object {hash} not found"))?;
    let obj = repo.load_required(&full)?;
    if raw || !obj.kind.is_json() {
        use std::io::Write;
        std::io::stdout().write_all(&obj.body)?;
        return Ok(());
    }
    println!("{}", bit_core::json::stringify_indent(&obj.json_value()?, 2)?);
    Ok(())
}

fn cat_component(repo: &Repository, id: &str) -> Result<()> {
    let (cid, version) = ComponentId::parse(id);
    let comp = match ModelComponent::load(repo, &cid)? {
        Some(c) => c,
        None => {
            // allow a bare name when the scope is unknown
            let bare = id.split_once('@').filter(|(n, _)| !n.is_empty()).map_or(id, |(n, _)| n);
            let index = repo.read_index()?;
            let item = index.find_component(bare).with_context(|| format!("component {bare} not found"))?;
            ModelComponent::from_raw(&repo.load_required(&item.hash)?)?
        }
    };
    if let Some(v) = version.filter(|v| !v.is_empty()) {
        // `latest` on a lane is the lane's head (legacy getHeadRegardlessOfLane)
        let lane_head = (v == "latest")
            .then(|| bit_core::workspace::Workspace::find(&std::env::current_dir().ok()?).ok())
            .flatten()
            .and_then(|ws| ws.bitmap().ok()?.lane_id())
            .and_then(|l| bit_core::heads::LaneId::parse(&l))
            .and_then(|l| bit_core::heads::Lane::load(repo, &l).ok().flatten())
            .and_then(|l| l.head_of(&bit_core::models::ComponentId::new(comp.value["scope"].as_str().unwrap_or_default(), comp.value["name"].as_str().unwrap_or_default())).cloned());
        let hash = if v == "latest" { lane_head.or_else(|| comp.head()) } else { comp.resolve(&v) };
        let hash = hash.with_context(|| format!("version {v} of {id} not found"))?;
        let ver = bit_core::models::Version::load(repo, &hash)?.with_context(|| format!("Version {hash} is missing"))?;
        println!("{}", bit_core::json::stringify_indent(&ver.value, 2)?);
        return Ok(());
    }
    println!("{}", bit_core::json::stringify_indent(&comp.value, 2)?);
    Ok(())
}

fn verify_scope(path: PathBuf) -> Result<()> {
    let repo = Repository::open(&path)?;
    let start = std::time::Instant::now();
    let r = bit_core::verify::verify_scope(&repo)?;
    println!("objects:               {}", r.total);
    for (t, n) in &r.by_type {
        println!("  {t:<20} {n}");
    }
    println!("json re-encode diffs:  {}", r.json_mismatch.len());
    println!("header size diffs:     {}", r.size_mismatch.len());
    println!("content hash diffs:    {}", r.hash_mismatch.len());
    println!("address diffs:         {}", r.address_mismatch.len());
    println!("errors:                {}", r.errors.len());
    println!("identical compressed:  {} / {}", r.identical_compressed, r.total);
    println!("time:                  {:?}", start.elapsed());
    for (label, list) in [
        ("json", &r.json_mismatch),
        ("size", &r.size_mismatch),
        ("hash", &r.hash_mismatch),
        ("address", &r.address_mismatch),
        ("error", &r.errors),
    ] {
        for item in list.iter().take(5) {
            println!("  {label}: {item}");
        }
    }
    if !r.ok() {
        bail!("scope verification found differences");
    }
    Ok(())
}

/// Before a build, lint or test: the workspace's links to Bit's core aspects that point into a Bit install this
/// machine doesn't have (another tool's, or node_modules from another machine) - its envs would fail to load with
/// "Cannot find package '@teambit/…'" - named, with the fix: `bitx install` replaces them with links into bitx's runtime.
fn warn_dangling_global_bit_links() -> anyhow::Result<()> {
    let Ok(ws) = std::env::current_dir().and_then(|d| bit_core::workspace::Workspace::find(&d).map_err(std::io::Error::other)) else { return Ok(()) };
    let gone = bit_core::env_host::dangling_global_bit_links(&ws.root);
    if let Some(first) = gone.first() {
        let more = if gone.len() > 1 { format!(" and {} more", gone.len() - 1) } else { String::new() };
        eprintln!("⚠ node_modules links {first}{more} to a Bit install that isn't on this machine: run `bitx install` to link them from bitx's runtime");
    }
    Ok(())
}

/// What `bitx run`'s script reads (it runs in a child process): the app's arguments (`--args`), and whether
/// to open the browser once the app is up (legacy does, unless --no-browser).
fn run_env(no_browser: bool, args: Option<&str>) {
    std::env::set_var("BITX_RUN_OPEN", if no_browser { "0" } else { "1" });
    if let Some(a) = args {
        std::env::set_var("BITX_RUN_ARGS", a);
    }
}

/// A command bitx doesn't define: git's everyday commands (and `bitx git <anything>`) run git, with the same
/// arguments and exit code; anything else is an unknown command - a typo never turns into a git command.
/// On Unix the delegate replaces this process (it keeps the PID, terminal and signals); `BITX_TRACE=1`
/// prints the decision.
fn passthrough(mut args: Vec<OsString>) -> Result<()> {
    let first = args.first().and_then(|a| a.to_str()).unwrap_or_default().to_string();
    if first == "git" {
        args.remove(0);
        return run_tool("git", args);
    }
    // a Bit command bitx doesn't have yet: say so (git would run something else, or fail confusingly)
    // legacy commands bitx has no use for: why, instead of running legacy
    match first.as_str() {
        "capsule" => bail!("bitx doesn't use capsules: compile, build and test run on the workspace's components where they are"),
        "ui-build" => bail!("bitx start serves its UI natively, there is nothing to pre-build"),
        "outdated" => bail!("bitx update lists the outdated dependencies (pick which to update, or --yes for all)"),
        "preview" => bail!("bitx start serves the components' previews natively (bitx build writes them for a deploy)"),
        _ => {}
    }
    if BIT_ONLY_COMMANDS.contains(&first.as_str()) {
        bail!("bitx doesn't have \"{first}\" yet");
    }

    // Bit's clone only, from bit.cloud - a git repository is git's to clone (`bitx git clone` reaches git
    // explicitly) - and Bit's remote when the arguments are Bit's (else git's)
    if first == "clone" {
        let name = crate::help_view::invoked_name(std::env::args_os().next().as_ref());
        if crate::clone_cmds::wants_help(&args[1..]) {
            crate::clone_cmds::clone_help(&name);
            return Ok(());
        }
        if !crate::clone_cmds::is_bit_clone(&args[1..]) {
            return Err(crate::clone_cmds::not_a_bit_clone(&name));
        }
        return crate::clone_cmds::clone(args[1..].to_vec());
    }
    if first == "remote" && crate::clone_cmds::is_bit_remote(&args[1..]) {
        return crate::clone_cmds::remote(args[1..].to_vec());
    }
    // legacy `bit fetch --lanes [lane…]`: the lanes' objects (remote refs updated, the workspace unchanged); any
    // other fetch is git's
    if first == "fetch" && args[1..].iter().any(|a| a == "--lanes" || a == "-l") {
        let lanes: Vec<String> = args[1..].iter().filter_map(|a| a.to_str()).filter(|a| !a.starts_with('-')).map(String::from).collect();
        let all_history = args[1..].iter().any(|a| a == "--all-history");
        // no lanes named: every remote-tracked lane, and main
        if lanes.is_empty() {
            return crate::lane_view::fetch_tracked(all_history);
        }
        for l in &lanes {
            crate::lane_view::fetch(Some(l), false)?;
        }
        return Ok(());
    }
    if GIT_COMMANDS.contains(&first.as_str()) {
        return run_tool("git", args);
    }
    if let Some(code) = aspect_command(&first, &args[1..])? {
        std::process::exit(code);
    }
    let mut known: Vec<String> = <Cli as clap::CommandFactory>::command()
        .get_subcommands()
        .filter(|c| !c.is_hide_set())
        .flat_map(|c| std::iter::once(c.get_name().to_string()).chain(c.get_visible_aliases().map(String::from)))
        .collect();
    known.extend(GIT_COMMANDS.iter().map(|s| s.to_string()));
    let hint = known
        .iter()
        .map(|k| (edit_distance(&first, k), k))
        .filter(|(d, k)| *d <= 1.max(first.len() / 3) && *d < k.len())
        .min_by_key(|(d, _)| *d)
        .map(|(_, k)| format!("\n\n  did you mean \"{k}\"?"))
        .unwrap_or_default();
    bail!("unknown command \"{first}\"{hint}\n\n  bitx --help lists the commands; bitx git <command> runs any git command")
}

/// A command one of the workspace's configured aspects registers on the CLI (legacy: their providers'
/// `cli.register(...)`), run in the env host: what it printed and its output, and its exit code. None outside a
/// workspace, or when no configured aspect registers `name`.
fn aspect_command(name: &str, args: &[OsString]) -> Result<Option<i32>> {
    let Ok(ws) = bit_core::workspace::Workspace::find(&std::env::current_dir()?) else { return Ok(None) };
    let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let Some(run) = bit_core::aspect_runtime::run_command(&ws, name, &args)? else { return Ok(None) };
    for line in &run.logs {
        println!("{line}");
    }
    if !run.output.is_empty() {
        println!("{}", run.output);
    }
    Ok(Some(run.code))
}

/// git's everyday commands bitx doesn't define itself: they run git (the rest of git: `bitx git …`)
const GIT_COMMANDS: &[&str] = &[
    "am", "apply", "archive", "bisect", "branch", "bundle", "cherry-pick", "clean", "clone", "commit",
    "describe", "fetch", "format-patch", "gc", "grep", "ls-files", "mv", "notes", "pull", "push", "range-diff",
    "rebase", "reflog", "remote", "restore", "rev-parse", "rm", "shortlog", "show-branch", "sparse-checkout",
    "submodule", "worktree",
];

/// Levenshtein distance (for "did you mean")
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            cur.push((prev[j] + usize::from(ca != *cb)).min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}

/// `bitx ripple`'s subcommands (legacy `bit ripple`, teambit.cloud/ripple)
#[derive(Subcommand)]
pub enum RippleCmd {
    /// list recent Ripple CI jobs (filtered by workspace owner by default)
    List {
        /// show jobs from all owners, not just the workspace owner
        #[arg(long)]
        all: bool,
        /// filter by organization (default: detected from workspace defaultScope)
        #[arg(short, long)]
        owner: Option<String>,
        /// filter by scope (e.g. "teambit.cloud")
        #[arg(short, long)]
        scope: Option<String>,
        /// filter by lane ID (e.g. "scope/lane-name")
        #[arg(long)]
        lane: Option<String>,
        /// filter by username
        #[arg(short, long)]
        user: Option<String>,
        /// filter by status (e.g. SUCCESS, FAILURE, RUNNING)
        #[arg(long)]
        status: Option<String>,
        /// max number of jobs to show (default: 20)
        #[arg(short, long)]
        limit: Option<String>,
        /// return the output as JSON
        #[arg(short, long)]
        json: bool,
    },
    /// show job details and component build task summaries (auto-detects current lane, or your last export when on main)
    Log {
        /// the Ripple CI job ID (optional — auto-detects from current lane, or your last export when on main)
        job_id: Option<String>,
        /// lane ID to find the latest job for (default: detected from .bitmap)
        #[arg(long)]
        lane: Option<String>,
        /// show build tasks for a specific component (full component ID)
        #[arg(short, long)]
        component: Option<String>,
        /// return the output as JSON
        #[arg(short, long)]
        json: bool,
    },
    /// show build errors for a Ripple CI job (auto-detects current lane, or your last export when on main)
    Errors {
        /// the Ripple CI job ID (optional — auto-detects from current lane, or your last export when on main)
        job_id: Option<String>,
        /// lane ID to find the latest job for (default: detected from .bitmap)
        #[arg(long)]
        lane: Option<String>,
        /// show full build log for failed containers (not just the error summary)
        #[arg(long)]
        full_log: bool,
        /// return the output as JSON
        #[arg(short, long)]
        json: bool,
    },
    /// retry a failed Ripple CI job (auto-detects current lane when no job-id given)
    Retry {
        /// the Ripple CI job ID to retry (optional — auto-detects from current lane)
        job_id: Option<String>,
        /// lane ID to find the latest job for (default: detected from .bitmap)
        #[arg(long)]
        lane: Option<String>,
        /// return the output as JSON
        #[arg(short, long)]
        json: bool,
    },
    /// stop a running Ripple CI job (auto-detects current lane when no job-id given)
    Stop {
        /// the Ripple CI job ID to stop (optional — auto-detects from current lane)
        job_id: Option<String>,
        /// lane ID to find the latest job for (default: detected from .bitmap)
        #[arg(long)]
        lane: Option<String>,
        /// return the output as JSON
        #[arg(short, long)]
        json: bool,
    },
    /// start a Ripple CI simulation for a lane to reveal which dependents break (auto-detects current lane)
    ///
    /// a simulation builds the dependents of the lane components against the lane heads on bit.cloud, without
    /// merging or publishing anything. it runs against the lane as it exists on bit.cloud, so export the lane
    /// first. simulations are heavy jobs and are billed as such: run them at review time, not on every change.
    /// dependents are searched in the lane's own scope by default; widen or narrow the search with --scopes,
    /// --owners and --exclude-scopes. follow the job with "bitx ripple log"; once it finishes, "bitx ripple
    /// errors" shows what broke.
    Simulate {
        /// lane ID to simulate, e.g. "scope/lane-name" (default: detected from .bitmap)
        #[arg(long)]
        lane: Option<String>,
        /// comma-separated scopes to search for dependents in (default: the lane scope)
        #[arg(long)]
        scopes: Option<String>,
        /// comma-separated owners (organizations) to search for dependents in
        #[arg(long)]
        owners: Option<String>,
        /// comma-separated scopes to exclude from the dependents search
        #[arg(long, value_name = "SCOPES")]
        exclude_scopes: Option<String>,
        /// return the output as JSON
        #[arg(short, long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum CiCmd {
    /// Ensures the workspace passes CI checks on every commit: status, then each component built and tested
    Verify,
    /// Exports a feature lane when a pull request is opened or updated (lane from --lane or the git branch)
    Pr {
        /// the snap message (default: the last git commit's message)
        #[arg(short, long)]
        message: Option<String>,
        /// the lane id (default: <defaultScope>/<git branch>)
        #[arg(short, long)]
        lane: Option<String>,
        /// run the env's whole build pipeline in this job before the export, instead of on Ripple CI
        #[arg(short, long)]
        build: bool,
        /// with --build: don't run the components' tests (the env's tester task)
        #[arg(long)]
        skip_tests: bool,
        /// with --build: test failures don't fail the build
        #[arg(long)]
        loose: bool,
        /// with --build: export even when the build fails (the failed components unbuilt)
        #[arg(long)]
        ignore_build_errors: bool,
        /// fail on warnings as well as errors
        #[arg(short, long)]
        strict: bool,
        /// run everything but the export
        #[arg(short, long)]
        dry_run: bool,
        /// reuse the remote lane across commits (keeps its history) instead of recreating it
        #[arg(long)]
        keep_lane: bool,
        /// stay on the PR lane afterwards (the workspace is discarded, e.g. an ephemeral CI container)
        #[arg(long)]
        skip_cleanup: bool,
        /// Ripple CI build tasks to skip (comma separated); also `[skip-tasks: …]` in the commit message
        #[arg(long)]
        skip_tasks: Option<String>,
        /// the result as JSON on stdout: status, error, lane, components, dependents, export, git, timings
        #[arg(long)]
        json: bool,
        /// then open the lane's bit.cloud change request, or update it (title and description from the pull request)
        #[arg(long)]
        change_request: bool,
        /// wait for the Ripple CI build of the export, report its result on the pull request, fail when it fails
        #[arg(long)]
        wait: bool,
        /// how long --wait waits for the build (e.g. 30m, 1h)
        #[arg(long, default_value = "30m", value_parser = crate::ci_cmds::parse_duration)]
        wait_timeout: std::time::Duration,
        /// how often --wait polls the build
        #[arg(long, default_value = "10s", value_parser = crate::ci_cmds::parse_duration, hide = true)]
        wait_interval: std::time::Duration,
        /// also run a Ripple CI simulation of the lane's dependents (a heavy, billed job: opt in)
        #[arg(long)]
        simulate: bool,
    },
    /// One CI entry point: reads the git event (GitHub Actions) and runs the matching step - a branch push or pull
    /// request updates its lane (and change request), a merge to the default branch releases, a closed pull request
    /// or a deleted branch removes the lane
    Run {
        /// the lane id (default: <defaultScope>/<git branch of the event>)
        #[arg(short, long)]
        lane: Option<String>,
        /// show what the event would do; a lane update snaps but doesn't export
        #[arg(short, long)]
        dry_run: bool,
        /// the result as JSON on stdout (the run's output on stderr)
        #[arg(long)]
        json: bool,
        /// skip `ci verify` (build and tests) before a lane update
        #[arg(long)]
        no_verify: bool,
        /// run the env's whole build pipeline in this job before the export and report it on the pull
        /// request, instead of Ripple CI's build
        #[arg(short, long)]
        build: bool,
        /// with --build: don't run the components' tests (the env's tester task)
        #[arg(long)]
        skip_tests: bool,
        /// with --build: test failures don't fail the build
        #[arg(long)]
        loose: bool,
        /// with --build: export even when the build fails (the failed components unbuilt)
        #[arg(long)]
        ignore_build_errors: bool,

        /// wait for the Ripple CI build of the export, report its result on the pull request, fail when it fails
        #[arg(long)]
        wait: bool,
        /// how long --wait waits for the build (e.g. 30m, 1h)
        #[arg(long, default_value = "30m", value_parser = crate::ci_cmds::parse_duration)]
        wait_timeout: std::time::Duration,
        /// how often --wait polls the build
        #[arg(long, default_value = "10s", value_parser = crate::ci_cmds::parse_duration, hide = true)]
        wait_interval: std::time::Duration,
        /// also run a Ripple CI simulation of the lane's dependents (a heavy, billed job: opt in)
        #[arg(long)]
        simulate: bool,
    },
    /// Writes the CI file that runs `bitx ci run` (GitHub Actions, GitLab CI, Azure Pipelines or Bitbucket Pipelines: detected, or a flag), then lists the manual steps
    Init {
        /// a GitHub Actions workflow (.github/workflows/bit.yml)
        #[arg(long, group = "ci_provider")]
        github: bool,
        /// a GitLab CI pipeline (.gitlab-ci.yml)
        #[arg(long, group = "ci_provider")]
        gitlab: bool,
        /// an Azure Pipelines pipeline (azure-pipelines.yml)
        #[arg(long, group = "ci_provider")]
        azure: bool,
        /// a Bitbucket Pipelines pipeline (bitbucket-pipelines.yml)
        #[arg(long, group = "ci_provider")]
        bitbucket: bool,
        /// replace a bitx block edited by hand; overwrite a bit.yml bitx didn't write
        #[arg(short, long)]
        force: bool,
        /// write nothing: show the file, or the diff against the existing one
        #[arg(short, long)]
        dry_run: bool,
        /// write nothing; exit non-zero when the Bit CI is missing, outdated or duplicated by another Bit workflow
        #[arg(long, conflicts_with_all = ["force", "dry_run", "migrate", "keep_existing"])]
        check: bool,
        /// replace existing Bit CI (bit-tasks workflows, `bit ci` steps) with bitx's block
        #[arg(long, conflicts_with = "keep_existing")]
        migrate: bool,
        /// add bitx's block even though other Bit CI exports too (duplicate exports)
        #[arg(long)]
        keep_existing: bool,
    },
    /// Tags and exports new versions after a pull request is merged, commits .bitmap, archives the PR lane
    Merge {
        /// the tag message (default: the last git commit's message)
        #[arg(short, long)]
        message: Option<String>,
        /// run the env's whole build pipeline in this job before the export, instead of on Ripple CI
        #[arg(short, long)]
        build: bool,
        /// with --build: don't run the components' tests (the env's tester task)
        #[arg(long)]
        skip_tests: bool,
        /// with --build: test failures don't fail the build
        #[arg(long)]
        loose: bool,
        /// with --build: export even when the build fails (the failed components unbuilt)
        #[arg(long)]
        ignore_build_errors: bool,
        /// fail on warnings as well as errors
        #[arg(short, long)]
        strict: bool,
        /// major, premajor, minor, preminor, patch, prepatch or prerelease (default: from the commit message, else patch)
        #[arg(short = 'l', long)]
        increment: Option<String>,
        /// pre-release identifier (e.g. "dev" for 1.0.0-dev.1)
        #[arg(long)]
        prerelease_id: Option<String>,
        /// --increment patch
        #[arg(short, long)]
        patch: bool,
        /// --increment minor
        #[arg(long)]
        minor: bool,
        /// --increment major
        #[arg(long)]
        major: bool,
        /// --increment prerelease, with this identifier
        #[arg(long, num_args = 0..=1, default_missing_value = "")]
        pre_release: Option<String>,
        /// the increment of auto-tagged dependents
        #[arg(long)]
        auto_tag_increment: Option<String>,
        /// increment by this much (default 1)
        #[arg(long, default_value_t = 1)]
        increment_by: u32,
        /// tag even versions the registry has (bitx doesn't publish locally: accepted)
        #[arg(long, hide = true)]
        no_skip_published_versions: bool,
        /// a file of `component-id: version` lines
        #[arg(long)]
        versions_file: Option<String>,
        /// show the git diff before committing
        #[arg(long)]
        verbose: bool,
        /// on a merge conflict during checkout: ours, theirs or manual
        #[arg(short = 'r', long)]
        auto_merge_resolve: Option<String>,
        /// don't merge during checkout, overwrite with the incoming files
        #[arg(long)]
        force_theirs: bool,
        /// the lane to archive after the merge (default: detected from the merged branch)
        #[arg(long)]
        lane_name: Option<String>,
        /// commit, but don't push (CI pushes)
        #[arg(long)]
        skip_push: bool,
        /// no .bitmap commit at all
        #[arg(long)]
        no_bitmap_commit: bool,
        /// the result as JSON on stdout: status, error, components, dependents, export, git, timings
        #[arg(long)]
        json: bool,
    },
    /// Reconciles Bit lanes and the main scope with git branches (pull requests: a git host isn't wired yet)
    Sync {
        /// the lane to reconcile: a name on the defaultScope, or scope/name
        lane: Option<String>,
        /// the lane a git branch mirrors
        #[arg(long)]
        branch: Option<String>,
        /// every mapped lane, then the main scope (what runs with no target)
        #[arg(long)]
        all: bool,
        /// the main scope against the default branch
        #[arg(long)]
        main: bool,
        /// plan only: write nothing to git or the scope
        #[arg(long)]
        dry_run: bool,
        /// scaffold the onboarding files (workflows, the sync config block) and exit
        #[arg(long)]
        init: bool,
    },
}

#[derive(Subcommand)]
pub enum ConfigCmd {
    /// every key and value (secrets masked)
    #[command(alias = "ls")]
    List {
        /// only this origin's configs, as stored: scope, workspace or global
        #[arg(short, long)]
        origin: Option<String>,
        #[arg(short, long)]
        json: bool,
    },
    Get { key: String },
    Set {
        key: String,
        value: String,
        /// save it in the local scope (scope.json)
        #[arg(short, long)]
        local: bool,
        /// save it in the workspace (workspace.jsonc)
        #[arg(short = 't', long)]
        local_track: bool,
    },
    #[command(alias = "delete", alias = "rm")]
    Del {
        key: String,
        /// delete it from this origin (scope, workspace or global), not the first that has it
        #[arg(short, long)]
        origin: Option<String>,
    },
}

/// Bit's commands git doesn't have (and bitx doesn't implement yet): never passed to git.
const BIT_ONLY_COMMANDS: &[&str] = &[
    "aspect", "cloud", "details", "eject-conf",
    "internalize", "local-only", "log-file", "npmrc",
    "system",
];

fn run_tool(tool: &str, args: Vec<OsString>) -> Result<()> {
    if std::env::var_os("BITX_TRACE").is_some_and(|v| v != "0") {
        let line: Vec<String> = args.iter().map(|a| a.to_string_lossy().to_string()).collect();
        eprintln!("bitx: not native, running: {tool} {}", line.join(" "));
    }
    // (a tool can be a .cmd shim on Windows, which Command doesn't look up by itself)
    let mut cmd = Command::new(bit_core::platform::which(tool).unwrap_or_else(|| tool.into()));
    cmd.args(&args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        return Err(err).with_context(|| format!("running {tool}"));
    }
    #[cfg(not(unix))]
    {
        let status = cmd.status().with_context(|| format!("running {tool}"))?;
        std::process::exit(status.code().unwrap_or(1));
    }
}
