use std::path::PathBuf;

use anyhow::Result;
use clap::Args;
use curvelab_core::embedded::read_settings;

#[derive(Args)]
pub(super) struct InspectArgs {
    dng: PathBuf,
}

pub(super) fn run(args: InspectArgs) -> Result<()> {
    println!("{}", read_settings(&args.dng)?.to_json()?);
    Ok(())
}
