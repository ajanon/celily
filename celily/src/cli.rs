include!("cli_def.rs");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worktree_name_accepts_safe_names() {
        for name in ["foo", "card_selection_fix", "2026-09", "juju4.1", "A-b_c"] {
            assert_eq!(parse_worktree_name(name).as_deref(), Ok(name));
        }
    }

    #[test]
    fn worktree_name_rejects_unsafe_names() {
        for name in [
            "",
            ".",
            "..",
            ".hidden",
            "-flag",
            "a/b",
            "../x",
            "a b",
            "a%b",
            "caf\u{e9}",
        ] {
            assert!(parse_worktree_name(name).is_err(), "accepted {name:?}");
        }
    }

    #[test]
    fn basic_mount() {
        let m = parse_cli_mount("/src:/dst").unwrap();
        assert_eq!(m.source, PathBuf::from("/src"));
        assert_eq!(m.target, PathBuf::from("/dst"));
    }

    #[test]
    fn relative_paths() {
        let m = parse_cli_mount("./foo:./bar").unwrap();
        assert_eq!(m.source, PathBuf::from("./foo"));
        assert_eq!(m.target, PathBuf::from("./bar"));
    }

    /// Two fields exactly: the access field is gone, and a third field
    /// must not end up in the target.
    #[test]
    fn not_two_fields() {
        for arg in [
            "",
            "/only-source",
            "/src:/dst:readonly",
            "/src:/dst:readwrite",
            "a:b:c:d",
        ] {
            let err = parse_cli_mount(arg).unwrap_err();
            assert!(err.contains("expected 'source:target'"), "{arg}: {err}");
        }
    }
}
