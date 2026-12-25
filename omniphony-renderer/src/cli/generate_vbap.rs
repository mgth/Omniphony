//! `orender generate-vbap`: sample the gain tables a config renders on, and
//! write them to a file (`docs/from-file-evaluator-architecture.md`).
//!
//! The tables are those of the config's own render section, for the layout
//! given or the config's: nothing about them is chosen here, or a renderer
//! started on that config would ask for others.

use anyhow::{Context, Result, ensure};
use orender_engine::bridge_loader::resolve_bridges;
use orender_engine::table_file::{bridge_grid_hint, sample_tables};
use renderer::config::{Config, ConfigLoadStatus, default_config_path};

use super::command::{Cli, GenerateVbapArgs};

pub fn cmd_generate_vbap(args: &GenerateVbapArgs, cli: &Cli) -> Result<()> {
    ensure!(
        args.az_res.is_none() && args.el_res.is_none() && args.spread_res.is_none(),
        "--az-res, --el-res and --spread-res are gone: the tables are sampled on the grid the \
         config renders on (`evaluation_grid` and the `evaluation_*` keys of its render section)"
    );
    let config = match cli.config.clone().or_else(default_config_path) {
        Some(path) => match Config::load_or_default_with_status(&path) {
            // The default one may be missing, as for a render.
            (_, ConfigLoadStatus::Missing) if cli.config.is_some() => {
                anyhow::bail!("there is no config file at {}", path.display())
            }
            (_, ConfigLoadStatus::ParseError) => {
                anyhow::bail!("{} cannot be read, fix it first", path.display())
            }
            (config, _) => config,
        },
        None => Config::default(),
    };
    let render = config.render.unwrap_or_default();
    let hint = bridge_grid_hint(resolve_bridges(&args.bridge_paths, &render.bridges()));
    let hint = match hint {
        Err(error) if !args.bridge_paths.is_empty() => return Err(error),
        hint => hint,
    };
    let tables = sample_tables(render, args.speaker_layout.as_deref(), hint)?;
    let bytes = tables.to_bytes()?;
    std::fs::write(&args.output, &bytes)
        .with_context(|| format!("cannot write {}", args.output.display()))?;
    println!(
        "{}: {} gain table(s), {} bytes",
        args.output.display(),
        tables.len(),
        bytes.len()
    );
    Ok(())
}
