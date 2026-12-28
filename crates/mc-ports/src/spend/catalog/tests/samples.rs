use std::collections::BTreeMap;
use std::path::Path;

use fusiform_protocol::CatalogTrustStatus;
use sha2::{Digest, Sha256};

use super::*;

#[test]
fn catalog_trust_samples_match_their_checksums_and_reader_decisions() {
    use CatalogUse::{Current, Refresh, Withdrawn};

    let dir = Path::new(env!("MC_MODULE_MANIFEST_DIR")).join("testdata/fusiform-catalog-trust-v1");
    let mut samples: BTreeMap<_, _> =
        include_str!("../../../../../mc-module/testdata/fusiform-catalog-trust-v1/SHA256SUMS")
            .lines()
            .map(|line| {
                let (hash, file) = line.split_once("  ").unwrap();
                let bytes = std::fs::read(dir.join(file)).unwrap();
                assert_eq!(format!("{:x}", Sha256::digest(&bytes)), hash, "{file}");
                (file, bytes)
            })
            .collect();
    assert_eq!(samples.len(), 16);

    let verified = "b5c5d3e41310b47d2bf2e7e3663c8c4f";
    let withdrawn = "c7c97470c44bc940714e10b66cbe3f48";
    let recovered = "598f601da6e7505aaeba4f0d3e481e32";
    let restored = "78bfaccfb6b31ec414b6f5f215c09f49";
    let upgraded = "173606f05a72c4ea3aa76781a68c4c19";
    let pending = "1b6edc0665cce82dbdc4b0525845eec9";

    for (name, id, held, expected) in [
        ("verified-file.json", verified, Some(verified), Current),
        ("withdrawn-file.json", withdrawn, Some(verified), Withdrawn),
        ("recovered-file.json", recovered, Some(verified), Refresh),
        (
            "restored-file-before.json",
            verified,
            Some(recovered),
            Refresh,
        ),
        (
            "restored-file-after.json",
            restored,
            Some(recovered),
            Refresh,
        ),
        ("upgraded-file.json", upgraded, None, Current),
        (
            "first-release-pending-file.json",
            pending,
            Some(pending),
            Refresh,
        ),
    ] {
        samples.remove(name).unwrap();
        let trust = read_catalog_trust(&dir.join(name)).unwrap();
        assert_eq!(trust.id, id, "{name}");
        assert_eq!(trust.permits(held), expected, "{name}");
        if expected != Withdrawn && id != pending {
            assert_eq!(trust.permits(Some(id)), Current, "{name}");
        }
    }

    for (name, id, held, expected, proof_pending) in [
        (
            "verified-status.json",
            verified,
            Some(verified),
            Current,
            false,
        ),
        (
            "recovered-status.json",
            recovered,
            Some(verified),
            Refresh,
            false,
        ),
        (
            "restored-status.json",
            restored,
            Some(recovered),
            Refresh,
            false,
        ),
        ("upgraded-status.json", upgraded, None, Current, false),
        (
            "first-release-pending-status.json",
            pending,
            Some(pending),
            Refresh,
            false,
        ),
        (
            "proof-pending-status.json",
            restored,
            Some(restored),
            Current,
            true,
        ),
    ] {
        let bytes = samples.remove(name).unwrap();
        let status: Status =
            decode_reply(&bytes).unwrap_or_else(|_| panic!("{name} did not decode"));
        let trust = status.trust.unwrap();
        assert_eq!(trust.id, id, "{name}");
        assert_eq!(trust.permits(held), expected, "{name}");
        let bytes: Value = serde_json::from_slice(&bytes).unwrap();
        let object: CatalogTrustStatus = serde_json::from_value(bytes["trust"].clone()).unwrap();
        assert_eq!(object.proof_pending, proof_pending, "{name}");
    }

    for name in ["withdrawn-status.json", "withdrawn-catalog-get.json"] {
        let bytes = samples.remove(name).unwrap();
        match decode_reply::<Value>(&bytes) {
            Err(ReadFailure::Withdrawn(Some(id))) => assert_eq!(id, withdrawn, "{name}"),
            _ => panic!("{name} must be recognized as withdrawal"),
        }
    }

    let bytes = samples.remove("catalog-get.json").unwrap();
    let reply: PriceReply = decode_reply(&bytes).unwrap_or_else(|_| panic!("catalog.get decode"));
    assert_eq!(reply.trust_id.as_deref(), Some(verified));
    let restored = read_catalog_trust(&dir.join("restored-file-after.json")).unwrap();
    assert_eq!(restored.permits(reply.trust_id.as_deref()), Refresh);
    assert!(samples.is_empty());
}
