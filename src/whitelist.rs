use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};

/// Set of absolute, canonicalized file paths that the CLI is allowed to serve.
pub struct Whitelist {
    paths: HashSet<PathBuf>,
}

impl Whitelist {
    pub fn new() -> Self {
        Self {
            paths: HashSet::new(),
        }
    }

    pub fn add(&mut self, abs: PathBuf) {
        self.paths.insert(abs);
    }

    pub fn contains(&self, abs: &Path) -> bool {
        self.paths.contains(abs)
    }
}

/// Resolve a browser-supplied path against the directory of `referrer` and
/// canonicalize. Returns an error if the file doesn't exist or escapes via
/// a symlink trick that the file system rejects.
pub fn resolve_against(referrer: &Path, path: &str) -> Result<PathBuf> {
    // The browser sends an "absolute POSIX path" rooted at the host's filesystem.
    // We re-resolve from referrer's directory if path is relative, which it
    // should normally not be — but allow it for safety.
    let target: PathBuf = if path.starts_with('/') {
        PathBuf::from(path)
    } else {
        let dir = referrer
            .parent()
            .ok_or_else(|| anyhow!("referrer has no parent"))?;
        dir.join(path)
    };
    let canon = std::fs::canonicalize(&target)
        .map_err(|e| anyhow!("canonicalize {}: {}", target.display(), e))?;
    Ok(canon)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mdview-test-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        // canonicalize() resolves /tmp → /private/tmp on macOS, so normalize
        // the fixture path the same way the production code does.
        std::fs::canonicalize(d).unwrap()
    }

    #[test]
    fn rejects_nonexistent() {
        let dir = tmpdir("nonexistent");
        let referrer = dir.join("entry.md");
        fs::write(&referrer, "").unwrap();
        let err = resolve_against(&referrer, "./missing.png");
        assert!(err.is_err(), "should fail when target doesn't exist");
    }

    #[test]
    fn resolves_dotdot_to_canonical_form() {
        let dir = tmpdir("dotdot");
        let sub = dir.join("sub");
        fs::create_dir(&sub).unwrap();
        let referrer = sub.join("a.md");
        fs::write(&referrer, "").unwrap();
        let sibling = dir.join("b.md");
        fs::write(&sibling, "").unwrap();

        let resolved = resolve_against(&referrer, "../b.md").unwrap();
        let canon_sibling = std::fs::canonicalize(&sibling).unwrap();
        assert_eq!(resolved, canon_sibling);
    }

    #[test]
    fn whitelist_blocks_unreferenced_sibling() {
        // The whole point: even though the sibling file exists in the same
        // directory as the entry, it must NOT be accessible unless the entry
        // markdown explicitly references it.
        let dir = tmpdir("unreferenced");
        let entry = dir.join("entry.md");
        fs::write(&entry, "no refs in here").unwrap();
        let secret = dir.join("secret.txt");
        fs::write(&secret, "hunter2").unwrap();

        let entry_canon = std::fs::canonicalize(&entry).unwrap();
        let secret_canon = std::fs::canonicalize(&secret).unwrap();

        let mut wl = Whitelist::new();
        wl.add(entry_canon.clone());

        // The viewer asks for the secret. We canonicalize, look it up.
        let resolved = resolve_against(&entry, "./secret.txt").unwrap();
        assert_eq!(resolved, secret_canon);
        assert!(
            !wl.contains(&resolved),
            "unreferenced sibling must not be served"
        );

        // Even with `..` games — same answer.
        let resolved_dotdot = resolve_against(&entry, &format!("./sub/../{}", "secret.txt"));
        // sub/ doesn't exist, so this fails to canonicalize. Either way, blocked.
        if let Ok(p) = resolved_dotdot {
            assert!(!wl.contains(&p));
        }
    }

    #[test]
    fn whitelist_allows_referenced_file() {
        let dir = tmpdir("referenced");
        let entry = dir.join("entry.md");
        fs::write(&entry, "![](./img.png)").unwrap();
        let img = dir.join("img.png");
        fs::write(&img, [0u8; 4]).unwrap();

        let mut wl = Whitelist::new();
        wl.add(std::fs::canonicalize(&entry).unwrap());
        // Simulate the expand_for step:
        wl.add(std::fs::canonicalize(&img).unwrap());

        let resolved = resolve_against(&entry, "./img.png").unwrap();
        assert!(wl.contains(&resolved));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_resolves_before_whitelist_check() {
        use std::os::unix::fs::symlink;
        let dir = tmpdir("symlink");
        let real = dir.join("real.txt");
        fs::write(&real, "ok").unwrap();
        let link = dir.join("link");
        symlink(&real, &link).unwrap();

        let real_canon = std::fs::canonicalize(&real).unwrap();

        // Whitelist only contains the *real* path (because canonicalize is
        // called on insert). Requests targeting the symlink must still match.
        let mut wl = Whitelist::new();
        wl.add(real_canon.clone());

        let referrer = dir.join("anything");
        fs::write(&referrer, "").unwrap();
        let via_symlink = resolve_against(&referrer, link.to_str().unwrap()).unwrap();
        assert_eq!(via_symlink, real_canon);
        assert!(wl.contains(&via_symlink));

        // And a symlink that points OUTSIDE the whitelist resolves to its
        // outside target and gets rejected.
        let outside =
            std::env::temp_dir().join(format!("mdview-outside-{}.txt", std::process::id()));
        fs::write(&outside, "secret").unwrap();
        let dangerous_link = dir.join("escape");
        symlink(&outside, &dangerous_link).unwrap();
        let resolved = resolve_against(&referrer, dangerous_link.to_str().unwrap()).unwrap();
        let outside_canon = std::fs::canonicalize(&outside).unwrap();
        assert_eq!(resolved, outside_canon);
        assert!(
            !wl.contains(&resolved),
            "symlink to outside-whitelist target must be denied"
        );
        let _ = fs::remove_file(&outside);
    }
}
