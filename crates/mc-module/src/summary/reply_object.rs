//! Read the outer JSON object of a historian reply without changing its values.

use serde_json::{Map, Value};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Error {
    Unparseable,
    NotObject,
}

#[derive(Debug)]
pub(super) struct ReplyObject {
    pub fields: Map<String, Value>,
    frame: bool,
    trailing_text: bool,
    pub missing_braces: bool,
}

impl ReplyObject {
    pub fn log_recovery(&self, model: Option<&str>) {
        if let Some(model) =
            model.filter(|_| self.frame || self.trailing_text || self.missing_braces)
        {
            let rules: Vec<_> = [
                (self.frame, "code_frame"),
                (self.trailing_text, "trailing_text"),
                (self.missing_braces, "missing_closing_braces"),
            ]
            .into_iter()
            .filter_map(|(used, name)| used.then_some(name))
            .collect();
            tracing::info!(%model, rules = ?rules, "ck-mc: historian: recovered JSON reply framing");
        }
    }
}

pub(super) fn read(text: &str) -> Result<ReplyObject, Error> {
    let mut reply = ReplyObject {
        fields: Map::new(),
        frame: false,
        trailing_text: false,
        missing_braces: false,
    };
    // Keep serde's exact interpretation of already valid replies, including duplicate keys.
    let strict = serde_json::from_str::<Value>(text);
    if let Ok(value) = strict {
        let Value::Object(fields) = value else {
            return Err(Error::NotObject);
        };
        reply.fields = fields;
        return Ok(reply);
    }

    let text = text.trim();
    let body = if let Some(body) = text.strip_prefix("```") {
        reply.frame = true;
        body.strip_prefix("json").unwrap_or(body).trim_start()
    } else {
        text
    };
    if !body.starts_with('{') {
        return Err(Error::Unparseable);
    }

    let mut stream = serde_json::Deserializer::from_str(body).into_iter::<Value>();
    match stream.next() {
        Some(Ok(Value::Object(fields))) => {
            let rest = body[stream.byte_offset()..].trim_start();
            let rest = if reply.frame {
                rest.strip_prefix("```").unwrap_or(rest)
            } else {
                rest
            };
            reply.trailing_text = !rest.trim().is_empty();
            reply.fields = fields;
            Ok(reply)
        }
        // A closing frame after missing braces can make serde encounter
        // backticks instead of EOF. Remove only that frame before completing.
        Some(Err(error)) if error.is_eof() || (reply.frame && body.ends_with("```")) => {
            let body = if reply.frame {
                body.strip_suffix("```").unwrap_or(body).trim_end()
            } else {
                body
            };
            reply.fields = complete(body).ok_or(Error::Unparseable)?;
            reply.missing_braces = true;
            Ok(reply)
        }
        _ => Err(Error::Unparseable),
    }
}

fn complete(body: &str) -> Option<Map<String, Value>> {
    // A bare opening brace could close as an empty object, but no value was
    // written there. Everything else must parse with exactly these extra braces.
    if body.ends_with('{') {
        return None;
    }
    let mut stack = Vec::new();
    let mut string = false;
    let mut escaped = false;
    for byte in body.bytes() {
        if string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                string = false;
            }
            continue;
        }
        match byte {
            b'"' => string = true,
            b'{' => stack.push(b'}'),
            b'[' => stack.push(b']'),
            b'}' | b']' if stack.pop() != Some(byte) => return None,
            _ => {}
        }
    }
    if string || stack.is_empty() || stack.contains(&b']') {
        return None;
    }
    let mut completed = String::with_capacity(body.len() + stack.len());
    completed.push_str(body);
    completed.extend(std::iter::repeat_n('}', stack.len()));
    serde_json::from_str(&completed).ok()
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Debug, Clone, Copy)]
    pub(crate) enum Shape {
        TrailingText,
        JsonFrame,
        OpenFrame,
        MissingOuterBrace,
        MissingBothBraces,
    }

    impl Shape {
        pub(crate) const ALL: [Self; 5] = [
            Self::TrailingText,
            Self::JsonFrame,
            Self::OpenFrame,
            Self::MissingOuterBrace,
            Self::MissingBothBraces,
        ];

        pub(crate) fn apply(self, reply: &str) -> String {
            match self {
                Self::TrailingText => format!("{reply}</final"),
                Self::JsonFrame => format!("\n```json\n{reply}\n```\n"),
                Self::OpenFrame => format!("```\n{reply}"),
                Self::MissingOuterBrace => reply.strip_suffix('}').unwrap().to_owned(),
                Self::MissingBothBraces => reply.strip_suffix("}}").unwrap().to_owned(),
            }
        }
    }

    #[test]
    fn exact_json_keeps_serde_duplicate_key_semantics() {
        let text = " \n{\"x\":1,\"x\":2}\t";
        let reply = read(text).unwrap();
        assert_eq!(reply.fields["x"], 2);
        let log = crate::test_log::capture();
        reply.log_recovery(Some("test-model"));
        assert!(log.text().is_empty());
        assert_eq!(read("[]").unwrap_err(), Error::NotObject);
    }

    #[test]
    fn reads_one_code_frame() {
        for text in [
            "```json\n{}\n```",
            " \t```\n{}\n```\n",
            "```json\n{}",
            "```\n{}",
        ] {
            let reply = read(text).unwrap();
            assert!(reply.frame);
            assert!(!reply.trailing_text);
            assert!(!reply.missing_braces);
        }
    }

    #[test]
    fn reads_first_complete_object_before_trailing_text() {
        for text in [r#"{"x":1}</final"#, r#"{"x":1}{"x":2}"#] {
            let reply = read(text).unwrap();
            assert_eq!(reply.fields["x"], 1);
            assert!(reply.trailing_text);
            assert!(!reply.missing_braces);
        }
    }

    #[test]
    fn completes_only_the_open_objects_after_a_complete_value() {
        for (text, expected) in [
            (r#"{"a":{"b":true}"#, json!({"a":{"b":true}})),
            (
                r#"{"a":{"b":[1,null,{"c":-1.2e+3}]"#,
                json!({"a":{"b":[1,null,{"c":-1200.0}]}}),
            ),
            (
                r#"{"a":{"b":"a } [ { \" \\""#,
                json!({"a":{"b":"a } [ { \" \\"}}),
            ),
        ] {
            let reply = read(text).unwrap();
            assert_eq!(Value::Object(reply.fields), expected);
            assert!(reply.missing_braces);
        }
    }

    #[test]
    fn refuses_missing_values_delimiters_and_leading_prose() {
        for text in [
            "",
            "  \r\n",
            "```json\n```",
            "```",
            "```xml\n{}\n```",
            "````json\n{}\n````",
            "```\n```json\n{}\n```\n```",
            "Here is the summary: {}",
            "```json\nHere is the summary: {}\n```",
            r#"{"result":{"xml":"<output>cut inside }"#,
            r#"{"a":{"b":"cut after escaped quote \""#,
            r#"{"a":[1,2"#,
            r#"{"a":[{"b":2"#,
            r#"{"a":tru"#,
            r#"{"a":nul"#,
            r#"{"a":1e+"#,
            r#"{"a":1."#,
            r#"{"a":-"#,
            r#"{"a":1,"#,
            r#"{"a":1,}"#,
            r#"{"a"#,
            r#"{"a":"#,
            r#"{"a":{"#,
            r#"{"#,
            r#"{"a":[1}"#,
            r#"{"a":"bad \u12""#,
        ] {
            assert_eq!(read(text).unwrap_err(), Error::Unparseable, "{text:?}");
        }
    }

    #[test]
    fn logs_combined_recovery_once_without_reply_text() {
        let log = crate::test_log::capture();
        for (text, rules) in [
            (
                "```json\n{\"made-up\":true\n```",
                r#"["code_frame", "missing_closing_braces"]"#,
            ),
            (
                "```\n{\"made-up\":true}\n``` extra",
                r#"["code_frame", "trailing_text"]"#,
            ),
        ] {
            read(text).unwrap().log_recovery(Some("test-model"));
            assert!(log
                .text()
                .contains(&format!("model=test-model rules={rules}")));
        }
        assert_eq!(log.count("recovered JSON reply framing"), 2);
        assert!(!log.text().contains("made-up"));
    }
}
