use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use lopdf::{Dictionary, Document, Object, Stream, decode_text_string};

use super::{
    Error, Fields, Kind, MAX_PAGES, MAX_TREE_DEPTH, Result, StreamBudget, optional, pdf, resolve,
};

#[derive(Default)]
pub(super) struct Embedded {
    pub(super) bodies: HashSet<*const Stream>,
    named: HashMap<*const Dictionary, u64>,
}

impl Embedded {
    pub(super) fn annotations(
        &mut self,
        doc: &Document,
        page: &Dictionary,
        number: usize,
        fields: &mut Fields,
    ) -> Result<()> {
        let Some(array) = optional(doc, page, b"Annots")? else {
            return Ok(());
        };
        for annotation in pdf(array.as_array())? {
            let dict = pdf(resolve(doc, annotation)?.as_dict())?;
            for key in [b"Contents".as_slice(), b"T", b"Subj", b"RC"] {
                if let Some(value) = optional(doc, dict, key)? {
                    // Rich contents may be a stream, but the ordinary annotation's
                    // Contents entry is its plain-text equivalent. Don't load appearance streams.
                    if key == b"RC" && matches!(value, Object::Stream(_)) {
                        continue;
                    }
                    fields.push(
                        Kind::Annotation,
                        Some(number),
                        pdf(decode_text_string(value))?,
                    )?;
                }
            }
            if let Some(value) = optional(doc, dict, b"FS")? {
                self.spec(doc, value, Some(number), fields)?;
            }
            if let Some(value) = optional(doc, dict, b"AF")? {
                self.associated(doc, value, Some(number), fields)?;
            }
        }
        Ok(())
    }

    pub(super) fn names(
        &mut self,
        doc: &Document,
        catalog: &Dictionary,
        fields: &mut Fields,
    ) -> Result<()> {
        if let Some(names) = optional(doc, catalog, b"Names")? {
            let names = pdf(names.as_dict())?;
            if let Some(root) = optional(doc, names, b"EmbeddedFiles")? {
                self.tree(doc, pdf(root.as_dict())?, fields, &mut HashSet::new(), 0)?;
            }
        }
        // Inspect typed and embedded file specifications elsewhere, including direct
        // dictionaries and associated files; never follow arbitrary reference edges.
        let mut stack = Vec::new();
        for object in doc.objects.values() {
            stack.push(object);
            while let Some(object) = stack.pop() {
                let dict = match object {
                    Object::Dictionary(dict) => dict,
                    Object::Stream(stream) => &stream.dict,
                    Object::Array(array) => {
                        stack.extend(array.iter().rev());
                        continue;
                    }
                    _ => continue,
                };
                if (dict.has_type(b"Filespec") || dict.has(b"EF") || dict.has(b"RF"))
                    && !self.named.contains_key(&(dict as *const Dictionary))
                {
                    self.spec_dict(doc, dict, None, fields)?;
                }
                if let Some(value) = optional(doc, dict, b"AF")? {
                    self.associated(doc, value, None, fields)?;
                }
                stack.extend(dict.iter().rev().map(|(_, value)| value));
            }
        }
        Ok(())
    }

    fn associated(
        &mut self,
        doc: &Document,
        value: &Object,
        page: Option<usize>,
        fields: &mut Fields,
    ) -> Result<()> {
        for item in pdf(value.as_array())? {
            self.spec(doc, resolve(doc, item)?, page, fields)?;
        }
        Ok(())
    }

    fn tree(
        &mut self,
        doc: &Document,
        node: &Dictionary,
        fields: &mut Fields,
        seen: &mut HashSet<*const Dictionary>,
        depth: usize,
    ) -> Result<()> {
        if depth == MAX_TREE_DEPTH {
            return Err(Error::Limit);
        }
        if !seen.insert(node) {
            return Err(Error::Malformed);
        }
        if let Some(names) = optional(doc, node, b"Names")? {
            let pairs = pdf(names.as_array())?.chunks_exact(2);
            if !pairs.remainder().is_empty() {
                return Err(Error::Malformed);
            }
            for pair in pairs {
                fields.push(
                    Kind::EmbeddedName,
                    None,
                    pdf(decode_text_string(resolve(doc, &pair[0])?))?,
                )?;
                self.spec(doc, resolve(doc, &pair[1])?, None, fields)?;
            }
        }
        if let Some(kids) = optional(doc, node, b"Kids")? {
            for child in pdf(kids.as_array())? {
                self.tree(
                    doc,
                    pdf(resolve(doc, child)?.as_dict())?,
                    fields,
                    seen,
                    depth + 1,
                )?;
            }
        }
        Ok(())
    }

    fn spec(
        &mut self,
        doc: &Document,
        value: &Object,
        page: Option<usize>,
        fields: &mut Fields,
    ) -> Result<()> {
        if let Object::Dictionary(dict) = value {
            return self.spec_dict(doc, dict, page, fields);
        }
        fields.push(Kind::EmbeddedName, page, pdf(decode_text_string(value))?)
    }

    fn spec_dict(
        &mut self,
        doc: &Document,
        dict: &Dictionary,
        page: Option<usize>,
        fields: &mut Fields,
    ) -> Result<()> {
        let bit = 1 << page.unwrap_or(MAX_PAGES);
        let names = self.named.entry(dict).or_default();
        if *names & bit != 0 {
            return Ok(());
        }
        *names |= bit;
        for key in [b"F".as_slice(), b"UF", b"DOS", b"Mac", b"Unix"] {
            if let Some(value) = optional(doc, dict, key)? {
                fields.push(Kind::EmbeddedName, page, pdf(decode_text_string(value))?)?;
            }
        }
        if let Some(value) = optional(doc, dict, b"EF")? {
            for (_, body) in pdf(value.as_dict())?.iter() {
                let stream = pdf(resolve(doc, body)?.as_stream())?;
                self.bodies.insert(stream);
            }
        }
        if let Some(value) = optional(doc, dict, b"RF")? {
            for (_, related) in pdf(value.as_dict())?.iter() {
                let array = pdf(resolve(doc, related)?.as_array())?;
                let pairs = array.chunks_exact(2);
                if !pairs.remainder().is_empty() {
                    return Err(Error::Malformed);
                }
                for pair in pairs {
                    let name = pdf(decode_text_string(resolve(doc, &pair[0])?))?;
                    fields.push(Kind::EmbeddedName, page, name)?;
                    self.bodies
                        .insert(pdf(resolve(doc, &pair[1])?.as_stream())?);
                }
            }
        }
        Ok(())
    }
}

pub(super) fn metadata(
    doc: &Document,
    catalog: &Dictionary,
    streams: &mut StreamBudget<'_>,
    fields: &mut Fields,
) -> Result<()> {
    if let Some(info) = optional(doc, &doc.trailer, b"Info")? {
        for (_, value) in pdf(info.as_dict())?.iter() {
            let value = resolve(doc, value)?;
            if matches!(value, Object::String(..)) {
                fields.push(Kind::Metadata, None, pdf(decode_text_string(value))?)?;
            }
        }
    }
    if let Some(metadata) = optional(doc, catalog, b"Metadata")? {
        let bytes = streams.read(pdf(metadata.as_stream())?)?;
        // XMP is XML; accept UTF-8 and BOM-tagged UTF-16, with no DTD or external entities.
        let xml = xml_string(&bytes)?;
        let document = roxmltree::Document::parse_with_options(
            &xml,
            roxmltree::ParsingOptions {
                nodes_limit: 32_768,
                ..Default::default()
            },
        )
        .map_err(|err| match err {
            roxmltree::Error::NodesLimitReached => Error::Limit,
            _ => Error::Malformed,
        })?;
        for node in document.descendants() {
            if node.is_text() {
                push_xml(fields, node.text().unwrap_or_default())?;
            }
            for attribute in node.attributes() {
                push_xml(fields, attribute.value())?;
            }
        }
    }
    Ok(())
}

fn push_xml(fields: &mut Fields, text: &str) -> Result<()> {
    if text.trim().is_empty() {
        return Ok(());
    }
    if text.len() > fields.remaining {
        return Err(Error::Limit);
    }
    fields.push(Kind::Metadata, None, text.to_owned())
}

fn xml_string(bytes: &[u8]) -> Result<Cow<'_, str>> {
    match bytes {
        [lead @ (0xfe | 0xff), trail, rest @ ..]
            if (*lead, *trail) == (0xfe, 0xff) || (*lead, *trail) == (0xff, 0xfe) =>
        {
            if rest.len() % 2 != 0 {
                return Err(Error::Malformed);
            }
            char::decode_utf16(rest.chunks_exact(2).map(|pair| {
                let pair = [pair[0], pair[1]];
                if *lead == 0xfe {
                    u16::from_be_bytes(pair)
                } else {
                    u16::from_le_bytes(pair)
                }
            }))
            .collect::<std::result::Result<String, _>>()
            .map(Cow::Owned)
            .map_err(|_| Error::Malformed)
        }
        _ => std::str::from_utf8(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))
            .map(Cow::Borrowed)
            .map_err(|_| Error::Malformed),
    }
}
