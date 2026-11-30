//! The head takes its memory categories from the one view the session builds
//! when its memory context is set: a render shares it and copies nothing,
//! whether or not the context gives the session a writer authority.

use super::*;
use crate::memory_context::ContextAnswer;

/// The memory context of a coding project, as Entorhinal's answer and the
/// profile choice give it.
fn coding_context() -> crate::memory_profile::MemoryContext {
    let mut answer = crate::memory_profile::desk_tests::project_reply("@cortexkit/domain-software");
    let context = crate::memory_profile::resolve(
        &ContextAnswer::Answer(serde_json::from_value(answer["result"].take()).unwrap()),
        &ContextAnswer::NotAnswering,
        &[],
    );
    assert_eq!(
        context.profile.name.as_deref(),
        Some("@cortexkit/memory-swe")
    );
    context
}

#[test]
fn every_render_shares_the_categories_built_for_the_context() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, _) = head_bytes_tests::head(dir.path());
    session.set_memory_context(coding_context());
    let authority = session.authority.as_ref().expect("a coding authority");
    assert!(session.memory_categories().same_view(&authority.categories));
    assert!(session
        .memory_categories()
        .same_view(&session.memory_categories()));

    // A stored context without its frozen tag-to-id lookup
    // (`category_ids`), as contexts stored by older builds are, gives no
    // authority; its view is still built once, not again on each render.
    let dir = tempfile::tempdir().unwrap();
    let (mut session, _) = head_bytes_tests::head(dir.path());
    let mut context = coding_context();
    context.category_ids = None;
    session.set_memory_context(context);
    assert!(session.authority.is_none());
    assert!(session
        .memory_categories()
        .same_view(&session.memory_categories()));
    assert_eq!(
        &session.memory_categories(),
        crate::memory_categories::Categories::bundled()
    );
}

/// Counts every allocation in the process, so it runs alone: with
/// `--features heap-profile -- --ignored --test-threads=1` and its name.
#[cfg(feature = "heap-profile")]
#[test]
#[ignore = "counts the process's allocations: run alone with --features heap-profile -- --ignored --test-threads=1"]
fn a_warm_coding_head_takes_its_categories_without_allocating() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, _) = head_bytes_tests::head(dir.path());
    session.set_memory_context(coding_context());
    assert!(session.authority.is_some());
    // Warm before measuring; only the accessor is measured.
    assert_eq!(session.memory_categories().all().count(), 12);
    let _profiler = dhat::Profiler::builder().testing().build();
    let before = dhat::HeapStats::get();
    let taken = std::hint::black_box(session.memory_categories());
    let after = dhat::HeapStats::get();
    let blocks = after.total_blocks - before.total_blocks;
    let bytes = after.total_bytes - before.total_bytes;
    eprintln!("warm coding head category lookup: {blocks} allocations, {bytes} bytes");
    assert_eq!(taken.all().count(), 12);
    assert_eq!(
        blocks, 0,
        "a warm head shares the view built for its context"
    );
}
