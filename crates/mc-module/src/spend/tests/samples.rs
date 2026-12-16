use std::fmt::Write;
use std::path::Path;

use sha2::{Digest, Sha256};

use super::*;

const VOYAGE: &str = "https://api.voyageai.com/v1";
const VOYAGE_ACCOUNT: &str = "apikey:sample-voyage";

struct Sample {
    file: &'static str,
    endpoint: &'static str,
    account: &'static str,
    model: &'static str,
    path: &'static str,
    body: &'static str,
}

const SAMPLES: [Sample; 4] = [
    Sample {
        file: "voyage-embedding-upkeep.request.json",
        endpoint: VOYAGE,
        account: VOYAGE_ACCOUNT,
        model: "voyage-4",
        path: "embeddings",
        body: EMBED,
    },
    Sample {
        file: "voyage-rerank-search.request.json",
        endpoint: VOYAGE,
        account: VOYAGE_ACCOUNT,
        model: "rerank-2.5",
        path: "rerank",
        body: RERANK,
    },
    Sample {
        file: "voyage-embedding-no-usage.request.json",
        endpoint: VOYAGE,
        account: VOYAGE_ACCOUNT,
        model: "voyage-4",
        path: "embeddings",
        body: NO_USAGE,
    },
    Sample {
        file: "other-endpoint-embedding.request.json",
        endpoint: "https://api.embeddings.example/v1",
        account: "apikey:sample-other",
        model: "example-embedding-v1",
        path: "embeddings",
        body: EMBED,
    },
];

async fn send(sample: &Sample, ordinal: usize, ctx: &Context, local: &Endpoint) {
    let source = Arc::new(TestVault(Notify::new(), sample.account));
    let vault = Vault::new(source.clone());
    vault.replace_keys([Some(sample.account), None]);
    vault.start();
    tokio::time::timeout(Duration::from_secs(2), source.0.notified())
        .await
        .unwrap();
    let key = ApiKey::Vault(vault.key(sample.account));

    local.respond(200, sample.body, false);
    let request = crate::embedding::client_for(&local.url)
        .unwrap()
        .post(format!("{}/{}", local.url, sample.path))
        .header(
            reqwest::header::AUTHORIZATION,
            key.current().unwrap().authorization().unwrap(),
        );
    // The logical endpoint supplies the provider label, but the HTTP response
    // comes from loopback. Fix only the generated identity and clock for replay.
    let texts = ["fixture text".to_owned()];
    let work = if sample.path == "rerank" {
        Retrieval::Rerank {
            query: "fixture query",
            documents: &texts,
        }
    } else {
        Retrieval::Embedding {
            inputs: &texts,
            background: true,
        }
    };
    let mut reply = ctx
        .send(
            sample.endpoint,
            Some(sample.model),
            Some(&key),
            work,
            request,
        )
        .await
        .unwrap();
    let report = reply.receipt.as_mut().unwrap().report.as_mut().unwrap();
    report.producer_ref = format!("mc-spend-sample-{}", ordinal + 1);
    report.occurred_at_ms = 1_767_268_928_000 + 1_000 * ordinal as u64;
    assert!(reply.json().await.unwrap().is_some());
}

#[tokio::test]
async fn spend_report_samples_match_live_wire_bytes() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/mc-spend-report-samples-v1");
    let update = std::env::var("MC_UPDATE_SPEND_REPORT_SAMPLES").as_deref() == Ok("1");
    let mut checksums = String::new();
    let endpoint = Endpoint::hanging().await;
    let reporter = Reporter::default();
    let mut reports = record(&reporter);
    for (ordinal, sample) in SAMPLES.iter().enumerate() {
        let context = Context {
            reporter: Some(reporter.clone()),
            owner: Owner {
                project_id: Some("pj-spend-sample".into()),
            },
        };
        send(sample, ordinal, &context, &endpoint).await;
        let bytes = received_bytes(&mut reports).await;
        let file = sample.file;
        writeln!(checksums, "{:x}  {file}", Sha256::digest(&bytes)).unwrap();
        check_sample(&dir.join(file), &bytes, update);
    }
    check_sample(&dir.join("SHA256SUMS"), checksums.as_bytes(), update);
}

fn check_sample(path: &Path, bytes: &[u8], update: bool) {
    if update {
        std::fs::write(path, bytes).unwrap();
    }
    let saved = std::fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    assert_eq!(saved, bytes, "{}", path.display());
}
