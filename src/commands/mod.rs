//! Subcommand implementations.

pub mod auth;
pub mod checkout;
pub mod pull;
pub mod status;

use crate::{
    auth as token, cache,
    config::LoadedConfig,
    gitlab,
    workspace::{CacheOptions, Workspace},
};

/// Load the workspace of the config: GitLab tree (cache or API) mapped to the
/// local folder tree.
pub async fn open_workspace(loaded: &LoadedConfig, refresh: bool) -> anyhow::Result<Workspace> {
    let gitlab_config = &loaded.config.gitlab;
    let root = loaded.workspace_root()?;
    let token = token::resolve(&gitlab_config.host)?;
    let client = gitlab::Client::new(&gitlab_config.host, token)?;
    let options = gitlab::ProjectListOptions::default();
    let cache_options = CacheOptions {
        cache: cache::TreeCache::new(
            &gitlab_config.host,
            &gitlab_config.group,
            options.include_archived,
        ),
        max_age: loaded.config.cache.max_age,
        refresh,
    };
    let ws = Workspace::load(&client, &gitlab_config.group, root, options, &cache_options).await?;
    for (path, err) in &ws.skipped {
        tracing::warn!("skipped {}: {err}", path.display());
    }
    Ok(ws)
}

/// Note printed after the output when the GitLab tree came from the cache.
pub fn print_cache_note(ws: &Workspace) {
    if let crate::workspace::TreeOrigin::Cached { age } = ws.origin {
        println!(
            "(GitLab data cached {}, --refresh to update)",
            cache::format_age(age)
        );
    }
}
