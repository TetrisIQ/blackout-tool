//! Command line interface: `kit list | show | profiles | plan | download | install | uninstall | verify | status | net`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use serde::Serialize;

use crate::catalog::Catalog;
use crate::catalog::http::{CachedHttp, Http, UreqHttp};
use crate::catalog::manifest::Manifest;
use crate::catalog::resolve::{LiveResolver, Resolved, Resolver};
use crate::datadir;
use crate::diskspace::{FreeSpace, Statvfs};
use crate::download::{
    self, Options as DownloadOptions, Outcome as DownloadOutcome, Progress, RangeSource, RateLimiter, Target,
    UreqRange,
};
use crate::install::reconcile::{ensure_tools, verify_service};
use crate::install::runner::{CommandRunner, RealRunner};
use crate::install::state::{Record, State, StateGuard};
use crate::install::{self, Ctx, DEFAULT_PORT, InstallInput, Paths, installer_for, portal, tools};
use crate::plan::{self, Selection, format_bytes, margin_for};

/// How long cached Kiwix catalog responses count as fresh.
const CACHE_TTL: Duration = Duration::from_secs(24 * 3600);

#[derive(Debug, Parser)]
#[command(
    name = "kit",
    version = crate::selfupdate::VERSION,
    about = "Emergency offline kit: pick, size and install offline content"
)]
pub struct Cli {
    /// Use this catalog directory alone (default: the catalogs added with `kit catalog`)
    #[arg(long, global = true, env = "KIT_CATALOG")]
    pub catalog: Option<PathBuf>,

    /// Never use the network; rely on cached catalog data only
    #[arg(long, global = true)]
    pub offline: bool,

    /// Where Kiwix catalog responses are cached (default: $XDG_CACHE_HOME/kit)
    #[arg(long, global = true, env = "KIT_CACHE_DIR")]
    pub cache_dir: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// List available packages
    List {
        /// Only show this category
        #[arg(long)]
        category: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Show one package, including live size and checksum for Kiwix content
    Show {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// List install profiles
    Profiles {
        #[arg(long)]
        json: bool,
    },
    /// Compute total size for a profile or selection and check free disk space
    Plan(PlanArgs),
    /// Download (and verify) the packages of a profile or selection; re-run to resume
    Download(DownloadArgs),
    /// Download if needed, then install: library, content server, landing page
    Install(InstallArgs),
    /// Crawl a website into a local ZIM (an offline copy, like the Wayback Machine) and install it
    Archive(ArchiveArgs),
    /// Remove installed packages (the downloaded files are kept unless --purge)
    Uninstall(UninstallArgs),
    /// Check installed packages and the content server
    Verify(VerifyArgs),
    /// Show what is installed and whether the server runs
    Status(StatusArgs),
    /// Show this machine's memory and graphics card and the local model that fits it
    Hw {
        #[arg(long)]
        json: bool,
    },
    /// Show or change where kit keeps its data (e.g. an external disk)
    DataDir(DataDirArgs),
    /// Catalog repositories: add, remove, update, order and check them
    Catalog(crate::cli_catalog::CatalogArgs),
    /// Offline maps: the street and place search index
    Maps(MapsArgs),
    /// "Did you mean ...?" for the search: an optional word index per ZIM, in levels of effort
    Spell(crate::cli_spell::SpellArgs),
    /// Program updates: look for a newer kit on GitHub, install it, pick stable or beta releases
    SelfUpdate(crate::cli_update::SelfUpdateArgs),
    /// Local HTTPS for kit.local and the services (CA, Caddy, hosts); every step is reversible
    Net(crate::cli_net::NetArgs),
}

#[derive(Debug, Args)]
#[command(group(clap::ArgGroup::new("what").required(true).args(["profile", "select"])))]
pub struct PlanArgs {
    /// Profile id (see `kit profiles`)
    #[arg(long)]
    pub profile: Option<String>,

    /// Custom selection: comma-separated package ids
    #[arg(long, value_delimiter = ',')]
    pub select: Vec<String>,

    /// Where content will be stored (default: $XDG_DATA_HOME/kit)
    #[arg(long)]
    pub data_dir: Option<PathBuf>,

    #[arg(long)]
    pub json: bool,
}

/// Flags shared by `download` and `install`.
#[derive(Debug, Args)]
pub struct Tuning {
    /// Parallel connections per file
    #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u64).range(1..=64))]
    pub jobs: u64,

    /// Bandwidth limit in bytes per second; suffixes k, M, G (decimal), e.g. 5M
    #[arg(long, value_parser = parse_rate)]
    pub limit_rate: Option<u64>,

    /// Chunk size in bytes (advanced; a resumed download keeps the size it started with)
    #[arg(long, default_value_t = download::DEFAULT_CHUNK_SIZE, value_parser = clap::value_parser!(u64).range(1..))]
    pub chunk_size: u64,

    /// Attempts per chunk before giving up
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..))]
    pub retries: u32,
}

#[derive(Debug, Args)]
#[command(group(clap::ArgGroup::new("what").required(true).args(["profile", "select"])))]
pub struct DownloadArgs {
    /// Profile id (see `kit profiles`)
    #[arg(long)]
    pub profile: Option<String>,

    /// Custom selection: comma-separated package ids
    #[arg(long, value_delimiter = ',')]
    pub select: Vec<String>,

    /// Where content will be stored (default: $XDG_DATA_HOME/kit)
    #[arg(long, env = "KIT_DATA_DIR")]
    pub data_dir: Option<PathBuf>,

    #[command(flatten)]
    pub tuning: Tuning,
}

#[derive(Debug, Args)]
#[command(group(clap::ArgGroup::new("what").required(true).args(["profile", "select"])))]
pub struct InstallArgs {
    /// Profile id (see `kit profiles`)
    #[arg(long)]
    pub profile: Option<String>,

    /// Custom selection: comma-separated package ids
    #[arg(long, value_delimiter = ',')]
    pub select: Vec<String>,

    /// Where content will be stored (default: $XDG_DATA_HOME/kit)
    #[arg(long, env = "KIT_DATA_DIR")]
    pub data_dir: Option<PathBuf>,

    /// Port of the local content server on 127.0.0.1 (default: 6589, or the one used before)
    #[arg(long, value_parser = clap::value_parser!(u16).range(1024..))]
    pub port: Option<u16>,

    /// Install what is already downloaded; fetch nothing
    #[arg(long)]
    pub no_download: bool,

    /// Show what would be done without changing anything
    #[arg(long)]
    pub dry_run: bool,

    #[command(flatten)]
    pub tuning: Tuning,
}

#[derive(Debug, Args)]
pub struct ArchiveArgs {
    /// Start page; only pages below this address are crawled (e.g. https://example.org/library/)
    pub url: String,

    /// Package id, `[a-z0-9][a-z0-9_-]*`; remove it later with `kit uninstall <id>`
    #[arg(long)]
    pub id: String,

    /// Title shown in the library (default: the id)
    #[arg(long)]
    pub name: Option<String>,

    #[arg(long, default_value = "Offline copy of a website")]
    pub description: String,

    /// License of the content (SPDX id, or e.g. "personal copy"); required
    #[arg(long)]
    pub license: String,

    /// Parallel browser tabs
    #[arg(long, default_value_t = 2)]
    pub workers: u32,

    /// Stop after this many pages (try 50 first to check the result)
    #[arg(long)]
    pub page_limit: Option<u32>,

    /// Skip URLs matching this regex; repeatable
    #[arg(long)]
    pub exclude: Vec<String>,

    /// Page-load condition for the crawler: `load` for JavaScript-heavy sites
    #[arg(long, default_value = "domcontentloaded")]
    pub wait_until: String,

    /// zimit container image
    #[arg(long, default_value = crate::archive::DEFAULT_IMAGE)]
    pub image: String,

    #[arg(long, env = "KIT_DATA_DIR")]
    pub data_dir: Option<PathBuf>,

    #[arg(long, value_parser = clap::value_parser!(u16).range(1024..))]
    pub port: Option<u16>,
}

#[derive(Debug, Args)]
pub struct MapsArgs {
    #[command(subcommand)]
    pub action: MapsAction,
}

#[derive(Debug, Subcommand)]
pub enum MapsAction {
    /// Build the street and place search of installed maps (`kit install` does this by itself;
    /// use it to repeat it after an interruption or with --force)
    Index {
        /// Map package ids (default: every installed map)
        ids: Vec<String>,
        /// Rebuild even if the index belongs to this very map file
        #[arg(long)]
        force: bool,
        #[arg(long, env = "KIT_DATA_DIR")]
        data_dir: Option<PathBuf>,
    },
}

#[derive(Debug, Args)]
pub struct UninstallArgs {
    /// Package ids
    #[arg(required = true, num_args = 1..)]
    pub ids: Vec<String>,

    /// Also delete the downloaded files
    #[arg(long)]
    pub purge: bool,

    #[arg(long, env = "KIT_DATA_DIR")]
    pub data_dir: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct VerifyArgs {
    /// Package ids (default: all installed)
    pub ids: Vec<String>,

    /// Also re-hash the files (slow for large ZIMs)
    #[arg(long)]
    pub deep: bool,

    #[arg(long, env = "KIT_DATA_DIR")]
    pub data_dir: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct DataDirArgs {
    #[command(subcommand)]
    pub action: Option<DataDirAction>,
}

#[derive(Debug, Subcommand)]
pub enum DataDirAction {
    /// Where the data is, how much it takes, and how much is free there (the default)
    Show {
        #[arg(long, env = "KIT_DATA_DIR")]
        data_dir: Option<PathBuf>,
    },
    /// Use another place from now on, e.g. an external disk
    Set {
        /// New location: an empty or new directory, absolute, without spaces or special characters
        path: PathBuf,
        /// Move what is installed there too (stops the services for the time it takes)
        #[arg(long = "move")]
        move_data: bool,
        /// Port of the content server (only used when the services are restarted after a move)
        #[arg(long)]
        port: Option<u16>,
        #[arg(long, env = "KIT_DATA_DIR")]
        data_dir: Option<PathBuf>,
    },
    /// Go back to the default place ($XDG_DATA_HOME/kit); data is not moved
    Reset,
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    #[arg(long, env = "KIT_DATA_DIR")]
    pub data_dir: Option<PathBuf>,
}

fn parse_rate(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let (digits, factor) = match s.chars().last() {
        Some('k' | 'K') => (&s[..s.len() - 1], 1_000),
        Some('m' | 'M') => (&s[..s.len() - 1], 1_000_000),
        Some('g' | 'G') => (&s[..s.len() - 1], 1_000_000_000),
        _ => (s, 1),
    };
    let n: u64 = digits
        .parse()
        .map_err(|_| format!("{s:?} is not a rate like 500k, 5M or 1048576"))?;
    n.checked_mul(factor)
        .filter(|r| *r > 0)
        .ok_or_else(|| "rate must be between 1 and 2^64 bytes per second".to_string())
}

/// Network and disk access, injectable for tests.
pub struct Env<'a> {
    pub http: &'a dyn Http,
    pub space: &'a dyn FreeSpace,
    pub ranges: &'a dyn RangeSource,
    pub runner: &'a dyn CommandRunner,
    /// Asks the running content server what it serves (`kit verify`).
    pub probe: &'a dyn Http,
    /// Directory for systemd user units.
    pub unit_dir: PathBuf,
    /// Directory for Podman Quadlet files.
    pub quadlet_dir: PathBuf,
    /// Where to look for `kiwix-serve`, `systemctl`, ...
    pub search_path: Vec<PathBuf>,
    pub user: Option<String>,
    /// How long to wait for the service to start.
    pub start_wait: Duration,
    /// Verify that the port is free before starting the service.
    pub check_port: bool,
    /// Runs commands as root (through `sudo`); only used by `kit net`.
    pub root: &'a dyn CommandRunner,
    pub needs_sudo: bool,
    pub home: PathBuf,
    pub hosts_path: PathBuf,
    /// Where kit keeps its own settings (`~/.config/kit`).
    pub config_dir: PathBuf,
}

/// What a successful command wants the process exit code to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    /// `kit plan` / `download` / `install` refused: not enough free disk space.
    InsufficientSpace,
    /// `kit verify` found a problem.
    ChecksFailed,
}

impl Outcome {
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::InsufficientSpace => 3,
            Self::ChecksFailed => 1,
        }
    }
}

pub fn run(cli: &Cli, out: &mut dyn Write) -> Result<Outcome> {
    let cache_dir = match &cli.cache_dir {
        Some(d) => d.clone(),
        None => xdg_dir("XDG_CACHE_HOME", ".cache")?,
    };
    let http = CachedHttp::new(UreqHttp::default(), cache_dir, CACHE_TTL, cli.offline);
    let (jobs, rate) = match &cli.command {
        Command::Download(a) => (a.tuning.jobs as usize, a.tuning.limit_rate),
        Command::Install(a) => (a.tuning.jobs as usize, a.tuning.limit_rate),
        _ => (1, None),
    };
    let ranges = UreqRange::new(Arc::new(RateLimiter::new(rate)), jobs);
    run_with(
        cli,
        out,
        &Env {
            http: &http,
            space: &Statvfs,
            ranges: &ranges,
            runner: &RealRunner,
            probe: &UreqHttp::default(),
            unit_dir: unit_dir()?,
            quadlet_dir: quadlet_dir()?,
            search_path: tools::path_dirs(),
            user: std::env::var("USER").ok().filter(|u| !u.is_empty()),
            start_wait: Duration::from_secs(3),
            check_port: true,
            root: &crate::netcfg::SudoRunner,
            needs_sudo: !crate::netcfg::running_as_root(),
            home: PathBuf::from(std::env::var_os("HOME").unwrap_or_default()),
            hosts_path: PathBuf::from("/etc/hosts"),
            config_dir: config_dir()?,
        },
    )
}

/// Same as [`run`] with the network and disk lookups injected.
pub fn run_with(cli: &Cli, out: &mut dyn Write, env: &Env) -> Result<Outcome> {
    let (http, space) = (env.http, env.space);
    if let Command::Catalog(args) = &cli.command {
        return crate::cli_catalog::catalog_cmd(args, env, cli.offline, out);
    }
    if let Command::Spell(args) = &cli.command {
        return crate::cli_spell::spell_cmd(args, env, out);
    }
    if let Command::SelfUpdate(args) = &cli.command {
        return crate::cli_update::self_update_cmd(args, env, cli.offline, out);
    }
    let catalog = crate::cli_catalog::load_catalog(cli.catalog.as_deref(), env, cli.offline)?;
    match &cli.command {
        Command::List { category, json } => list(&catalog, category.as_deref(), *json, out)?,
        Command::Show { id, json } => show(&catalog, id, *json, http, out)?,
        Command::Profiles { json } => profiles(&catalog, *json, out)?,
        Command::Hw { json } => hw_cmd(&catalog, *json, env, out)?,
        Command::Plan(args) => return plan_cmd(&catalog, args, http, space, env, out),
        Command::Download(args) => return download_cmd(&catalog, args, env, out),
        Command::Install(args) => return install_cmd(&catalog, args, env, out),
        Command::Archive(args) => return archive_cmd(args, env, out),
        Command::Uninstall(args) => return uninstall_cmd(args, env, out),
        Command::Verify(args) => return verify_cmd(args, env, out),
        Command::Status(args) => return status_cmd(args, env, out),
        Command::DataDir(args) => return data_dir_cmd(args, env, out),
        Command::Net(args) => return crate::cli_net::net_cmd(args, &catalog, env, out),
        Command::Maps(args) => return maps_cmd(args, env, out),
        Command::Catalog(_) | Command::Spell(_) | Command::SelfUpdate(_) => {
            unreachable!("handled before the catalog is loaded")
        }
    }
    Ok(Outcome::Ok)
}

fn xdg_dir(var: &str, home_rel: &str) -> Result<PathBuf> {
    if let Some(p) = std::env::var_os(var).filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(p).join("kit"));
    }
    let home = std::env::var_os("HOME").context("neither $HOME nor $XDG dirs are set")?;
    let rel = if var == "XDG_DATA_HOME" {
        ".local/share"
    } else {
        home_rel
    };
    Ok(PathBuf::from(home).join(rel).join("kit"))
}

fn quadlet_dir() -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(std::env::var_os("HOME").context("neither $HOME nor $XDG_CONFIG_HOME is set")?)
            .join(".config"),
    };
    Ok(base.join("containers/systemd"))
}

pub(crate) fn paths_for(env: &Env, data_dir: PathBuf) -> Result<Paths> {
    Ok(Paths::new(data_dir, env.unit_dir.clone())?.with_quadlet_dir(env.quadlet_dir.clone())?)
}

fn unit_dir() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(p).join("systemd/user"));
    }
    let home = std::env::var_os("HOME").context("neither $HOME nor $XDG_CONFIG_HOME is set")?;
    Ok(PathBuf::from(home).join(".config/systemd/user"))
}

pub(crate) fn config_dir() -> Result<PathBuf> {
    xdg_dir("XDG_CONFIG_HOME", ".config")
}

/// The data directory: the explicit one, else the one saved by `kit data-dir set`, else the default.
pub(crate) fn default_data_dir() -> Result<PathBuf> {
    xdg_dir("XDG_DATA_HOME", "")
}

pub(crate) fn data_dir_of(explicit: &Option<PathBuf>) -> Result<PathBuf> {
    Ok(datadir::resolve(explicit.as_deref(), &config_dir()?, || {
        xdg_dir("XDG_DATA_HOME", "")
    })?
    .0)
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub(crate) fn table(rows: &[Vec<String>], right_aligned: &[usize]) -> String {
    let cols = rows.first().map_or(0, Vec::len);
    let widths: Vec<usize> = (0..cols)
        .map(|c| rows.iter().map(|r| r[c].chars().count()).max().unwrap_or(0))
        .collect();
    let mut out = String::new();
    for r in rows {
        let cells: Vec<String> = r
            .iter()
            .enumerate()
            .map(|(c, cell)| {
                if right_aligned.contains(&c) {
                    format!("{cell:>w$}", w = widths[c])
                } else {
                    format!("{cell:<w$}", w = widths[c])
                }
            })
            .collect();
        out.push_str(cells.join("  ").trim_end());
        out.push('\n');
    }
    out
}

fn list(catalog: &Catalog, category: Option<&str>, json: bool, out: &mut dyn Write) -> Result<()> {
    let pkgs: Vec<&Manifest> = catalog
        .packages()
        .filter(|m| category.is_none_or(|c| m.category == c))
        .collect();
    if json {
        serde_json::to_writer_pretty(&mut *out, &pkgs)?;
        writeln!(out)?;
        return Ok(());
    }
    if pkgs.is_empty() {
        writeln!(out, "no packages found")?;
        return Ok(());
    }
    let origins = pkgs
        .iter()
        .filter_map(|m| catalog.origin(&m.id))
        .collect::<std::collections::BTreeSet<_>>()
        .len()
        > 1;
    let mut head = ["ID", "TYPE", "CATEGORY", "SIZE", "LANGUAGES", "LICENSE"]
        .map(String::from)
        .to_vec();
    if origins {
        head.push("CATALOG".into());
    }
    let mut rows = vec![head];
    for m in pkgs {
        let origin = origins.then(|| catalog.origin(&m.id).unwrap_or("-").to_string());
        rows.push(
            vec![
                m.id.clone(),
                m.kind.as_str().into(),
                m.category.clone(),
                match (m.source.kiwix.is_some(), m.size_bytes) {
                    (true, _) => "live".into(),
                    (false, Some(s)) => format_bytes(s),
                    (false, None) => "?".into(),
                },
                if m.languages.is_empty() {
                    "-".into()
                } else {
                    m.languages.join(",")
                },
                m.license.spdx.clone(),
            ]
            .into_iter()
            .chain(origin)
            .collect(),
        );
    }
    write!(out, "{}", table(&rows, &[3]))?;
    writeln!(
        out,
        "\nSizes marked \"live\" are read from the Kiwix catalog; see `kit show <id>` or `kit plan`."
    )?;
    Ok(())
}

#[derive(Serialize)]
struct ShowJson<'a> {
    manifest: &'a Manifest,
    resolved: Option<Resolved>,
    resolve_error: Option<String>,
}

fn show(catalog: &Catalog, id: &str, json: bool, http: &dyn Http, out: &mut dyn Write) -> Result<()> {
    let m = catalog.package(id)?;
    let resolver = LiveResolver::new(http);
    let resolved = resolver.resolve(m);
    if json {
        let (resolved, resolve_error) = match resolved {
            Ok(r) => (Some(r), None),
            Err(e) => (None, Some(e.to_string())),
        };
        serde_json::to_writer_pretty(
            &mut *out,
            &ShowJson {
                manifest: m,
                resolved,
                resolve_error,
            },
        )?;
        writeln!(out)?;
        return Ok(());
    }
    writeln!(out, "{} - {}", m.id, m.name)?;
    writeln!(out, "  {}", m.description)?;
    writeln!(out, "  type:       {}", m.kind.as_str())?;
    if let Some(origin) = catalog.origin(id) {
        writeln!(out, "  catalog:    {origin}")?;
    }
    writeln!(out, "  category:   {}", m.category)?;
    if !m.languages.is_empty() {
        writeln!(out, "  languages:  {}", m.languages.join(", "))?;
    }
    write!(out, "  license:    {}", m.license.spdx)?;
    if let Some(u) = &m.license.url {
        write!(out, " ({u})")?;
    }
    writeln!(out)?;
    if let Some(a) = &m.license.attribution {
        writeln!(out, "  attribution: {a}")?;
    }
    if !m.depends_on.is_empty() {
        writeln!(out, "  depends on: {}", m.depends_on.join(", "))?;
    }
    if !m.post_install.is_empty() {
        writeln!(out, "  post-install: {}", m.post_install.join(", "))?;
    }
    if let Some(k) = &m.source.kiwix {
        writeln!(
            out,
            "  source:     Kiwix catalog {} (flavour {}, language {})",
            k.name,
            k.flavour.as_deref().unwrap_or("any"),
            k.lang.as_deref().unwrap_or("any")
        )?;
    }
    if let Some(a) = &m.source.flatpak {
        writeln!(out, "  flatpak:    {a} (Flathub)")?;
    }
    if let Some(o) = &m.source.ollama {
        writeln!(out, "  model:      {} (Ollama registry)", o.name())?;
    }
    if let Some(t) = &m.source.translation {
        writeln!(
            out,
            "  languages:  {} -> {} (Mozilla Bergamot models)",
            t.from, t.to
        )?;
    }
    if let Some(g) = &m.group {
        writeln!(out, "  group:      {g}")?;
    }
    if let Some(i) = &m.source.image {
        writeln!(out, "  image:      {i}")?;
    }
    if !m.source.packages.is_empty() {
        writeln!(out, "  packages:   {}", m.source.packages.join(", "))?;
    }
    match resolved {
        Ok(r) => {
            let origin = if r.live { "live" } else { "manifest" };
            writeln!(
                out,
                "  size:       {} ({} bytes, {origin})",
                format_bytes(r.size_bytes),
                r.size_bytes
            )?;
            if let Some(h) = &r.sha256 {
                writeln!(out, "  sha256:     {h}")?;
            }
            if let Some(v) = &r.version {
                writeln!(out, "  version:    {v}")?;
            }
            if let Some(u) = &r.url {
                writeln!(out, "  url:        {u}")?;
            }
            if !r.mirrors.is_empty() {
                writeln!(out, "  mirrors:    {}", r.mirrors.len())?;
            }
        }
        Err(e) => writeln!(out, "  size:       unavailable ({e})")?,
    }
    for w in resolver.warnings() {
        writeln!(out, "warning: {w}")?;
    }
    Ok(())
}

fn profiles(catalog: &Catalog, json: bool, out: &mut dyn Write) -> Result<()> {
    let ps: Vec<_> = catalog.profiles().collect();
    if json {
        serde_json::to_writer_pretty(&mut *out, &ps)?;
        writeln!(out)?;
        return Ok(());
    }
    let mut rows = vec![
        ["ID", "BUDGET", "PACKAGES", "DESCRIPTION"]
            .map(String::from)
            .to_vec(),
    ];
    for p in ps {
        rows.push(vec![
            p.id.clone(),
            format_bytes(p.budget_bytes),
            p.packages.len().to_string(),
            p.description.clone(),
        ]);
    }
    write!(out, "{}", table(&rows, &[1, 2]))?;
    writeln!(
        out,
        "\nUse `kit plan --profile <id>` or `kit plan --select id,id,...` for a custom set."
    )?;
    Ok(())
}

fn selection_from(catalog: &Catalog, profile: Option<&str>, select: &[String]) -> Result<Selection> {
    match profile {
        Some(id) => {
            let p = catalog.profile(id)?;
            Ok(Selection {
                label: format!("profile {} ({})", p.id, p.name),
                ids: p.packages.clone(),
                budget_bytes: Some(p.budget_bytes),
            })
        }
        None => {
            if select.iter().any(|s| s.trim().is_empty()) {
                bail!("--select contains an empty package id");
            }
            Ok(Selection {
                label: "custom selection".into(),
                ids: select.to_vec(),
                budget_bytes: None,
            })
        }
    }
}

/// Replaces `llm_auto` in the selection with the model that fits this machine, and says which.
fn resolve_auto_model(
    catalog: &Catalog,
    selection: &mut Selection,
    http: &dyn Http,
    runner: &dyn CommandRunner,
    out: &mut dyn Write,
) -> Result<()> {
    if !selection.ids.iter().any(|i| i == crate::ai::AUTO_LLM) {
        return Ok(());
    }
    let hw = crate::hw::detect(&crate::hw::RealFiles, runner);
    let resolver = LiveResolver::new(http);
    if let Some(line) = crate::ai::expand_auto(&mut selection.ids, catalog, &resolver, &hw)? {
        writeln!(out, "{line}")?;
    }
    Ok(())
}

fn hw_cmd(catalog: &Catalog, json: bool, env: &Env, out: &mut dyn Write) -> Result<()> {
    let hw = crate::hw::detect(&crate::hw::RealFiles, env.runner);
    let resolver = LiveResolver::new(env.http);
    let (cands, warnings) = crate::ai::candidates(catalog, &resolver);
    let choice = crate::ai::choose(&hw, &cands);
    if json {
        let rows: Vec<_> = cands
            .iter()
            .map(|c| {
                serde_json::json!({
                    "id": c.id, "weights_bytes": c.weights_bytes,
                    "working_set_bytes": c.working_set_bytes(),
                    "thinking": c.thinking, "fits_fast": crate::ai::fits_fast(&hw, c),
                })
            })
            .collect();
        let recommended = choice.as_ref().ok().map(|c| c.id.clone());
        let doc =
            serde_json::json!({ "hw": hw, "models": rows, "recommended": recommended, "warnings": warnings });
        writeln!(out, "{}", serde_json::to_string_pretty(&doc)?)?;
        return Ok(());
    }
    writeln!(
        out,
        "CPU:  {} ({} threads{})",
        hw.cpu_model,
        hw.cpu_threads,
        if hw.avx2 { ", AVX2" } else { "" }
    )?;
    writeln!(
        out,
        "RAM:  {} total, {} free",
        format_bytes(hw.ram_total_bytes),
        format_bytes(hw.ram_available_bytes)
    )?;
    if hw.gpus.is_empty() {
        writeln!(out, "GPU:  none found (models run on the CPU)")?;
    }
    for g in &hw.gpus {
        writeln!(out, "GPU:  {} with {}", g.name, format_bytes(g.vram_bytes))?;
    }
    writeln!(
        out,
        "\nLocal models (fast = runs entirely in GPU memory, or small enough for the CPU):"
    )?;
    for c in &cands {
        writeln!(
            out,
            "  {:<16} {:>9}  needs ~{:>9}  {}{}",
            c.id,
            format_bytes(c.weights_bytes),
            format_bytes(c.working_set_bytes()),
            if crate::ai::fits_fast(&hw, c) {
                "fast"
            } else {
                "too big for fast answers"
            },
            if c.thinking { ", can reason" } else { "" }
        )?;
    }
    for w in &warnings {
        writeln!(out, "  note: {w}")?;
    }
    match choice {
        Ok(c) => writeln!(
            out,
            "\nRecommended: {} - {}\nInstall it with: kit install --select {}",
            c.id, c.reason, c.id
        )?,
        Err(e) => writeln!(out, "\nNo recommendation: {e}")?,
    }
    Ok(())
}

/// Prints one status line per second on a terminal, or every 10 s when output is a log.
struct StderrProgress {
    tty: bool,
    inner: Mutex<ProgressInner>,
}

struct ProgressInner {
    started: Instant,
    last_print: Option<Instant>,
    first_done: Option<u64>,
}

impl StderrProgress {
    fn new() -> Self {
        use std::io::IsTerminal;
        Self {
            tty: std::io::stderr().is_terminal(),
            inner: Mutex::new(ProgressInner {
                started: Instant::now(),
                last_print: None,
                first_done: None,
            }),
        }
    }
}

impl Progress for StderrProgress {
    fn on_progress(&self, done: u64, total: u64) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let first = *st.first_done.get_or_insert(done);
        let every = Duration::from_secs(if self.tty { 1 } else { 10 });
        let finished = done >= total;
        if !finished && st.last_print.is_some_and(|t| t.elapsed() < every) {
            return;
        }
        st.last_print = Some(Instant::now());
        let secs = st.started.elapsed().as_secs_f64().max(0.001);
        let speed = (done.saturating_sub(first)) as f64 / secs;
        let line = format!(
            "  {:5.1}%  {} / {}  {}/s",
            done as f64 * 100.0 / total as f64,
            format_bytes(done),
            format_bytes(total),
            format_bytes(speed as u64)
        );
        if self.tty {
            eprint!("\r{line:<70}");
        } else {
            eprintln!("{line}");
        }
    }

    fn on_verify(&self) {
        if self.tty {
            eprint!("\r{:<70}\r", "");
        }
        eprintln!("  verifying checksum...");
    }
}

struct Job<'a> {
    item: &'a plan::PlanItem,
    target: Target,
}

/// One download target per plan item that has a direct download and passes `keep`.
fn build_jobs<'a>(
    plan: &'a plan::Plan,
    downloads: &Path,
    keep: &dyn Fn(&plan::PlanItem) -> bool,
    out: &mut dyn Write,
) -> Result<Vec<Job<'a>>> {
    let mut jobs = Vec::new();
    for item in plan.items.iter().filter(|i| keep(i)) {
        let (Some(url), Some(sha256)) = (&item.url, &item.sha256) else {
            writeln!(
                out,
                "skipping {}: no direct download (handled by its installer)",
                item.id
            )?;
            continue;
        };
        let name = download::file_name_from_url(url)
            .with_context(|| format!("{}: cannot derive a file name from {url}", item.id))?;
        let mut sources = vec![url.clone()];
        sources.extend(item.mirrors.iter().cloned());
        let target = Target {
            name,
            dir: downloads.join(&item.id),
            sources,
            size: item.size_bytes,
            sha256: sha256.clone(),
        };
        jobs.push(Job { item, target });
    }
    Ok(jobs)
}

enum Fetched {
    Done,
    /// Refused before fetching anything: not enough disk space.
    NoSpace,
}

/// Disk preflight, then download every job (resuming where possible).
fn fetch(
    jobs: &[Job],
    label: &str,
    warnings: &[String],
    tuning: &Tuning,
    downloads: &Path,
    env: &Env,
    out: &mut dyn Write,
) -> Result<Fetched> {
    let remaining: u64 = jobs.iter().map(|j| download::remaining_bytes(&j.target)).sum();
    let needed = remaining.saturating_add(margin_for(remaining));
    let free = env
        .space
        .available(downloads)
        .with_context(|| format!("cannot determine free space for {}", downloads.display()))?;
    writeln!(
        out,
        "{label}: {} file(s), {} still to download, {} free in {}",
        jobs.len(),
        format_bytes(remaining),
        format_bytes(free),
        downloads.display()
    )?;
    for w in warnings {
        writeln!(out, "warning: {w}")?;
    }
    if free < needed {
        writeln!(
            out,
            "INSUFFICIENT DISK SPACE: need {} (including a {}% margin), short by {}. Nothing was downloaded.",
            format_bytes(needed),
            plan::MARGIN_PERCENT,
            format_bytes(needed - free)
        )?;
        return Ok(Fetched::NoSpace);
    }

    let opts = DownloadOptions {
        jobs: tuning.jobs as usize,
        chunk_size: tuning.chunk_size,
        retries: tuning.retries,
        ..DownloadOptions::default()
    };
    for (n, job) in jobs.iter().enumerate() {
        writeln!(
            out,
            "[{}/{}] {} ({})",
            n + 1,
            jobs.len(),
            job.item.id,
            format_bytes(job.target.size)
        )?;
        out.flush()?;
        let progress = StderrProgress::new();
        match download::download(&job.target, &opts, env.ranges, &progress) {
            Ok(DownloadOutcome::AlreadyPresent) => writeln!(out, "  already downloaded and verified")?,
            Ok(DownloadOutcome::Downloaded { resumed_bytes }) if resumed_bytes > 0 => writeln!(
                out,
                "  done, verified (resumed after {})",
                format_bytes(resumed_bytes)
            )?,
            Ok(DownloadOutcome::Downloaded { .. }) => writeln!(out, "  done, verified")?,
            Err(e) => bail!("{}: {e}", job.item.id),
        }
    }
    Ok(Fetched::Done)
}

fn download_cmd(catalog: &Catalog, args: &DownloadArgs, env: &Env, out: &mut dyn Write) -> Result<Outcome> {
    let mut selection = selection_from(catalog, args.profile.as_deref(), &args.select)?;
    resolve_auto_model(catalog, &mut selection, env.http, env.runner, out)?;
    let data_dir = data_dir_of(&args.data_dir)?;
    let resolver = LiveResolver::new(env.http);
    let plan = plan::build(catalog, &selection, &resolver, env.space, &data_dir)?;
    let downloads = data_dir.join("downloads");
    let jobs = build_jobs(&plan, &downloads, &|_| true, out)?;
    match fetch(
        &jobs,
        &plan.label,
        &plan.warnings,
        &args.tuning,
        &downloads,
        env,
        out,
    )? {
        Fetched::NoSpace => Ok(Outcome::InsufficientSpace),
        Fetched::Done => {
            writeln!(out, "All downloads complete: {}", downloads.display())?;
            Ok(Outcome::Ok)
        }
    }
}

pub(crate) fn make_ctx<'a>(env: &'a Env, paths: &Paths, port: u16) -> Ctx<'a> {
    Ctx {
        paths: paths.clone(),
        runner: env.runner,
        probe: env.probe,
        search_path: env.search_path.clone(),
        port,
        user: env.user.clone(),
        start_wait: env.start_wait,
        now: unix_now(),
        check_port: env.check_port,
    }
}

fn is_current(state: &State, item: &plan::PlanItem, catalog: &Catalog, paths: &install::Paths) -> bool {
    let Some(r) = state.packages.get(&item.id) else {
        return false;
    };
    if item.kind == crate::catalog::PackageType::Container {
        let manifest = catalog.package(&item.id).ok();
        let image = manifest.and_then(|m| m.source.image.as_deref());
        // A service whose first-run login was never created (the start timed out, say) is retried.
        let unprovisioned = manifest
            .and_then(|m| m.service.as_ref())
            .is_some_and(|s| s.provision.is_some())
            && !paths.credentials_file(&item.id).exists();
        return r.service.as_ref().map(|s| s.image.as_str()) == image && image.is_some() && !unprovisioned;
    }
    if item.kind == crate::catalog::PackageType::Flatpak {
        return r.app.is_some();
    }
    if item.kind == crate::catalog::PackageType::Model {
        return r.model.is_some();
    }
    if item.kind == crate::catalog::PackageType::Translation {
        // Newer models of Mozilla are an update (Phase 10); a complete folder is current.
        return catalog
            .package(&item.id)
            .ok()
            .and_then(|m| m.source.translation.as_ref())
            .is_some_and(|t| install::translation::is_complete(&paths.translate_dir().join(t.pair())));
    }
    if item.kind == crate::catalog::PackageType::Collection {
        // The record is written once every book is there. New books of the site are not
        // fetched by a plain re-run; that is an update (Phase 10).
        return !r.files.is_empty()
            && catalog
                .package(&item.id)
                .ok()
                .and_then(|m| m.content.as_ref())
                .is_some_and(|c| paths.media_dir(&c.media).join(&item.id).exists());
    }
    r.files.len() == 1
        && Some(&r.files[0].sha256) == item.sha256.as_ref()
        && (item.kind != crate::catalog::PackageType::Zim
            || catalog
                .package(&item.id)
                .is_ok_and(|m| r.category.as_deref() == Some(m.category.as_str())))
}

fn install_input(
    item: &plan::PlanItem,
    job: Option<&Job>,
    manifest: &Manifest,
    verified: bool,
) -> InstallInput {
    InstallInput {
        id: item.id.clone(),
        name: item.name.clone(),
        license: item.license.clone(),
        version: item.version.clone(),
        source: job.map(|j| j.target.final_path()).unwrap_or_default(),
        file_name: job.map(|j| j.target.name.clone()).unwrap_or_default(),
        size: job.map_or(0, |j| j.target.size),
        sha256: job.map(|j| j.target.sha256.clone()).unwrap_or_default(),
        verified,
        image: manifest.source.image.clone(),
        service: manifest.service.clone(),
        content: manifest.content.clone(),
        flatpak: manifest.source.flatpak.clone(),
        group: manifest.group.clone(),
        collection: manifest.source.collection,
        ollama: manifest.source.ollama.clone(),
        translation: manifest.source.translation.clone(),
        model_spec: manifest.model.clone(),
        category: Some(manifest.category.clone()),
    }
}

/// The programs the selected kinds of packages need (plus the ZIM tools when ZIMs are installed).
fn ensure_tools_for(ctx: &Ctx, kinds: &[crate::catalog::PackageType], has_zims: bool) -> Result<()> {
    use crate::catalog::PackageType as T;
    if has_zims || kinds.contains(&T::Zim) {
        ensure_tools(ctx)?;
    }
    if kinds.contains(&T::Flatpak) {
        tools::require("flatpak", &ctx.search_path)?;
    }
    if kinds.contains(&T::Model) {
        tools::require("ollama", &ctx.search_path)?;
    }
    // Collections need no program: kit fetches the books itself.
    if kinds.contains(&T::Container) {
        for t in ["podman", "systemctl"] {
            tools::require(t, &ctx.search_path)?;
        }
    }
    Ok(())
}

fn install_cmd(catalog: &Catalog, args: &InstallArgs, env: &Env, out: &mut dyn Write) -> Result<Outcome> {
    let mut selection = selection_from(catalog, args.profile.as_deref(), &args.select)?;
    resolve_auto_model(catalog, &mut selection, env.http, env.runner, out)?;
    let data_dir = data_dir_of(&args.data_dir)?;
    let paths = paths_for(env, data_dir.clone())?;
    // A short look at the state; the lock is only held while installing, not while downloading.
    let prior = StateGuard::open(&paths)?.state.clone();
    let port = args.port.or(prior.port).unwrap_or(DEFAULT_PORT);
    let ctx = make_ctx(env, &paths, port);

    let resolver = LiveResolver::new(env.http);
    let plan = plan::build(catalog, &selection, &resolver, env.space, &data_dir)?;
    for item in &plan.items {
        installer_for(item.kind).map_err(|e| anyhow::anyhow!("{}: {e}", item.id))?;
        if item.kind == crate::catalog::PackageType::Files && catalog.package(&item.id)?.content.is_none() {
            bail!(
                "{}: packages of type files without a `content` block cannot be installed yet",
                item.id
            );
        }
    }
    // Fail before downloading gigabytes if installing cannot work.
    let kinds: Vec<_> = plan.items.iter().map(|i| i.kind).collect();
    ensure_tools_for(&ctx, &kinds, !prior.library_files().is_empty())?;

    for item in plan
        .items
        .iter()
        .filter(|i| is_current(&prior, i, catalog, &paths))
    {
        writeln!(out, "{}: already installed", item.id)?;
    }
    let jobs = build_jobs(
        &plan,
        &paths.downloads_dir(),
        &|i| !is_current(&prior, i, catalog, &paths),
        out,
    )?;
    // Everything not current gets installed, with or without a download (containers have none).
    let todo: Vec<&plan::PlanItem> = plan
        .items
        .iter()
        .filter(|i| !is_current(&prior, i, catalog, &paths))
        .collect();
    let input_for = |item: &plan::PlanItem, verified: bool| -> Result<InstallInput> {
        let job = jobs.iter().find(|j| j.item.id == item.id);
        Ok(install_input(item, job, catalog.package(&item.id)?, verified))
    };

    if args.dry_run {
        let remaining: u64 = jobs.iter().map(|j| download::remaining_bytes(&j.target)).sum();
        writeln!(out, "Dry run for {}: nothing will be changed.", plan.label)?;
        writeln!(out, "  download: {} still to fetch", format_bytes(remaining))?;
        for item in &todo {
            for step in installer_for(item.kind)?.plan(&input_for(item, false)?, &ctx, &prior)? {
                writeln!(out, "  {}: {step}", item.id)?;
            }
        }
        return Ok(Outcome::Ok);
    }

    let verified = if args.no_download {
        false
    } else {
        match fetch(
            &jobs,
            &plan.label,
            &plan.warnings,
            &args.tuning,
            &paths.downloads_dir(),
            env,
            out,
        )? {
            Fetched::NoSpace => return Ok(Outcome::InsufficientSpace),
            Fetched::Done => true,
        }
    };

    let mut notes = std::collections::BTreeSet::new();
    let mut guard = StateGuard::open(&paths)?;
    if todo.is_empty() && !guard.packages.is_empty() {
        // Nothing new, but the pages are derived from the state and may be from an older kit.
        install::reconcile::reconcile(&ctx, &guard)?;
    }
    for item in &todo {
        writeln!(out, "installing {} ...", item.id)?;
        out.flush()?;
        let installer = installer_for(item.kind)?;
        notes.extend(installer.install(&input_for(item, verified)?, &ctx, &mut guard)?);
    }
    let any_installed = !guard.library_files().is_empty();
    drop(guard);
    notes.extend(build_map_indexes(&ctx, &[], false, out)?);
    // Only the packages that were switched on (`kit spell enable`), and only when stale.
    notes.extend(crate::cli_spell::build_indexes(&ctx, &[], false, out)?);
    for n in &notes {
        writeln!(out, "note: {n}")?;
    }
    if any_installed {
        writeln!(out, "Content server: http://localhost:{port}/")?;
        writeln!(
            out,
            "Landing page:   {}",
            paths.portal_dir().join("index.html").display()
        )?;
    }
    Ok(Outcome::Ok)
}

/// The book name (file name without `.zim`) of an installed map package.
fn map_book_of(r: &Record) -> Option<String> {
    (r.kind == crate::catalog::PackageType::Zim && r.category.as_deref() == Some("maps"))
        .then(|| r.files.first()?.name.strip_suffix(".zim").map(str::to_string))
        .flatten()
}

/// Builds the search index of the installed maps (those named in `only`, or all) that lack one.
/// A map works without it, so a failure is a note and not an error. Returns notes to show.
fn build_map_indexes(ctx: &Ctx, only: &[String], force: bool, out: &mut dyn Write) -> Result<Vec<String>> {
    // The lock is only held to look at the state, not while the index is built.
    let maps: Vec<(String, String)> = {
        let guard = StateGuard::open(&ctx.paths)?;
        guard
            .packages
            .values()
            .filter(|r| only.is_empty() || only.contains(&r.id))
            .filter_map(|r| Some((r.id.clone(), map_book_of(r)?)))
            .collect()
    };
    let (mut notes, mut built) = (Vec::new(), false);
    for (id, book) in maps {
        let zim = ctx.paths.library_dir().join(format!("{book}.zim"));
        let dir = crate::mapsearch::index_dir(&ctx.paths.maps_dir(), &book);
        if !force && crate::mapsearch::is_current(&dir, &zim) {
            continue;
        }
        writeln!(
            out,
            "{id}: building the street and place search (this takes a while for a big country) ..."
        )?;
        out.flush()?;
        let mut last = 0;
        let result = crate::mapsearch::build(&zim, &dir, &mut |done, total| {
            let pct = done * 100 / total.max(1);
            if pct >= last + 10 || (pct == 100 && last < 100) {
                last = pct - pct % 10;
                let _ = writeln!(out, "{id}: search index {pct}%");
            }
        });
        match result {
            Ok(m) => {
                built = true;
                writeln!(out, "{id}: {} places and {} streets indexed", m.places, m.streets)?;
            }
            Err(e) => notes.push(format!(
                "{id}: the search index could not be built ({e}); the map works without it"
            )),
        }
    }
    if built {
        // The portal links the new index.
        let guard = StateGuard::open(&ctx.paths)?;
        install::reconcile::reconcile(ctx, &guard)?;
    }
    Ok(notes)
}

fn maps_cmd(args: &MapsArgs, env: &Env, out: &mut dyn Write) -> Result<Outcome> {
    match &args.action {
        MapsAction::Index { ids, force, data_dir } => {
            let paths = paths_for(env, data_dir_of(data_dir)?)?;
            let state = StateGuard::open(&paths)?;
            let known: Vec<&str> = state
                .packages
                .values()
                .filter_map(|r| map_book_of(r).map(|_| r.id.as_str()))
                .collect();
            if known.is_empty() {
                bail!("no map is installed");
            }
            if let Some(bad) = ids.iter().find(|i| !known.contains(&i.as_str())) {
                bail!("{bad} is not an installed map");
            }
            let ctx = make_ctx(env, &paths, state.port.unwrap_or(DEFAULT_PORT));
            drop(state);
            if let Some(note) = build_map_indexes(&ctx, ids, *force, out)?.into_iter().next() {
                bail!("{note}");
            }
            Ok(Outcome::Ok)
        }
    }
}

fn archive_cmd(args: &ArchiveArgs, env: &Env, out: &mut dyn Write) -> Result<Outcome> {
    let spec = crate::archive::ArchiveSpec {
        url: args.url.clone(),
        id: args.id.clone(),
        name: args.name.clone().unwrap_or_else(|| args.id.clone()),
        description: args.description.clone(),
        license: args.license.clone(),
        image: args.image.clone(),
        workers: args.workers,
        page_limit: args.page_limit,
        exclude: args.exclude.clone(),
        wait_until: args.wait_until.clone(),
    };
    spec.validate()?;
    let paths = paths_for(env, data_dir_of(&args.data_dir)?)?;
    let mut guard = StateGuard::open(&paths)?;
    if guard
        .packages
        .get(&spec.id)
        .is_some_and(|r| r.kind != crate::catalog::PackageType::Zim)
    {
        bail!("{} is already installed and is not a website archive", spec.id);
    }
    let ctx = make_ctx(env, &paths, args.port.or(guard.port).unwrap_or(DEFAULT_PORT));
    install::reconcile::ensure_tools(&ctx)?;
    writeln!(
        out,
        "crawling {} (this can take hours; re-run to refresh) ...",
        spec.url
    )?;
    out.flush()?;
    for n in crate::archive::archive(&spec, &ctx, &mut guard)? {
        writeln!(out, "note: {n}")?;
    }
    writeln!(
        out,
        "archived {} as {}; remove with `kit uninstall {}`",
        spec.url, spec.id, spec.id
    )?;
    Ok(Outcome::Ok)
}

fn uninstall_cmd(args: &UninstallArgs, env: &Env, out: &mut dyn Write) -> Result<Outcome> {
    let paths = paths_for(env, data_dir_of(&args.data_dir)?)?;
    let mut guard = StateGuard::open(&paths)?;
    let ctx = make_ctx(env, &paths, guard.port.unwrap_or(DEFAULT_PORT));
    let mut notes = std::collections::BTreeSet::new();
    for id in &args.ids {
        let Some(kind) = guard.packages.get(id).map(|r| r.kind) else {
            writeln!(out, "{id} is not installed")?;
            continue;
        };
        // A map's search index goes with it (before the portal is rebuilt without the map).
        if let Some(book) = guard.packages.get(id).and_then(map_book_of) {
            let _ = std::fs::remove_dir_all(crate::mapsearch::index_dir(&paths.maps_dir(), &book));
        }
        // The spelling index and its setting go with the package.
        if let Some(book) = guard.packages.get(id).and_then(crate::spell::book_of) {
            crate::cli_spell::forget(&paths, id, &book);
        }
        notes.extend(installer_for(kind)?.uninstall(id, &ctx, &mut guard, args.purge)?);
        writeln!(out, "uninstalled {id}")?;
    }
    for n in &notes {
        writeln!(out, "note: {n}")?;
    }
    if paths.data_dir.join("net/state.json").exists() {
        // Changing hosts/nft needs root, so it is never done as a side effect of an uninstall.
        writeln!(
            out,
            "note: local HTTPS is enabled and may still serve removed packages; \
             run `kit net enable` to refresh it or `kit net disable` to turn it off"
        )?;
    }
    Ok(Outcome::Ok)
}

fn verify_cmd(args: &VerifyArgs, env: &Env, out: &mut dyn Write) -> Result<Outcome> {
    let paths = paths_for(env, data_dir_of(&args.data_dir)?)?;
    let guard = StateGuard::open(&paths)?;
    if guard.packages.is_empty() {
        writeln!(out, "Nothing is installed.")?;
        return Ok(Outcome::Ok);
    }
    let ctx = make_ctx(env, &paths, guard.port.unwrap_or(DEFAULT_PORT));
    let records: Vec<&Record> = if args.ids.is_empty() {
        guard.packages.values().collect()
    } else {
        args.ids
            .iter()
            .map(|id| {
                guard
                    .packages
                    .get(id)
                    .with_context(|| format!("{id} is not installed"))
            })
            .collect::<Result<_>>()?
    };
    let mut checks = Vec::new();
    for r in records {
        checks.extend(installer_for(r.kind)?.verify(r, &ctx, args.deep));
    }
    checks.extend(verify_service(&ctx, &guard));
    let failed = checks.iter().filter(|c| !c.ok).count();
    for c in &checks {
        writeln!(
            out,
            "[{}] {} ({})",
            if c.ok { " ok " } else { "FAIL" },
            c.name,
            c.detail
        )?;
    }
    if failed == 0 {
        writeln!(out, "All {} checks passed.", checks.len())?;
        Ok(Outcome::Ok)
    } else {
        writeln!(out, "{failed} of {} checks failed.", checks.len())?;
        Ok(Outcome::ChecksFailed)
    }
}

fn data_dir_cmd(args: &DataDirArgs, env: &Env, out: &mut dyn Write) -> Result<Outcome> {
    let current_of = |explicit: &Option<PathBuf>| {
        datadir::resolve(explicit.as_deref(), &env.config_dir, || {
            xdg_dir("XDG_DATA_HOME", "")
        })
    };
    match &args.action {
        None | Some(DataDirAction::Show { data_dir: None }) => show_data_dir(current_of(&None)?, env, out)?,
        Some(DataDirAction::Show { data_dir }) => show_data_dir(current_of(data_dir)?, env, out)?,
        Some(DataDirAction::Reset) => {
            datadir::clear(&env.config_dir)?;
            let (dir, _) = current_of(&None)?;
            writeln!(out, "Back to the default place: {}", dir.display())?;
            writeln!(out, "Nothing was moved; the data stays where it is.")?;
        }
        Some(DataDirAction::Set {
            path,
            move_data,
            port,
            data_dir,
        }) => {
            let new =
                std::path::absolute(path).with_context(|| format!("cannot resolve {}", path.display()))?;
            let (old, source) = current_of(data_dir)?;
            install::relocate::check_target(&old, &new)?;
            if *move_data {
                let paths = paths_for(env, old.clone())?;
                let port = port
                    .or_else(|| StateGuard::open(&paths).ok().and_then(|g| g.port))
                    .unwrap_or(DEFAULT_PORT);
                let ctx = make_ctx(env, &paths, port);
                let moved = install::relocate::relocate(&ctx, &new, &env.config_dir, env.space, &mut |m| {
                    let _ = writeln!(std::io::stderr(), "{m} ...");
                })?;
                writeln!(out, "Moved {} to {}", old.display(), new.display())?;
                for n in &moved.notes {
                    writeln!(out, "note: {n}")?;
                }
            } else {
                std::fs::create_dir_all(&new).with_context(|| format!("cannot create {}", new.display()))?;
                datadir::save(&env.config_dir, &new)?;
                writeln!(out, "kit will keep its data in {} from now on.", new.display())?;
                if old.exists() {
                    writeln!(
                        out,
                        "Nothing was moved: what is installed stays in {} (add --move to move it).",
                        old.display()
                    )?;
                }
            }
            if source == datadir::Source::Explicit {
                writeln!(
                    out,
                    "note: --data-dir / KIT_DATA_DIR is set and wins over the saved place; unset it to use {}",
                    new.display()
                )?;
            }
        }
    }
    Ok(Outcome::Ok)
}

fn show_data_dir((dir, source): (PathBuf, datadir::Source), env: &Env, out: &mut dyn Write) -> Result<()> {
    let how = match source {
        datadir::Source::Explicit => "--data-dir / KIT_DATA_DIR",
        datadir::Source::Saved => "saved by `kit data-dir set`",
        datadir::Source::Default => "default",
    };
    writeln!(out, "Data directory: {} ({how})", dir.display())?;
    if dir.exists() {
        let used = install::relocate::tree_size(&dir).unwrap_or(0);
        writeln!(out, "Used:           {}", format_bytes(used))?;
    } else {
        writeln!(out, "Used:           (does not exist yet)")?;
    }
    if let Ok(free) = env.space.available(&dir) {
        writeln!(out, "Free there:     {}", format_bytes(free))?;
    }
    Ok(())
}

fn status_cmd(args: &StatusArgs, env: &Env, out: &mut dyn Write) -> Result<Outcome> {
    let paths = paths_for(env, data_dir_of(&args.data_dir)?)?;
    let guard = StateGuard::open(&paths)?;
    if guard.packages.is_empty() {
        writeln!(out, "Nothing is installed. Try: kit install --profile mini")?;
        return Ok(Outcome::Ok);
    }
    let mut rows = vec![
        ["ID", "SIZE", "VERSION", "INSTALLED", "LICENSE"]
            .map(String::from)
            .to_vec(),
    ];
    for r in guard.packages.values() {
        rows.push(vec![
            r.id.clone(),
            format_bytes(r.size_bytes()),
            r.version
                .as_deref()
                .map_or("-".into(), |v| v.chars().take(10).collect()),
            portal::format_utc(r.installed_at),
            r.license.clone(),
        ]);
    }
    write!(out, "{}", table(&rows, &[1]))?;
    let port = guard.port.unwrap_or(DEFAULT_PORT);
    let sysctl = tools::find_in_path("systemctl", &env.search_path);
    let is_active = |unit: &str| {
        sysctl
            .as_ref()
            .and_then(|t| {
                env.runner
                    .run(tools::s(t), &["--user", "is-active", "--quiet", unit])
                    .ok()
            })
            .is_some_and(|o| o.success)
    };
    if !guard.library_files().is_empty() {
        writeln!(
            out,
            "\nContent server: {} at http://localhost:{port}/",
            if is_active(install::service::UNIT_NAME) {
                "running"
            } else {
                "NOT running (see: kit verify)"
            }
        )?;
        writeln!(
            out,
            "Landing page:   {}",
            paths.portal_dir().join("index.html").display()
        )?;
    }
    for (rec, sv) in guard.services() {
        writeln!(
            out,
            "\nService {}: {} at https://{} (direct: http://127.0.0.1:{}/)",
            rec.id,
            if is_active(&sv.unit) {
                "running"
            } else {
                "NOT running (see: kit verify)"
            },
            sv.host,
            sv.port
        )?;
        if let Some(c) = install::container::read_credentials(&paths, &rec.id) {
            writeln!(out, "  login: {} / {}", c.username, c.password)?;
        }
    }
    Ok(Outcome::Ok)
}

fn plan_cmd(
    catalog: &Catalog,
    args: &PlanArgs,
    http: &dyn Http,
    space: &dyn FreeSpace,
    env: &Env,
    out: &mut dyn Write,
) -> Result<Outcome> {
    let mut selection = selection_from(catalog, args.profile.as_deref(), &args.select)?;
    resolve_auto_model(catalog, &mut selection, http, env.runner, out)?;
    let data_dir = match &args.data_dir {
        Some(d) => d.clone(),
        None => xdg_dir("XDG_DATA_HOME", "")?,
    };
    let resolver = LiveResolver::new(http);
    let plan = plan::build(catalog, &selection, &resolver, space, &data_dir)?;
    if args.json {
        serde_json::to_writer_pretty(
            &mut *out,
            &serde_json::json!({ "plan": plan, "sufficient": plan.sufficient() }),
        )?;
        writeln!(out)?;
    } else {
        write!(out, "{}", plan::render(&plan))?;
    }
    Ok(if plan.sufficient() {
        Outcome::Ok
    } else {
        Outcome::InsufficientSpace
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::http::testing::FakeHttp;
    use crate::catalog::kiwix::{DEFAULT_BASE, KiwixClient};
    use crate::catalog::manifest::KiwixRef;
    use crate::install::runner::CmdOutput;
    use crate::install::runner::testing::{FakeRunner, system};
    use sha2::{Digest, Sha256};
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FixedSpace(u64);
    impl FreeSpace for FixedSpace {
        fn available(&self, _: &Path) -> io::Result<u64> {
            Ok(self.0)
        }
    }

    /// Range source for tests that must never download anything.
    struct NoRanges;
    impl RangeSource for NoRanges {
        fn read_range(
            &self,
            url: &str,
            _: u64,
            _: u64,
            _: u64,
            _: &mut Vec<u8>,
        ) -> Result<(), download::FetchError> {
            Err(download::FetchError::SourceUnusable(format!(
                "unexpected download of {url}"
            )))
        }
    }

    const OPDS: &str = include_str!("../tests/fixtures/kiwix/opds_wikipedia_de_all.xml");
    const META_NOPIC: &str = include_str!("../tests/fixtures/kiwix/meta4_wikipedia_de_all_nopic_2026-10.xml");
    const META_MINI: &str = include_str!("../tests/fixtures/kiwix/meta4_wikipedia_de_all_mini_2026-10.xml");
    const SHA: &str = "0e281a87af92a798297fc671f8b37004cb7874ac051e13876b7335be96649e59";

    fn write(dir: &Path, rel: &str, text: &str) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn kiwix_yaml(id: &str, flavour: &str) -> String {
        format!(
            "id: {id}\nname: Wikipedia DE {flavour}\ndescription: d\ncategory: wikipedia\ntype: zim\n\
             source:\n  kiwix: {{name: wikipedia_de_all, flavour: {flavour}, lang: deu}}\n\
             license: {{spdx: CC-BY-SA-4.0}}\nlanguages: [de]\n"
        )
    }

    /// Catalog with two Kiwix packages, one static package that depends on the first, and profiles.
    fn catalog_dir() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            "wikipedia/wiki_nopic.yaml",
            &kiwix_yaml("wiki_nopic", "nopic"),
        );
        write(
            d.path(),
            "wikipedia/wiki_mini.yaml",
            &kiwix_yaml("wiki_mini", "mini"),
        );
        write(
            d.path(),
            "games/game.yaml",
            &format!(
                "id: game\nname: Game\ndescription: d\ncategory: games\ntype: files\n\
                 source: {{url: 'https://example.org/game.tar'}}\nsha256: {SHA}\nsize_bytes: 1000000000\n\
                 license: {{spdx: GPL-3.0-or-later}}\ndepends_on: [wiki_mini]\n"
            ),
        );
        write(
            d.path(),
            "profiles/small.yaml",
            "id: small\nname: Small\ndescription: tiny\nbudget_bytes: 10000000000\npackages: [wiki_nopic, game]\n",
        );
        d
    }

    fn http() -> FakeHttp {
        let probe = FakeHttp::default();
        let url = KiwixClient::new(&probe, DEFAULT_BASE).query_url(&KiwixRef {
            name: "wikipedia_de_all".into(),
            flavour: None,
            lang: Some("deu".into()),
        });
        FakeHttp::default()
            .with(&url, OPDS)
            .with(
                "https://lb.download.kiwix.org/zim/wikipedia/wikipedia_de_all_nopic_2026-10.zim.meta4",
                META_NOPIC,
            )
            .with(
                "https://lb.download.kiwix.org/zim/wikipedia/wikipedia_de_all_mini_2026-10.zim.meta4",
                META_MINI,
            )
    }

    /// Everything outside the process that install commands touch, faked.
    struct Host {
        _dir: tempfile::TempDir,
        runner: FakeRunner,
        probe: FakeHttp,
        units: PathBuf,
        search_path: Vec<PathBuf>,
        ranges: Box<dyn RangeSource>,
    }

    impl Host {
        /// No tools installed, every command fails, nothing may be downloaded.
        fn none() -> Self {
            let dir = tempfile::tempdir().unwrap();
            Self {
                units: dir.path().join("units"),
                _dir: dir,
                runner: FakeRunner::new(|_, _| Ok(CmdOutput::failed("no host access in tests"))),
                probe: FakeHttp::default(),
                search_path: vec![],
                ranges: Box::new(NoRanges),
            }
        }

        /// kiwix-tools and systemctl present and healthy.
        fn healthy(ranges: Box<dyn RangeSource>) -> Self {
            let mut h = Self::none();
            let bin = h._dir.path().join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            for t in ["kiwix-manage", "kiwix-serve", "systemctl"] {
                crate::install::tools::fake_exe(&bin, t);
            }
            h.search_path = vec![bin];
            h.runner = system(true);
            h.ranges = ranges;
            h
        }
    }

    fn exec_on(
        host: &Host,
        dir: &Path,
        args: &[&str],
        http: &dyn Http,
        free: u64,
    ) -> (Result<Outcome>, String) {
        let mut argv = vec!["kit", "--catalog", dir.to_str().unwrap()];
        argv.extend_from_slice(args);
        let cli = Cli::try_parse_from(argv).unwrap();
        let mut out = Vec::new();
        let r = run_with(
            &cli,
            &mut out,
            &Env {
                http,
                space: &FixedSpace(free),
                ranges: &*host.ranges,
                runner: &host.runner,
                probe: &host.probe,
                unit_dir: host.units.clone(),
                quadlet_dir: host.units.join("quadlet"),
                search_path: host.search_path.clone(),
                user: Some("tester".into()),
                start_wait: Duration::ZERO,
                check_port: false,
                root: &host.runner,
                needs_sudo: false,
                home: host.units.clone(),
                hosts_path: host.units.join("hosts"),
                config_dir: host.units.join("config"),
            },
        );
        (r, String::from_utf8(out).unwrap())
    }

    fn exec(dir: &Path, args: &[&str], http: &dyn Http, free: u64) -> (Result<Outcome>, String) {
        exec_on(&Host::none(), dir, args, http, free)
    }

    #[test]
    fn plan_profile_prints_correct_size_table() {
        let d = catalog_dir();
        let (r, out) = exec(
            d.path(),
            &["plan", "--profile", "small", "--data-dir", "/data"],
            &http(),
            u64::MAX,
        );
        assert_eq!(r.unwrap(), Outcome::Ok);
        assert!(out.contains("wiki_nopic"), "{out}");
        assert!(out.contains("18.6 GB"), "{out}");
        assert!(out.contains("wiki_mini (dependency)"), "dependency listed: {out}");
        assert!(out.contains("4.7 GB"), "{out}");
        assert!(out.contains("1.0 GB"), "{out}");
        // 18585337585 + 4686161304 + 1000000000 = 24271498889 packages; reserve = largest (18585337585)
        assert!(out.contains("24.3 GB"), "{out}");
        assert!(out.contains("OK: fits"), "{out}");
    }

    #[test]
    fn plan_refuses_when_disk_is_too_small() {
        let d = catalog_dir();
        let (r, out) = exec(d.path(), &["plan", "--profile", "small"], &http(), 25_000_000_000);
        assert_eq!(r.unwrap(), Outcome::InsufficientSpace);
        assert_eq!(Outcome::InsufficientSpace.exit_code(), 3);
        assert!(out.contains("INSUFFICIENT DISK SPACE"), "{out}");
    }

    #[test]
    fn plan_json_is_machine_readable() {
        let d = catalog_dir();
        let (r, out) = exec(
            d.path(),
            &["plan", "--select", "wiki_mini", "--json"],
            &http(),
            u64::MAX,
        );
        assert_eq!(r.unwrap(), Outcome::Ok);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["sufficient"], true);
        assert_eq!(v["plan"]["total_bytes"], 4_686_161_304u64);
        assert_eq!(v["plan"]["items"][0]["type"], "zim");
    }

    #[test]
    fn plan_fails_cleanly_when_sizes_cannot_be_read() {
        let d = catalog_dir();
        let down = FakeHttp {
            fail: true,
            ..Default::default()
        };
        let (r, _) = exec(d.path(), &["plan", "--select", "wiki_nopic"], &down, u64::MAX);
        let msg = format!("{:#}", r.unwrap_err());
        assert!(
            msg.contains("cannot determine the size") && msg.contains("wiki_nopic"),
            "{msg}"
        );
    }

    #[test]
    fn plan_static_only_selection_needs_no_network() {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            "a.yaml",
            &format!(
                "id: a\nname: A\ndescription: d\ncategory: c\ntype: files\nsource: {{url: 'https://e.org/a'}}\n\
                 sha256: {SHA}\nsize_bytes: 10\nlicense: {{spdx: CC0-1.0}}\n"
            ),
        );
        let down = FakeHttp {
            fail: true,
            ..Default::default()
        };
        let (r, _) = exec(d.path(), &["plan", "--select", "a"], &down, u64::MAX);
        assert_eq!(r.unwrap(), Outcome::Ok);
        assert_eq!(down.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn plan_unknown_profile_and_package_are_errors() {
        let d = catalog_dir();
        let (r, _) = exec(d.path(), &["plan", "--profile", "nope"], &http(), u64::MAX);
        assert!(format!("{:#}", r.unwrap_err()).contains("unknown profile"));
        let (r, _) = exec(d.path(), &["plan", "--select", "nope"], &http(), u64::MAX);
        assert!(format!("{:#}", r.unwrap_err()).contains("unknown package"));
    }

    #[test]
    fn rate_parsing() {
        assert_eq!(parse_rate("1048576"), Ok(1_048_576));
        assert_eq!(parse_rate("500k"), Ok(500_000));
        assert_eq!(parse_rate("5M"), Ok(5_000_000));
        assert_eq!(parse_rate("2g"), Ok(2_000_000_000));
        for bad in ["", "0", "fast", "-5", "5MB", "99999999999999999999g"] {
            assert!(parse_rate(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn download_refuses_without_enough_space_and_fetches_nothing() {
        let d = catalog_dir();
        let (r, out) = exec(
            d.path(),
            &["download", "--profile", "small", "--data-dir", "/data"],
            &http(),
            1000,
        );
        assert_eq!(r.unwrap(), Outcome::InsufficientSpace);
        assert!(
            out.contains("INSUFFICIENT DISK SPACE") && out.contains("Nothing was downloaded"),
            "{out}"
        );
    }

    #[test]
    fn download_arguments_are_validated() {
        assert!(Cli::try_parse_from(["kit", "download"]).is_err());
        assert!(Cli::try_parse_from(["kit", "download", "--select", "a", "--jobs", "0"]).is_err());
        assert!(
            Cli::try_parse_from([
                "kit",
                "download",
                "--select",
                "a",
                "--limit-rate",
                "5M",
                "--jobs",
                "8"
            ])
            .is_ok()
        );
    }

    #[test]
    fn plan_needs_exactly_one_of_profile_or_select() {
        assert!(Cli::try_parse_from(["kit", "plan"]).is_err());
        assert!(Cli::try_parse_from(["kit", "plan", "--profile", "a", "--select", "b"]).is_err());
        assert!(Cli::try_parse_from(["kit", "plan", "--select", "a,b"]).is_ok());
    }

    #[test]
    fn list_shows_packages_and_filters_by_category() {
        let d = catalog_dir();
        let (r, out) = exec(d.path(), &["list"], &http(), 0);
        r.unwrap();
        assert!(
            out.contains("wiki_nopic") && out.contains("game") && out.contains("live"),
            "{out}"
        );
        assert!(out.contains("1.0 GB"), "static size shown: {out}");
        let (_, out) = exec(d.path(), &["list", "--category", "games"], &http(), 0);
        assert!(out.contains("game") && !out.contains("wiki_nopic"), "{out}");
        let (_, out) = exec(d.path(), &["list", "--json"], &http(), 0);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&out)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            3
        );
    }

    #[test]
    fn show_prints_live_data() {
        let d = catalog_dir();
        let (r, out) = exec(d.path(), &["show", "wiki_nopic"], &http(), 0);
        r.unwrap();
        assert!(
            out.contains("59af34df2f21e1824d96a534cfef0a7776b589ee215ad2a7f7bb3b6328ca30ba"),
            "{out}"
        );
        assert!(out.contains("18585337585 bytes, live"), "{out}");
        assert!(out.contains("CC-BY-SA-4.0"));
    }

    #[test]
    fn show_degrades_gracefully_without_network() {
        let d = catalog_dir();
        let down = FakeHttp {
            fail: true,
            ..Default::default()
        };
        let (r, out) = exec(d.path(), &["show", "wiki_nopic"], &down, 0);
        r.unwrap();
        assert!(out.contains("size:       unavailable"), "{out}");
        let (r, _) = exec(d.path(), &["show", "ghost"], &down, 0);
        assert!(r.is_err());
    }

    #[test]
    fn profiles_listing() {
        let d = catalog_dir();
        let (r, out) = exec(d.path(), &["profiles"], &http(), 0);
        r.unwrap();
        assert!(out.contains("small") && out.contains("10.0 GB"), "{out}");
    }

    #[test]
    fn broken_catalog_is_reported() {
        let d = catalog_dir();
        write(d.path(), "bad.yaml", "id: bad\n");
        let (r, _) = exec(d.path(), &["list"], &http(), 0);
        assert!(format!("{:#}", r.unwrap_err()).contains("bad.yaml"));
    }

    /// Serves one fixed byte string for every URL and counts requests.
    struct BytesRange {
        bytes: Vec<u8>,
        calls: std::sync::Arc<AtomicUsize>,
    }
    impl RangeSource for BytesRange {
        fn read_range(
            &self,
            _url: &str,
            start: u64,
            len: u64,
            _total: u64,
            buf: &mut Vec<u8>,
        ) -> Result<(), download::FetchError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            buf.clear();
            buf.extend_from_slice(&self.bytes[start as usize..(start + len) as usize]);
            Ok(())
        }
    }

    const ZIM_BYTES: &[u8] = b"pretend this is a ZIM file";

    /// A catalog with one static `zim` package and one `files` package.
    fn install_catalog() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let sha = crate::download::state::to_hex(&Sha256::digest(ZIM_BYTES));
        write(
            d.path(),
            "wiki.yaml",
            &format!(
                "id: wiki\nname: Test Wiki\ndescription: d\ncategory: c\ntype: zim\n\
                 source: {{url: 'http://127.0.0.1:1/wiki_2026-10.zim'}}\nsha256: {sha}\nsize_bytes: {}\n\
                 license: {{spdx: CC-BY-SA-4.0}}\n",
                ZIM_BYTES.len()
            ),
        );
        write(
            d.path(),
            "tool.yaml",
            &format!(
                "id: tool\nname: Tool\ndescription: d\ncategory: c\ntype: files\n\
                 source: {{url: 'http://127.0.0.1:1/tool.tar'}}\nsha256: {SHA}\nsize_bytes: 10\n\
                 license: {{spdx: CC0-1.0}}\n"
            ),
        );
        d
    }

    fn bytes_host() -> (Host, std::sync::Arc<AtomicUsize>) {
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let host = Host::healthy(Box::new(BytesRange {
            bytes: ZIM_BYTES.to_vec(),
            calls: calls.clone(),
        }));
        (host, calls)
    }

    #[test]
    fn install_status_verify_uninstall_roundtrip() {
        let cat = install_catalog();
        let data = tempfile::tempdir().unwrap();
        let dd = data.path().to_str().unwrap();
        let (mut host, calls) = bytes_host();
        host.probe = FakeHttp::default().with(
            "http://127.0.0.1:6589/catalog/v2/entries?count=1",
            "<feed><totalResults>1</totalResults></feed>",
        );

        let (r, out) = exec_on(
            &host,
            cat.path(),
            &["install", "--select", "wiki", "--data-dir", dd],
            &http(),
            u64::MAX,
        );
        assert_eq!(r.unwrap(), Outcome::Ok, "{out}");
        assert!(
            out.contains("installing wiki") && out.contains("http://localhost:6589/"),
            "{out}"
        );
        assert!(calls.load(Ordering::SeqCst) > 0);
        let lib = data.path().join("library/wiki_2026-10.zim");
        assert_eq!(std::fs::read(&lib).unwrap(), ZIM_BYTES);
        assert!(data.path().join("downloads/wiki/wiki_2026-10.zim").exists());
        assert!(host.units.join("kit-kiwix.service").exists());
        assert!(data.path().join("portal/index.html").exists());

        let (r, out) = exec_on(&host, cat.path(), &["status", "--data-dir", dd], &http(), 0);
        r.unwrap();
        assert!(
            out.contains("wiki") && out.contains("running") && out.contains("localhost:6589"),
            "{out}"
        );

        let (r, out) = exec_on(
            &host,
            cat.path(),
            &["verify", "--deep", "--data-dir", dd],
            &http(),
            0,
        );
        assert_eq!(r.unwrap(), Outcome::Ok, "{out}");
        assert!(out.contains("checks passed") && out.contains("checksum"), "{out}");

        // Running install again is a no-op: nothing downloaded, nothing reinstalled.
        let before = calls.load(Ordering::SeqCst);
        let (r, out) = exec_on(
            &host,
            cat.path(),
            &["install", "--select", "wiki", "--data-dir", dd],
            &http(),
            u64::MAX,
        );
        assert_eq!(r.unwrap(), Outcome::Ok);
        assert!(out.contains("wiki: already installed"), "{out}");
        assert_eq!(calls.load(Ordering::SeqCst), before);

        let (r, out) = exec_on(
            &host,
            cat.path(),
            &["uninstall", "wiki", "--purge", "--data-dir", dd],
            &http(),
            0,
        );
        r.unwrap();
        assert!(out.contains("uninstalled wiki"), "{out}");
        assert!(!lib.exists() && !host.units.join("kit-kiwix.service").exists());
        assert!(!data.path().join("downloads/wiki").exists());

        let (_, out) = exec_on(&host, cat.path(), &["status", "--data-dir", dd], &http(), 0);
        assert!(out.contains("Nothing is installed"), "{out}");
    }

    #[test]
    fn data_dir_set_move_carries_the_installation_to_another_place() {
        let cat = install_catalog();
        let root = tempfile::tempdir().unwrap();
        let (old, new) = (root.path().join("a"), root.path().join("disk/kit"));
        let (old_s, new_s) = (old.to_str().unwrap(), new.to_str().unwrap());
        let (mut host, _) = bytes_host();
        host.probe = FakeHttp::default().with(
            "http://127.0.0.1:6589/catalog/v2/entries?count=1",
            "<feed><totalResults>1</totalResults></feed>",
        );
        let (r, out) = exec_on(
            &host,
            cat.path(),
            &["install", "--select", "wiki", "--data-dir", old_s],
            &http(),
            u64::MAX,
        );
        assert_eq!(r.unwrap(), Outcome::Ok, "{out}");

        let (r, out) = exec_on(
            &host,
            cat.path(),
            &["data-dir", "show", "--data-dir", old_s],
            &http(),
            u64::MAX,
        );
        r.unwrap();
        assert!(out.contains(old_s) && out.contains("Used:"), "{out}");

        let (r, out) = exec_on(
            &host,
            cat.path(),
            &["data-dir", "set", new_s, "--move", "--data-dir", old_s],
            &http(),
            u64::MAX,
        );
        assert_eq!(r.unwrap(), Outcome::Ok, "{out}");
        assert!(out.contains("Moved"), "{out}");
        assert!(!old.exists() && new.join("library/wiki_2026-10.zim").exists());
        let unit = std::fs::read_to_string(host.units.join("kit-kiwix.service")).unwrap();
        assert!(unit.contains(new_s) && !unit.contains(old_s), "{unit}");
        assert_eq!(
            datadir::load(&host.units.join("config")).unwrap().as_deref(),
            Some(new.as_path()),
            "the new place is remembered"
        );

        // Still one installation, now found at the new place.
        let (r, out) = exec_on(&host, cat.path(), &["status", "--data-dir", new_s], &http(), 0);
        r.unwrap();
        assert!(out.contains("wiki") && out.contains("running"), "{out}");
        // A target that holds something is refused, and nothing is touched.
        let (r, _) = exec_on(
            &host,
            cat.path(),
            &["data-dir", "set", new_s, "--move", "--data-dir", new_s],
            &http(),
            u64::MAX,
        );
        assert!(r.is_err());
    }

    #[test]
    fn install_dry_run_changes_nothing() {
        let cat = install_catalog();
        let data = tempfile::tempdir().unwrap();
        let (host, calls) = bytes_host();
        let args = [
            "install",
            "--select",
            "wiki",
            "--dry-run",
            "--data-dir",
            data.path().to_str().unwrap(),
        ];
        let (r, out) = exec_on(&host, cat.path(), &args, &http(), u64::MAX);
        assert_eq!(r.unwrap(), Outcome::Ok);
        assert!(
            out.contains("Dry run") && out.contains("rebuild") && out.contains("127.0.0.1:6589"),
            "{out}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(host.runner.calls().is_empty());
        assert!(
            !host.units.exists()
                && !data.path().join("library").exists()
                && !data.path().join("downloads").exists()
        );
    }

    #[test]
    fn install_refuses_unsupported_types_before_downloading() {
        let cat = install_catalog();
        let data = tempfile::tempdir().unwrap();
        let (host, calls) = bytes_host();
        let (r, _) = exec_on(
            &host,
            cat.path(),
            &[
                "install",
                "--select",
                "wiki,tool",
                "--data-dir",
                data.path().to_str().unwrap(),
            ],
            &http(),
            u64::MAX,
        );
        let msg = format!("{:#}", r.unwrap_err());
        assert!(
            msg.contains("tool") && msg.contains("cannot be installed yet"),
            "{msg}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn install_without_kiwix_tools_fails_before_downloading() {
        let cat = install_catalog();
        let data = tempfile::tempdir().unwrap();
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let mut host = Host::healthy(Box::new(BytesRange {
            bytes: ZIM_BYTES.to_vec(),
            calls: calls.clone(),
        }));
        host.search_path.clear();
        let (r, _) = exec_on(
            &host,
            cat.path(),
            &[
                "install",
                "--select",
                "wiki",
                "--data-dir",
                data.path().to_str().unwrap(),
            ],
            &http(),
            u64::MAX,
        );
        let msg = format!("{:#}", r.unwrap_err());
        assert!(
            msg.contains("kiwix-manage") && msg.contains("Install it with"),
            "{msg}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn install_refuses_without_disk_space() {
        let cat = install_catalog();
        let data = tempfile::tempdir().unwrap();
        let (host, calls) = bytes_host();
        let args = [
            "install",
            "--select",
            "wiki",
            "--data-dir",
            data.path().to_str().unwrap(),
        ];
        let (r, out) = exec_on(&host, cat.path(), &args, &http(), 5);
        assert_eq!(r.unwrap(), Outcome::InsufficientSpace);
        assert!(out.contains("INSUFFICIENT DISK SPACE"), "{out}");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(!host.units.exists());
    }

    #[test]
    fn install_no_download_needs_the_file_and_verifies_it() {
        let cat = install_catalog();
        let data = tempfile::tempdir().unwrap();
        let dd = data.path().to_str().unwrap();
        let (host, calls) = bytes_host();
        let args = ["install", "--select", "wiki", "--no-download", "--data-dir", dd];
        let (r, _) = exec_on(&host, cat.path(), &args, &http(), u64::MAX);
        assert!(format!("{:#}", r.unwrap_err()).contains("kit download"));

        // A file with the right size but wrong content must be rejected by the checksum.
        write(
            data.path(),
            "downloads/wiki/wiki_2026-10.zim",
            &"x".repeat(ZIM_BYTES.len()),
        );
        let (r, _) = exec_on(&host, cat.path(), &args, &http(), u64::MAX);
        assert!(format!("{:#}", r.unwrap_err()).contains("checksum"));
        assert!(!data.path().join("library/wiki_2026-10.zim").exists());

        // The genuine file installs.
        std::fs::write(data.path().join("downloads/wiki/wiki_2026-10.zim"), ZIM_BYTES).unwrap();
        let (r, _) = exec_on(&host, cat.path(), &args, &http(), u64::MAX);
        assert_eq!(r.unwrap(), Outcome::Ok);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn verify_fails_loudly_when_the_server_is_down() {
        let cat = install_catalog();
        let data = tempfile::tempdir().unwrap();
        let dd = data.path().to_str().unwrap();
        let (mut host, _) = bytes_host();
        let (r, _) = exec_on(
            &host,
            cat.path(),
            &["install", "--select", "wiki", "--data-dir", dd],
            &http(),
            u64::MAX,
        );
        r.unwrap();
        host.probe = FakeHttp {
            fail: true,
            ..Default::default()
        };
        let (r, out) = exec_on(&host, cat.path(), &["verify", "--data-dir", dd], &http(), 0);
        assert_eq!(r.unwrap(), Outcome::ChecksFailed);
        assert_eq!(Outcome::ChecksFailed.exit_code(), 1);
        assert!(out.contains("FAIL") && out.contains("server answers"), "{out}");
    }

    #[test]
    fn net_needs_an_installed_package_and_the_tools_and_status_says_off() {
        let cat = install_catalog();
        let data = tempfile::tempdir().unwrap();
        let dd = data.path().to_str().unwrap();
        let (mut host, _) = bytes_host();
        host.probe = FakeHttp::default().with(
            "http://127.0.0.1:6589/catalog/v2/entries?count=1",
            "<feed><totalResults>1</totalResults></feed>",
        );
        let (r, _) = exec_on(
            &host,
            cat.path(),
            &["net", "enable", "--dry-run", "--data-dir", dd],
            &http(),
            0,
        );
        let e = r.unwrap_err().to_string();
        assert!(e.contains("no package is installed"), "{e}");

        let (r, _) = exec_on(
            &host,
            cat.path(),
            &["install", "--select", "wiki", "--data-dir", dd],
            &http(),
            u64::MAX,
        );
        r.unwrap();
        // The fake host has no caddy: a clear error, nothing touched.
        let (r, _) = exec_on(
            &host,
            cat.path(),
            &["net", "enable", "--dry-run", "--data-dir", dd],
            &http(),
            0,
        );
        let e = r.unwrap_err().to_string();
        assert!(e.contains("`caddy` not found"), "{e}");
        assert!(!data.path().join("net").exists());

        let (r, out) = exec_on(
            &host,
            cat.path(),
            &["net", "status", "--data-dir", dd],
            &http(),
            0,
        );
        assert_eq!(r.unwrap(), Outcome::ChecksFailed);
        assert!(out.contains("not enabled"), "{out}");
        let (r, out) = exec_on(
            &host,
            cat.path(),
            &["net", "disable", "--data-dir", dd],
            &http(),
            0,
        );
        assert_eq!(r.unwrap(), Outcome::Ok, "{out}");
    }

    #[test]
    fn container_service_installs_shows_its_login_and_uninstalls() {
        let cat = tempfile::tempdir().unwrap();
        write(
            cat.path(),
            "music.yaml",
            "id: music\nname: Music Server\ndescription: d\ncategory: services\ntype: container\n\
             source: {image: 'docker.io/example/music:1@sha256:0e281a87af92a798297fc671f8b37004cb7874ac051e13876b7335be96649e59'}\n\
             size_bytes: 1000\nlicense: {spdx: GPL-3.0-only}\n\
             service: {host: music.kit.local, port: 4533, health_path: /ping, provision: navidrome, \
             mounts: [{kind: data, target: /data}]}\n",
        );
        let data = tempfile::tempdir().unwrap();
        let dd = data.path().to_str().unwrap();
        let (mut host, calls) = bytes_host();
        crate::install::tools::fake_exe(&host.search_path[0], "podman");
        host.probe = FakeHttp::default().with("http://127.0.0.1:4533/ping", "pong");
        let (r, out) = exec_on(
            &host,
            cat.path(),
            &["install", "--select", "music", "--data-dir", dd],
            &http(),
            u64::MAX,
        );
        assert_eq!(r.unwrap(), Outcome::Ok, "{out}");
        assert_eq!(calls.load(Ordering::SeqCst), 0, "no download for a container");
        assert!(
            out.contains("installing music") && out.contains("https://music.kit.local"),
            "{out}"
        );
        assert!(host.units.join("quadlet/kit-music.container").exists());
        assert!(!out.contains("Content server"), "{out}");

        let (r, out) = exec_on(&host, cat.path(), &["status", "--data-dir", dd], &http(), 0);
        r.unwrap();
        assert!(
            out.contains("Service music")
                && out.contains("https://music.kit.local")
                && out.contains("login: admin /"),
            "{out}"
        );

        let (r, out) = exec_on(
            &host,
            cat.path(),
            &["install", "--select", "music", "--data-dir", dd],
            &http(),
            u64::MAX,
        );
        r.unwrap();
        assert!(out.contains("music: already installed"), "{out}");

        let (r, out) = exec_on(
            &host,
            cat.path(),
            &["uninstall", "music", "--data-dir", dd],
            &http(),
            0,
        );
        r.unwrap();
        assert!(
            out.contains("uninstalled music") && out.contains("--purge"),
            "{out}"
        );
        assert!(!host.units.join("quadlet/kit-music.container").exists());
    }

    #[test]
    fn net_arguments_are_validated() {
        assert!(Cli::try_parse_from(["kit", "net"]).is_err());
        assert!(Cli::try_parse_from(["kit", "net", "enable", "--listen-port", "80"]).is_err());
        assert!(Cli::try_parse_from(["kit", "net", "enable", "--dry-run", "--renew-ca"]).is_ok());
        assert!(Cli::try_parse_from(["kit", "net", "disable", "--remove-ca"]).is_ok());
        assert!(Cli::try_parse_from(["kit", "net", "check", "--samples", "5", "--seed", "1"]).is_ok());
    }

    #[test]
    fn uninstall_unknown_and_verify_empty_are_harmless() {
        let cat = install_catalog();
        let data = tempfile::tempdir().unwrap();
        let dd = data.path().to_str().unwrap();
        let (host, _) = bytes_host();
        let (r, out) = exec_on(
            &host,
            cat.path(),
            &["uninstall", "ghost", "--data-dir", dd],
            &http(),
            0,
        );
        assert_eq!(r.unwrap(), Outcome::Ok);
        assert!(out.contains("ghost is not installed"));
        let (r, out) = exec_on(&host, cat.path(), &["verify", "--data-dir", dd], &http(), 0);
        assert_eq!(r.unwrap(), Outcome::Ok);
        assert!(out.contains("Nothing is installed"));
        let (r, _) = exec_on(
            &host,
            cat.path(),
            &["verify", "ghost", "--data-dir", dd],
            &http(),
            0,
        );
        assert_eq!(r.unwrap(), Outcome::Ok, "empty install short-circuits");
    }

    #[test]
    fn install_arguments_are_validated() {
        assert!(Cli::try_parse_from(["kit", "install"]).is_err());
        assert!(Cli::try_parse_from(["kit", "install", "--select", "a", "--port", "80"]).is_err());
        assert!(
            Cli::try_parse_from(["kit", "install", "--select", "a", "--port", "6590", "--dry-run"]).is_ok()
        );
        assert!(Cli::try_parse_from(["kit", "uninstall"]).is_err());
        assert!(Cli::try_parse_from(["kit", "uninstall", "a", "b", "--purge"]).is_ok());
    }
}
