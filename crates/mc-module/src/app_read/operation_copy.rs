//! What a person reads about each operation a paired phone or a paired
//! computer's app may use: on the page where they switch off what a device may
//! do, the title names the operation and the description stands below it.

/// Name, title and description, one row for each relayed operation.
const COPY: [(&str, &str, &str); 21] = [
    (
        "context.cache_why",
        "See why a chat was read again in full",
        "Shows why Magic Context rebuilt the text that a model gets for a chat, which costs more than continuing.",
    ),
    (
        "context.compartment",
        "Read one summary of a chat",
        "Shows one summary of an earlier part of a chat, with its key points.",
    ),
    (
        "context.head",
        "See what every request of a chat begins with",
        "Lists the summaries, memories and documents that stand before the messages, with their sizes.",
    ),
    (
        "context.head_section",
        "Read what every request of a chat begins with",
        "Shows the text of one of those parts, such as the memories.",
    ),
    (
        "context.search",
        "Search the messages of a chat",
        "Finds messages of one chat by their words, also those that are already summarized.",
    ),
    (
        "context.states",
        "See what is still in a chat's context",
        "Shows for each message whether the model still gets it, or whether it was summarized or removed. No message text.",
    ),
    (
        "context.watch",
        "Follow a chat's context",
        "Tells the app when something about a chat's context has changed, so that it can read it again.",
    ),
    (
        "dreamer.run",
        "Read one nightly run",
        "Shows what one nightly memory task did, and what it changed.",
    ),
    (
        "dreamer.runs",
        "List nightly runs",
        "Lists the nightly memory tasks that ran, with their results.",
    ),
    (
        "dreamer.status",
        "See the nightly tasks",
        "Shows which nightly memory tasks are on, when they run next, and what is running.",
    ),
    (
        "facts.page",
        "List facts from chats",
        "Lists the facts that summaries took from the chats of a project.",
    ),
    (
        "memories.fit",
        "Try another size for memories",
        "Shows which memories a chat would begin with if they had more or less room. It changes nothing.",
    ),
    (
        "memories.get",
        "Read one memory",
        "Shows one memory with its text, its history and where it came from.",
    ),
    (
        "memories.page",
        "List memories",
        "Lists the memories of a project, of a workspace or about the person.",
    ),
    (
        "memories.stats",
        "Count memories",
        "Counts memories by kind and state, and says whether they are shared with the other computers.",
    ),
    (
        "notes.page",
        "List notes",
        "Lists the notes that agents keep for later.",
    ),
    (
        "observations.page",
        "List observations about the person",
        "Lists what agents noticed about how the person works, before it becomes a memory.",
    ),
    (
        "project.removal_review",
        "See what removing a project deletes",
        "Counts the memories, notes and chats of a project before it is removed. It deletes nothing.",
    ),
    (
        "project.removal_status",
        "Follow the removal of a project",
        "Shows how far the deletion of a removed project's data has come.",
    ),
    (
        "projects.list",
        "List projects with memories or notes",
        "Lists the projects that have memories or notes on this computer, removed ones too, and counts them.",
    ),
    (
        "session_data.read",
        "See a chat's context",
        "Shows a chat's summaries, notes and memories, and whether a summary is being written.",
    ),
    (
        "sessions.page",
        "List chats with stored context",
        "Lists the chats of a project that Magic Context keeps summaries for.",
    ),
];

/// The title and the description of the relayed operation `name`.
pub(crate) fn of(name: &str) -> (&'static str, &'static str) {
    COPY.iter()
        .find(|(known, _, _)| *known == name)
        .map(|(_, title, description)| (*title, *description))
        .unwrap_or_else(|| {
            panic!("{name} has no text for the page that lists what a device may do")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_page_texts_fit_what_connected_devices_accepts() {
        for (name, title, description) in COPY {
            assert!(title.chars().count() <= 60, "{name}: {title}");
            assert!(description.chars().count() <= 120, "{name}: {description}");
        }
    }
}
