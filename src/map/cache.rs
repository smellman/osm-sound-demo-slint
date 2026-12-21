//! The map's tile cache, and keeping it in step with the archives it caches.
//!
//! The cache keeps a PMTiles archive read over the network as byte ranges of
//! the archive's URL. tile.openstreetmap.jp replaces its archives every week
//! under the same URLs, and every offset in the new one means something else:
//! a header kept from the old archive leads into directories and tiles of the
//! new one, and the map draws nothing. The server sends no lifetime, so a
//! stale range is still used while it is revalidated, and the two get mixed.
//!
//! So the cache is cleared whenever an archive's ETag differs from the one
//! seen when the cache was filled. Only the cache's own files are deleted:
//! the archives under `pmtiles/` are read in place and never cached.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The cache database.
pub fn path() -> PathBuf {
    std::env::temp_dir().join("osm-sound-demo-slint-tiles.sqlite")
}

/// The archives' ETags as they were when the cache was filled, beside it.
fn versions_path(cache: &Path) -> PathBuf {
    cache.with_extension("versions.json")
}

/// The files SQLite keeps for the database at `cache`: the database itself,
/// and the journal and write-ahead log it may leave beside it.
fn files(cache: &Path) -> Vec<PathBuf> {
    let mut files = vec![cache.to_owned()];
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut name = cache.as_os_str().to_owned();
        name.push(suffix);
        files.push(PathBuf::from(name));
    }
    files.push(versions_path(cache));
    files
}

/// Deletes the cache at `cache`, and the versions recorded for it. The map's
/// context must be gone, so nothing has the database open.
pub fn clear(cache: &Path) {
    for file in files(cache) {
        match std::fs::remove_file(&file) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => eprintln!("deleting {} failed: {error}", file.display()),
        }
    }
}

/// Whether the cache has to go: an archive the server now names with another
/// ETag than when the cache was filled, or a cache filled before versions were
/// recorded. An archive the server did not answer for counts as unchanged.
fn is_stale(
    recorded: Option<&BTreeMap<String, String>>,
    current: &BTreeMap<String, String>,
    cache_exists: bool,
) -> bool {
    match recorded {
        None => cache_exists,
        Some(recorded) => current
            .iter()
            .any(|(url, etag)| recorded.get(url).is_some_and(|seen| seen != etag)),
    }
}

/// Clears the cache at `cache` if any of `archives`, the URLs of the archives
/// read over the network, has changed on the server since it was filled, and
/// records their versions for next time. Run before the map's context opens
/// the database.
pub fn check(cache: &Path, archives: &[String]) {
    if archives.is_empty() {
        return;
    }
    let record = versions_path(cache);
    let recorded: Option<BTreeMap<String, String>> = std::fs::read(&record)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());

    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(3)))
        .build()
        .new_agent();
    // Offline, the first archive fails and the rest are not tried, so the
    // map waits on one timeout at most.
    let current: BTreeMap<String, String> = archives
        .iter()
        .map_while(|url| Some((url.clone(), etag(&agent, url)?)))
        .collect();

    let mut versions = recorded.clone().unwrap_or_default();
    if is_stale(recorded.as_ref(), &current, cache.exists()) {
        eprintln!("an archive changed on the server; clearing the tile cache");
        clear(cache);
        // What was recorded described the cache just deleted.
        versions.clear();
    }
    versions.extend(current);
    match serde_json::to_vec(&versions) {
        Ok(bytes) => {
            if let Err(error) = std::fs::write(&record, bytes) {
                eprintln!("recording the archives' versions failed: {error}");
            }
        }
        Err(error) => eprintln!("recording the archives' versions failed: {error}"),
    }
}

/// The archive's ETag, or `None` if the server could not be asked.
fn etag(agent: &ureq::Agent, url: &str) -> Option<String> {
    let response = agent.head(url).call().ok()?;
    let etag = response.headers().get("etag")?.to_str().ok()?;
    Some(etag.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn versions(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(url, etag)| (url.to_string(), etag.to_string()))
            .collect()
    }

    #[test]
    fn a_changed_etag_makes_the_cache_stale() {
        let recorded = versions(&[("planet", "\"a\""), ("hoppo", "\"h\"")]);
        let current = versions(&[("planet", "\"b\""), ("hoppo", "\"h\"")]);
        assert!(is_stale(Some(&recorded), &current, true));
    }

    #[test]
    fn the_same_etags_keep_the_cache() {
        let recorded = versions(&[("planet", "\"a\"")]);
        assert!(!is_stale(Some(&recorded), &recorded.clone(), true));
    }

    #[test]
    fn an_archive_the_server_did_not_answer_for_keeps_the_cache() {
        let recorded = versions(&[("planet", "\"a\"")]);
        assert!(!is_stale(Some(&recorded), &BTreeMap::new(), true));
    }

    #[test]
    fn a_cache_without_recorded_versions_is_stale() {
        let current = versions(&[("planet", "\"a\"")]);
        assert!(is_stale(None, &current, true));
        assert!(!is_stale(None, &current, false));
    }

    #[test]
    fn clearing_deletes_only_the_cache_files() {
        let dir =
            std::env::temp_dir().join(format!("osm-sound-demo-cache-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("pmtiles")).expect("creating the test directory");
        let cache = dir.join("tiles.sqlite");
        for file in files(&cache) {
            std::fs::write(&file, b"cache").expect("writing a cache file");
        }
        let archive = dir.join("pmtiles").join("planet.pmtiles");
        let neighbour = dir.join("tiles.sqlite.bak");
        std::fs::write(&archive, b"archive").expect("writing an archive");
        std::fs::write(&neighbour, b"other").expect("writing a neighbour");

        clear(&cache);

        for file in files(&cache) {
            assert!(!file.exists(), "{} is left", file.display());
        }
        assert!(archive.exists(), "the archive was deleted");
        assert!(neighbour.exists(), "a file beside the cache was deleted");
        std::fs::remove_dir_all(&dir).expect("removing the test directory");
    }
}
