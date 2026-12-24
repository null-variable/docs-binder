//! OPC container (ZIP + relationships) and XML tree shared by the codecs of zipped formats.

pub mod xml;

use std::{
    collections::BTreeMap,
    io::{Cursor, Read, Write},
    sync::Arc,
};

use quick_xml::{Reader, XmlVersion, events::Event};
use zip::{ZipArchive, ZipWriter, result::ZipError};

const MAX_PARTS: usize = 65_536;
const MAX_UNPACKED: u64 = 2 << 30;
const MAX_RATIO: u64 = 200;

#[derive(Debug, thiserror::Error)]
pub enum OpcError {
    #[error("not a readable OOXML package: {0}")]
    Zip(#[from] ZipError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("invalid relationships: {0}")]
    Xml(#[from] quick_xml::Error),
    #[error("package exceeds the {0} limit")]
    Limit(&'static str),
    #[error("part {0} is not UTF-8")]
    Encoding(String),
    #[error("package has no main document part")]
    NoMainPart,
}

#[derive(Debug)]
pub struct Relation {
    pub id: String,
    kind: String,
    /// Name of the part.
    pub target: String,
}

impl Relation {
    /// Whether the type ends in `kind`. The start differs between versions of the format.
    pub fn is(&self, kind: &str) -> bool {
        self.kind.ends_with(kind)
    }
}

pub struct Package {
    bytes: Arc<[u8]>,
    archive: ZipArchive<Cursor<Arc<[u8]>>>,
}

impl Package {
    pub fn open(bytes: Vec<u8>) -> Result<Self, OpcError> {
        let bytes: Arc<[u8]> = bytes.into();
        let mut archive = ZipArchive::new(Cursor::new(bytes.clone()))?;
        if archive.len() > MAX_PARTS {
            return Err(OpcError::Limit("part count"));
        }
        let limit = MAX_UNPACKED.min(bytes.len() as u64 * MAX_RATIO);
        let mut total = 0u64;
        for i in 0..archive.len() {
            total = total.saturating_add(archive.by_index_raw(i)?.size());
        }
        if total > limit {
            return Err(OpcError::Limit("unpacked size"));
        }
        Ok(Self { bytes, archive })
    }

    pub fn part(&mut self, name: &str) -> Result<String, OpcError> {
        String::from_utf8(self.bytes(name)?).map_err(|_| OpcError::Encoding(name.into()))
    }

    /// A part that need not be text.
    pub fn bytes(&mut self, name: &str) -> Result<Vec<u8>, OpcError> {
        let file = self.archive.by_name(name)?;
        // The declared size was checked in `open`; do not trust the stream to respect it.
        let declared = file.size();
        let mut out = Vec::new();
        file.take(declared + 1).read_to_end(&mut out)?;
        if out.len() as u64 > declared {
            return Err(OpcError::Limit("unpacked size"));
        }
        Ok(out)
    }

    /// Name of the part that the package relationships mark as the main document.
    pub fn main_part(&mut self) -> Result<String, OpcError> {
        self.related("", "/officeDocument")?
            .ok_or(OpcError::NoMainPart)
    }

    /// Name of the part that `source` refers to with a relationship type ending in `kind`.
    /// The package itself is the source `""`.
    pub fn related(&mut self, source: &str, kind: &str) -> Result<Option<String>, OpcError> {
        let relations = self.relations(source)?;
        Ok(relations.into_iter().find(|r| r.is(kind)).map(|r| r.target))
    }

    /// What `source` refers to inside of the package.
    pub fn relations(&mut self, source: &str) -> Result<Vec<Relation>, OpcError> {
        let (folder, name) = source.rsplit_once('/').unwrap_or(("", source));
        let rels = match self.part(&resolve(folder, &format!("_rels/{name}.rels"))) {
            Err(OpcError::Zip(ZipError::FileNotFound)) => return Ok(Vec::new()),
            other => other?,
        };
        let mut relations = Vec::new();
        let mut reader = Reader::from_str(&rels);
        loop {
            match reader.read_event()? {
                Event::Start(e) | Event::Empty(e) => {
                    let attr = |name| -> Result<Option<String>, quick_xml::Error> {
                        match e.try_get_attribute(name)? {
                            Some(a) => Ok(Some(
                                a.normalized_value(XmlVersion::Implicit1_0)?.into_owned(),
                            )),
                            None => Ok(None),
                        }
                    };
                    let is_external = attr("TargetMode")?.is_some_and(|m| m == "External");
                    if let (false, Some(kind), Some(target)) =
                        (is_external, attr("Type")?, attr("Target")?)
                    {
                        relations.push(Relation {
                            id: attr("Id")?.unwrap_or_default(),
                            kind,
                            target: resolve(folder, &target),
                        });
                    }
                }
                Event::Eof => return Ok(relations),
                _ => {}
            }
        }
    }

    /// Writes the package with some parts replaced, or left out for `None`. Other parts keep their
    /// compressed bytes; without replacements the result is the original file.
    pub fn patched(&self, parts: &BTreeMap<String, Option<String>>) -> Result<Vec<u8>, OpcError> {
        if parts.is_empty() {
            return Ok(self.bytes.to_vec());
        }
        let mut archive = self.archive.clone();
        let mut out = ZipWriter::new(Cursor::new(Vec::with_capacity(self.bytes.len())));
        for i in 0..archive.len() {
            let file = archive.by_index_raw(i)?;
            let name = file.name()?.into_owned();
            match parts.get(&name) {
                Some(None) => {}
                Some(Some(content)) => {
                    let options = file.options();
                    out.start_file(name, options)?;
                    out.write_all(content.as_bytes())?;
                }
                None => out.raw_copy_file(file)?,
            }
        }
        Ok(out.finish()?.into_inner())
    }
}

/// Part name of a relationship target, which is relative to `folder` unless it starts with `/`.
fn resolve(folder: &str, target: &str) -> String {
    let mut path: Vec<&str> = match target.starts_with('/') {
        true => Vec::new(),
        false => folder.split('/').collect(),
    };
    for segment in target.split('/') {
        match segment {
            ".." => {
                path.pop();
            }
            "." => {}
            _ => path.push(segment),
        }
    }
    path.retain(|s| !s.is_empty());
    path.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;

    fn package(parts: &[(&str, &[u8])]) -> Vec<u8> {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, content) in parts {
            zip.start_file(*name, SimpleFileOptions::default()).unwrap();
            zip.write_all(content).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn rejects_zip_bomb() {
        let bytes = package(&[("a", &vec![0; 10_000_000])]);
        assert!(matches!(
            Package::open(bytes),
            Err(OpcError::Limit("unpacked size"))
        ));
    }

    #[test]
    fn resolves_relationship_targets() {
        assert_eq!(resolve("word", "styles.xml"), "word/styles.xml");
        assert_eq!(resolve("word", "/word/styles.xml"), "word/styles.xml");
        assert_eq!(resolve("a/b", "../c/./d.xml"), "a/c/d.xml");
        assert_eq!(resolve("", "word/document.xml"), "word/document.xml");
    }

    #[test]
    fn replaces_only_named_parts() {
        let bytes = package(&[("a", b"one"), ("b", b"two")]);
        let package = Package::open(bytes.clone()).unwrap();
        assert_eq!(package.patched(&BTreeMap::new()).unwrap(), bytes);
        let patched = package
            .patched(&BTreeMap::from([("a".into(), Some("changed".into()))]))
            .unwrap();
        let mut reopened = Package::open(patched).unwrap();
        assert_eq!(reopened.part("a").unwrap(), "changed");
        assert_eq!(reopened.part("b").unwrap(), "two");
        let without = package.patched(&BTreeMap::from([("a".into(), None)]));
        let mut reopened = Package::open(without.unwrap()).unwrap();
        assert!(reopened.part("a").is_err());
        assert_eq!(reopened.part("b").unwrap(), "two");
    }
}
