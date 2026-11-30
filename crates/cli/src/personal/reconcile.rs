use std::path::PathBuf;

use anyhow::Result;
use clap::ValueEnum;
use reposync_core::personal_config::PersonalConfig;
use reposync_personal::reconcile::{run_offline, Choice};

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum Accept {
    Svn,
    Git,
}

pub async fn run(
    config: &PersonalConfig,
    accept: Option<Accept>,
    content: Option<PathBuf>,
) -> Result<()> {
    let choice = match (accept, content) {
        (Some(Accept::Git), None) => Choice::Git,
        (Some(Accept::Svn), None) => Choice::Svn,
        (None, Some(path)) => {
            anyhow::ensure!(
                path.metadata()?.is_file(),
                "content file must be a regular file"
            );
            Choice::Content(std::fs::read(path)?)
        }
        (None, None) => {
            println!("{}", run_offline(config, None).await?);
            return Ok(());
        }
        _ => anyhow::bail!("choose either --accept or --content-file"),
    };
    println!("{}", run_offline(config, Some(choice)).await?);
    Ok(())
}
