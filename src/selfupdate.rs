//! Program updates: find a newer `kit` among the GitHub releases of this repository, download it,
//! verify it and replace the executables next to the running one.
//!
//! Two channels: **stable** (releases that are not marked "pre-release" on GitHub) and **beta**
//! (every release, pre-releases included). The channel is a setting (`<config>/settings.json`).
//! The release process is described in `docs/releasing.md`.
//!
//! Network access goes through [`Http`], process execution through [`CommandRunner`]; tests inject
//! fakes. Nothing here touches the host except the folder of the executable being replaced.

use std::cmp::Ordering;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::catalog::http::Http;
use crate::install::runner::CommandRunner;

/// The version of this build. Release builds get it from the tag (`KIT_RELEASE_VERSION`, set by
/// `release.yml`), so no commit is needed to bump it; other builds use `Cargo.toml`.
pub const VERSION: &str = match option_env!("KIT_RELEASE_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

/// Where releases are listed (GitHub REST API; pre-releases are part of the list).
pub const DEFAULT_API: &str = "https://api.github.com/repos/TetrisIQ/blackout-tool/releases?per_page=30";

/// No release asset is larger than this.
const MAX_BINARY: u64 = 512 * 1024 * 1024;

// ── versions ───────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
enum Ident {
    Num(u64),
    Alpha(String),
}

impl Ord for Ident {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Ident::Num(a), Ident::Num(b)) => a.cmp(b),
            (Ident::Num(_), Ident::Alpha(_)) => Ordering::Less,
            (Ident::Alpha(_), Ident::Num(_)) => Ordering::Greater,
            (Ident::Alpha(a), Ident::Alpha(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for Ident {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// `MAJOR.MINOR.PATCH[-pre.release]` (semantic versioning; a leading `v` and `+build` are ignored).
/// A pre-release is older than the release it precedes: `0.3.0-beta.2 < 0.3.0`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    core: [u64; 3],
    pre: Vec<Ident>,
}

impl Version {
    pub fn parse(text: &str) -> Result<Self> {
        let t = text.trim();
        let t = t.strip_prefix('v').unwrap_or(t);
        let t = t.split('+').next().unwrap_or(t);
        let (core, pre) = match t.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (t, None),
        };
        let bad = || anyhow::anyhow!("{text:?} is not a version like 1.2.3 or 1.2.3-beta.1");
        let nums: Vec<u64> = core
            .split('.')
            .map(|p| p.parse::<u64>().map_err(|_| bad()))
            .collect::<Result<_>>()?;
        let [major, minor, patch] = nums[..] else {
            return Err(bad());
        };
        let pre = match pre {
            None => Vec::new(),
            Some(p) => p
                .split('.')
                .map(|id| {
                    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                        return Err(bad());
                    }
                    Ok(match id.parse::<u64>() {
                        Ok(n) => Ident::Num(n),
                        Err(_) => Ident::Alpha(id.to_string()),
                    })
                })
                .collect::<Result<_>>()?,
        };
        Ok(Self {
            core: [major, minor, patch],
            pre,
        })
    }

    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.core
            .cmp(&other.core)
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

// ── settings ───────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    Stable,
    Beta,
}

impl Channel {
    pub fn name(self) -> &'static str {
        match self {
            Channel::Stable => "stable",
            Channel::Beta => "beta",
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default)]
    beta: bool,
}

fn settings_path(config_dir: &Path) -> PathBuf {
    config_dir.join("settings.json")
}

pub fn load_channel(config_dir: &Path) -> Result<Channel> {
    let path = settings_path(config_dir);
    let s: Settings = match fs::read_to_string(&path) {
        Ok(t) => serde_json::from_str(&t).with_context(|| format!("{} is not valid", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Settings::default(),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    Ok(if s.beta { Channel::Beta } else { Channel::Stable })
}

pub fn save_channel(config_dir: &Path, channel: Channel) -> Result<()> {
    fs::create_dir_all(config_dir).with_context(|| format!("cannot create {}", config_dir.display()))?;
    let path = settings_path(config_dir);
    let tmp = path.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(&Settings {
        beta: channel == Channel::Beta,
    })?;
    fs::write(&tmp, text + "\n").with_context(|| format!("cannot write {}", tmp.display()))?;
    fs::rename(&tmp, &path).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(())
}

// ── finding an update ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

/// A newer release this machine can install.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Update {
    /// Without the leading `v`, e.g. `0.3.0-beta.1`.
    pub version: String,
    pub tag: String,
    pub prerelease: bool,
    /// The release notes written on GitHub.
    pub notes: String,
    /// The release page.
    pub url: String,
    pub size: u64,
    pub asset_url: String,
    pub sha256_url: String,
}

/// What `kit self-update check --json` prints and the window reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub current: String,
    pub channel: Channel,
    pub update: Option<Update>,
}

/// The CPU architecture in the names of release files (`x86_64`, `aarch64`).
pub fn arch() -> &'static str {
    std::env::consts::ARCH
}

/// Name of the archive of a release: `kit-<version>-<arch>-linux.tar.gz`.
pub fn asset_name(version: &str, arch: &str) -> String {
    format!("kit-{version}-{arch}-linux.tar.gz")
}

/// The newest release of `releases_json` (the GitHub list) that is newer than `current`, allowed
/// by `channel`, and has a file for `arch`. Drafts are never offered. The release's own
/// "pre-release" flag decides the channel; a pre-release is never offered to the stable channel,
/// whatever its tag says. Releases with a tag that is not a version are skipped.
pub fn find_update(
    releases_json: &str,
    current: &Version,
    channel: Channel,
    arch: &str,
) -> Result<Option<Update>> {
    let releases: Vec<GhRelease> = serde_json::from_str(releases_json)
        .context("the release list from GitHub is not what was expected")?;
    let mut best: Option<(Version, Update)> = None;
    for r in releases {
        if r.draft || (r.prerelease && channel == Channel::Stable) {
            continue;
        }
        let Ok(v) = Version::parse(&r.tag_name) else {
            continue;
        };
        if v <= *current || best.as_ref().is_some_and(|(b, _)| v <= *b) {
            continue;
        }
        let version = r.tag_name.trim().trim_start_matches('v').to_string();
        let want = asset_name(&version, arch);
        let want_sha = format!("{want}.sha256");
        let find = |name: &str| r.assets.iter().find(|a| a.name == name);
        let (Some(archive), Some(sha)) = (find(&want), find(&want_sha)) else {
            continue;
        };
        best = Some((
            v,
            Update {
                version,
                tag: r.tag_name.clone(),
                prerelease: r.prerelease,
                notes: r.body.unwrap_or_default().trim().to_string(),
                url: r.html_url.clone(),
                size: archive.size,
                asset_url: archive.browser_download_url.clone(),
                sha256_url: sha.browser_download_url.clone(),
            },
        ));
    }
    Ok(best.map(|(_, u)| u))
}

/// Accepts `https://` URLs, and plain `http://` only for a loopback host (tests, local mirrors).
/// URLs with user info (`http://127.0.0.1:80@evil.example/`) are refused: the text before `@`
/// would pass for a loopback host while the request goes elsewhere.
pub fn require_secure_url(url: &str) -> Result<()> {
    let authority = |rest: &str| rest.split(['/', '?', '#']).next().unwrap_or_default().to_string();
    if let Some(rest) = url.strip_prefix("https://") {
        if authority(rest).contains('@') {
            bail!("the URL {url:?} must not contain user info");
        }
        return Ok(());
    }
    if let Some(rest) = url.strip_prefix("http://") {
        let auth = authority(rest);
        if auth.contains('@') {
            bail!("the URL {url:?} must not contain user info");
        }
        let local = ["127.0.0.1", "localhost", "[::1]"].iter().any(|h| {
            auth.strip_prefix(h)
                .is_some_and(|r| r.is_empty() || r.starts_with(':'))
        });
        if local {
            return Ok(());
        }
    }
    bail!("the URL {url:?} must be https://");
}

/// Asks GitHub for the release list and returns the update for `current`, if any. The download
/// URLs of the update are checked here, before anything is downloaded.
pub fn check(http: &dyn Http, api_url: &str, current: &str, channel: Channel) -> Result<Report> {
    let cur = Version::parse(current)?;
    let json = http
        .get(api_url)
        .map_err(|e| anyhow::anyhow!("cannot ask GitHub for releases: {e}"))?;
    let update = find_update(&json, &cur, channel, arch())?;
    if let Some(u) = &update {
        require_secure_url(&u.asset_url).context("the release file")?;
        require_secure_url(&u.sha256_url).context("the release checksum")?;
    }
    Ok(Report {
        current: current.to_string(),
        channel,
        update,
    })
}

// ── installing ─────────────────────────────────────────────────────────────────────────────

/// A staging folder next to the executables (same file system, so `rename` is atomic); removed
/// again when dropped, whatever happened.
struct Staging(PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The first 64-hex-digit word of a `.sha256` file (`<hash>  <name>` or just `<hash>`).
fn parse_sha256_file(text: &str) -> Result<String> {
    let word = text.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
    if word.len() == 64 && word.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(word)
    } else {
        bail!("the checksum file of the release is not a SHA-256")
    }
}

/// Unpacks `kit` and `kit-gui` (nothing else, no paths) from the `.tar.gz` into `dir`; returns
/// the names found.
fn unpack(archive: &Path, dir: &Path) -> Result<Vec<&'static str>> {
    let file = fs::File::open(archive)?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(file));
    let mut found = Vec::new();
    for entry in tar.entries().context("the downloaded archive is not a .tar.gz")? {
        let mut entry = entry.context("the downloaded archive is damaged")?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path()?.into_owned();
        let name = match path.strip_prefix(".").unwrap_or(&path).to_str() {
            Some("kit") => "kit",
            Some("kit-gui") => "kit-gui",
            _ => continue,
        };
        if entry.size() > MAX_BINARY {
            bail!("{name} in the archive is larger than {MAX_BINARY} bytes");
        }
        let dest = dir.join(name);
        let mut out = fs::File::create(&dest)?;
        std::io::copy(&mut entry.by_ref().take(MAX_BINARY), &mut out)?;
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o755))?;
        found.push(name);
    }
    Ok(found)
}

/// Result of [`install`].
#[derive(Debug)]
pub struct Installed {
    pub version: String,
    /// Files that were replaced.
    pub replaced: Vec<PathBuf>,
}

/// Downloads `update`, checks its SHA-256, lets the new `kit` report its version, and then
/// replaces `exe` (the running `kit`) and, when it sits next to it, `kit-gui`.
///
/// Every file is renamed over the old one, so a running process keeps working and a failure
/// before the first rename changes nothing. Folders that cannot be written (a package manager
/// owns them) are reported, not worked around.
pub fn install(
    http: &dyn Http,
    update: &Update,
    exe: &Path,
    runner: &dyn CommandRunner,
) -> Result<Installed> {
    require_secure_url(&update.asset_url).context("the release file")?;
    require_secure_url(&update.sha256_url).context("the release checksum")?;
    let dir = exe.parent().context("the kit executable has no folder")?;
    let stage = Staging(dir.join(format!(".kit-update-{}", std::process::id())));
    fs::create_dir_all(&stage.0).with_context(|| {
        format!(
            "cannot write to {}. If a package manager installed kit there, update it with that; \
             otherwise run kit from a folder you own",
            dir.display()
        )
    })?;

    let archive = stage.0.join("release.tar.gz");
    let (_, got) = http
        .get_file(&update.asset_url, &archive)
        .map_err(|e| anyhow::anyhow!("download failed: {e}"))?;
    let want = parse_sha256_file(
        &http
            .get(&update.sha256_url)
            .map_err(|e| anyhow::anyhow!("cannot read the checksum of the release: {e}"))?,
    )?;
    if got != want {
        bail!(
            "the download of kit {} does not match its checksum; nothing was changed",
            update.version
        );
    }

    let names = unpack(&archive, &stage.0)?;
    if !names.contains(&"kit") {
        bail!(
            "the archive of kit {} has no `kit` program; nothing was changed",
            update.version
        );
    }
    let staged_kit = stage.0.join("kit");
    let staged_kit = staged_kit.to_str().context("the folder name is not valid text")?;
    let out = runner
        .run(staged_kit, &["--version"])
        .context("the downloaded kit cannot be started")?;
    if !out.success || !out.stdout.contains(&update.version) {
        bail!(
            "the downloaded kit does not report version {} (it said {:?}); nothing was changed",
            update.version,
            out.stdout.trim()
        );
    }

    let mut targets = vec![("kit", exe.to_path_buf())];
    let gui = exe.with_file_name("kit-gui");
    if names.contains(&"kit-gui") && gui.is_file() {
        targets.push(("kit-gui", gui));
    }
    let mut replaced = Vec::new();
    for (name, dest) in targets {
        fs::rename(stage.0.join(name), &dest).with_context(|| {
            format!(
                "cannot replace {}{}",
                dest.display(),
                if replaced.is_empty() {
                    String::new()
                } else {
                    format!(" (already replaced: {replaced:?})")
                }
            )
        })?;
        replaced.push(dest);
    }
    Ok(Installed {
        version: update.version.clone(),
        replaced,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::http::HttpError;
    use crate::install::runner::CmdOutput;
    use std::collections::HashMap;
    use std::io::Write;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    #[test]
    fn versions_parse_and_order_like_semver() {
        assert_eq!(v("v1.2.3"), v("1.2.3"));
        assert!(v("1.2.10") > v("1.2.9"));
        assert!(v("0.3.0-beta.1") < v("0.3.0-beta.2"));
        assert!(v("0.3.0-beta.2") < v("0.3.0-beta.10"));
        assert!(v("0.3.0-alpha") < v("0.3.0-beta"));
        assert!(v("0.3.0-beta.9") < v("0.3.0"));
        assert!(v("0.3.0") < v("0.3.1-beta.1"));
        assert!(v("1.0.0-1") < v("1.0.0-alpha"));
        assert_eq!(v("1.0.0+build5"), v("1.0.0"));
        assert!(v("1.0.0-rc.1").is_prerelease() && !v("1.0.0").is_prerelease());
        for bad in ["", "1", "1.2", "1.2.x", "1.2.3-", "1.2.3-a..b", "latest"] {
            assert!(Version::parse(bad).is_err(), "{bad:?} should not parse");
        }
    }

    fn release(tag: &str, pre: bool, draft: bool, with_assets: bool) -> String {
        let version = tag.trim_start_matches('v');
        let name = asset_name(version, "x86_64");
        let assets = if with_assets {
            format!(
                r#"[{{"name":"{name}","browser_download_url":"https://dl/{tag}/{name}","size":1234}},
                    {{"name":"{name}.sha256","browser_download_url":"https://dl/{tag}/{name}.sha256","size":90}}]"#
            )
        } else {
            "[]".into()
        };
        format!(
            r#"{{"tag_name":"{tag}","prerelease":{pre},"draft":{draft},"body":"notes of {tag}",
                "html_url":"https://github.com/o/r/releases/tag/{tag}","assets":{assets}}}"#
        )
    }

    fn list(items: &[String]) -> String {
        format!("[{}]", items.join(","))
    }

    fn find(json: &str, current: &str, channel: Channel) -> Option<String> {
        find_update(json, &v(current), channel, "x86_64")
            .unwrap()
            .map(|u| u.version)
    }

    #[test]
    fn stable_channel_ignores_prereleases_and_drafts() {
        let json = list(&[
            release("v0.4.0-beta.1", true, false, true),
            release("v0.3.5", false, true, true),
            release("v0.3.0", false, false, true),
            release("v0.2.0", false, false, true),
        ]);
        assert_eq!(find(&json, "0.2.0", Channel::Stable).as_deref(), Some("0.3.0"));
        assert_eq!(find(&json, "0.3.0", Channel::Stable), None);
        assert_eq!(find(&json, "0.9.0", Channel::Stable), None, "never a downgrade");
    }

    #[test]
    fn beta_channel_offers_the_newest_of_all() {
        let json = list(&[
            release("v0.4.0-beta.1", true, false, true),
            release("v0.4.0-beta.2", true, false, true),
            release("v0.3.0", false, false, true),
        ]);
        assert_eq!(
            find(&json, "0.3.0", Channel::Beta).as_deref(),
            Some("0.4.0-beta.2")
        );
        assert_eq!(find(&json, "0.4.0-beta.2", Channel::Beta), None);
        // The final release replaces its own betas.
        let json = list(&[
            release("v0.4.0", false, false, true),
            release("v0.4.0-beta.2", true, false, true),
        ]);
        assert_eq!(
            find(&json, "0.4.0-beta.2", Channel::Beta).as_deref(),
            Some("0.4.0")
        );
        // A beta user running an older stable gets the beta; the update says it is a pre-release.
        let json = list(&[release("v0.4.0-beta.1", true, false, true)]);
        let u = find_update(&json, &v("0.3.0"), Channel::Beta, "x86_64")
            .unwrap()
            .unwrap();
        assert!(u.prerelease);
        assert_eq!(u.notes, "notes of v0.4.0-beta.1");
        assert_eq!(u.size, 1234);
    }

    #[test]
    fn the_github_flag_not_the_tag_decides_the_channel() {
        // A pre-release with a plain tag must not reach stable users.
        let json = list(&[release("v0.5.0", true, false, true)]);
        assert_eq!(find(&json, "0.3.0", Channel::Stable), None);
        assert_eq!(find(&json, "0.3.0", Channel::Beta).as_deref(), Some("0.5.0"));
    }

    #[test]
    fn releases_without_a_file_for_this_machine_are_skipped() {
        let json = list(&[
            release("v0.4.0", false, false, false),
            release("v0.3.0", false, false, true),
            release("nightly", false, false, true),
        ]);
        assert_eq!(find(&json, "0.2.0", Channel::Stable).as_deref(), Some("0.3.0"));
        assert_eq!(
            find_update(&json, &v("0.2.0"), Channel::Stable, "riscv64").unwrap(),
            None
        );
        assert!(find_update("not json", &v("0.2.0"), Channel::Stable, "x86_64").is_err());
    }

    #[test]
    fn plain_http_only_for_a_real_loopback_host() {
        for ok in [
            "https://api.github.com/x",
            "http://127.0.0.1:8080/r",
            "http://localhost/r",
            "http://[::1]:1/r",
        ] {
            assert!(require_secure_url(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://example.com/r",
            "http://127.0.0.1:80@evil.example/r",
            "http://localhost@evil.example/",
            "http://127.0.0.1.evil.example/r",
            "https://user:pw@example.com/r",
            "ftp://x/",
        ] {
            assert!(require_secure_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn channel_setting_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("kit");
        assert_eq!(load_channel(&cfg).unwrap(), Channel::Stable);
        save_channel(&cfg, Channel::Beta).unwrap();
        assert_eq!(load_channel(&cfg).unwrap(), Channel::Beta);
        save_channel(&cfg, Channel::Stable).unwrap();
        assert_eq!(load_channel(&cfg).unwrap(), Channel::Stable);
        fs::write(cfg.join("settings.json"), "{ nope").unwrap();
        assert!(load_channel(&cfg).is_err());
    }

    // ── install ──

    struct FakeHttp {
        files: HashMap<String, Vec<u8>>,
    }

    impl Http for FakeHttp {
        fn get(&self, url: &str) -> Result<String, HttpError> {
            self.files
                .get(url)
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .ok_or_else(|| HttpError::Request {
                    url: url.into(),
                    message: "404".into(),
                })
        }
        fn get_file(&self, url: &str, dest: &Path) -> Result<(u64, String), HttpError> {
            use sha2::{Digest, Sha256};
            let b = self.files.get(url).ok_or_else(|| HttpError::Request {
                url: url.into(),
                message: "404".into(),
            })?;
            fs::write(dest, b).unwrap();
            let hex = Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect();
            Ok((b.len() as u64, hex))
        }
    }

    struct FakeVersion(String);

    impl CommandRunner for FakeVersion {
        fn run(&self, _program: &str, _args: &[&str]) -> std::io::Result<CmdOutput> {
            Ok(CmdOutput {
                success: true,
                stdout: format!("kit {}\n", self.0),
                stderr: String::new(),
            })
        }
    }

    fn tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        for (name, data) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            tar.append_data(&mut h, name, *data).unwrap();
        }
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&tar.into_inner().unwrap()).unwrap();
        gz.finish().unwrap()
    }

    fn sha(b: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect()
    }

    fn update(version: &str) -> Update {
        Update {
            version: version.into(),
            tag: format!("v{version}"),
            prerelease: false,
            notes: String::new(),
            url: String::new(),
            size: 0,
            asset_url: "https://dl/a.tar.gz".into(),
            sha256_url: "https://dl/a.tar.gz.sha256".into(),
        }
    }

    fn http_with(archive: Vec<u8>, sha_text: String) -> FakeHttp {
        FakeHttp {
            files: HashMap::from([
                ("https://dl/a.tar.gz".to_string(), archive),
                ("https://dl/a.tar.gz.sha256".to_string(), sha_text.into_bytes()),
            ]),
        }
    }

    #[test]
    fn install_replaces_kit_and_the_window_next_to_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (kit, gui) = (tmp.path().join("kit"), tmp.path().join("kit-gui"));
        fs::write(&kit, "old kit").unwrap();
        fs::write(&gui, "old gui").unwrap();
        let archive = tar_gz(&[("kit", b"new kit"), ("kit-gui", b"new gui"), ("README", b"x")]);
        let http = http_with(archive.clone(), format!("{}  a.tar.gz\n", sha(&archive)));
        let done = install(&http, &update("0.3.0"), &kit, &FakeVersion("0.3.0".into())).unwrap();
        assert_eq!(done.replaced.len(), 2);
        assert_eq!(fs::read_to_string(&kit).unwrap(), "new kit");
        assert_eq!(fs::read_to_string(&gui).unwrap(), "new gui");
        assert_eq!(fs::metadata(&kit).unwrap().permissions().mode() & 0o111, 0o111);
        // Nothing is left behind next to the programs.
        let mut names: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["kit", "kit-gui"]);
    }

    #[test]
    fn the_window_is_not_added_when_it_was_not_there() {
        let tmp = tempfile::tempdir().unwrap();
        let kit = tmp.path().join("kit");
        fs::write(&kit, "old").unwrap();
        let archive = tar_gz(&[("./kit", b"new"), ("./kit-gui", b"gui")]);
        let http = http_with(archive.clone(), sha(&archive));
        install(&http, &update("0.3.0"), &kit, &FakeVersion("0.3.0".into())).unwrap();
        assert_eq!(fs::read_to_string(&kit).unwrap(), "new");
        assert!(!tmp.path().join("kit-gui").exists());
    }

    #[test]
    fn a_wrong_checksum_changes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let kit = tmp.path().join("kit");
        fs::write(&kit, "old").unwrap();
        let archive = tar_gz(&[("kit", b"new")]);
        let http = http_with(archive, "0".repeat(64));
        let e = install(&http, &update("0.3.0"), &kit, &FakeVersion("0.3.0".into())).unwrap_err();
        assert!(e.to_string().contains("checksum"), "{e}");
        assert_eq!(fs::read_to_string(&kit).unwrap(), "old");
        assert_eq!(
            fs::read_dir(tmp.path()).unwrap().count(),
            1,
            "staging folder removed"
        );
    }

    #[test]
    fn a_kit_of_another_version_or_a_broken_archive_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let kit = tmp.path().join("kit");
        fs::write(&kit, "old").unwrap();
        let archive = tar_gz(&[("kit", b"new")]);
        let http = http_with(archive.clone(), sha(&archive));
        let e = install(&http, &update("0.3.0"), &kit, &FakeVersion("0.2.9".into())).unwrap_err();
        assert!(e.to_string().contains("does not report version 0.3.0"), "{e}");

        let no_kit = tar_gz(&[("other", b"x"), ("sub/kit", b"evil")]);
        let http = http_with(no_kit.clone(), sha(&no_kit));
        let e = install(&http, &update("0.3.0"), &kit, &FakeVersion("0.3.0".into())).unwrap_err();
        assert!(e.to_string().contains("no `kit` program"), "{e}");

        let junk = b"not an archive".to_vec();
        let http = http_with(junk.clone(), sha(&junk));
        assert!(install(&http, &update("0.3.0"), &kit, &FakeVersion("0.3.0".into())).is_err());
        assert_eq!(fs::read_to_string(&kit).unwrap(), "old");
    }

    #[test]
    fn sha256_file_formats() {
        let h = "ab".repeat(32);
        assert_eq!(parse_sha256_file(&format!("{h}  file.tar.gz\n")).unwrap(), h);
        assert_eq!(parse_sha256_file(&h.to_uppercase()).unwrap(), h);
        assert!(parse_sha256_file("<html>").is_err());
        assert!(parse_sha256_file("").is_err());
    }
}
