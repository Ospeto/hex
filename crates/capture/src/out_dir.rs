use std::path::Path;

pub(crate) fn profile_dir(out_dir: &Path) -> Option<&Path> {
    out_dir
        .ancestors()
        .skip(1)
        .find(|dir| dir.file_name().is_some_and(|name| name == "build"))
        .and_then(Path::parent)
}

#[cfg(test)]
mod tests {
    use super::profile_dir;
    use std::path::Path;

    #[test]
    fn resolves_pre_1_100_out_dir_layout() {
        let out_dir = Path::new("/repo/target/release/build/scrawl-capture-0123456789abcdef/out");
        assert_eq!(
            profile_dir(out_dir),
            Some(Path::new("/repo/target/release"))
        );
    }

    #[test]
    fn resolves_1_100_out_dir_layout() {
        let out_dir = Path::new("/repo/target/release/build/scrawl-capture/0123456789abcdef/out");
        assert_eq!(
            profile_dir(out_dir),
            Some(Path::new("/repo/target/release"))
        );
    }

    #[test]
    fn resolves_target_triple_and_outer_build_ancestor() {
        let out_dir = Path::new(
            "/work/build/hex/target/aarch64-apple-darwin/release/build/scrawl-capture/abc/out",
        );
        assert_eq!(
            profile_dir(out_dir),
            Some(Path::new(
                "/work/build/hex/target/aarch64-apple-darwin/release"
            ))
        );
    }

    #[test]
    fn returns_none_without_build_ancestor() {
        assert_eq!(profile_dir(Path::new("/tmp/out")), None);
    }
}
