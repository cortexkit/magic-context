# Antigravity: pictures of people and tools

Recorded against the real Antigravity agent 1.6.1 on Linux, with stand-ins for the model and
the tools. Each pair holds the request and response JSON bodies. Words and pictures are made up.

A person sends a message with a picture. The model calls `echo`, whose answer is a text, a small
picture and a large one. While the tool runs, the person sends a second message with a picture,
which joins the turn after the tool's answer.

- `role-describe`: `attachments`, `media_refs` and `tool_media_refs` are declared.
- `session-upload-begin`, `session-upload-append`, `session-upload-commit`: the first picture.
- `session-send`: the message that names it.
- `session-read-media-refs` (`media: "media_refs"`, `tool_media: "refs"`): a person's picture is
  a part of its own after the text, `{inlineData: <media_ref>}`. A tool's pictures stand in
  `functionResponse.parts`, in the order the tool gave them, as `{inlineData: <media_ref>}`. The
  result stays one part. `parts` is there only on a result that has pictures, and is never empty.
- `session-read-descriptors` (`media: "descriptors"`): the same references. `digest` and
  `part_digests` are those of the body with the pictures' bytes, here and in every other read.
- `session-read`: a plain read holds no bytes. A person's picture is a text part that says what
  isn't shown. A tool's follow the result's own text, one line each, and `parts` is left out.
- `session-history-display`: a person's picture is a `file` part, a tool's are the `files` of its
  `tool_result`.
- `session-entries`: from a second chat of the same form, which has a compaction provider and no
  second message. A person's picture is a `file` part, a tool's are the `attachments` of the
  call's part, on the reply that made the call. Their ids are their places among the result's
  pictures.
- `session-media-read-person`, `session-media-read-tool`: the bytes of two of the pictures.
- `session-subscribe`: every STREAM_DATA body from the session's first event until the feed went
  quiet after the run.

The agent keeps a file for each picture and names it by its path in the text that it gives the
model. No reader gets such a line, and no answer here holds a path.

The agent shrinks a person's large picture before it stores it. Then the picture that readers get,
and its `sha256`, are those of the smaller one, which is what the model sees.

`SHA256SUMS` covers every other file here.
