# All of these but the last answer a read, so nothing was changed.

# The app tried to read from the memory store, which couldn't answer. A memory is one thing that was remembered.
memories_unreadable = The memories can’t be read at the moment.
    .help = Try again in a moment. If this continues, let { -cortexkit } check itself.
    .command = ck doctor
# What is saved about this chat couldn't be read.
chats_unreadable = This chat’s details can’t be read at the moment.
    .help = Try again in a moment. If this continues, let { -cortexkit } check itself.
    .command = ck doctor
# What is needed to search the chat's messages couldn't be read.
search_unreadable = The chat’s messages can’t be searched at the moment.
    .help = Try again in a moment. If this continues, let { -cortexkit } check itself.
    .command = ck doctor
# Stands below the hits of a search inside one chat, or in place of "No results". The search worked, but some old messages of the chat
# are gone from the computer's storage for good. There is nothing to do about it. This can be read on a phone, so it doesn't say "here" or "on this computer".
messages_lost = Some older messages in this chat can’t be searched because their saved copy can’t be read.
# "This" is whatever the person wanted to look at. A chat that was brought here needs a new message before it can be shown.
chat_ready_with_next_message = This shows after the next message in the chat.
    .help = Send a message in the chat to see this.
# "This" as above. The chat hasn't answered since this part of CortexKit was started.
chat_not_started = This shows after the next answer in the chat.
    .help = Send a message in the chat to see this.
# No chat is known for this project.
project_without_chats = { $project ->
        [missing] No chat in this project has used { -context-and-memory-manager } yet.
        [unnamed] No chat in this project has used { -context-and-memory-manager } yet.
       *[other] No chat in { $project } has used { -context-and-memory-manager } yet.
    }
memory_gone = This memory isn’t there any more.
# A summary of the older part of a chat.
summary_gone = This summary isn’t there any more.
# A chat that began before this part was installed, for example. The chat isn't lost.
chat_unknown = { -context-and-memory-manager } doesn’t know this chat.
    .help = The chat itself isn’t affected.
# The app can't tell which of the two is meant. Nobody but us can repair that. One of the two can be a closed one, so the help doesn't
# say that both can go on.
chat_not_unique = Two chats have the same ID, so neither can be shown. That’s our mistake, and there’s nothing you can do about it.
    .help = Your chats work as before.
# The app was in the middle of reading a chat's context when a newer one took its place.
head_changed_meanwhile = This chat’s context changed in the meantime.
    .help = Open it again to see it as it is now.
# The answer is larger than what the app can receive at once.
answer_too_large = This is too large to be shown.
# It has begun, and the chat isn't shown any more.
chat_being_deleted = This chat is being deleted.
# These three stand beside a chat's status and say why its older part isn't being summarized at the moment. Nothing is lost, and the chat goes on.
# The next entry, if there is one, is the exact reason in the words of { -ai-model-routing },
# with what to do about it. So this one has no advice of its own.
summary_without_model = No AI model can summarize this chat at the moment.
# The summary was allowed at an earlier price or for another key or account. After ten minutes the next one starts with a new check.
summary_approval_changed = The spending check for this chat’s summary doesn’t cover the current account or price.
    .help = The next summary is checked again.
# Which spending limit isn't known, and it may not be reached at all, so the text must not say that it is.
summary_totals_missing = This chat’s summaries wait because the spending on your other computers couldn’t be checked.
    .help = It’s tried again every few minutes.
# The app asked for something that only a newer version can do.
function_unknown = This version of { -context-and-memory-manager } can’t do that yet.
    .help = Update { -context-and-memory-manager }.

# Not a read: while a backup was put back, this part couldn't open its files from the backup. CortexKit then puts the files from before back.
store_unreadable = { -context-and-memory-manager } couldn’t read its part of the backup, so what was here before stays.
    .help = Try another backup.
# Not a read: the backup itself was fine, but the memories, notes and chats made on this computer since couldn't be added to it.
# CortexKit then puts the files from before back.
kept_not_written = { -context-and-memory-manager } couldn’t add what you made on this computer to the backup, so what was here before stays.
    .help = Try again. If this continues, let { -cortexkit } check itself.
    .command = ck doctor
# Not a read: the backup is another computer's, and one of the Fonsos on this computer had moved here from it.
fonso_not_made_here = A Fonso on this computer came from the computer of the backup, so that backup can’t be brought back here.
    .help = Bring it back on a computer without this Fonso.
