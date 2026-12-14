//! `rbcs password` command.

use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context as _, bail};
use clap::Args;

use rbcs_common::password::hash_password;

#[derive(Args, Debug)]
pub struct PasswordArgs {
    /// Write the hash to a file instead of stdout.
    #[arg(short, long, value_name = "OUTPUT_FILE")]
    pub output_file: Option<PathBuf>,
}

pub fn run(args: PasswordArgs) -> anyhow::Result<()> {
    let password = rpassword::prompt_password("Type your password: ")
        .context("failed to read the password")?;
    let confirmation = rpassword::prompt_password("Type your password again for confirmation: ")
        .context("failed to read the password")?;
    if password != confirmation {
        bail!("passwords do not match");
    }
    if password.is_empty() {
        bail!("password must not be empty");
    }
    let hash = hash_password(&password)?;
    match args.output_file {
        Some(path) => {
            let mut file = std::fs::File::create(&path)
                .with_context(|| format!("failed to create '{}'", path.display()))?;
            writeln!(file, "{hash}")?;
        }
        None => println!("{hash}"),
    }
    Ok(())
}
