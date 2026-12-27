# The app tried to read from the memory store, which could not answer.
memories_unreadable = The memories can’t be read at the moment.

# The app could not read what was saved for this chat.
chats_unreadable = What belongs to this chat can’t be read at the moment.

# The app could not read the information needed to search the chat’s messages.
search_unreadable = The chat’s messages can’t be searched at the moment.

# A chat that was brought here needs a new message before this information appears.
chat_ready_with_next_message = This shows after the next message in the chat.

# The chat hasn’t prepared its transcript for the app since the module started.
chat_not_started = This shows once the chat has run since the last start.

# No chat is known for this project. The app can show a project name if one is available.
project_without_chats = { $project ->
    [missing] No chat in this project has used { -context-and-memory-manager } yet.
   *[other] No chat in { $project } has used { -context-and-memory-manager } yet.
}

# The memory the app asked for can no longer be found.
memory_gone = This memory isn’t there any more.

# The summary the app asked for can no longer be found.
summary_gone = This summary isn’t there any more.

# This chat isn’t known to the module on this computer.
chat_unknown = { -context-and-memory-manager } doesn’t know this chat.

# Two chats have the same identifier, so the app can’t safely pick one.
chat_not_unique = Two chats have the same id here, so neither can be shown.

# The app asked for a piece of a previously confirmed version of the chat’s context.
head_changed_meanwhile = This chat’s context changed in the meantime. It’s loaded again.

# The answer is larger than the app can receive in one reply.
answer_too_large = This is too large to show here.

# Deletion has begun and the chat will no longer be shown here.
chat_being_deleted = This chat is being deleted.

# The installed module doesn’t know the requested function.
function_unknown = This version of { -context-and-memory-manager } can’t do that yet.
    .help = Update it.
