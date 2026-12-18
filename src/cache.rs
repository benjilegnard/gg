//! Local cache of the GitLab group tree.
//!
//! One JSON file per host, root group and archived setting, in
//! `$XDG_CACHE_HOME/gg/` (or `~/.cache/gg/`). A file is ignored when its header
//! does not match (format version, gg version, host, group, archived setting),
//! when it cannot be parsed, or when it is older than `max_age`.
//!
//! The cache holds private project names and URLs: on Unix, folders are
//! created `0700` and files `0600`.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::gitlab::GroupTree;

/// Bump when the file layout changes in a way serde cannot read.
const FORMAT_VERSION: u32 = 1;
const GG_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Header fields identifying what a cache file holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Header {
    format_version: u32,
    gg_version: String,
    host: String,
    group: String,
    include_archived: bool,
}

#[derive(Serialize, Deserialize)]
struct CacheFile {
    #[serde(flatten)]
    header: Header,
    /// Seconds since the Unix epoch.
    fetched_at: u64,
    tree: GroupTree,
}

/// A tree read from the cache.
#[derive(Debug)]
pub struct Cached {
    pub tree: GroupTree,
    /// Time since the tree was fetched from GitLab.
    pub age: Duration,
}

/// Cache file of one group tree.
#[derive(Debug, Clone)]
pub struct TreeCache {
    path: PathBuf,
    header: Header,
}

impl TreeCache {
    /// Cache for `group` on `host`, in the default cache folder. `None` when
    /// no cache folder can be found (no `XDG_CACHE_HOME` nor `HOME`).
    pub fn new(host: &str, group: &str, include_archived: bool) -> Option<Self> {
        Some(Self::in_dir(&default_dir()?, host, group, include_archived))
    }

    /// Cache for `group` on `host`, in `dir`.
    pub fn in_dir(dir: &Path, host: &str, group: &str, include_archived: bool) -> Self {
        let suffix = if include_archived { ".archived" } else { "" };
        let host_dir = encode(host.split_once("://").map_or(host, |(_, rest)| rest));
        let path = dir
            .join(host_dir)
            .join(format!("{}{suffix}.json", encode(group)));
        TreeCache {
            path,
            header: Header {
                format_version: FORMAT_VERSION,
                gg_version: GG_VERSION.to_string(),
                host: host.to_string(),
                group: group.to_string(),
                include_archived,
            },
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read the cached tree. Returns `None` (logged at debug level) when the
    /// file is missing, unreadable, from another version or for another tree.
    pub fn load(&self, now: SystemTime) -> Option<Cached> {
        let path = self.path.display();
        let content = match fs::read(&self.path) {
            Ok(content) => content,
            Err(err) => {
                tracing::debug!(%path, %err, "no usable cache");
                return None;
            }
        };
        let file: CacheFile = match serde_json::from_slice(&content) {
            Ok(file) => file,
            Err(err) => {
                tracing::debug!(%path, %err, "ignoring unreadable cache");
                return None;
            }
        };
        if file.header != self.header {
            tracing::debug!(%path, "ignoring cache from another version or tree");
            return None;
        }
        // A fetch time in the future (clock change) counts as stale.
        let age = now
            .duration_since(UNIX_EPOCH + Duration::from_secs(file.fetched_at))
            .unwrap_or(Duration::MAX);
        Some(Cached {
            tree: file.tree,
            age,
        })
    }

    /// Write the tree, atomically (temporary file then rename).
    pub fn store(&self, tree: &GroupTree, now: SystemTime) -> io::Result<()> {
        let fetched_at = now
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_secs();
        let file = CacheFile {
            header: self.header.clone(),
            fetched_at,
            tree: tree.clone(),
        };
        let content = serde_json::to_vec(&file).map_err(io::Error::other)?;

        let dir = self.path.parent().expect("cache path has a parent");
        create_private_dir(dir)?;
        let tmp = self
            .path
            .with_extension(format!("json.{}.tmp", std::process::id()));
        write_private_file(&tmp, &content)?;
        fs::rename(&tmp, &self.path).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })?;
        tracing::debug!(path = %self.path.display(), bytes = content.len(), "cache written");
        Ok(())
    }
}

/// `$XDG_CACHE_HOME/gg`, or `~/.cache/gg`.
fn default_dir() -> Option<PathBuf> {
    let non_empty = |var| std::env::var_os(var).filter(|v| !v.is_empty());
    non_empty("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| non_empty("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .map(|dir| dir.join("gg"))
}

/// Make a host or group path usable as one file name, without collisions:
/// `%`, `/`, `:` and `\` are percent-encoded.
fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '%' => out.push_str("%25"),
            '/' => out.push_str("%2F"),
            ':' => out.push_str("%3A"),
            '\\' => out.push_str("%5C"),
            c => out.push(c),
        }
    }
    out
}

pub(crate) fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

fn write_private_file(path: &Path, content: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(content)?;
    file.sync_all()
}

/// Short human age: `just now`, `12 min ago`, `3 h ago`, `2 days ago`.
pub fn format_age(age: Duration) -> String {
    let minutes = age.as_secs() / 60;
    match minutes {
        0 => "just now".to_string(),
        1..60 => format!("{minutes} min ago"),
        60..1440 => format!("{} h ago", minutes / 60),
        _ => format!("{} days ago", minutes / 1440),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gitlab::Group;
    use tempfile::TempDir;

    const HOST: &str = "https://gitlab.example.com:8443/sub";

    fn tree() -> GroupTree {
        GroupTree {
            root: Group {
                id: 1,
                name: "b".into(),
                path: "b".into(),
                full_path: "a/b".into(),
                parent_id: None,
                web_url: "https://x/a/b".into(),
            },
            subgroups: vec![],
            projects: vec![],
        }
    }

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn file_path_is_encoded_per_host_and_group() {
        let dir = Path::new("/cache");
        let cache = TreeCache::in_dir(dir, HOST, "a/b", false);
        assert_eq!(
            cache.path(),
            Path::new("/cache/gitlab.example.com%3A8443%2Fsub/a%2Fb.json")
        );
        let archived = TreeCache::in_dir(dir, HOST, "a/b", true);
        assert_eq!(
            archived.path(),
            Path::new("/cache/gitlab.example.com%3A8443%2Fsub/a%2Fb.archived.json")
        );
        assert_ne!(
            TreeCache::in_dir(dir, HOST, "a_b", false).path(),
            cache.path()
        );
    }

    #[test]
    fn round_trip_with_age() {
        let tmp = TempDir::new().unwrap();
        let cache = TreeCache::in_dir(tmp.path(), HOST, "a/b", false);
        assert!(cache.load(at(1000)).is_none());
        cache.store(&tree(), at(1000)).unwrap();
        let cached = cache.load(at(1600)).unwrap();
        assert_eq!(cached.tree, tree());
        assert_eq!(cached.age, Duration::from_secs(600));
    }

    #[test]
    fn future_fetch_time_is_stale() {
        let tmp = TempDir::new().unwrap();
        let cache = TreeCache::in_dir(tmp.path(), HOST, "a/b", false);
        cache.store(&tree(), at(2000)).unwrap();
        assert_eq!(cache.load(at(1000)).unwrap().age, Duration::MAX);
    }

    #[test]
    fn ignores_other_header_or_corrupt_file() {
        let tmp = TempDir::new().unwrap();
        let cache = TreeCache::in_dir(tmp.path(), HOST, "a/b", false);
        cache.store(&tree(), at(1000)).unwrap();

        let mut other = cache.clone();
        other.header.gg_version = "0.0.0-other".into();
        assert!(other.load(at(1000)).is_none());

        fs::write(cache.path(), b"{not json").unwrap();
        assert!(cache.load(at(1000)).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let cache = TreeCache::in_dir(&tmp.path().join("new"), HOST, "a/b", false);
        cache.store(&tree(), at(1000)).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(cache.path()), 0o600);
        assert_eq!(mode(cache.path().parent().unwrap()), 0o700);
        // No temporary file left behind.
        assert_eq!(
            fs::read_dir(cache.path().parent().unwrap())
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn formats_age() {
        assert_eq!(format_age(Duration::from_secs(59)), "just now");
        assert_eq!(format_age(Duration::from_secs(12 * 60)), "12 min ago");
        assert_eq!(format_age(Duration::from_secs(3 * 3600 + 5)), "3 h ago");
        assert_eq!(format_age(Duration::from_secs(2 * 86400)), "2 days ago");
    }
}
