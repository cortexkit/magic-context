//! Rehearse a move-in's renumbering on a copy of `context.db`, before a real
//! move: runs only the conversion of the session's stored message numbers,
//! on whatever database it is given, and prints the outcome.
//!
//! ```text
//! cargo run -p mc-module --example renumber_rehearsal -- <context.db copy> <harness> <session> <messages.json>
//! cargo run -p mc-module --example renumber_rehearsal -- --runner-move <store-copy dir> <source-harness>/<id> <target-harness>/<id> <move-in.json>
//! ```
//!
//! `messages.json` is the list the runner's move tool would send: every
//! message row of the session's active path in host order, each
//! `{mid, entry, finished_summary}`; on Pi, every journal entry of the active
//! branch with its `pi` kind, which selects the Pi plugin's numbering. Never
//! point it at the live database.

use cortexkit_role_compaction::read::Cursor;
use mc_module::move_renumber::{renumber, HostMessage, Numbering};

#[path = "renumber_rehearsal/runner.rs"]
mod runner;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [flag, dir, source, target, request] = args.as_slice() {
        if flag == "--runner-move" {
            return runner::rehearse(dir.as_ref(), source, target, request.as_ref());
        }
    }
    let [db, harness, session, messages] = args.as_slice() else {
        return Err(
            "usage: renumber_rehearsal <context.db copy> <harness> <session> <messages.json>"
                .into(),
        );
    };
    let messages: Vec<HostMessage> = serde_json::from_reader(std::fs::File::open(messages)?)?;
    let newest = messages
        .iter()
        .rev()
        .find_map(|message| message.entry.map(|entry| (message.mid.clone(), entry)))
        .ok_or("no message has an entry")?;
    let newest = Cursor::new(newest.1, &newest.0, "");
    let mut conn = mc_module::context_db::open_connection(db.as_ref(), Default::default())?;
    // Pi numbering is lined up with the stored summaries first, so messages
    // the session file lost become unreachable slots. A real move does the
    // same before converting (`move_in::move_in`).
    let numbering = if messages.iter().any(|message| message.pi.is_some()) {
        Numbering::pi(&messages, &newest)?.align_pi(&conn, harness, session)?
    } else {
        Numbering::opencode(&messages, &newest)?
    };
    renumber(&mut conn, harness, session, &numbering)?;
    println!("renumbered {session}: newest entry {}", newest.ordinal);
    for warning in numbering.alignment_warnings() {
        println!("{warning}");
    }
    Ok(())
}
