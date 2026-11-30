//! Emergency Offline Kit: downloads and installs a curated set of offline knowledge and
//! entertainment. See `ROADMAP.md` and `docs/decisions.md`.

pub mod ai;
pub mod archive;
pub mod catalog;
pub mod cli;
pub mod cli_catalog;
pub mod cli_net;
pub mod cli_spell;
pub mod cli_update;
pub mod datadir;
pub mod diskspace;
pub mod hw;
pub mod mapsearch;
pub mod plan;
pub mod selfupdate;
pub mod spell;

// Placeholders for later phases; each gets its content in the phase named in ROADMAP.md.
pub mod download;
pub mod install;
pub mod netcfg;
pub mod services;
pub mod ui;
pub mod zimfile;
