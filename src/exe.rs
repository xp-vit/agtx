//! The path of the running agtx binary, as other processes should call it.

use std::path::PathBuf;

/// Linux appends this to `/proc/self/exe` once the running file is unlinked or
/// replaced.
const DELETED_SUFFIX: &str = " (deleted)";

/// `path` without one trailing `" (deleted)"`.
///
/// `std::env::current_exe()` reads `/proc/self/exe`. When the running binary is
/// replaced underneath the process — `scripts/dev-install.sh`, or agtx's own
/// self-update, both rename a new file over the old one — Linux reports the old
/// inode as `"<path> (deleted)"`. The file now installed at `<path>` is the one
/// a hook or MCP config should name, so only the suffix is dropped. A path that
/// merely contains the word (`/a/deleted/agtx`, `/a/agtx-deleted`) is kept.
pub fn strip_deleted_suffix(path: &str) -> &str {
    path.strip_suffix(DELETED_SUFFIX).unwrap_or(path)
}

/// The agtx binary path to bake into hook commands, MCP configs and spawned
/// children: `current_exe()` with the `" (deleted)"` suffix dropped, or the bare
/// name `agtx` (resolved through `PATH`) when the path cannot be read.
pub fn agtx_binary_path() -> PathBuf {
    match std::env::current_exe() {
        Ok(exe) => {
            let s = exe.to_string_lossy();
            match s.strip_suffix(DELETED_SUFFIX) {
                Some(stripped) => PathBuf::from(stripped),
                None => exe,
            }
        }
        Err(_) => PathBuf::from("agtx"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_the_deleted_suffix() {
        assert_eq!(strip_deleted_suffix("/a/agtx (deleted)"), "/a/agtx");
    }

    #[test]
    fn keeps_a_plain_path() {
        assert_eq!(strip_deleted_suffix("/a/agtx"), "/a/agtx");
    }

    #[test]
    fn keeps_paths_that_only_mention_deleted() {
        assert_eq!(strip_deleted_suffix("/a/deleted/agtx"), "/a/deleted/agtx");
        assert_eq!(strip_deleted_suffix("/a/agtx-deleted"), "/a/agtx-deleted");
    }

    #[test]
    fn strips_only_one_suffix() {
        assert_eq!(
            strip_deleted_suffix("/a/x (deleted) (deleted)"),
            "/a/x (deleted)"
        );
    }

    #[test]
    fn binary_path_has_no_deleted_suffix() {
        let p = agtx_binary_path();
        assert!(!p.to_string_lossy().ends_with(DELETED_SUFFIX));
    }
}
