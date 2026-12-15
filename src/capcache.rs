//! A small on-disk cache of what a program prints when asked about itself
//! (`qemu-system-x86_64 -device help`, `virtiofsd --help`).
//!
//! The answers depend only on the program, and asking costs a process start
//! each (a few of them for every VM start). They are kept per program, keyed by
//! its path, modification time and size, so that a new build is asked again.
//! A cache that cannot be read or written is simply not used.

use std::collections::BTreeMap;
use std::path::Path;

type Entries = BTreeMap<String, BTreeMap<String, String>>;

/// `path|mtime|size`: changes whenever the program is replaced.
fn identity(program: &Path) -> Option<String> {
    let meta = std::fs::metadata(program).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    Some(format!(
        "{}|{}.{:09}|{}",
        program.display(),
        mtime.as_secs(),
        mtime.subsec_nanos(),
        meta.len()
    ))
}

fn read(cache: &Path) -> Entries {
    std::fs::read(cache)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn write(cache: &Path, entries: &Entries) {
    let Ok(bytes) = serde_json::to_vec(entries) else {
        return;
    };
    let tmp = cache.with_extension(format!("tmp{}", std::process::id()));
    if std::fs::write(&tmp, bytes).is_ok() && std::fs::rename(&tmp, cache).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// What `program` answers to `query`: from `cache` if it has the answer for
/// this very program, otherwise from `ask` (and remembered, unless `ask` gave
/// nothing, which means the program is broken and not worth remembering).
pub fn lookup(
    cache: &Path,
    program: &Path,
    query: &str,
    ask: impl FnOnce() -> Option<String>,
) -> Option<String> {
    let Some(id) = identity(program) else {
        return ask();
    };
    let mut entries = read(cache);
    if let Some(hit) = entries.get(&id).and_then(|q| q.get(query)) {
        return Some(hit.clone());
    }
    let answer = ask()?;
    // An older build of the same program is not needed any more.
    let path_prefix = format!("{}|", program.display());
    entries.retain(|k, _| k == &id || !k.starts_with(&path_prefix));
    entries
        .entry(id)
        .or_default()
        .insert(query.to_string(), answer.clone());
    write(cache, &entries);
    Some(answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn asks_once_per_program_and_query() {
        let dir = crate::testutil::temp_dir("capcache");
        let cache = dir.join("cache.json");
        let prog = dir.join("prog");
        std::fs::write(&prog, "one").unwrap();
        let asked = Cell::new(0);
        let ask = |text: &'static str| {
            let asked = &asked;
            move || {
                asked.set(asked.get() + 1);
                Some(text.to_string())
            }
        };
        assert_eq!(lookup(&cache, &prog, "-a", ask("A")).unwrap(), "A");
        assert_eq!(lookup(&cache, &prog, "-a", ask("changed")).unwrap(), "A");
        assert_eq!(asked.get(), 1);
        // Another query is another answer.
        assert_eq!(lookup(&cache, &prog, "-b", ask("B")).unwrap(), "B");
        assert_eq!(asked.get(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_replaced_program_is_asked_again() {
        let dir = crate::testutil::temp_dir("capcache-new");
        let cache = dir.join("cache.json");
        let prog = dir.join("prog");
        std::fs::write(&prog, "one").unwrap();
        assert_eq!(
            lookup(&cache, &prog, "q", || Some("old".into())).unwrap(),
            "old"
        );
        // A different size is a different program, whatever the clock says.
        std::fs::write(&prog, "longer").unwrap();
        assert_eq!(
            lookup(&cache, &prog, "q", || Some("new".into())).unwrap(),
            "new"
        );
        // And the old build's answers are gone from the file.
        assert_eq!(read(&cache).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_answer_is_not_remembered_and_a_bad_cache_is_ignored() {
        let dir = crate::testutil::temp_dir("capcache-none");
        let cache = dir.join("cache.json");
        let prog = dir.join("prog");
        std::fs::write(&prog, "x").unwrap();
        assert!(lookup(&cache, &prog, "q", || None).is_none());
        assert!(!cache.exists());
        std::fs::write(&cache, "not json").unwrap();
        assert_eq!(
            lookup(&cache, &prog, "q", || Some("a".into())).unwrap(),
            "a"
        );
        // A program that is not there cannot be keyed: ask every time.
        let gone = dir.join("gone");
        assert_eq!(
            lookup(&cache, &gone, "q", || Some("z".into())).unwrap(),
            "z"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
