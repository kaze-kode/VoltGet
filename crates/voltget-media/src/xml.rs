// SPDX-License-Identifier: AGPL-3.0-only
//! A small, bounded XML tree for MPD parsing.
//!
//! quick-xml is a streaming reader and never expands DTD entities; only the
//! five predefined entities and character references are decoded. We refuse
//! any DOCTYPE outright (MPDs never need one), cap nesting depth, element
//! count and attributes per element, so building the tree costs memory
//! proportional to the (already size-capped) input and no more.

use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;

use crate::error::{malformed, too_large, unsupported, MediaError};
use crate::limits::Limits;

/// quick-xml checks attributes for duplicates with a linear scan, which is
/// quadratic on an element with a huge attribute list. No MPD element has
/// anywhere near this many attributes.
const MAX_ATTRIBUTES: usize = 128;

#[derive(Debug, Default)]
pub(crate) struct Node {
    pub name: String,
    pub attrs: Vec<(String, String)>,
    pub children: Vec<Node>,
    pub text: String,
}

impl Node {
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn child(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|c| c.name == name)
    }

    pub fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Node> + 'a {
        self.children.iter().filter(move |c| c.name == name)
    }
}

fn syntax_error(reader: &Reader<&[u8]>) -> MediaError {
    // Position only: quick-xml's messages can quote document content.
    malformed(format!(
        "XML syntax error near byte {}",
        reader.error_position()
    ))
}

fn open(e: &BytesStart<'_>, reader: &Reader<&[u8]>) -> Result<Node, MediaError> {
    let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
    let mut attrs = Vec::new();
    for attr in e.attributes() {
        if attrs.len() >= MAX_ATTRIBUTES {
            return Err(too_large("too many attributes on one XML element"));
        }
        let attr = attr.map_err(|_| syntax_error(reader))?;
        let key = attr.key;
        // XLink would make us fetch remote elements; we only plan what the
        // document itself contains.
        if key.prefix().is_some_and(|p| p.as_ref() == b"xlink")
            && key.local_name().as_ref() == b"href"
        {
            return Err(unsupported("XLink remote elements"));
        }
        let value = attr
            .unescape_value()
            .map_err(|_| syntax_error(reader))?
            .into_owned();
        attrs.push((
            String::from_utf8_lossy(key.local_name().as_ref()).into_owned(),
            value,
        ));
    }
    Ok(Node {
        name,
        attrs,
        ..Node::default()
    })
}

pub(crate) fn parse(xml: &str, limits: &Limits) -> Result<Node, MediaError> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut stack: Vec<Node> = Vec::new();
    let mut root: Option<Node> = None;
    let mut elements = 0usize;

    let mut attach = |node: Node, stack: &mut Vec<Node>| -> Result<(), MediaError> {
        match stack.last_mut() {
            Some(parent) => parent.children.push(node),
            None if root.is_none() => root = Some(node),
            None => return Err(malformed("more than one root element")),
        }
        Ok(())
    };

    loop {
        let event = reader.read_event().map_err(|_| syntax_error(&reader))?;
        match event {
            Event::Start(ref e) | Event::Empty(ref e) => {
                elements += 1;
                if elements > limits.max_xml_elements {
                    return Err(too_large(format!(
                        "more than {} XML elements",
                        limits.max_xml_elements
                    )));
                }
                let node = open(e, &reader)?;
                if matches!(event, Event::Empty(_)) {
                    attach(node, &mut stack)?;
                } else {
                    if stack.len() >= limits.max_xml_depth {
                        return Err(too_large(format!(
                            "XML nesting deeper than {}",
                            limits.max_xml_depth
                        )));
                    }
                    stack.push(node);
                }
            }
            Event::End(_) => {
                let node = stack.pop().ok_or_else(|| syntax_error(&reader))?;
                attach(node, &mut stack)?;
            }
            Event::Text(t) => {
                if let Some(top) = stack.last_mut() {
                    let s = t.unescape().map_err(|_| syntax_error(&reader))?;
                    top.text.push_str(&s);
                }
            }
            Event::CData(c) => {
                if let Some(top) = stack.last_mut() {
                    let bytes = c.into_inner();
                    let s = std::str::from_utf8(&bytes).map_err(|_| syntax_error(&reader))?;
                    top.text.push_str(s);
                }
            }
            Event::DocType(_) => return Err(unsupported("XML DOCTYPE declarations")),
            Event::Decl(_) | Event::PI(_) | Event::Comment(_) => {}
            Event::Eof => break,
        }
    }
    if !stack.is_empty() {
        return Err(malformed("unclosed XML element"));
    }
    root.ok_or_else(|| malformed("empty XML document"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_tree_with_namespaces_and_entities() {
        let doc = r#"<?xml version="1.0"?><!-- c --><m:MPD xmlns:m="urn:x" a="1 &amp; 2"><BaseURL>http://h/&lt;x&gt;/</BaseURL><P/><P b="&#65;"/></m:MPD>"#;
        let root = parse(doc, &Limits::default()).expect("valid");
        assert_eq!(root.name, "MPD");
        assert_eq!(root.attr("a"), Some("1 & 2"));
        assert_eq!(
            root.child("BaseURL").map(|b| b.text.as_str()),
            Some("http://h/<x>/")
        );
        assert_eq!(root.children_named("P").count(), 2);
        assert_eq!(
            root.children_named("P").nth(1).and_then(|p| p.attr("b")),
            Some("A")
        );
    }

    #[test]
    fn refuses_doctype_and_unknown_entities() {
        let l = Limits::default();
        let dtd = r#"<?xml version="1.0"?><!DOCTYPE MPD [<!ENTITY a "aaaa">]><MPD x="&a;"/>"#;
        assert!(matches!(parse(dtd, &l), Err(MediaError::Unsupported(_))));
        assert!(matches!(
            parse(r#"<MPD x="&a;"/>"#, &l),
            Err(MediaError::Malformed(_))
        ));
        assert!(matches!(
            parse(r#"<MPD>&a;</MPD>"#, &l),
            Err(MediaError::Malformed(_))
        ));
    }

    #[test]
    fn structural_errors() {
        let l = Limits::default();
        assert!(matches!(parse("", &l), Err(MediaError::Malformed(_))));
        assert!(matches!(
            parse("<a><b></a>", &l),
            Err(MediaError::Malformed(_))
        ));
        assert!(matches!(parse("<a>", &l), Err(MediaError::Malformed(_))));
        assert!(matches!(
            parse("<a/><b/>", &l),
            Err(MediaError::Malformed(_))
        ));
        assert!(matches!(
            parse(r#"<a x="1" x="2"/>"#, &l),
            Err(MediaError::Malformed(_))
        ));
    }

    #[test]
    fn enforces_depth_element_and_attribute_caps() {
        let l = Limits::default();
        let deep = format!("{}{}", "<a>".repeat(65), "</a>".repeat(65));
        assert!(matches!(parse(&deep, &l), Err(MediaError::TooLarge(_))));
        let ok = format!("{}{}", "<a>".repeat(64), "</a>".repeat(64));
        assert!(parse(&ok, &l).is_ok());

        let small = Limits {
            max_xml_elements: 10,
            ..Limits::default()
        };
        let many = format!("<a>{}</a>", "<b/>".repeat(10));
        assert!(matches!(parse(&many, &small), Err(MediaError::TooLarge(_))));

        let attrs: String = (0..200).map(|i| format!(" a{i}=\"1\"")).collect();
        assert!(matches!(
            parse(&format!("<a{attrs}/>"), &l),
            Err(MediaError::TooLarge(_))
        ));
    }

    #[test]
    fn refuses_xlink() {
        let doc = r#"<MPD xmlns:xlink="http://www.w3.org/1999/xlink"><Period xlink:href="https://evil/p.xml"/></MPD>"#;
        assert!(matches!(
            parse(doc, &Limits::default()),
            Err(MediaError::Unsupported(_))
        ));
    }
}
