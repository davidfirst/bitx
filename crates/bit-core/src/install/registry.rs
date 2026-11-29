//! npm registries: which registry serves a package (from .npmrc), auth, and tarball download into a
//! content-addressed store verified by the lockfile integrity.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use sha2::{Digest, Sha512};

pub const NPM_REGISTRY: &str = "https://registry.npmjs.org";
pub const BIT_REGISTRY: &str = "https://node-registry.bit.cloud";

/// npm's registry: `BITX_NPM_REGISTRY_URL` when set (for tests: a local registry standing in for npm, so what bitx
/// does when npm lacks a package runs offline), else registry.npmjs.org.
pub fn npm_registry() -> String {
    url_override("BITX_NPM_REGISTRY_URL").unwrap_or_else(|| NPM_REGISTRY.to_string())
}

/// bit.cloud's registry: `BITX_BIT_REGISTRY_URL` when set (for tests: a local stand-in for it), else the `registry`
/// in Bit's global config (legacy's CFG_REGISTRY_URL_KEY, `bit config set registry <url>`: a self-hosted bit.cloud's),
/// else node-registry.bit.cloud.
pub fn bit_registry() -> String {
    url_override("BITX_BIT_REGISTRY_URL").or_else(configured_bit_registry).unwrap_or_else(|| BIT_REGISTRY.to_string())
}

/// The `registry` Bit's global config sets (read once per process)
fn configured_bit_registry() -> Option<String> {
    static CONFIGURED: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    CONFIGURED
        .get_or_init(|| crate::remote::GlobalConfig::load().get("registry").map(|v| v.trim().trim_end_matches('/').to_string()).filter(|v| v.starts_with("http://") || v.starts_with("https://")))
        .clone()
}

fn url_override(var: &str) -> Option<String> {
    std::env::var(var).ok().map(|v| v.trim().trim_end_matches('/').to_string()).filter(|v| !v.is_empty())
}

/// npm's abbreviated metadata, full metadata as the fallback
pub const ABBREVIATED_METADATA: &str = "application/vnd.npm.install-v1+json; q=1.0, application/json; q=0.8";

/// Registry routing from `~/.npmrc` and the workspace `.npmrc`, plus the bit.cloud token.
pub struct Registries {
    default: String,
    scoped: HashMap<String, String>,
    /// "//host/path/" → token
    tokens: HashMap<String, String>,
    bit_token: Option<String>,
    /// scopes bit.cloud's registry didn't answer for (not there, or no answer in time): not asked again
    no_bit: std::sync::Mutex<std::collections::HashSet<String>>,
    /// scopes npm doesn't have that bit.cloud's registry served (legacy installs through it by default:
    /// `installFromBitDevRegistry`): their packages come from it for the rest of the install
    found_on_bit: std::sync::Mutex<HashMap<String, String>>,
    /// versions (name, version) npm doesn't have that bit.cloud's registry serves (a package published to both,
    /// whose newer versions - or snaps - are only on bit.cloud's: legacy, installing through bit.cloud's registry,
    /// gets them): their tarballs come from it
    bit_versions: std::sync::Mutex<std::collections::HashSet<(String, String)>>,
    /// a scoped package npm 404s is looked up on bit.cloud's registry (unless the workspace turns
    /// `installFromBitDevRegistry` off, or an .npmrc routes the scope)
    bit_fallback: bool,
    /// the file remotes' components as packages: asked before any registry
    scopes: super::scope_registry::ScopePackages,
}

impl Registries {
    pub fn load(workspace_root: &Path, bit_token: Option<String>) -> Self {
        let bit_fallback = crate::workspace::Workspace::find(workspace_root)
            .ok()
            .and_then(|ws| ws.config().ok().flatten())
            .map(|c| c["teambit.dependencies/dependency-resolver"]["installFromBitDevRegistry"] != false)
            .unwrap_or(true)
            // BITX_BIT_CLOUD=off: never ask bit.cloud's registry (sandboxed runs, tests that must stay off bit.cloud);
            // a local stand-in for it (BITX_BIT_REGISTRY_URL on loopback) still answers
            && (std::env::var("BITX_BIT_CLOUD").map_or(true, |v| v != "off") || crate::ripple::is_loopback(&bit_registry()));
        let mut r = Registries {
            default: npm_registry(),
            scoped: HashMap::new(),
            tokens: HashMap::new(),
            bit_token,
            found_on_bit: std::sync::Mutex::new(HashMap::new()),
            no_bit: std::sync::Mutex::new(std::collections::HashSet::new()),
            bit_versions: std::sync::Mutex::new(std::collections::HashSet::new()),
            bit_fallback,
            scopes: super::scope_registry::ScopePackages::new(workspace_root),
        };
        let home = crate::platform::home_dir();
        for path in [home.join(".npmrc"), workspace_root.join(".npmrc")] {
            let Ok(src) = fs::read_to_string(&path) else { continue };
            for line in src.lines() {
                let line = line.trim();
                if line.starts_with('#') || line.starts_with(';') {
                    continue;
                }
                let Some((k, v)) = line.split_once('=') else { continue };
                let (k, v) = (k.trim(), v.trim().trim_matches('"'));
                if k == "registry" {
                    r.default = v.trim_end_matches('/').to_string();
                } else if let Some(scope) = k.strip_suffix(":registry") {
                    r.scoped.insert(scope.to_string(), v.trim_end_matches('/').to_string());
                } else if let Some(prefix) = k.strip_suffix(":_authToken") {
                    r.tokens.insert(prefix.trim_end_matches('/').to_string(), v.to_string());
                }
            }
        }
        r
    }

    /// The packages the workspace's file remotes (bare scopes) serve.
    pub fn scope_packages(&self) -> &super::scope_registry::ScopePackages {
        &self.scopes
    }

    pub fn registry_for(&self, name: &str) -> String {
        if let Some(scope) = name.strip_prefix('@').and_then(|n| n.split('/').next()) {
            let scope = format!("@{scope}");
            if let Some(reg) = self.scoped.get(&scope) {
                return reg.clone();
            }
            if let Some(reg) = self.found_on_bit.lock().unwrap().get(&scope) {
                return reg.clone();
            }
        }
        self.default.clone()
    }

    /// bit.cloud's registry, for a scoped package npm (the default) doesn't have: None when the fallback
    /// doesn't apply. Once used, the scope stays routed there.
    pub fn bit_fallback_for(&self, name: &str) -> Option<String> {
        let scope = name.strip_prefix('@').and_then(|n| n.split('/').next())?;
        let scope = format!("@{scope}");
        if !self.bit_fallback || self.default != npm_registry() || self.scoped.contains_key(&scope) || self.found_on_bit.lock().unwrap().contains_key(&scope) {
            return None;
        }
        if self.no_bit.lock().unwrap().contains(&scope) {
            return None;
        }
        // a workspace scope directory remote (`file://`) or scope server (`http://`, a self-hosted scope): its
        // components' packages are not on bit.cloud's registry
        if crate::file_remote::remotes().contains_key(&scope[1..]) || crate::file_remote::http_remotes().contains_key(&scope[1..]) {
            return None;
        }
        Some(bit_registry())
    }

    /// bit.cloud's registry didn't serve this package's scope: the rest of the install doesn't ask it again.
    pub fn bit_missed(&self, name: &str) {
        if let Some(scope) = name.strip_prefix('@').and_then(|n| n.split('/').next()) {
            self.no_bit.lock().unwrap().insert(format!("@{scope}"));
        }
    }

    /// `name@version` comes from bit.cloud's registry (npm doesn't have that version).
    pub fn serve_from_bit(&self, name: &str, version: &str) {
        self.bit_versions.lock().unwrap().insert((name.to_string(), version.to_string()));
    }

    /// The registry `name@version`'s tarball comes from: bit.cloud's for a version only it has, else the package's.
    pub fn registry_for_version(&self, name: &str, version: &str) -> String {
        if self.bit_versions.lock().unwrap().contains(&(name.to_string(), version.to_string())) {
            return bit_registry();
        }
        self.registry_for(name)
    }

    pub fn route_scope_to(&self, name: &str, registry: &str) {
        if let Some(scope) = name.strip_prefix('@').and_then(|n| n.split('/').next()) {
            self.found_on_bit.lock().unwrap().insert(format!("@{scope}"), registry.to_string());
        }
    }

    /// pnpm's `registries` (`default` and scopes, with a trailing slash) and `authHeaderByUri` (`//host/path/` → header).
    pub fn pnpm_config(&self) -> (HashMap<String, String>, HashMap<String, String>) {
        let mut registries: HashMap<String, String> = self.scoped.iter().map(|(s, r)| (s.clone(), format!("{r}/"))).collect();
        // (and the scopes this install found on bit.cloud's registry only)
        for (s, r) in self.found_on_bit.lock().unwrap().iter() {
            registries.entry(s.clone()).or_insert_with(|| format!("{r}/"));
        }
        registries.insert("default".into(), format!("{}/", self.default));
        let mut auth: HashMap<String, String> = HashMap::new();
        for r in registries.values() {
            if let Some(t) = self.token_for(r.trim_end_matches('/')) {
                let uri = format!("{}/", r.trim_start_matches("https:").trim_start_matches("http:").trim_end_matches('/'));
                auth.insert(uri, format!("Bearer {t}"));
            }
        }
        (registries, auth)
    }

    pub fn token_for(&self, registry: &str) -> Option<String> {
        let key = registry.trim_start_matches("https:").trim_start_matches("http:").trim_end_matches('/').to_string();
        if let Some(t) = self.tokens.get(&key) {
            return Some(t.clone());
        }
        if registry.starts_with(&bit_registry()) {
            return self.bit_token.clone();
        }
        None
    }

    /// `{registry}/{name}/-/{unscoped-name}-{version}.tgz`
    pub fn tarball_url(&self, name: &str, version: &str) -> String {
        let unscoped = name.rsplit('/').next().unwrap_or(name);
        format!("{}/{name}/-/{unscoped}-{version}.tgz", self.registry_for_version(name, version))
    }
}

/// How many times a registry request is made before its failure counts (the first try included).
pub const ATTEMPTS: u32 = 4;

/// Whether a registry request's failure is worth another try: no answer in time, a connection refused or cut off,
/// the registry's rate limit (429) or a server error (5xx, an overloaded proxy's 502/503/504) - not an answer that
/// stays the same (404, a refused token).
pub fn transient(err: &str) -> bool {
    if let Some(status) = err.split("HTTP ").nth(1).and_then(|r| r.get(..3)).and_then(|c| c.parse::<u16>().ok()) {
        return status == 408 || status == 429 || status >= 500;
    }
    let e = err.to_lowercase();
    ["timed out", "timeout", "no complete response", "connection", "broke off", "reset", "broken pipe", "unexpected eof", "dns", "lookup", "temporarily", "network", "io error", "tls"]
        .iter()
        .any(|m| e.contains(m))
}

/// The wait before retry `attempt` (1 = the first retry) of a request that failed with `err`: doubling from half a
/// second (a rate limit from two seconds), with up to half of it again at random so concurrent requests don't retry in
/// step, never past 30 s - or the registry's own `Retry-After` when it sent one (also at most 30 s).
pub fn backoff(attempt: u32, err: &str) -> Duration {
    const MAX_MS: u64 = 30_000;
    if let Some(secs) = err.split("retry after ").nth(1).and_then(|r| r.split(|c: char| !c.is_ascii_digit()).next()).and_then(|n| n.parse::<u64>().ok()) {
        return Duration::from_millis((secs * 1000).min(MAX_MS));
    }
    let base: u64 = if err.contains("HTTP 429") { 2000 } else { 500 };
    let ms = base.saturating_mul(1u64 << attempt.saturating_sub(1).min(10)).min(MAX_MS);
    let jitter = (uuid::Uuid::new_v4().as_u128() as u64) % (ms / 2 + 1);
    Duration::from_millis((ms + jitter).min(MAX_MS))
}

/// ` (retry after N s)` when the registry said when to come back (`Retry-After` in seconds), else nothing.
fn retry_after_note<B>(resp: &ureq::http::Response<B>) -> String {
    resp.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<u64>().ok()).map(|s| format!(" (retry after {s} s)")).unwrap_or_default()
}

/// `~/.bitx/store/v1/<sha512-hex>/` holds an extracted package (the tarball's `package/` contents).
pub struct Store {
    pub root: PathBuf,
}

impl Store {
    pub fn open() -> Result<Self> {
        let base = std::env::var_os("BITX_STORE").map(PathBuf::from).unwrap_or_else(|| {
            crate::platform::home_dir().join(".bitx").join("store")
        });
        let root = base.join("v1");
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    pub fn path_for(&self, integrity: &str) -> Result<PathBuf> {
        let (algo, hex) = integrity_digest(integrity)?;
        Ok(self.root.join(algo).join(&hex[..2]).join(&hex[2..]))
    }

    pub fn has(&self, integrity: &str) -> bool {
        self.path_for(integrity).map(|p| p.join(".complete").exists()).unwrap_or(false)
    }

    /// [`Store::has`], and the entry recorded as used now when it is: its `.complete` marker's modification time,
    /// rewritten when it's a day old (one stat per package, a write at most once a day) - what store pruning
    /// (`install::prune`) reads as the last time an install used the package.
    pub fn has_and_mark(&self, integrity: &str) -> bool {
        let Ok(marker) = self.path_for(integrity).map(|p| p.join(".complete")) else { return false };
        let Ok(meta) = fs::metadata(&marker) else { return false };
        if meta.modified().ok().and_then(|t| t.elapsed().ok()).is_none_or(|a| a > Duration::from_secs(24 * 60 * 60)) {
            if let Ok(f) = fs::OpenOptions::new().write(true).open(&marker) {
                let _ = f.set_modified(std::time::SystemTime::now());
            }
        }
        true
    }
}

/// `sha512-<base64>` (preferred) or `sha1-<base64>` → (algorithm, hex digest).
pub fn integrity_digest(integrity: &str) -> Result<(&'static str, String)> {
    let parts: Vec<&str> = integrity.split_whitespace().collect();
    let (algo, b64) = if let Some(b) = parts.iter().find_map(|i| i.strip_prefix("sha512-")) {
        ("sha512", b)
    } else if let Some(b) = parts.iter().find_map(|i| i.strip_prefix("sha1-")) {
        ("sha1", b)
    } else {
        bail!("unsupported integrity \"{integrity}\"");
    };
    let raw = base64::engine::general_purpose::STANDARD.decode(b64).context("decoding integrity")?;
    Ok((algo, raw.iter().map(|b| format!("{b:02x}")).collect()))
}

pub struct Downloader {
    agent: ureq::Agent,
}

impl Downloader {
    pub fn new() -> Self {
        // every phase bounded: a registry that stalls mid-response (seen on a body read that never ended) must fail
        // the request, not hang the install
        let agent: ureq::Agent = crate::platform::http_config()
            .timeout_global(Some(Duration::from_secs(300)))
            .timeout_connect(Some(Duration::from_secs(20)))
            .timeout_recv_response(Some(Duration::from_secs(60)))
            .timeout_recv_body(Some(Duration::from_secs(180)))
            .http_status_as_error(false)
            .build()
            .into();
        Self { agent }
    }

    /// Download, verify against `integrity`, extract into the store. Returns the downloaded byte count.
    /// Returns the downloaded byte count, and the registry's integrity when the recorded one matched no
    /// tarball and the registry's own did (the package is then stored under the registry's integrity).
    pub fn fetch_into_store(
        &self,
        regs: &Registries,
        store: &Store,
        name: &str,
        version: &str,
        integrity: &str,
        accept_published: bool,
    ) -> Result<(usize, Option<String>)> {
        // a file remote's component: the tarball its scope stores, never downloaded
        if let Some(packed) = regs.scope_packages().tarball(name, version)? {
            verify(&packed.bytes, integrity)?;
            extract(&packed.bytes, &store.path_for(integrity)?)?;
            return Ok((packed.bytes.len(), None));
        }
        let registry = regs.registry_for_version(name, version);
        let integrity_failed = |e: &anyhow::Error| format!("{e:#}").contains("integrity check failed");
        let not_found = |e: &anyhow::Error| format!("{e:#}").contains("HTTP 404");
        let first = match self.fetch_from(regs, store, &registry, &regs.tarball_url(name, version), integrity) {
            // the same version can be a different tarball on a scoped registry than on npm (bit.cloud
            // repacks @teambit packages published to npm too); the recorded integrity says which one: npm's
            Err(e) if registry != npm_registry() && integrity_failed(&e) => {
                let unscoped = name.rsplit('/').next().unwrap_or(name);
                let npm = npm_registry();
                let npm_url = format!("{npm}/{name}/-/{unscoped}-{version}.tgz");
                self.fetch_from(regs, store, &npm, &npm_url, integrity)
                    .map_err(|npm_err| anyhow!("{e:#} (from {registry}); npm: {npm_err:#}"))
            }
            // ...and the other way: a lockfile legacy Bit wrote records bit.cloud's tarball (legacy installs through
            // bit.cloud's registry by default), not npm's of the same version (@pnpm/network.ca-file@1.0.2, published
            // by Bit, has a different tarball on each) - or a version npm doesn't have at all, only bit.cloud's
            // registry (resolved there by an earlier install: bit.lock records the version, not where it came from)
            Err(e) if registry == npm_registry() && (integrity_failed(&e) || not_found(&e)) && regs.bit_fallback_for(name).is_some() => {
                let unscoped = name.rsplit('/').next().unwrap_or(name);
                let bit = bit_registry();
                let bit_url = format!("{bit}/{name}/-/{unscoped}-{version}.tgz");
                self.fetch_from(regs, store, &bit, &bit_url, integrity).map_err(|bit_err| anyhow!("{e:#}; {bit}: {bit_err:#}"))
            }
            r => r,
        };
        // a tarball not at the conventional name: the registry keeps a version's key normalized but its file as
        // published (esprima-fb's `3001.1.0-dev-harmony-fb` is `esprima-fb-3001.0001.0000-dev-harmony-fb.tgz`) -
        // the packument's dist.tarball says where, on the same registry
        let first = match first {
            Err(e) if not_found(&e) => match self.dist_tarball(regs, &registry, name, version).filter(|u| *u != regs.tarball_url(name, version)) {
                Some(url) => self.fetch_from(regs, store, &registry, &url, integrity).map_err(|t| anyhow!("{e:#}; {url}: {t:#}")),
                None => Err(e),
            },
            r => r,
        };
        match first {
            Ok(n) => Ok((n, None)),
            // a recorded integrity no registry serves (recorded from a mirror): the registry's published
            // dist.integrity, only when asked to accept it (it's then recorded in bit.lock, for review)
            Err(e) if integrity_failed(&e) => {
                let published = self.dist_integrity(regs, name, version).map_err(|m| anyhow!("{e:#}; registry metadata: {m:#}"))?;
                if published == integrity {
                    return Err(e);
                }
                if !accept_published {
                    return Err(anyhow!(
                        "{e:#}: the recorded integrity matches no tarball the registry serves; the registry publishes {published}. \
                         bitx install --accept-registry-integrity accepts it and records it in bit.lock"
                    ));
                }
                let n = self
                    .fetch_from(regs, store, &registry, &regs.tarball_url(name, version), &published)
                    .map_err(|r| anyhow!("{e:#}; against the registry's integrity: {r:#}"))?;
                Ok((n, Some(published)))
            }
            Err(e) => Err(e),
        }
    }

/// A version's `dist.tarball` from its packument, when it's on `registry` itself (never another host: the token
    /// sent is that registry's)
    fn dist_tarball(&self, regs: &Registries, registry: &str, name: &str, version: &str) -> Option<String> {
        let url = format!("{registry}/{}", name.replacen('/', "%2F", 1));
        let v = self.get_json(regs, registry, &url).ok()?;
        v["versions"][version]["dist"]["tarball"].as_str().filter(|t| t.starts_with(registry)).map(String::from)
    }

    fn fetch_from(&self, regs: &Registries, store: &Store, registry: &str, url: &str, integrity: &str) -> Result<usize> {
        let url = url.to_string();
        let registry = registry.to_string();
        let mut last: Option<anyhow::Error> = None;
        for attempt in 0..ATTEMPTS {
            if let Some(e) = &last {
                std::thread::sleep(backoff(attempt, &format!("{e:#}")));
            }
            let mut req = self.agent.get(&url).header("user-agent", concat!("bitx/", env!("CARGO_PKG_VERSION")));
            if let Some(t) = regs.token_for(&registry) {
                req = req.header("Authorization", &format!("Bearer {t}"));
            }
            match req.call() {
                Ok(mut resp) if resp.status().is_success() => {
                    let mut bytes = Vec::new();
                    // a body cut off part-way (a connection reset, a stalled read) is tried again, like no answer
                    if let Err(e) = resp.body_mut().with_config().limit(2 * 1024 * 1024 * 1024).reader().read_to_end(&mut bytes) {
                        last = Some(anyhow!("{url}: the download broke off after {} bytes: {e}", bytes.len()));
                        continue;
                    }
                    // the caller names the package
                    verify(&bytes, integrity)?;
                    extract(&bytes, &store.path_for(integrity)?)?;
                    return Ok(bytes.len());
                }
                Ok(resp) => {
                    let e = anyhow!("{url} responded with HTTP {}{}", resp.status(), retry_after_note(&resp));
                    // (a 404, a refused token: the same answer next time)
                    if !transient(&format!("{e:#}")) {
                        return Err(e);
                    }
                    last = Some(e);
                }
                Err(e) => last = Some(anyhow!("{url}: {e}")),
            }
        }
        Err(last.unwrap())
    }
}

impl Downloader {
    /// GET registry JSON (abbreviated metadata when the registry supports it), with the registry's token.
    /// `get_json_as`, given at most 120 s on a detached thread: a connection that stalls mid-response (a body read
    /// seen blocked for half an hour despite the client's timeouts) becomes an error instead of hanging the install.
    pub fn get_json_deadline(&self, regs: &Registries, registry: &str, url: &str, accept: &str) -> Result<serde_json::Value> {
        self.get_json_within(regs, registry, url, accept, Duration::from_secs(120))
    }

    /// `get_json_deadline` with its own limit.
    pub fn get_json_within(&self, regs: &Registries, registry: &str, url: &str, accept: &str, limit: Duration) -> Result<serde_json::Value> {
        self.fetch_within(regs, registry, url, accept, limit, false)
    }

    /// A package's registry metadata, read straight into what an install uses (`SlimPackument`): a full document
    /// (every version's readme, description, maintainers: tens of MB for a popular package) never sits in memory as
    /// JSON - 3,500 of them took a cold install of Bit's runtime to 6.5 GB, and an 8 GB CI runner down with it
    pub fn get_packument_deadline(&self, regs: &Registries, registry: &str, url: &str, accept: &str) -> Result<serde_json::Value> {
        self.fetch_within(regs, registry, url, accept, Duration::from_secs(120), true)
    }

    fn fetch_within(&self, regs: &Registries, registry: &str, url: &str, accept: &str, limit: Duration, slim: bool) -> Result<serde_json::Value> {
        let agent = self.agent.clone();
        let token = regs.token_for(registry);
        let (url_s, accept_s) = (url.to_string(), accept.to_string());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(if slim { Self::fetch_packument(&agent, token.as_deref(), &url_s, &accept_s) } else { Self::fetch_json(&agent, token.as_deref(), &url_s, &accept_s) });
        });
        rx.recv_timeout(limit).unwrap_or_else(|_| Err(anyhow!("{url}: no complete response within {} s", limit.as_secs())))
    }

    fn fetch_packument(agent: &ureq::Agent, token: Option<&str>, url: &str, accept: &str) -> Result<serde_json::Value> {
        let mut req = agent.get(url).header("user-agent", concat!("bitx/", env!("CARGO_PKG_VERSION"))).header("accept", accept);
        if let Some(t) = token {
            req = req.header("Authorization", &format!("Bearer {t}"));
        }
        let mut resp = req.call().with_context(|| format!("fetching {url}"))?;
        if !resp.status().is_success() {
            bail!("{url} responded with HTTP {}{}", resp.status(), retry_after_note(&resp));
        }
        let reader = std::io::BufReader::new(resp.body_mut().with_config().limit(256 * 1024 * 1024).reader());
        let slim: SlimPackument = serde_json::from_reader(reader).with_context(|| format!("reading {url}"))?;
        Ok(serde_json::to_value(slim)?)
    }

    fn fetch_json(agent: &ureq::Agent, token: Option<&str>, url: &str, accept: &str) -> Result<serde_json::Value> {
        let mut req = agent.get(url).header("user-agent", concat!("bitx/", env!("CARGO_PKG_VERSION"))).header("accept", accept);
        if let Some(t) = token {
            req = req.header("Authorization", &format!("Bearer {t}"));
        }
        let mut resp = req.call().with_context(|| format!("fetching {url}"))?;
        if !resp.status().is_success() {
            bail!("{url} responded with HTTP {}{}", resp.status(), retry_after_note(&resp));
        }
        Ok(resp.body_mut().with_config().limit(256 * 1024 * 1024).read_json()?)
    }

    pub fn get_json(&self, regs: &Registries, registry: &str, url: &str) -> Result<serde_json::Value> {
        self.get_json_as(regs, registry, url, "application/vnd.npm.install-v1+json; q=1.0, application/json; q=0.8")
    }

    /// GET registry JSON with an explicit `accept` (full metadata carries publish times).
    pub fn get_json_as(&self, regs: &Registries, registry: &str, url: &str, accept: &str) -> Result<serde_json::Value> {
        let mut req = self
            .agent
            .get(url)
            .header("user-agent", concat!("bitx/", env!("CARGO_PKG_VERSION")))
            .header("accept", accept);
        if let Some(t) = regs.token_for(registry) {
            req = req.header("Authorization", &format!("Bearer {t}"));
        }
        let mut resp = req.call().with_context(|| format!("fetching {url}"))?;
        if !resp.status().is_success() {
            bail!("{url} responded with HTTP {}{}", resp.status(), retry_after_note(&resp));
        }
        Ok(resp.body_mut().with_config().limit(256 * 1024 * 1024).read_json()?)
    }

    /// The registry's `dist.integrity` for `name@version` (for graph entries recorded without one).
    pub fn dist_integrity(&self, regs: &Registries, name: &str, version: &str) -> Result<String> {
        if let Some(i) = regs.scope_packages().integrity(name, version)? {
            return Ok(i);
        }
        // a published version's integrity never changes: one looked up before, whose tarball the store holds, is
        // known without the registry (an install from dependency graphs - bitx sign - works offline on a warm store)
        let cache = crate::platform::bitx_dir().join("cache").join("integrity").join(crate::hash::sha1_hex(format!("{name}@{version}").as_bytes()));
        if let Some(i) = std::fs::read_to_string(&cache).ok().map(|s| s.trim().to_string()).filter(|i| Store::open().is_ok_and(|st| st.has(i))) {
            return Ok(i);
        }
        let i = self.dist_integrity_uncached(regs, name, version)?;
        if std::fs::create_dir_all(cache.parent().unwrap()).is_ok() {
            let _ = std::fs::write(&cache, &i);
        }
        Ok(i)
    }

    fn dist_integrity_uncached(&self, regs: &Registries, name: &str, version: &str) -> Result<String> {
        let registry = regs.registry_for_version(name, version);
        let url = format!("{registry}/{}", name.replacen('/', "%2F", 1));
        let mut v = self.get_json(regs, &registry, &url).with_context(|| format!("fetching metadata of {name}"))?;
        // a version npm doesn't have: bit.cloud's registry's, when it has it (as legacy, installing through it, finds it)
        let mut registry = registry;
        if v["versions"][version].is_null() && registry == npm_registry() {
            if let Some(bit) = regs.bit_fallback_for(name) {
                let bit_url = format!("{bit}/{}", name.replacen('/', "%2F", 1));
                if let Ok(b) = self.get_json_within(regs, &bit, &bit_url, ABBREVIATED_METADATA, Duration::from_secs(15)) {
                    if !b["versions"][version].is_null() {
                        regs.serve_from_bit(name, version);
                        v = b;
                        registry = bit;
                    }
                }
            }
        }
        let dist = &v["versions"][version]["dist"];
        dist["integrity"]
            .as_str()
            .map(String::from)
            .or_else(|| dist["shasum"].as_str().map(|s| {
                let bytes: Vec<u8> = (0..s.len()).step_by(2).filter_map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect();
                format!("sha1-{}", base64::engine::general_purpose::STANDARD.encode(bytes))
            }))
            .ok_or_else(|| match v["dist-tags"]["latest"].as_str() {
                // the component's version is tagged, but its package isn't on the registry (yet)
                Some(latest) => anyhow!("{name}@{version} isn't published on {registry} (its latest there is {latest})"),
                None => anyhow!("{name}@{version} was not found in {registry}"),
            })
    }
}

impl Default for Downloader {
    fn default() -> Self {
        Self::new()
    }
}

fn verify(bytes: &[u8], integrity: &str) -> Result<()> {
    let (algo, expected) = integrity_digest(integrity)?;
    let got: String = match algo {
        "sha512" => Sha512::digest(bytes).iter().map(|b| format!("{b:02x}")).collect(),
        _ => crate::hash::sha1_hex(bytes),
    };
    if got != expected {
        bail!("integrity check failed (expected {algo} {}…, got {}…, {} bytes)", &expected[..12.min(expected.len())], &got[..12.min(got.len())], bytes.len());
    }
    Ok(())
}

/// Extract a .tgz into `dest`, stripping the top-level directory (usually `package/`).
fn extract(tgz: &[u8], dest: &Path) -> Result<()> {
    let tmp = dest.with_extension(format!("tmp{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir_all(&tmp)?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(tgz));
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_path_buf();
        let mut comps = path.components();
        comps.next(); // top-level dir
        let rel: PathBuf = comps.collect();
        if rel.as_os_str().is_empty() || rel.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
            continue;
        }
        let out = tmp.join(&rel);
        match entry.header().entry_type() {
            tar::EntryType::Directory => fs::create_dir_all(&out)?,
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                if let Some(p) = out.parent() {
                    fs::create_dir_all(p)?;
                }
                let mut buf = Vec::with_capacity(entry.size() as usize);
                entry.read_to_end(&mut buf)?;
                fs::write(&out, buf)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = entry.header().mode().unwrap_or(0o644);
                    let mode = if mode & 0o111 != 0 { 0o755 } else { 0o644 };
                    fs::set_permissions(&out, fs::Permissions::from_mode(mode))?;
                }
            }
            _ => {}
        }
    }
    fs::write(tmp.join(".complete"), b"")?;
    if let Some(p) = dest.parent() {
        fs::create_dir_all(p)?;
    }
    if fs::rename(&tmp, dest).is_err() {
        // another process won the race; keep theirs
        let _ = fs::remove_dir_all(&tmp);
    }
    Ok(())
}

/// What an install reads of a package's registry metadata; serde skips every other field while reading, so it's
/// never held (see `Downloader::get_packument_deadline`)
#[derive(serde::Deserialize, serde::Serialize)]
struct SlimPackument {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<serde_json::Value>,
    #[serde(default, rename = "dist-tags", skip_serializing_if = "Option::is_none")]
    dist_tags: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    time: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    modified: Option<serde_json::Value>,
    #[serde(default)]
    versions: std::collections::BTreeMap<String, SlimVersion>,
}

/// A version's manifest, as much as the install reads of it
#[derive(serde::Deserialize, serde::Serialize)]
struct SlimVersion {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dependencies: Option<serde_json::Value>,
    #[serde(default, rename = "optionalDependencies", skip_serializing_if = "Option::is_none")]
    optional_dependencies: Option<serde_json::Value>,
    #[serde(default, rename = "peerDependencies", skip_serializing_if = "Option::is_none")]
    peer_dependencies: Option<serde_json::Value>,
    #[serde(default, rename = "peerDependenciesMeta", skip_serializing_if = "Option::is_none")]
    peer_dependencies_meta: Option<serde_json::Value>,
    #[serde(default, rename = "bundleDependencies", skip_serializing_if = "Option::is_none")]
    bundle_dependencies: Option<serde_json::Value>,
    #[serde(default, rename = "bundledDependencies", skip_serializing_if = "Option::is_none")]
    bundled_dependencies: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bin: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    directories: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dist: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    os: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cpu: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    libc: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    engines: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scripts: Option<LifecycleScripts>,
    #[serde(default, rename = "hasInstallScript", skip_serializing_if = "Option::is_none")]
    has_install_script: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    deprecated: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gypfile: Option<serde_json::Value>,
    #[serde(default, rename = "_hasShrinkwrap", skip_serializing_if = "Option::is_none")]
    has_shrinkwrap: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    license: Option<serde_json::Value>,
}

/// The lifecycle scripts an install runs (a manifest's other scripts aren't read)
#[derive(serde::Deserialize, serde::Serialize)]
struct LifecycleScripts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preinstall: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    install: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    postinstall: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prepare: Option<serde_json::Value>,
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    /// What a registry request is tried again for: no answer, a cut-off download, a rate limit, a server error - not
    /// a 404 or a refused token.
    #[test]
    fn transient_failures() {
        for e in [
            "https://registry.npmjs.org/x responded with HTTP 503",
            "https://registry.npmjs.org/x responded with HTTP 429 (retry after 3 s)",
            "https://registry.npmjs.org/x responded with HTTP 502",
            "https://registry.npmjs.org/x: no complete response within 120 s",
            "https://registry.npmjs.org/x: timeout: global",
            "https://registry.npmjs.org/x.tgz: the download broke off after 1024 bytes: connection reset by peer",
            "fetching https://registry.npmjs.org/x: io: Connection refused",
        ] {
            assert!(transient(e), "{e}");
        }
        for e in ["https://registry.npmjs.org/x responded with HTTP 404", "https://node-registry.bit.cloud/x responded with HTTP 401", "integrity check failed (expected sha512 …)"] {
            assert!(!transient(e), "{e}");
        }
    }

    /// Doubling waits with jitter, a rate limit's longer, the registry's Retry-After when it sent one - all capped.
    #[test]
    fn backoff_grows_and_is_capped() {
        let ms = |a, e| backoff(a, e).as_millis() as u64;
        let e = "x responded with HTTP 503";
        assert!((500..=750).contains(&ms(1, e)), "{}", ms(1, e));
        assert!((1000..=1500).contains(&ms(2, e)));
        assert!((4000..=6000).contains(&ms(4, e)));
        assert!(ms(20, e) <= 30_000);
        assert!(ms(1, "x responded with HTTP 429") >= 2000);
        assert_eq!(ms(1, "x responded with HTTP 429 (retry after 7 s)"), 7000);
        assert_eq!(ms(1, "x responded with HTTP 503 (retry after 600 s)"), 30_000);
    }

    /// A version npm doesn't have that bit.cloud's registry serves: its tarball comes from bit.cloud's registry, the
    /// package's other versions from npm; the bit.cloud token goes to bit.cloud's registry only.
    #[test]
    fn a_bit_only_version_comes_from_bit_cloud() {
        let dir = std::env::temp_dir().join(format!("bitx-regs-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        // (no .npmrc read: the routing as it is without one)
        let regs = Registries {
            default: npm_registry(),
            scoped: HashMap::new(),
            tokens: HashMap::new(),
            bit_token: Some("test-token".into()),
            no_bit: Default::default(),
            found_on_bit: Default::default(),
            bit_versions: Default::default(),
            bit_fallback: true,
            scopes: super::super::scope_registry::ScopePackages::new(&dir),
        };
        let name = "@teambit/mdx.ui.mdx-scope-context";
        regs.serve_from_bit(name, "1.1.1");
        assert_eq!(regs.tarball_url(name, "1.1.1"), format!("{}/{name}/-/mdx.ui.mdx-scope-context-1.1.1.tgz", bit_registry()));
        assert_eq!(regs.tarball_url(name, "1.0.7"), format!("{}/{name}/-/mdx.ui.mdx-scope-context-1.0.7.tgz", npm_registry()));
        assert_eq!(regs.registry_for(name), npm_registry(), "the package's other versions stay npm's");
        assert!(regs.token_for(&bit_registry()).is_some_and(|t| t == "test-token"));
        assert!(regs.token_for(&npm_registry()).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
