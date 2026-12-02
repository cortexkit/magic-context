//! Reading the list to its end: complete only when every page was read in
//! one pass.

use std::collections::VecDeque;
use std::sync::Mutex;

use super::support_tests::opened;
use crate::retire::listing::{read_pages, Listing, Page, MAX_PAGES};

fn page(session: &str, next: Option<&str>, caught_up: bool) -> Page {
    Page {
        chats: vec![opened("agent-retired", "agent-retired", "pi", session)],
        next_cursor: next.map(str::to_owned),
        caught_up,
        incarnation: "0123456789abcdef".into(),
    }
}

/// Serve `pages` in order, recording the cursor each read passed.
async fn read(pages: Vec<Result<Page, String>>) -> (Listing, Vec<Option<String>>) {
    let pages = Mutex::new(VecDeque::from(pages));
    let asked = Mutex::new(Vec::new());
    let listing = read_pages(|cursor| {
        asked.lock().unwrap().push(cursor);
        let next = pages.lock().unwrap().pop_front();
        async move { next.unwrap_or(Err("no more pages".into())) }
    })
    .await;
    (listing, asked.into_inner().unwrap())
}

#[tokio::test]
async fn two_pages_read_to_the_end_are_one_complete_list() {
    let (listing, asked) = read(vec![
        Ok(page("s1", Some("c1"), true)),
        Ok(page("s2", None, true)),
    ])
    .await;
    let Listing::Complete { chats, caught_up } = listing else {
        panic!("not complete: {listing:?}");
    };
    assert!(caught_up);
    assert_eq!(chats.len(), 2);
    assert_eq!(
        asked,
        [None, Some("c1".to_owned())],
        "the cursor goes back unchanged"
    );
}

#[tokio::test]
async fn a_read_is_caught_up_only_when_every_page_says_so() {
    let (listing, _) = read(vec![
        Ok(page("s1", Some("c1"), true)),
        Ok(page("s2", None, false)),
    ])
    .await;
    assert!(matches!(
        listing,
        Listing::Complete {
            caught_up: false,
            ..
        }
    ));
}

#[tokio::test]
async fn a_page_that_fails_makes_the_whole_read_unknown() {
    let (listing, _) = read(vec![
        Ok(page("s1", Some("c1"), true)),
        Err("the page does not decode".into()),
    ])
    .await;
    assert!(matches!(listing, Listing::Unknown(_)), "{listing:?}");
}

#[tokio::test]
async fn a_cursor_that_does_not_move_on_makes_the_read_unknown() {
    let (listing, _) = read(vec![
        Ok(page("s1", Some("c1"), true)),
        Ok(page("s2", Some("c1"), true)),
    ])
    .await;
    assert!(matches!(listing, Listing::Unknown(_)), "{listing:?}");
    let (listing, _) = read(vec![
        Ok(page("s1", Some("c1"), true)),
        Ok(page("s2", Some("c2"), true)),
        Ok(page("s3", Some("c1"), true)),
    ])
    .await;
    assert!(
        matches!(listing, Listing::Unknown(_)),
        "a cursor seen before: {listing:?}"
    );
}

#[tokio::test]
async fn a_list_with_more_pages_than_the_bound_is_unknown() {
    let pages = (0..=MAX_PAGES)
        .map(|n| Ok(page("s", Some(&format!("c{n}")), true)))
        .collect();
    let (listing, asked) = read(pages).await;
    assert!(matches!(listing, Listing::Unknown(_)), "{listing:?}");
    assert_eq!(asked.len(), MAX_PAGES);
}
