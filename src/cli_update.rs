//! `kit self-update`: look for a newer release of kit on GitHub, install it, choose the channel.

use std::io::Write;

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand, ValueEnum};

use crate::cli::{Env, Outcome};
use crate::plan::format_bytes;
use crate::selfupdate::{self, Channel};

#[derive(Debug, Args)]
pub struct SelfUpdateArgs {
    /// Where the list of releases comes from (tests and mirrors); default: GitHub
    #[arg(long, global = true, env = "KIT_UPDATE_API", hide = true)]
    pub api: Option<String>,

    #[command(subcommand)]
    pub action: Option<SelfUpdateAction>,
}

#[derive(Debug, Subcommand)]
pub enum SelfUpdateAction {
    /// Look for a newer release (the default); changes nothing
    Check {
        #[arg(long)]
        json: bool,
    },
    /// Download the newer release, verify it and replace `kit` (and `kit-gui` next to it)
    Install,
    /// Show or set the channel: `stable` (releases) or `beta` (also GitHub pre-releases)
    Channel { channel: Option<ChannelArg> },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ChannelArg {
    Stable,
    Beta,
}

fn api_url(args: &SelfUpdateArgs) -> Result<String> {
    let url = args
        .api
        .clone()
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| selfupdate::DEFAULT_API.into());
    selfupdate::require_secure_url(&url)?;
    Ok(url)
}

pub fn self_update_cmd(
    args: &SelfUpdateArgs,
    env: &Env,
    offline: bool,
    out: &mut dyn Write,
) -> Result<Outcome> {
    // An explicit channel change must work even when the saved settings are unreadable, so the
    // saved channel is loaded only by the actions that need it.
    if let Some(SelfUpdateAction::Channel { channel: Some(c) }) = &args.action {
        let c = match c {
            ChannelArg::Stable => Channel::Stable,
            ChannelArg::Beta => Channel::Beta,
        };
        selfupdate::save_channel(&env.config_dir, c)?;
        writeln!(out, "channel: {}", c.name())?;
        return Ok(Outcome::Ok);
    }
    let channel = selfupdate::load_channel(&env.config_dir)?;
    match args
        .action
        .as_ref()
        .unwrap_or(&SelfUpdateAction::Check { json: false })
    {
        SelfUpdateAction::Check { json } => {
            if offline {
                bail!("cannot look for updates with --offline");
            }
            let report = selfupdate::check(env.probe, &api_url(args)?, selfupdate::VERSION, channel)?;
            if *json {
                serde_json::to_writer_pretty(&mut *out, &report)?;
                writeln!(out)?;
                return Ok(Outcome::Ok);
            }
            writeln!(out, "kit {} ({} channel)", report.current, channel.name())?;
            match &report.update {
                None => writeln!(out, "up to date")?,
                Some(u) => {
                    let kind = if u.prerelease { " (beta)" } else { "" };
                    writeln!(
                        out,
                        "update available: {}{kind}, {}",
                        u.version,
                        format_bytes(u.size)
                    )?;
                    writeln!(out, "  {}", u.url)?;
                    if !u.notes.is_empty() {
                        for line in u.notes.lines().take(12) {
                            writeln!(out, "  | {line}")?;
                        }
                    }
                    writeln!(out, "install it with: kit self-update install")?;
                }
            }
        }
        SelfUpdateAction::Install => {
            if offline {
                bail!("cannot install updates with --offline");
            }
            let report = selfupdate::check(env.probe, &api_url(args)?, selfupdate::VERSION, channel)?;
            let Some(update) = report.update else {
                writeln!(
                    out,
                    "kit {} is up to date ({} channel)",
                    report.current,
                    channel.name()
                )?;
                return Ok(Outcome::Ok);
            };
            let exe = std::env::current_exe()
                .and_then(std::fs::canonicalize)
                .context("cannot find the kit executable")?;
            writeln!(
                out,
                "installing kit {} ({})",
                update.version,
                format_bytes(update.size)
            )?;
            let done = selfupdate::install(env.probe, &update, &exe, env.runner)?;
            for p in &done.replaced {
                writeln!(out, "replaced {}", p.display())?;
            }
            writeln!(out, "updated to {}; restart kit-gui to use it", done.version)?;
        }
        SelfUpdateAction::Channel { channel: None } => writeln!(out, "{}", channel.name())?,
        SelfUpdateAction::Channel { channel: Some(_) } => unreachable!("handled above"),
    }
    Ok(Outcome::Ok)
}
