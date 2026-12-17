//! `gg status`: GitLab projects mapped to local repositories.
//! Git state columns come with milestone 2.

use std::process::ExitCode;

use crate::{
    config::LoadedConfig,
    workspace::{self, EntryState},
};

pub async fn run(loaded: &LoadedConfig, refresh: bool) -> anyhow::Result<ExitCode> {
    let ws = super::open_workspace(loaded, refresh).await?;

    let (mut cloned, mut not_cloned, mut local_only) = (0, 0, 0);
    for entry in &ws.entries {
        let (symbol, note) = match entry.state {
            EntryState::Cloned(_) => {
                cloned += 1;
                ("●", "")
            }
            EntryState::NotCloned(_) => {
                not_cloned += 1;
                ("○", "  (not cloned)")
            }
            EntryState::LocalOnly => {
                local_only += 1;
                ("?", "  (not on GitLab)")
            }
        };
        println!("{symbol} {}{note}", entry.relative_path);
    }
    println!(
        "\n{} › {}: {cloned} cloned, {not_cloned} not cloned, {local_only} not on GitLab",
        ws.root
            .join(workspace::group_folder(&ws.group.full_path))
            .display(),
        ws.group.full_path,
    );
    super::print_cache_note(&ws);
    Ok(ExitCode::SUCCESS)
}
