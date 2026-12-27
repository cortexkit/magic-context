//! The loader of memory packs read through Entorhinal: every byte checked,
//! whole or not at all, within the limits, one load per pack, parents, the
//! retry classes of Entorhinal's refusals, and what is held in memory. Every
//! wait runs on tokio's paused clock, so no test depends on elapsed time.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::time::Instant;

use super::*;
use crate::memory_pack_service::entorhinal_packs::{decode, member_request};
use crate::memory_profile::pack_fixtures::{
    build, built_as_is, compiled, compiled_at, far, legal, legal_parts, Built, Fake, NoReads,
};

fn loader() -> Arc<Loader> {
    Arc::default()
}

async fn load(loader: &Arc<Loader>, fake: &Arc<Fake>, pack: &Built, closure: &[&Built]) -> Outcome {
    let closure: Vec<PackRef> = closure.iter().map(|built| built.pack.clone()).collect();
    loader.get(fake.clone(), &pack.pack, &closure, far()).await
}

fn failure(outcome: Outcome) -> Failure {
    match outcome {
        Ok(_) => panic!("the pack loaded"),
        Err(failure) => failure,
    }
}

/// The first prompt file of the legal fixture, and its bytes.
fn legal_file() -> (String, Vec<u8>) {
    let (_, files) = legal_parts();
    files.into_iter().next().unwrap()
}

#[tokio::test(start_paused = true)]
async fn another_publishers_pack_loads_whole_from_its_bytes() {
    let pack = legal(|_| {});
    let fake = Fake::serving(&[&pack]);
    let loader = loader();
    let held = load(&loader, &fake, &pack, &[]).await.unwrap();
    let profile = held.profile.as_ref().unwrap();
    assert_eq!(profile.name, "@acme/memory-legal");
    assert_eq!(held.chain.len(), 2, "the compiled base and the pack");
    assert_eq!(held.chain[0].env["name"], "@cortexkit/memory-base");
    // ck.json, then each listed file once; nothing of the compiled base.
    assert_eq!(fake.read_count(), pack.files.len());
    assert!(loader.held(pack.id()).is_some());
}

#[tokio::test(start_paused = true)]
async fn a_compiled_pack_is_never_read() {
    let loader = loader();
    for at in [0, 1] {
        let held = loader
            .get(Arc::new(NoReads), &compiled(at), &[], far())
            .await
            .unwrap();
        assert_eq!(held.chain.len(), at + 1);
        assert!(
            loader.held(&compiled(at).id).is_none(),
            "compiled packs are not held"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn every_failed_check_keeps_nothing_and_names_what_failed() {
    let (path, bytes) = legal_file();
    let flip = |bytes: &[u8]| {
        let mut bytes = bytes.to_vec();
        bytes[0] = if bytes[0] == b'#' { b'%' } else { b'#' };
        bytes
    };
    // (case, the pack, a change to what Entorhinal serves, the code, how
    // many reads happen at most: a check of ck.json reads no file).
    type Serve = Box<dyn Fn(&Fake, &Built)>;
    let cases: Vec<(&str, Built, Serve, &str, Option<usize>)> = vec![
        (
            "a byte of ck.json",
            legal(|_| {}),
            Box::new(|fake, pack| {
                let mut ck = pack.files["ck.json"].clone();
                let at = ck.windows(11).position(|w| w == b"\"summary\":\"").unwrap() + 11;
                ck[at] = if ck[at] == b'X' { b'Y' } else { b'X' };
                fake.replace("ck.json", ck);
            }),
            "manifest_hash_mismatch",
            Some(1),
        ),
        (
            "a byte of a file",
            legal(|_| {}),
            Box::new({
                let (path, bytes) = (path.clone(), bytes.clone());
                move |fake, _| fake.replace(&path, flip(&bytes))
            }),
            "member_hash_mismatch",
            None,
        ),
        (
            "a file's size",
            legal(|_| {}),
            Box::new({
                let (path, bytes) = (path.clone(), bytes.clone());
                move |fake, _| fake.replace(&path, [bytes.as_slice(), b"x"].concat())
            }),
            "member_size_mismatch",
            None,
        ),
        (
            "a missing file",
            legal(|_| {}),
            Box::new({
                let path = path.clone();
                move |fake, _| fake.always(&path, ReadError::Refused("member_not_found".into()))
            }),
            "member_not_found",
            None,
        ),
        (
            "an extra path",
            {
                let (env, mut files) = legal_parts();
                files.insert("prompts/extra.md".into(), b"extra\n".to_vec());
                build(env, files)
            },
            Box::new(|_, _| {}),
            "body_ref_missing",
            Some(1),
        ),
        (
            "a manifest the schema refuses",
            legal(|env| env["body"]["categories"][0]["tag"] = json!("not a tag")),
            Box::new(|_, _| {}),
            "profile_schema_invalid",
            Some(1),
        ),
        (
            "a manifest whose files are not a list",
            {
                let (mut env, files) = legal_parts();
                env["files"] = json!("everything");
                built_as_is(env, files)
            },
            Box::new(|_, _| {}),
            "profile_schema_invalid",
            Some(1),
        ),
        (
            "a carriage return in a file",
            {
                let (env, mut files) = legal_parts();
                let text = files.get_mut(&path).unwrap();
                text.insert(text.len() - 1, b'\r');
                build(env, files)
            },
            Box::new(|_, _| {}),
            "text_invalid",
            None,
        ),
    ];
    for (case, pack, serve, code, most_reads) in cases {
        let fake = Fake::serving(&[&pack]);
        serve(&fake, &pack);
        let loader = loader();
        let failure = failure(load(&loader, &fake, &pack, &[]).await);
        assert_eq!(failure.code, code, "{case}: {failure:?}");
        assert!(!failure.retried, "{case}");
        assert!(
            failure.reason.starts_with("@acme/memory-legal 1.0.0: "),
            "{case}: {}",
            failure.reason
        );
        assert!(loader.held(pack.id()).is_none(), "{case}: nothing is held");
        if let Some(most) = most_reads {
            assert_eq!(fake.read_count(), most, "{case}: no file was read");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_load_cut_after_any_file_keeps_nothing_and_the_next_starts_clean() {
    for pack in [legal(|_| {}), compiled_at(1, "1.3.0")] {
        let paths: Vec<String> = pack
            .files
            .keys()
            .filter(|p| *p != "ck.json")
            .cloned()
            .collect();
        for cut in [0, paths.len() / 2, paths.len() - 1] {
            let fake = Fake::serving(&[&pack]);
            fake.always(&paths[cut], ReadError::Refused("blob_corrupt".into()));
            let loader = loader();
            let failure = failure(load(&loader, &fake, &pack, &[]).await);
            assert_eq!(failure.code, "blob_corrupt");
            assert!(loader.held(pack.id()).is_none());
            // A final failure is remembered for a minute; then a new load
            // reads everything again from the start.
            tokio::time::sleep(REFUSED_FOR).await;
            fake.heal(&paths[cut]);
            let before = fake.read_count();
            let held = load(&loader, &fake, &pack, &[]).await.unwrap();
            assert_eq!(
                fake.read_count() - before,
                pack.files.len(),
                "{}",
                pack.id().name
            );
            assert_eq!(held.package().files.len(), paths.len());
        }
    }
}

/// A pack whose manifest lists `sizes` as files, with no other change.
fn declaring(sizes: &[u64]) -> Built {
    let (mut env, files) = legal_parts();
    env["files"] = sizes
        .iter()
        .enumerate()
        .map(|(i, size)| json!({"path": format!("prompts/f{i}.md"), "sha256": "0".repeat(64), "bytes": size}))
        .collect();
    built_as_is(env, files)
}

#[tokio::test(start_paused = true)]
async fn limits_are_refused_one_past_and_not_at_the_limit_before_any_file_is_read() {
    let mib = 1024 * 1024;
    for (case, at, past, code) in [
        (
            "files",
            vec![1; MAX_FILES],
            vec![1; MAX_FILES + 1],
            "limit_files",
        ),
        ("one file", vec![mib], vec![mib + 1], "limit_file_bytes"),
        (
            "all files",
            vec![mib; 4],
            vec![mib, mib, mib, mib, 1],
            "limit_total_bytes",
        ),
    ] {
        assert_eq!(MAX_FILE_BYTES, mib);
        assert_eq!(MAX_TOTAL_BYTES, 4 * mib);
        for (sizes, refused) in [(at, false), (past, true)] {
            let pack = declaring(&sizes);
            let fake = Fake::serving(&[&pack]);
            let failure = failure(load(&loader(), &fake, &pack, &[]).await);
            // At the limit the pack goes on to the next check, which refuses
            // these made-up inventories for another reason.
            assert_eq!(failure.code == code, refused, "{case}: {failure:?}");
            if refused {
                assert!(
                    failure.reason.contains("more than the"),
                    "{}",
                    failure.reason
                );
            }
            assert_eq!(fake.read_count(), 1, "{case}: only ck.json was read");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn an_oversized_manifest_is_refused_at_its_first_page() {
    let pack = legal(|_| {});
    let fake = Fake::serving(&[&pack]);
    fake.replace("ck.json", vec![b' '; MAX_MANIFEST_BYTES as usize + 1]);
    let failure = failure(load(&loader(), &fake, &pack, &[]).await);
    assert_eq!(failure.code, "limit_manifest_bytes");
    assert_eq!(fake.read_count(), 1);
}

#[tokio::test(start_paused = true)]
async fn files_are_read_in_pages_by_offset() {
    let pack = legal(|_| {});
    let (path, bytes) = legal_file();
    let fake = Fake::serving(&[&pack]);
    *fake.page.lock().unwrap() = 100;
    load(&loader(), &fake, &pack, &[]).await.unwrap();
    assert_eq!(fake.reads_of(&path).len(), bytes.len().div_ceil(100));
}

#[tokio::test(start_paused = true)]
async fn at_most_eight_files_are_read_at_a_time() {
    let pack = compiled_at(1, "1.3.0");
    assert!(pack.files.len() > PARALLEL_READS * 2);
    let fake = Fake::serving(&[&pack]);
    *fake.delay.lock().unwrap() = Duration::from_millis(10);
    load(&loader(), &fake, &pack, &[]).await.unwrap();
    assert_eq!(
        fake.most_in_flight
            .load(std::sync::atomic::Ordering::SeqCst),
        PARALLEL_READS
    );
}

#[tokio::test(start_paused = true)]
async fn one_load_per_pack_and_a_later_caller_joins_it() {
    let pack = legal(|_| {});
    let fake = Fake::serving(&[&pack]);
    *fake.delay.lock().unwrap() = Duration::from_millis(10);
    let loader = loader();
    let (first, second) = tokio::join!(
        load(&loader, &fake, &pack, &[]),
        load(&loader, &fake, &pack, &[])
    );
    assert!(Arc::ptr_eq(&first.unwrap(), &second.unwrap()));
    assert_eq!(fake.reads_of("ck.json").len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_parent_comes_from_the_compiled_packs_then_from_the_packs_sent_along() {
    let loader = loader();
    // The compiled base satisfies ^1.0.0 and is never read.
    let child = legal(|_| {});
    let fake = Fake::serving(&[&child]);
    let held = load(&loader, &fake, &child, &[]).await.unwrap();
    assert_eq!(held.chain[0].env["version"], "1.2.2");

    // ^1.3.0 needs a base the module does not carry: from the closure.
    let newer = |env: &mut Value| {
        env["requires"]["packages"]["@cortexkit/memory-base"] = json!("^1.3.0");
    };
    let child = legal(newer);
    let base = compiled_at(0, "1.3.0");
    let fake = Fake::serving(&[&child, &base]);
    let held = load(&loader, &fake, &child, &[&child, &base])
        .await
        .unwrap();
    assert_eq!(held.chain[0].env["version"], "1.3.0");
    assert!(held.profile.is_some());
    // The parent's own part is held too. Here it is only a parent, so no
    // chain is assembled for it.
    assert!(loader.holds_own(base.id()), "the parent is held too");
    assert!(loader.held(base.id()).is_none());

    // Without it in the closure the pack names its parent and the range.
    let fresh: Arc<Loader> = Arc::default();
    let fake = Fake::serving(&[&child]);
    let failure = failure(load(&fresh, &fake, &child, &[&child]).await);
    assert_eq!(failure.code, "parent_missing");
    assert!(
        failure.reason.contains("@cortexkit/memory-base ^1.3.0"),
        "{}",
        failure.reason
    );
}

fn recorded(case: &str) -> Value {
    let records: Vec<Value> = serde_json::from_str(include_str!(
        "../../testdata/entorhinal-catalog/catalog-member-v1/records.json"
    ))
    .unwrap();
    records.into_iter().find(|r| r["case"] == case).unwrap()
}

#[test]
fn entorhinals_recorded_member_replies_decode() {
    let reply = |case| {
        recorded(case)["reply_bytes"]
            .as_str()
            .unwrap()
            .as_bytes()
            .to_vec()
    };
    assert_eq!(
        decode(&reply("whole_member")),
        Ok(Chunk {
            bytes: b"Read me.\n".to_vec(),
            offset: 0,
            total: 9
        })
    );
    assert_eq!(
        decode(&reply("member_chunk")),
        Ok(Chunk {
            bytes: b"me".to_vec(),
            offset: 5,
            total: 9
        })
    );
    for code in ["member_not_found", "catalog_consumer_required"] {
        assert_eq!(decode(&reply(code)), Err(ReadError::Refused(code.into())));
    }
    // The module's request for a page is the recorded one, byte for byte.
    let chunk = recorded("member_chunk");
    let request = chunk["request_bytes"].as_str().unwrap();
    let params: Value = serde_json::from_str(request).unwrap();
    let ours = member_request(
        params["params"]["archive_sha256"].as_str().unwrap(),
        "guides/brief.md",
        5,
        2,
    );
    assert_eq!(serde_json::to_string(&ours).unwrap(), request);
}

#[tokio::test(start_paused = true)]
async fn a_final_refusal_is_not_retried_and_a_new_load_waits_a_minute() {
    let from_samples =
        |case| decode(recorded(case)["reply_bytes"].as_str().unwrap().as_bytes()).unwrap_err();
    for error in [
        from_samples("member_not_found"),
        from_samples("catalog_consumer_required"),
        ReadError::Refused("version_tombstoned".into()),
        ReadError::Refused("blob_corrupt".into()),
        ReadError::Refused("a_code_this_build_does_not_know".into()),
    ] {
        let pack = legal(|_| {});
        let fake = Fake::serving(&[&pack]);
        fake.always("ck.json", error.clone());
        let loader = loader();
        let failure = failure(load(&loader, &fake, &pack, &[]).await);
        assert!(!failure.retried, "{error:?}");
        assert_eq!(fake.read_count(), 1, "{error:?}: tried once");
        tokio::time::sleep(REFUSED_FOR - Duration::from_millis(1)).await;
        assert_eq!(load(&loader, &fake, &pack, &[]).await.unwrap_err(), failure);
        assert_eq!(fake.read_count(), 1, "{error:?}: remembered for a minute");
        tokio::time::sleep(Duration::from_millis(1)).await;
        fake.heal("ck.json");
        load(&loader, &fake, &pack, &[]).await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_read_that_may_succeed_later_is_retried_with_growing_pauses() {
    for error in [
        ReadError::Refused("blob_not_found".into()),
        ReadError::Refused("catalog_timeout".into()),
        ReadError::NotAnswering,
    ] {
        let pack = legal(|_| {});
        let fake = Fake::serving(&[&pack]);
        fake.queue("ck.json", vec![error.clone(); 7]);
        load(&loader(), &fake, &pack, &[]).await.unwrap();
        let reads = fake.reads_of("ck.json");
        let pauses: Vec<u64> = reads.windows(2).map(|w| (w[1] - w[0]).as_secs()).collect();
        assert_eq!(pauses, [1, 2, 4, 8, 16, 32, 60], "{error:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_retried_load_stops_once_nobody_waits_and_leaves_no_refusal() {
    let pack = legal(|_| {});
    let fake = Fake::serving(&[&pack]);
    fake.always("ck.json", ReadError::NotAnswering);
    let loader = loader();
    let start = Instant::now();
    let outcome = loader
        .get(
            fake.clone(),
            &pack.pack,
            &[],
            start + Duration::from_millis(2500),
        )
        .await;
    assert_eq!(outcome.unwrap_err().code, "loading");
    assert_eq!(start.elapsed(), Duration::from_millis(2500));
    tokio::time::sleep(Duration::from_secs(600)).await;
    // Read at 0 and 1 seconds; the pause that ends at 3 finds nobody
    // waiting any more, so the load ends without another read.
    assert_eq!(fake.reads_of("ck.json").len(), 2);
    assert!(loader.held(pack.id()).is_none());
    // Not a final failure: the next caller starts a new load at once.
    fake.heal("ck.json");
    load(&loader, &fake, &pack, &[]).await.unwrap();
    assert_eq!(fake.reads_of("ck.json").len(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_caller_waits_no_longer_than_its_deadline() {
    let pack = legal(|_| {});
    let fake = Fake::serving(&[&pack]);
    fake.hang.store(true, std::sync::atomic::Ordering::SeqCst);
    let start = Instant::now();
    let failure = failure(
        loader()
            .get(
                fake.clone(),
                &pack.pack,
                &[],
                start + Duration::from_secs(2),
            )
            .await,
    );
    assert_eq!(failure.code, "loading");
    assert_eq!(start.elapsed(), Duration::from_secs(2));
}

/// Own parts and chains count together towards the limit. A pack built on
/// the compiled base holds two entries: its own part and its chain, which
/// keeps the part in memory while it is held.
#[tokio::test(start_paused = true)]
async fn the_least_recently_used_pack_goes_first_but_never_one_in_use() {
    let loader = loader();
    let packs: Vec<Built> = (0..=MAX_HELD / 2)
        .map(|i| legal(|env| env["version"] = json!(format!("1.0.{i}"))))
        .collect();
    let fake = Fake::serving(&packs.iter().collect::<Vec<_>>());
    let in_use = load(&loader, &fake, &packs[0], &[]).await.unwrap();
    for pack in &packs[1..] {
        load(&loader, &fake, pack, &[]).await.unwrap();
    }
    assert_eq!(loader.lock().held.len(), MAX_HELD);
    assert!(loader.held(packs[0].id()).is_some(), "in use, so kept");
    assert!(loader.holds_own(packs[0].id()), "kept with its chain");
    assert!(loader.held(packs[1].id()).is_none(), "least recently used");
    assert!(!loader.holds_own(packs[1].id()));
    for pack in &packs[2..] {
        assert!(loader.held(pack.id()).is_some(), "{}", pack.id().version);
        assert!(loader.holds_own(pack.id()), "{}", pack.id().version);
    }
    drop(in_use);
}
#[tokio::test(start_paused = true)]
async fn a_pack_with_a_title_loads_like_the_pack_without_one() {
    let loader = loader();
    let plain = legal(|_| {});
    let fake = Fake::serving(&[&plain]);
    let held = load(&loader, &fake, &plain, &[]).await.unwrap();
    let body = held.profile.as_ref().unwrap().body.clone();
    // ASCII and a multi-byte title of exactly 64 bytes.
    let titles = ["A display name".to_owned(), "\u{e9}".repeat(32)];
    assert_eq!(titles[1].len(), 64);
    for title in titles {
        let pack = legal(|env| env["title"] = json!(title.clone()));
        let fake = Fake::serving(&[&pack]);
        let held = load(&loader, &fake, &pack, &[])
            .await
            .unwrap_or_else(|failure| panic!("title {title:?}: {failure:?}"));
        assert_eq!(held.profile.as_ref().unwrap().body, body, "title {title:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_pack_with_a_bad_title_is_refused() {
    let loader = loader();
    for (name, title) in [
        ("empty", json!("")),
        ("right-to-left override", json!("a\u{202e}b")),
    ] {
        let pack = legal(|env| env["title"] = title.clone());
        let fake = Fake::serving(&[&pack]);
        let failed = failure(load(&loader, &fake, &pack, &[]).await);
        assert_eq!(failed.code, "profile_schema_invalid", "{name}");
    }
}
#[tokio::test(start_paused = true)]
async fn a_pack_with_a_version_past_the_safe_integer_is_refused() {
    // The pin's shape is checked before anything is read, so a version
    // past the bound is refused as a pin of another shape; a manifest
    // carrying one is refused as `profile_schema_invalid` once read.
    let loader = loader();
    let pack = legal(|env| env["version"] = json!("9007199254740992.0.0"));
    let fake = Fake::serving(&[&pack]);
    let failed = failure(load(&loader, &fake, &pack, &[]).await);
    assert_eq!(failed.code, "identity_invalid");
    assert_eq!(fake.read_count(), 0);
}
#[tokio::test(start_paused = true)]
async fn a_pack_with_a_forked_from_loads_like_the_pack_without_one() {
    let loader = loader();
    let plain = legal(|_| {});
    let fake = Fake::serving(&[&plain]);
    let held = load(&loader, &fake, &plain, &[]).await.unwrap();
    let profile = held.profile.as_ref().unwrap();
    let body = profile.body.clone();
    let pack = legal(|env| {
        env["forked_from"] = json!({"name": "@acme/memory-upstream", "version": "1.2.3"});
    });
    let fake = Fake::serving(&[&pack]);
    let held = load(&loader, &fake, &pack, &[])
        .await
        .unwrap_or_else(|failure| panic!("forked_from: {failure:?}"));
    let profile = held.profile.as_ref().unwrap();
    assert_eq!(profile.body, body);
}

#[tokio::test(start_paused = true)]
async fn a_pack_with_a_bad_forked_from_is_refused() {
    let loader = loader();
    for (name, forked_from) in [
        (
            "unknown member",
            json!({"name": "@acme/memory-upstream", "version": "1.2.3", "reason": "why"}),
        ),
        (
            "bad version",
            json!({"name": "@acme/memory-upstream", "version": "not-a-version"}),
        ),
        (
            "version past the safe integer",
            json!({"name": "@acme/memory-upstream", "version": "9007199254740992.0.0"}),
        ),
    ] {
        let pack = legal(|env| env["forked_from"] = forked_from.clone());
        let fake = Fake::serving(&[&pack]);
        let failed = failure(load(&loader, &fake, &pack, &[]).await);
        assert_eq!(failed.code, "profile_schema_invalid", "{name}");
    }
}
