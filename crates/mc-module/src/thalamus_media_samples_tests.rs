//! Runner samples for media limits (Thalamus's, and Model Runner's run
//! error) checked with the readers used by ck-mc, or the contract crate's
//! types for shapes ck-mc does not receive.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

mod broca;
mod compaction;
mod runner;

const COMPACTION: &str = "media-limits-1202";
const RUNNER: &str = "run-media-limit-v1";

fn sample_dir(set: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/thalamus")
        .join(set)
}

fn sample(set: &str, name: &str) -> Vec<u8> {
    let path = sample_dir(set).join(name);
    std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[test]
fn sample_folders_match_thalamus_pins() {
    for (set, expected) in [
        (
            COMPACTION,
            "33e01b85379bd02fb5f8a697531e39f1f042d6a549471f1219803c8783d5b179",
        ),
        (
            RUNNER,
            "e79683622dabe9bd544148ee233c8d3b81c17c60b4516fa94de3059d0e7bd37d",
        ),
    ] {
        let sums = sample(set, "SHA256SUMS");
        assert_eq!(sha256(&sums), expected, "{set}/SHA256SUMS");
        let mut files = vec!["SHA256SUMS"];
        for line in std::str::from_utf8(&sums).unwrap().lines() {
            let (sum, name) = line.split_once("  ").expect("`sum  name` line");
            assert_eq!(sha256(&sample(set, name)), sum, "{set}/{name}");
            files.push(name);
        }
        if set == COMPACTION {
            // The upstream compaction sums cover the JSON vectors, not Thalamus's README.
            files.push("README.md");
            assert_eq!(
                sha256(&sample(set, "README.md")),
                "82bd35b72732b22362970fe943742f06375074d6208270c1c80e5448860b1608"
            );
        }
        let mut actual: Vec<_> = std::fs::read_dir(sample_dir(set))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        actual.sort_unstable();
        files.sort_unstable();
        assert_eq!(actual, files, "{set}");
    }
}
