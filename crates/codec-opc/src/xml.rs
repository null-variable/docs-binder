//! Element tree that records byte positions, so untouched XML can be copied verbatim.

use std::ops::Range;

use quick_xml::{Reader, XmlVersion, escape::resolve_predefined_entity, events::Event};

const MAX_DEPTH: usize = 256;

#[derive(Debug, thiserror::Error)]
pub enum XmlError {
    #[error("invalid document XML: {0}")]
    Xml(#[from] quick_xml::Error),
    #[error("invalid document: {0}")]
    Malformed(&'static str),
}

#[derive(Debug)]
pub struct Element<'a> {
    /// Qualified name as written.
    pub name: &'a str,
    pub span: Range<usize>,
    /// Between the opening and closing tags; empty for `<a/>`.
    pub content: Range<usize>,
    pub children: Vec<Element<'a>>,
}

impl<'a> Element<'a> {
    pub fn child(&self, name: &str) -> Option<&Element<'a>> {
        self.children.iter().find(|c| c.name == name)
    }

    pub fn is_empty_tag(&self) -> bool {
        self.content.start == self.span.end
    }

    pub fn attr(&self, xml: &str, name: &str) -> Result<Option<String>, XmlError> {
        let tag = &xml[self.span.start..self.content.start];
        let (Event::Start(e) | Event::Empty(e)) = Reader::from_str(tag).read_event()? else {
            return Ok(None);
        };
        let Some(attr) = e.try_get_attribute(name).map_err(quick_xml::Error::from)? else {
            return Ok(None);
        };
        Ok(Some(
            attr.normalized_value(XmlVersion::Implicit1_0)?.into_owned(),
        ))
    }

    /// Character data directly inside the element.
    pub fn text(&self, xml: &str) -> Result<String, XmlError> {
        let mut reader = Reader::from_str(&xml[self.content.clone()]);
        let mut out = String::new();
        loop {
            match reader.read_event()? {
                Event::Text(t) => out.push_str(&t.xml10_content()),
                Event::CData(t) => out.push_str(&t.xml10_content()),
                Event::GeneralRef(r) => match r.resolve_char_ref()? {
                    Some(c) => out.push(c),
                    None => out.push_str(
                        resolve_predefined_entity(&r.xml10_content())
                            .ok_or(XmlError::Malformed("unknown entity"))?,
                    ),
                },
                Event::Eof => return Ok(out),
                _ => {}
            }
        }
    }
}

pub fn parse(xml: &str) -> Result<Element<'_>, XmlError> {
    // The reader does not count a byte order mark in its positions.
    let base = xml.len() - xml.trim_start_matches('\u{FEFF}').len();
    let mut reader = Reader::from_str(&xml[base..]);
    let mut stack: Vec<Element> = Vec::new();
    loop {
        let start = base + reader.buffer_position() as usize;
        let event = reader.read_event()?;
        let end = base + reader.buffer_position() as usize;
        let closed = match event {
            Event::Start(e) | Event::Empty(e) => {
                let name = &xml[start + 1..start + 1 + e.name().into_inner().len()];
                let element = Element {
                    name,
                    span: start..end,
                    content: end..end,
                    children: Vec::new(),
                };
                if xml[..end].ends_with("/>") {
                    element
                } else {
                    if stack.len() == MAX_DEPTH {
                        return Err(XmlError::Malformed("XML is nested too deeply"));
                    }
                    stack.push(element);
                    continue;
                }
            }
            Event::End(_) => {
                let mut element = stack
                    .pop()
                    .ok_or(XmlError::Malformed("unexpected closing tag"))?;
                element.content.end = start;
                element.span.end = end;
                element
            }
            Event::DocType(_) => return Err(XmlError::Malformed("DTD is not allowed")),
            Event::Eof => return Err(XmlError::Malformed("unexpected end of XML")),
            _ => continue,
        };
        match stack.last_mut() {
            Some(parent) => parent.children.push(closed),
            None => return Ok(closed),
        }
    }
}
