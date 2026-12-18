//! Configuration loading.
//!
//! The workspace config is `gg.toml` (or `.gg.toml`), searched upward from the
//! current directory. If none is found, the global config is used:
//! `$XDG_CONFIG_HOME/gg/config.toml` (or `~/.config/gg/config.toml`).
//! An explicit path (`--config`) skips the search.
//!
//! The workspace root (the folder matching the root group) is the folder of
//! the config file, unless `root` is set. The global config has no default
//! root: it must set `root`.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::Deserialize;

use crate::{cli::Filters, git};

/// Workspace config file names, by priority (when both exist in the same folder).
pub const WORKSPACE_FILE_NAMES: [&str; 2] = ["gg.toml", ".gg.toml"];

/// Config file name in the global config directory.
pub const GLOBAL_FILE_NAME: &str = "config.toml";

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error(
        "no gg.toml or .gg.toml found in {} or its parents{}",
        start.display(),
        global.as_ref().map(|g| format!(", and no {}", g.display())).unwrap_or_default()
    )]
    NotFound {
        start: PathBuf,
        global: Option<PathBuf>,
    },
    #[error("cannot read {}", path.display())]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("invalid config {}", path.display())]
    Parse {
        path: PathBuf,
        source: Box<toml::de::Error>,
    },
    #[error("invalid config {}: {message}", path.display())]
    Invalid { path: PathBuf, message: String },
    #[error(
        "no workspace root: set `root = \"/path/to/workspace\"` in {}, or create a gg.toml in the workspace folder",
        path.display()
    )]
    NoRoot { path: PathBuf },
}

/// Content of a config file.
///
/// Unknown keys are ignored, so a config written for a newer version still loads.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Config {
    /// Workspace root folder. `~` is expanded, a relative path starts from the
    /// config file folder. Defaults to the config file folder.
    #[serde(default)]
    pub root: Option<PathBuf>,
    pub gitlab: GitlabConfig,
    #[serde(default)]
    pub cache: CacheConfig,
    #[serde(default)]
    pub clone: CloneConfig,
    #[serde(default)]
    pub run: RunConfig,
    /// Named filter sets, selected with `--set NAME`.
    #[serde(default)]
    pub sets: BTreeMap<String, FilterSet>,
}

/// A named filter set (`[sets.<name>]`): the same filters as the command
/// line flags. Repeatable flags take one string or a list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilterSet {
    #[serde(default)]
    pub filter: OneOrMany,
    pub name: Option<String>,
    #[serde(default)]
    pub topic: OneOrMany,
    #[serde(default)]
    pub not_cloned: bool,
    #[serde(default)]
    pub dirty: bool,
    #[serde(default)]
    pub behind: bool,
    pub on_branch: Option<String>,
    #[serde(default)]
    pub has_file: OneOrMany,
    #[serde(default)]
    pub contains: OneOrMany,
}

/// `"a"` or `["a", "b"]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(from = "OneOrManyRepr")]
pub struct OneOrMany(pub Vec<String>);

#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrManyRepr {
    One(String),
    Many(Vec<String>),
}

impl From<OneOrManyRepr> for OneOrMany {
    fn from(repr: OneOrManyRepr) -> Self {
        match repr {
            OneOrManyRepr::One(value) => OneOrMany(vec![value]),
            OneOrManyRepr::Many(values) => OneOrMany(values),
        }
    }
}

impl FilterSet {
    /// As if given on the command line.
    pub fn to_filters(&self) -> Filters {
        Filters {
            path_globs: self.filter.0.clone(),
            name: self.name.clone(),
            topics: self.topic.0.clone(),
            not_cloned: self.not_cloned,
            dirty: self.dirty,
            behind: self.behind,
            on_branch: self.on_branch.clone(),
            has_files: self.has_file.0.clone(),
            contains: self.contains.0.clone(),
            sets: Vec::new(),
        }
    }
}

/// Parallel execution settings, shared by commands working on many repositories.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RunConfig {
    /// Repositories processed at once. `--jobs` overrides it. The default stays
    /// below sshd's default `MaxStartups` (10), which drops extra connections.
    #[serde(default = "default_jobs")]
    pub jobs: usize,
    /// Per-repository time limit (e.g. `"10m"`), `"0s"` for no limit.
    #[serde(default = "default_timeout", with = "humantime_serde")]
    pub timeout: Duration,
    /// `gg run` log folders kept (one per run), `0` to disable the logs.
    #[serde(default = "default_keep_logs")]
    pub keep_logs: usize,
}

fn default_keep_logs() -> usize {
    10
}

impl Default for RunConfig {
    fn default() -> Self {
        RunConfig {
            jobs: default_jobs(),
            timeout: default_timeout(),
            keep_logs: default_keep_logs(),
        }
    }
}

impl RunConfig {
    /// The timeout, `None` when disabled (`0s`).
    pub fn timeout(&self) -> Option<Duration> {
        (!self.timeout.is_zero()).then_some(self.timeout)
    }
}

fn default_jobs() -> usize {
    8
}

fn default_timeout() -> Duration {
    Duration::from_secs(10 * 60)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct CloneConfig {
    /// URL used to clone projects.
    #[serde(default)]
    pub protocol: CloneProtocol,
    /// Shallow clone depth, `0` for full history.
    #[serde(default)]
    pub depth: u32,
    /// Partial clone filter (e.g. `"blob:none"`), see `git clone --filter`.
    #[serde(default)]
    pub filter: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CloneProtocol {
    #[default]
    Ssh,
    Https,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CacheConfig {
    /// How long the GitLab group tree is reused before it is fetched again
    /// (e.g. `"24h"`, `"30m"`, `"0s"` to always fetch).
    #[serde(default = "default_cache_max_age", with = "humantime_serde")]
    pub max_age: Duration,
}

impl Default for CacheConfig {
    fn default() -> Self {
        CacheConfig {
            max_age: default_cache_max_age(),
        }
    }
}

/// Groups and projects rarely move: one fetch a day is enough by default.
fn default_cache_max_age() -> Duration {
    Duration::from_secs(24 * 60 * 60)
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct GitlabConfig {
    /// GitLab instance URL, without trailing slash (e.g. `https://gitlab.example.com`).
    pub host: String,
    /// Full path of the root group, without leading / trailing slashes (e.g. `groupA/groupB`).
    pub group: String,
}

/// A config together with the file it was read from.
#[derive(Debug, Clone)]
pub struct LoadedConfig {
    /// Absolute path of the config file.
    pub path: PathBuf,
    pub config: Config,
    /// Resolved workspace root, `None` for a global config without `root`.
    root: Option<PathBuf>,
}

impl LoadedConfig {
    /// The workspace root folder (matching the root group).
    pub fn workspace_root(&self) -> Result<&Path, ConfigError> {
        self.root.as_deref().ok_or_else(|| ConfigError::NoRoot {
            path: self.path.clone(),
        })
    }
}

impl Config {
    /// Parse and normalize a config file content. `path` is only used in errors.
    pub fn parse(content: &str, path: &Path) -> Result<Self, ConfigError> {
        let mut config: Config = toml::from_str(content).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source: Box::new(source),
        })?;
        config.normalize();
        config.validate(path)?;
        Ok(config)
    }

    fn normalize(&mut self) {
        let gitlab = &mut self.gitlab;
        gitlab.host = gitlab.host.trim().trim_end_matches('/').to_string();
        gitlab.group = gitlab.group.trim().trim_matches('/').to_string();
    }

    fn validate(&self, path: &Path) -> Result<(), ConfigError> {
        let invalid = |message: &str| ConfigError::Invalid {
            path: path.to_path_buf(),
            message: message.to_string(),
        };
        let gitlab = &self.gitlab;
        if !(gitlab.host.starts_with("https://") || gitlab.host.starts_with("http://")) {
            return Err(invalid("gitlab.host must start with https:// or http://"));
        }
        if gitlab
            .host
            .split_once("://")
            .is_some_and(|(_, rest)| rest.is_empty())
        {
            return Err(invalid("gitlab.host has no hostname"));
        }
        if gitlab.group.is_empty() {
            return Err(invalid("gitlab.group must not be empty"));
        }
        if gitlab.group.split('/').any(str::is_empty) {
            return Err(invalid("gitlab.group must not contain empty segments"));
        }
        if let Some(filter) = &self.clone.filter {
            git::validate_filter(filter)
                .map_err(|message| invalid(&format!("clone.filter: {message}")))?;
        }
        if self.run.jobs == 0 {
            return Err(invalid("run.jobs must be at least 1"));
        }
        Ok(())
    }
}

/// Load the config from `explicit` if given, otherwise search for it.
pub fn load(explicit: Option<&Path>) -> Result<LoadedConfig, ConfigError> {
    if let Some(path) = explicit {
        return load_file(path, false);
    }
    let cwd = std::env::current_dir().map_err(|source| ConfigError::Read {
        path: PathBuf::from("."),
        source,
    })?;
    let global = global_config_file();
    let path = find(&cwd, global.as_deref()).ok_or_else(|| ConfigError::NotFound {
        start: cwd,
        global: global.clone(),
    })?;
    let is_global = global.as_deref() == Some(path.as_path());
    load_file(&path, is_global)
}

/// Read and parse a config file. A global config gets no default root.
pub fn load_file(path: &Path, is_global: bool) -> Result<LoadedConfig, ConfigError> {
    let read_error = |source| ConfigError::Read {
        path: path.to_path_buf(),
        source,
    };
    let path = std::path::absolute(path).map_err(read_error)?;
    let content = fs::read_to_string(&path).map_err(read_error)?;
    let config = Config::parse(&content, &path)?;
    let root = resolve_root(
        config.root.as_deref(),
        &path,
        is_global,
        home_dir().as_deref(),
    );
    tracing::debug!(path = %path.display(), is_global, root = ?root, "config loaded");
    Ok(LoadedConfig { path, config, root })
}

/// Workspace root: `root` from config (relative to the config folder, `~`
/// expanded), else the config folder, except for a global config.
fn resolve_root(
    root: Option<&Path>,
    config_path: &Path,
    is_global: bool,
    home: Option<&Path>,
) -> Option<PathBuf> {
    let config_dir = config_path.parent()?;
    match root {
        Some(root) => {
            let root = match (root.strip_prefix("~"), home) {
                (Ok(rest), Some(home)) => home.join(rest),
                _ => root.to_path_buf(),
            };
            // `join` keeps `root` as is when it is absolute.
            Some(config_dir.join(root))
        }
        None if is_global => None,
        None => Some(config_dir.to_path_buf()),
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Find a workspace config in `start` or its ancestors, then fall back to `global_file`.
pub fn find(start: &Path, global_file: Option<&Path>) -> Option<PathBuf> {
    start
        .ancestors()
        .flat_map(|dir| WORKSPACE_FILE_NAMES.map(|name| dir.join(name)))
        .chain(global_file.map(Path::to_path_buf))
        .find(|candidate| candidate.is_file())
}

/// `$XDG_CONFIG_HOME/gg/config.toml`, or `~/.config/gg/config.toml`.
fn global_config_file() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|home| home.join(".config")))
        .map(|dir| dir.join("gg").join(GLOBAL_FILE_NAME))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const VALID: &str = r#"
        [gitlab]
        host = "https://gitlab.example.com/"
        group = "/groupA/groupB/"
    "#;

    fn parse(content: &str) -> Result<Config, ConfigError> {
        Config::parse(content, Path::new("test.toml"))
    }

    fn write_config(dir: &Path) -> PathBuf {
        write_config_named(dir, WORKSPACE_FILE_NAMES[0])
    }

    fn write_config_named(dir: &Path, name: &str) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        fs::write(&path, VALID).unwrap();
        path
    }

    #[test]
    fn parses_and_normalizes() {
        let config = parse(VALID).unwrap();
        assert_eq!(config.gitlab.host, "https://gitlab.example.com");
        assert_eq!(config.gitlab.group, "groupA/groupB");
    }

    #[test]
    fn cache_max_age() {
        assert_eq!(
            parse(VALID).unwrap().cache.max_age,
            Duration::from_secs(86400)
        );
        let content = format!("{VALID}\n[cache]\nmax_age = \"30m\"\n");
        assert_eq!(
            parse(&content).unwrap().cache.max_age,
            Duration::from_secs(1800)
        );
        let content = format!("{VALID}\n[cache]\nmax_age = \"soon\"\n");
        assert!(matches!(parse(&content), Err(ConfigError::Parse { .. })));
    }

    #[test]
    fn clone_protocol() {
        assert_eq!(parse(VALID).unwrap().clone.protocol, CloneProtocol::Ssh);
        let content = format!("{VALID}\n[clone]\nprotocol = \"https\"\n");
        assert_eq!(
            parse(&content).unwrap().clone.protocol,
            CloneProtocol::Https
        );
        let content = format!("{VALID}\n[clone]\nprotocol = \"ftp\"\n");
        assert!(matches!(parse(&content), Err(ConfigError::Parse { .. })));
    }

    #[test]
    fn run_settings() {
        let run = parse(VALID).unwrap().run;
        assert_eq!(run.jobs, 8);
        assert_eq!(run.timeout(), Some(Duration::from_secs(600)));
        let content = format!("{VALID}\n[run]\njobs = 4\ntimeout = \"0s\"\n");
        let run = parse(&content).unwrap().run;
        assert_eq!(run.jobs, 4);
        assert_eq!(run.timeout(), None);
        let content = format!("{VALID}\n[run]\njobs = 0\n");
        assert!(matches!(parse(&content), Err(ConfigError::Invalid { .. })));
    }

    #[test]
    fn clone_depth_and_filter() {
        let clone = parse(VALID).unwrap().clone;
        assert_eq!((clone.depth, clone.filter), (0, None));
        let content = format!("{VALID}\n[clone]\ndepth = 1\nfilter = \"blob:none\"\n");
        let clone = parse(&content).unwrap().clone;
        assert_eq!(
            (clone.depth, clone.filter.as_deref()),
            (1, Some("blob:none"))
        );
        let content = format!("{VALID}\n[clone]\nfilter = \"blobs:none\"\n");
        let err = parse(&content).unwrap_err();
        assert!(matches!(err, ConfigError::Invalid { .. }), "{err}");
        assert!(err.to_string().contains("clone.filter"), "{err}");
    }

    #[test]
    fn keep_logs() {
        assert_eq!(parse(VALID).unwrap().run.keep_logs, 10);
        let content = format!("{VALID}\n[run]\nkeep_logs = 0\n");
        assert_eq!(parse(&content).unwrap().run.keep_logs, 0);
    }

    #[test]
    fn filter_sets() {
        let content = format!(
            "{VALID}\n[sets.frontend]\nfilter = \"frontend/**\"\nhas_file = \"package.json\"\n\
             [sets.jvm]\ntopic = [\"java\", \"kotlin\"]\ndirty = true\non_branch = \"main\"\n"
        );
        let config = parse(&content).unwrap();
        assert_eq!(config.sets.len(), 2);
        let frontend = config.sets["frontend"].to_filters();
        assert_eq!(frontend.path_globs, ["frontend/**"]);
        assert_eq!(frontend.has_files, ["package.json"]);
        let jvm = config.sets["jvm"].to_filters();
        assert_eq!(jvm.topics, ["java", "kotlin"]);
        assert!(jvm.dirty);
        assert_eq!(jvm.on_branch.as_deref(), Some("main"));
        assert!(parse(VALID).unwrap().sets.is_empty());

        // Typo in a key: refused, not ignored.
        let content = format!("{VALID}\n[sets.x]\nhas-file = \"pom.xml\"\n");
        let err = parse(&content).unwrap_err();
        assert!(matches!(err, ConfigError::Parse { .. }), "{err}");
        let source = std::error::Error::source(&err).unwrap().to_string();
        assert!(source.contains("has-file"), "{source}");
    }

    #[test]
    fn ignores_unknown_keys() {
        let content = format!("{VALID}\nmain_branch = \"develop\"\n[run]\njobs = 16\n");
        assert!(parse(&content).is_ok());
    }

    #[test]
    fn missing_field_is_a_parse_error() {
        let err = parse("[gitlab]\nhost = \"https://gitlab.com\"\n").unwrap_err();
        assert!(matches!(err, ConfigError::Parse { .. }), "{err}");
        let cause = std::error::Error::source(&err).unwrap().to_string();
        assert!(cause.contains("group"), "{cause}");
    }

    #[test]
    fn rejects_invalid_values() {
        for (host, group) in [
            ("gitlab.com", "a"),
            ("https://", "a"),
            ("https://gitlab.com", "/"),
            ("https://gitlab.com", "a//b"),
        ] {
            let content = format!("[gitlab]\nhost = \"{host}\"\ngroup = \"{group}\"\n");
            let err = parse(&content).unwrap_err();
            assert!(
                matches!(err, ConfigError::Invalid { .. }),
                "{host} {group}: {err}"
            );
        }
    }

    #[test]
    fn finds_config_in_parent() {
        let tmp = TempDir::new().unwrap();
        let expected = write_config(tmp.path());
        let nested = tmp.path().join("a/b/c");
        fs::create_dir_all(&nested).unwrap();
        assert_eq!(find(&nested, None), Some(expected));
    }

    #[test]
    fn nearest_config_wins() {
        let tmp = TempDir::new().unwrap();
        write_config(tmp.path());
        let expected = write_config(&tmp.path().join("a"));
        let nested = tmp.path().join("a/b");
        fs::create_dir_all(&nested).unwrap();
        assert_eq!(find(&nested, None), Some(expected));
    }

    #[test]
    fn falls_back_to_global_file() {
        let tmp = TempDir::new().unwrap();
        let start = tmp.path().join("workspace");
        fs::create_dir_all(&start).unwrap();
        let global = write_config_named(&tmp.path().join("gg"), GLOBAL_FILE_NAME);
        // The tempdir parents may hold a config on the test machine: only check when they don't.
        if find(&start, None).is_none() {
            assert_eq!(find(&start, Some(&global)), Some(global));
        }
    }

    #[test]
    fn global_file_name_is_not_a_workspace_config() {
        let tmp = TempDir::new().unwrap();
        let workspace = write_config_named(tmp.path(), GLOBAL_FILE_NAME);
        let global = write_config_named(&tmp.path().join("gg"), GLOBAL_FILE_NAME);
        assert_ne!(find(tmp.path(), Some(&global)), Some(workspace));
    }

    #[test]
    fn finds_hidden_workspace_config() {
        let tmp = TempDir::new().unwrap();
        let expected = write_config_named(tmp.path(), ".gg.toml");
        assert_eq!(find(tmp.path(), None), Some(expected));
    }

    #[test]
    fn visible_config_wins_over_hidden_one() {
        let tmp = TempDir::new().unwrap();
        write_config_named(tmp.path(), ".gg.toml");
        let expected = write_config_named(tmp.path(), "gg.toml");
        assert_eq!(find(tmp.path(), None), Some(expected));
    }

    #[test]
    fn load_file_reports_missing_file() {
        let tmp = TempDir::new().unwrap();
        let err = load_file(&tmp.path().join("nope.toml"), false).unwrap_err();
        assert!(matches!(err, ConfigError::Read { .. }), "{err}");
    }

    #[test]
    fn load_file_reads_config() {
        let tmp = TempDir::new().unwrap();
        let path = write_config(tmp.path());
        let loaded = load_file(&path, false).unwrap();
        assert_eq!(loaded.path, path);
        assert_eq!(loaded.config.gitlab.group, "groupA/groupB");
        assert_eq!(loaded.workspace_root().unwrap(), tmp.path());
    }

    #[test]
    fn global_config_needs_explicit_root() {
        let tmp = TempDir::new().unwrap();
        let path = write_config_named(tmp.path(), GLOBAL_FILE_NAME);
        let loaded = load_file(&path, true).unwrap();
        let err = loaded.workspace_root().unwrap_err();
        assert!(matches!(err, ConfigError::NoRoot { .. }), "{err}");
    }

    #[test]
    fn resolves_root() {
        let config = Path::new("/etc/gg/config.toml");
        let home = Some(Path::new("/home/me"));
        let resolve = |root: Option<&str>, is_global| {
            resolve_root(root.map(Path::new), config, is_global, home)
        };
        assert_eq!(resolve(None, false), Some("/etc/gg".into()));
        assert_eq!(resolve(None, true), None);
        assert_eq!(resolve(Some("/srv/work"), true), Some("/srv/work".into()));
        assert_eq!(resolve(Some("~/work"), true), Some("/home/me/work".into()));
        assert_eq!(resolve(Some("work"), false), Some("/etc/gg/work".into()));
        assert_eq!(
            resolve(Some("~other"), false),
            Some("/etc/gg/~other".into())
        );
    }
}
