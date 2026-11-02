// SPDX-License-Identifier: GPL-3.0-only
//! `surf-migrate-legacy` — copy legacy kovi tables into surf_* tables.
//!
//! Dry-run by default: reads the source, prints the JSON report (counts and
//! lossy fields) and writes nothing. `--apply` runs surf migrations on the
//! target and upserts in one transaction (re-runs converge; idempotent).

use std::str::FromStr;

use sqlx_postgres::{PgConnectOptions, PgPoolOptions};
use surf::legacy::{self, AccessList, Options};

const USAGE: &str = "\
usage: surf-migrate-legacy --source-url <postgres-url> [options]

  --source-url URL      legacy kovi database (opened read-only); env SURF_LEGACY_DATABASE_URL
  --target-url URL      database receiving surf_* tables (default: source url)
  --character ID        character id for memory rows (default: xiaojingyu)
  --owner-qq N          owner QQ; their person-scoped memories become owner_related
  --plugin-toml PATH    kovi.plugin.toml to read [model.access_list] (whitelist) from
  --apply               actually write (default is --dry-run)
  --dry-run             explicit dry run (default)
  -h, --help            this text";

fn main() -> anyhow::Result<()> {
    let mut source = std::env::var("SURF_LEGACY_DATABASE_URL").ok();
    let mut target = None;
    let mut character = "xiaojingyu".to_string();
    let mut owner_qq = None;
    let mut plugin_toml = None;
    let mut apply = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .ok_or_else(|| anyhow::anyhow!("{arg} needs a value\n{USAGE}"))
        };
        match arg.as_str() {
            "--source-url" => source = Some(value()?),
            "--target-url" => target = Some(value()?),
            "--character" => character = value()?,
            "--owner-qq" => owner_qq = Some(value()?.parse::<i64>()?),
            "--plugin-toml" => plugin_toml = Some(value()?),
            "--apply" => apply = true,
            "--dry-run" => apply = false,
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            other => anyhow::bail!("unknown argument {other}\n{USAGE}"),
        }
    }
    let source = source.ok_or_else(|| anyhow::anyhow!("--source-url is required\n{USAGE}"))?;
    let access_list = match plugin_toml {
        Some(path) => AccessList::from_plugin_toml(&std::fs::read_to_string(path)?)?,
        None => None,
    };
    let opts = Options {
        character_id: character.clone(),
        owner_qq,
        access_list,
        now_ms: chrono::Utc::now().timestamp_millis() as f64,
    };
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async move {
            let src_opts = PgConnectOptions::from_str(&source)?
                .options([("default_transaction_read_only", "on")]);
            let src = PgPoolOptions::new()
                .max_connections(2)
                .connect_with(src_opts)
                .await?;
            let mut plan = legacy::plan(&src, &opts).await?;
            plan.report.dry_run = !apply;
            if apply {
                let tgt = surf::pg::connect(target.as_deref().unwrap_or(&source)).await?;
                legacy::apply(&tgt, &character, &plan).await?;
            }
            println!("{}", serde_json::to_string_pretty(&plan.report)?);
            if !apply {
                eprintln!("dry run: nothing written; re-run with --apply to write surf_* rows");
            }
            anyhow::Ok(())
        })
}
