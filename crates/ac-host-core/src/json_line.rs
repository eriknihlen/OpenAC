//! JSON made by a program and written as one line: the builders and the
//! compact writer the agent bridges of the client and the launcher share.

use super::json::{Member, Node, Position, Value, write_string};

/// Where a value the program made stands: in no document.
const NOT_READ: Position = Position { line: 0, column: 0 };

/// `null`.
#[must_use]
pub fn null() -> Node {
    Node::made(Value::Null)
}

/// `true` or `false`.
#[must_use]
pub fn boolean(value: bool) -> Node {
    Node::made(Value::Bool(value))
}

/// An integer.
#[must_use]
pub fn integer(value: impl Into<i128>) -> Node {
    Node::made(Value::Number(value.into().to_string()))
}

/// A number; `null` when it is not finite.
#[must_use]
pub fn number(value: f64) -> Node {
    if value.is_finite() {
        Node::made(Value::Number(format!("{value}")))
    } else {
        null()
    }
}

/// A single-precision number, written as short as it reads back; `null`
/// when it is not finite.
#[must_use]
pub fn number32(value: f32) -> Node {
    if value.is_finite() {
        Node::made(Value::Number(format!("{value}")))
    } else {
        null()
    }
}

/// Text.
#[must_use]
pub fn text(value: &str) -> Node {
    Node::made(Value::String(value.to_owned()))
}

/// `value`, or `null`.
#[must_use]
pub fn optional<T>(value: Option<T>, make: impl FnOnce(T) -> Node) -> Node {
    value.map_or_else(null, make)
}

/// A list.
#[must_use]
pub fn array(items: impl IntoIterator<Item = Node>) -> Node {
    Node::made(Value::Array(items.into_iter().collect()))
}

/// An object, members in the order given.
#[must_use]
pub fn object<'a>(members: impl IntoIterator<Item = (&'a str, Node)>) -> Node {
    Node::made(Value::Object(
        members
            .into_iter()
            .map(|(name, value)| Member {
                name: name.to_owned(),
                value,
                at: NOT_READ,
            })
            .collect(),
    ))
}

/// `node` as one line of JSON (no spaces, no newlines), for a line-based
/// transport.
#[must_use]
pub fn to_line(node: &Node) -> String {
    let mut out = String::new();
    write_compact(&mut out, node);
    out
}

fn write_compact(out: &mut String, node: &Node) {
    match &node.value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(raw) => out.push_str(raw),
        Value::String(text) => write_string(out, text),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_compact(out, item);
            }
            out.push(']');
        }
        Value::Object(members) => {
            out.push('{');
            for (i, member) in members.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_string(out, &member.name);
                out.push(':');
                write_compact(out, &member.value);
            }
            out.push('}');
        }
    }
}

/// The member `name` of an object; none of any other value.
#[must_use]
pub fn member<'a>(node: &'a Node, name: &str) -> Option<&'a Node> {
    match &node.value {
        Value::Object(members) => members.iter().find(|m| m.name == name).map(|m| &m.value),
        _ => None,
    }
}

/// The member `name`, when it is text.
#[must_use]
pub fn text_member<'a>(node: Option<&'a Node>, name: &str) -> Option<&'a str> {
    match &member(node?, name)?.value {
        Value::String(text) => Some(text),
        _ => None,
    }
}

/// The member `name`, when it is `true` or `false`.
#[must_use]
pub fn bool_member(node: Option<&Node>, name: &str) -> Option<bool> {
    match member(node?, name)?.value {
        Value::Bool(value) => Some(value),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_holds_the_whole_document_and_reads_back() {
        let node = object([
            ("text", text("two\nlines \"quoted\"")),
            (
                "list",
                array([integer(-3), number(0.5), number(f64::NAN), null()]),
            ),
            ("yes", boolean(true)),
            ("none", optional(None, text)),
        ]);
        let line = to_line(&node);
        assert_eq!(
            line,
            r#"{"text":"two\nlines \"quoted\"","list":[-3,0.5,null,null],"yes":true,"none":null}"#
        );
        let read = crate::json::parse(line.as_bytes()).unwrap();
        assert_eq!(
            text_member(Some(&read), "text"),
            Some("two\nlines \"quoted\"")
        );
        assert_eq!(bool_member(Some(&read), "yes"), Some(true));
        assert_eq!(text_member(Some(&read), "yes"), None);
        assert!(member(&read, "missing").is_none());
    }
}
