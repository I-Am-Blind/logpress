//! Whether a folder can be opened as a store, and whether a store that was
//! opened is still there. The answer is a sentence when it cannot be read.
//!
//! A path is used exactly as the person chose it: a folder name may begin or
//! end with a space, and trimming it would open a different folder or none.

use std::io::Read;
use std::path::Path;

/// A folder with no `meta.db` in it.
pub const NOT_A_STORE: &str =
    "This folder is not a logpress store. A store folder holds a file called meta.db.";

/// A folder whose `meta.db` holds none of a store's tables: an empty file, or
/// another program's database.
pub const NOT_A_STORE_DATABASE: &str =
    "This folder is not a logpress store. Its meta.db file is empty or is not a logpress database.";

/// The first sixteen bytes of every SQLite database file.
const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";

/// Why a folder cannot be opened as a store, or `None` when it can.
pub fn store_problem(exists: bool, is_dir: bool, has_meta_db: bool) -> Option<&'static str> {
    if !exists {
        Some("That folder does not exist.")
    } else if !is_dir {
        Some("That is a file, not a folder. Choose the folder that holds meta.db.")
    } else if !has_meta_db {
        Some(NOT_A_STORE)
    } else {
        None
    }
}

/// Whether the file at `path` begins the way every SQLite database does.
fn is_database(path: &Path) -> bool {
    let mut head = [0u8; 16];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut head))
        .is_ok()
        && &head == SQLITE_HEADER
}

/// Whether the folder at `path` can be opened as a store.
pub fn check(path: &str) -> Result<(), String> {
    let dir = Path::new(path);
    let meta = dir.join("meta.db");
    if let Some(problem) = store_problem(dir.exists(), dir.is_dir(), meta.is_file()) {
        return Err(problem.to_string());
    }
    if !is_database(&meta) {
        return Err(NOT_A_STORE_DATABASE.to_string());
    }
    Ok(())
}

/// Whether a store that was opened is still a folder holding `meta.db`.
///
/// Asked before every engine run, because the engine answers some questions
/// about a folder that has gone as if it held an empty store. A blank path is
/// let through, for the run to refuse with its own sentence.
pub fn still_there(path: &str) -> Result<(), String> {
    if path.trim().is_empty() {
        return Ok(());
    }
    let dir = Path::new(path);
    if !dir.is_dir() {
        return Err(format!("The store folder is gone. It was at {path}."));
    }
    if !dir.join("meta.db").is_file() {
        return Err(NOT_A_STORE.to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A folder under the system's temporary directory, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir =
                std::env::temp_dir().join(format!("logpress-client-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.0.join(rel)
        }

        /// A folder holding a `meta.db` that starts as a database does.
        fn store(&self, rel: &str) -> PathBuf {
            let dir = self.path(rel);
            std::fs::create_dir_all(&dir).unwrap();
            let mut db = SQLITE_HEADER.to_vec();
            db.resize(4096, 0);
            std::fs::write(dir.join("meta.db"), db).unwrap();
            dir
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn text(p: &Path) -> &str {
        p.to_str().unwrap()
    }

    #[test]
    fn a_store_is_a_folder_holding_meta_db() {
        assert_eq!(store_problem(true, true, true), None);
        assert!(store_problem(false, false, false)
            .unwrap()
            .contains("does not exist"));
        assert!(store_problem(true, false, false)
            .unwrap()
            .contains("not a folder"));
        assert!(store_problem(true, true, false)
            .unwrap()
            .contains("meta.db"));
    }

    #[test]
    fn a_folder_whose_name_ends_in_a_space_is_opened_as_it_is() {
        let s = Scratch::new("trailing");
        let spaced = s.store("store ");
        assert_eq!(check(text(&spaced)), Ok(()));
        // The same name without its space is a different folder, and it does
        // not exist.
        assert_eq!(
            check(text(&s.path("store"))).unwrap_err(),
            "That folder does not exist."
        );
    }

    #[test]
    fn a_folder_whose_name_starts_with_a_space_is_not_another_one() {
        let s = Scratch::new("leading");
        s.store("store");
        assert!(check(text(&s.path(" store"))).is_err());
    }

    #[test]
    fn a_meta_db_that_is_not_a_database_is_not_a_store() {
        let s = Scratch::new("notdb");
        let empty = s.path("empty");
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::write(empty.join("meta.db"), b"").unwrap();
        assert_eq!(check(text(&empty)).unwrap_err(), NOT_A_STORE_DATABASE);
        let other = s.path("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("meta.db"), b"meta, but a spreadsheet").unwrap();
        assert_eq!(check(text(&other)).unwrap_err(), NOT_A_STORE_DATABASE);
    }

    #[test]
    fn a_store_that_goes_away_says_so() {
        let s = Scratch::new("gone");
        let dir = s.store("store");
        assert_eq!(still_there(text(&dir)), Ok(()));
        std::fs::remove_file(dir.join("meta.db")).unwrap();
        assert_eq!(still_there(text(&dir)).unwrap_err(), NOT_A_STORE);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            still_there(text(&dir)).unwrap_err(),
            format!("The store folder is gone. It was at {}.", text(&dir))
        );
        assert_eq!(still_there("  "), Ok(()));
    }
}
