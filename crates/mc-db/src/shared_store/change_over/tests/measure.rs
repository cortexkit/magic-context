use std::{
    sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    thread,
    time::{Duration, Instant},
};

use super::*;

fn retry_busy<T>(retries: &mut usize, mut call: impl FnMut() -> rusqlite::Result<T>) -> T {
    let start = Instant::now();
    loop {
        match call() {
            Err(error)
                if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                    && start.elapsed() < Duration::from_secs(10) =>
            {
                *retries += 1;
                thread::sleep(Duration::from_millis(1));
            }
            result => return result.unwrap(),
        }
    }
}

#[test]
#[ignore = "measures write contention with a 63,000-row file"]
fn conversion_63000_rows_with_a_contending_writer() {
    let f = Fixture::new();
    f.sql("BEGIN IMMEDIATE;
           INSERT INTO replica_applying VALUES(1);
           CREATE TABLE writer_probe (n INTEGER NOT NULL);
           INSERT INTO writer_probe VALUES(0);
           WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<63000)
             INSERT INTO memories(id,global_id,content,normalized_hash,level,owner_id,category,origin_category,
                                  importance,first_seen_at,last_seen_at,created_at,updated_at,status)
             SELECT i,printf('store.m%06d',i),
                    'What the user needs to remember about the project, how it follows from the code, and when it changes. '
                     || lower(hex(randomblob(400 + i % 500))),
                    printf('hash:%d',i),'global','global','swe:architecture','ARCHITECTURE',10,1,1,1,1,'active' FROM n;
           INSERT INTO replica_ids(kind,global_id,local_id,revision,seq)
             SELECT 'memory',global_id,id,1,id FROM memories;
           DELETE FROM replica_applying;
           COMMIT;");
    let body_bytes: i64 = f.value("SELECT SUM(length(content)) FROM memories");
    let done = AtomicBool::new(false);
    let wait = AtomicU64::new(0);
    let writes = AtomicU64::new(0);
    let (begin_time, finish_time, total, longest, batches, retries) = thread::scope(|scope| {
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Relaxed);
            }
        }
        let _stop = Stop(&done);
        scope.spawn(|| {
            let conn = Connection::open(f._dir.path().join("mc.db")).unwrap();
            conn.busy_timeout(Duration::from_secs(120)).unwrap();
            while !done.load(Relaxed) {
                let at = Instant::now();
                conn.execute_batch("BEGIN IMMEDIATE").unwrap();
                wait.fetch_max(at.elapsed().as_micros() as u64, Relaxed);
                conn.execute_batch("UPDATE writer_probe SET n=n+1; COMMIT")
                    .unwrap();
                writes.fetch_add(1, Relaxed);
                thread::sleep(Duration::from_millis(1));
            }
        });
        let at = Instant::now();
        let mut retries = 0;
        retry_busy(&mut retries, || {
            begin(
                &f.db,
                OldStream {
                    last_seq: 63000,
                    gap: false,
                },
            )
        });
        let begin_time = LAST_TRANSACTION.get();
        let mut longest = Duration::ZERO;
        let mut longest_commit = Duration::ZERO;
        let mut batches = 0;
        loop {
            let progress = retry_busy(&mut retries, || convert(&f.db, 200));
            longest = longest.max(LAST_TRANSACTION.get());
            longest_commit = longest_commit.max(LAST_COMMIT.get());
            batches += 1;
            thread::sleep(progress.pause);
            if progress.finished {
                break;
            }
        }
        assert!(retry_busy(&mut retries, || finish(&f.db)).is_some());
        eprintln!("conversion: longest page commit {longest_commit:?}");
        (
            begin_time,
            LAST_TRANSACTION.get(),
            at.elapsed(),
            longest,
            batches,
            retries,
        )
    });
    assert_eq!(f.value::<i64>("SELECT count(*) FROM shared_rows"), 63000);
    assert!(writes.load(Relaxed) > 0);
    eprintln!("conversion: 63000 rows, {body_bytes} content bytes, {batches} batches, total {total:?}, begin {begin_time:?}, finish {finish_time:?}, longest batch {longest:?}, converter busy retries {retries}, writer longest wait {}µs across {} writes", wait.load(Relaxed), writes.load(Relaxed));
}
