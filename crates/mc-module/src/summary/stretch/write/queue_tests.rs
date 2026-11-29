use super::queue::{Admission, Queue};
use cortexkit_role_compaction::read::SessionRef;
use std::sync::Arc;
use tokio::sync::oneshot::error::TryRecvError;

#[test]
fn one_stored_key_and_an_empty_holder_wakes_all_refused_owners() {
    let queue = Arc::new(Queue::default());
    let first = SessionRef::new("runner-a", "harness", "shared");
    let second = SessionRef::new("runner-b", "harness", "shared");
    let third = SessionRef::new("runner-c", "harness", "shared");
    let other = SessionRef::new("runner-a", "other-harness", "shared");
    let Admission::Ready(holder) = queue.key(&first) else {
        panic!("first admitted")
    };
    let Admission::Wait(mut second) = queue.key(&second) else {
        panic!("second waits")
    };
    let Admission::Wait(mut third) = queue.key(&third) else {
        panic!("third waits")
    };
    let Admission::Ready(_other) = queue.key(&other) else {
        panic!("other harness admitted")
    };
    assert_eq!(second.try_recv(), Err(TryRecvError::Empty));
    assert_eq!(third.try_recv(), Err(TryRecvError::Empty));
    drop(holder);
    assert_eq!(second.try_recv(), Ok(()));
    assert_eq!(third.try_recv(), Ok(()));
}

#[test]
fn two_permits_then_fifo_and_dropped_waiter_does_not_keep_a_permit() {
    let queue = Arc::new(Queue::default());
    let Admission::Ready(first) = queue.permit() else {
        panic!("first admitted")
    };
    let Admission::Ready(second) = queue.permit() else {
        panic!("second admitted")
    };
    let Admission::Wait(abandoned) = queue.permit() else {
        panic!("third waits")
    };
    let Admission::Wait(mut fourth) = queue.permit() else {
        panic!("fourth waits")
    };
    drop(abandoned);
    assert!(matches!(fourth.try_recv(), Err(TryRecvError::Empty)));
    drop(first);
    let Admission::Wait(mut late) = queue.permit() else {
        panic!("late request cannot overtake a wake")
    };
    assert!(matches!(late.try_recv(), Err(TryRecvError::Empty)));
    let granted = fourth
        .try_recv()
        .expect("first live waiter is granted the permit");
    drop(granted);
    assert!(late.try_recv().is_ok());
    drop(second);
    assert!(matches!(queue.permit(), Admission::Ready(_)));
}
