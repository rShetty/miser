use lopdf::content::Content;
use lopdf::{Dictionary, Document, Encoding, LoadOptions, Object, Stream, dictionary};
use serde::Serialize;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use super::{Error, Result};

#[path = "ancillary.rs"]
mod ancillary;
#[path = "structures.rs"]
mod structures;

const MAX_PAGES: usize = 32;
const MAX_TEXT_BYTES: usize = 256 * 1024;
const MAX_STREAM_BYTES: usize = 4 * 1024 * 1024;
const MAX_TREE_DEPTH: usize = 64;
const MAX_FORM_DEPTH: usize = 16;
const MAX_FIELDS: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Page,
    Annotation,
    Metadata,
    EmbeddedName,
}

#[derive(Debug, Serialize)]
pub(super) struct Field {
    kind: Kind,
    page: Option<usize>,
    index: usize,
    text: String,
}

struct Fields {
    fields: Vec<Field>,
    remaining: usize,
    indices: [[usize; 4]; MAX_PAGES + 1],
}

impl Fields {
    fn new() -> Self {
        Self {
            fields: Vec::new(),
            remaining: MAX_TEXT_BYTES,
            indices: [[0; 4]; MAX_PAGES + 1],
        }
    }

    fn push(&mut self, kind: Kind, page: Option<usize>, text: String) -> Result<()> {
        if text.trim().is_empty() {
            return Ok(());
        }
        if self.fields.len() == MAX_FIELDS || text.len() > self.remaining {
            return Err(Error::Limit);
        }
        self.remaining -= text.len();
        let index = &mut self.indices[page.unwrap_or(MAX_PAGES)][kind as usize];
        self.fields.push(Field {
            kind,
            page,
            index: *index,
            text,
        });
        *index += 1;
        Ok(())
    }
}

#[derive(Debug, Serialize)]
pub(super) struct Extraction {
    pub(super) fields: Vec<Field>,
    pub(super) page_count: usize,
    pub(super) text_complete: bool,
}

pub(super) fn extract(input: &[u8], allow_empty_pages: bool) -> Result<Extraction> {
    // The trailer (including the dictionary of an xref stream) is not compressed. Lopdf
    // auto-authenticates with an empty password; don't enter its reader if there is any
    // possible Encrypt key, even if it is only present in unparsed PDF data.
    if has_encrypt_name(input) {
        return Err(Error::Encrypted);
    }
    let doc = pdf(Document::load_mem_with_options(
        input,
        LoadOptions {
            strict: true,
            max_decompressed_size: Some(MAX_STREAM_BYTES),
            ..LoadOptions::default()
        },
    ))?;
    if doc.trailer.has(b"Encrypt") || doc.was_encrypted() {
        return Err(Error::Encrypted);
    }
    let catalog = pdf(doc.catalog())?;
    let mut pages = Vec::new();
    collect_pages(
        &doc,
        dict(&doc, catalog, b"Pages")?,
        None,
        &mut pages,
        &mut HashSet::new(),
        0,
    )?;
    if pages.is_empty() {
        return Err(Error::NoText);
    }

    let mut fields = Fields::new();
    let mut embedded = ancillary::Embedded::default();
    let mut remaining = MAX_FIELDS;
    for (number, page) in pages.iter().enumerate() {
        let annotations = annotations(&doc, page.dict)?;
        remaining = remaining
            .checked_sub(annotations.len())
            .ok_or(Error::Limit)?;
        embedded.annotations(&doc, annotations, number, &mut fields)?;
    }
    embedded.names(&doc, catalog, &mut fields)?;

    let mut streams = StreamBudget {
        remaining: MAX_STREAM_BYTES,
        embedded: &embedded.bodies,
    };
    ancillary::metadata(&doc, catalog, &mut streams, &mut fields)?;
    let mut encodings = HashMap::new();
    let mut text_complete = structures::extract(
        &doc,
        catalog,
        &pages,
        &mut streams,
        &mut encodings,
        &mut fields,
        remaining,
    )?;
    for (number, page) in pages.iter().enumerate() {
        let mut text = PageText {
            doc: &doc,
            streams: &mut streams,
            encodings: &mut encodings,
            text: String::new(),
            max: fields.remaining,
            appearance_complete: None,
        };
        text.page(page)?;
        if !text
            .text
            .chars()
            .any(|ch| !ch.is_whitespace() && !ch.is_control())
        {
            if !allow_empty_pages {
                return Err(Error::NoText);
            }
            text_complete = false;
        } else {
            fields.push(Kind::Page, Some(number), text.text)?;
        }
    }
    if !text_complete && !allow_empty_pages {
        return Err(Error::NoText);
    }
    Ok(Extraction {
        fields: fields.fields,
        page_count: pages.len(),
        text_complete,
    })
}

fn has_encrypt_name(input: &[u8]) -> bool {
    fn hex(b: u8) -> Option<u8> {
        (b as char).to_digit(16).map(|n| n as u8)
    }
    input.split(|&b| b == b'/').skip(1).any(|mut token| {
        for &expected in b"Encrypt" {
            match token {
                [b'#', hi, lo, rest @ ..]
                    if hex(*hi)
                        .zip(hex(*lo))
                        .is_some_and(|(hi, lo)| hi * 16 + lo == expected) =>
                {
                    token = rest
                }
                [first, rest @ ..] if *first == expected => token = rest,
                _ => return false,
            }
        }
        token.first().is_none_or(|b| {
            matches!(
                b,
                0 | b'\t'
                    | b'\n'
                    | 0x0c
                    | b'\r'
                    | b' '
                    | b'('
                    | b')'
                    | b'<'
                    | b'>'
                    | b'['
                    | b']'
                    | b'{'
                    | b'}'
                    | b'%'
            )
        })
    })
}

fn pdf<T>(result: lopdf::Result<T>) -> Result<T> {
    result.map_err(|err| match err {
        lopdf::Error::ReferenceLimit
        | lopdf::Error::Decompress(
            lopdf::DecompressError::MemoryLimitExceeded { .. }
            | lopdf::DecompressError::TooManyFilters { .. },
        ) => Error::Limit,
        _ => Error::Malformed,
    })
}

fn resolve<'a>(doc: &'a Document, object: &'a Object) -> Result<&'a Object> {
    Ok(pdf(doc.dereference(object))?.1)
}

fn get<'a>(doc: &'a Document, dict: &'a Dictionary, key: &[u8]) -> Result<&'a Object> {
    resolve(doc, pdf(dict.get(key))?)
}

fn optional<'a>(doc: &'a Document, dict: &'a Dictionary, key: &[u8]) -> Result<Option<&'a Object>> {
    match dict.get(key) {
        Ok(object) => Ok(Some(resolve(doc, object)?).filter(|obj| !obj.is_null())),
        Err(_) => Ok(None),
    }
}

fn dict<'a>(doc: &'a Document, parent: &'a Dictionary, key: &[u8]) -> Result<&'a Dictionary> {
    pdf(get(doc, parent, key)?.as_dict())
}

fn annotations<'a>(doc: &'a Document, page: &'a Dictionary) -> Result<&'a [Object]> {
    match optional(doc, page, b"Annots")? {
        Some(array) => Ok(pdf(array.as_array())?),
        None => Ok(&[]),
    }
}

struct Page<'a> {
    dict: &'a Dictionary,
    resources: Option<&'a Dictionary>,
}

fn collect_pages<'a>(
    doc: &'a Document,
    node: &'a Dictionary,
    inherited: Option<&'a Dictionary>,
    pages: &mut Vec<Page<'a>>,
    seen: &mut HashSet<*const Dictionary>,
    depth: usize,
) -> Result<()> {
    if depth == MAX_TREE_DEPTH {
        return Err(Error::Limit);
    }
    if !seen.insert(node) {
        return Err(Error::Malformed);
    }
    let resources = optional(doc, node, b"Resources")?
        .map(|obj| pdf(obj.as_dict()))
        .transpose()?
        .or(inherited);
    match pdf(node.get_type())? {
        b"Pages" => {
            let count = pdf(get(doc, node, b"Count")?.as_i64())?;
            let count = usize::try_from(count).map_err(|_| Error::Malformed)?;
            if count > MAX_PAGES - pages.len() {
                return Err(Error::Limit);
            }
            let start = pages.len();
            for child in pdf(get(doc, node, b"Kids")?.as_array())? {
                let child = pdf(resolve(doc, child)?.as_dict())?;
                collect_pages(doc, child, resources, pages, seen, depth + 1)?;
            }
            if pages.len() - start != count {
                return Err(Error::Malformed);
            }
        }
        b"Page" if depth > 0 => {
            if pages.len() == MAX_PAGES {
                return Err(Error::Limit);
            }
            pages.push(Page {
                dict: node,
                resources,
            });
        }
        _ => return Err(Error::Malformed),
    }
    Ok(())
}

struct StreamBudget<'a> {
    remaining: usize,
    embedded: &'a HashSet<*const Stream>,
}

impl StreamBudget<'_> {
    fn check(&self, stream: &Stream) -> Result<()> {
        // Never follow external stream file specifications or open embedded-file payloads.
        if stream.dict.has(b"F")
            || stream.dict.has_type(b"EmbeddedFile")
            || self.embedded.contains(&(stream as *const Stream))
        {
            return Err(Error::Malformed);
        }
        Ok(())
    }

    fn read<'a>(&mut self, stream: &'a Stream) -> Result<Cow<'a, [u8]>> {
        self.check(stream)?;
        let data = if stream.dict.has(b"Filter") {
            let filters = pdf(stream.filters())?;
            if filters.contains(&b"Crypt".as_slice()) {
                return Err(Error::Encrypted);
            }
            if filters.is_empty() {
                Cow::Borrowed(stream.content.as_slice())
            } else {
                Cow::Owned(pdf(stream.decompressed_content_with_limit(self.remaining))?)
            }
        } else {
            Cow::Borrowed(stream.content.as_slice())
        };
        self.remaining = self.remaining.checked_sub(data.len()).ok_or(Error::Limit)?;
        Ok(data)
    }
}

struct PageText<'a, 'budget> {
    doc: &'a Document,
    streams: &'budget mut StreamBudget<'a>,
    encodings: &'budget mut HashMap<*const Dictionary, Encoding<'a>>,
    text: String,
    max: usize,
    appearance_complete: Option<bool>,
}

impl<'a> PageText<'a, '_> {
    fn appearance(
        &mut self,
        stream: &'a Stream,
        page_resources: Option<&'a Dictionary>,
    ) -> Result<bool> {
        self.streams.check(stream)?;
        if let Some(subtype) = optional(self.doc, &stream.dict, b"Subtype")? {
            if pdf(subtype.as_name())? != b"Form" {
                return Ok(false);
            }
        }
        let resources = optional(self.doc, &stream.dict, b"Resources")?
            .map(|object| pdf(object.as_dict()))
            .transpose()?
            .or(page_resources);
        let data = self.streams.read(stream)?;
        self.appearance_complete = Some(optional(self.doc, &stream.dict, b"Ref")?.is_none());
        self.content(&data, resources, None, 0)?;
        Ok(self.appearance_complete == Some(true))
    }
    fn page(&mut self, page: &Page<'a>) -> Result<()> {
        match optional(self.doc, page.dict, b"Contents")? {
            Some(Object::Array(items)) => {
                // Content arrays form one logical stream, with font and text state shared.
                let mut data = Vec::new();
                for item in items {
                    let stream = pdf(resolve(self.doc, item)?.as_stream())?;
                    data.extend_from_slice(&self.streams.read(stream)?);
                    self.streams.remaining =
                        self.streams.remaining.checked_sub(1).ok_or(Error::Limit)?;
                    data.push(b'\n');
                }
                self.content(&data, page.resources, None, 0)
            }
            Some(Object::Stream(stream)) => {
                let data = self.streams.read(stream)?;
                self.content(&data, page.resources, None, 0)
            }
            Some(_) => Err(Error::Malformed),
            None => Ok(()),
        }
    }

    fn content(
        &mut self,
        data: &[u8],
        resources: Option<&'a Dictionary>,
        mut font: Option<&'a Dictionary>,
        depth: usize,
    ) -> Result<()> {
        if depth == MAX_FORM_DEPTH {
            return Err(Error::Limit);
        }
        let operations = pdf(Content::decode_strict(data))?.operations;
        let mut saved_fonts = Vec::new();
        for op in operations {
            match (op.operator.as_str(), op.operands.as_slice()) {
                ("Tf", [name, _]) => {
                    let resources = resources.ok_or(Error::Malformed)?;
                    font = Some(dict(
                        self.doc,
                        dict(self.doc, resources, b"Font")?,
                        pdf(name.as_name())?,
                    )?);
                }
                ("gs", [name]) => {
                    let resources = resources.ok_or(Error::Malformed)?;
                    let states = dict(self.doc, resources, b"ExtGState")?;
                    let state = dict(self.doc, states, pdf(name.as_name())?)?;
                    if let Some(setting) = optional(self.doc, state, b"Font")? {
                        let [face, _] = pdf(setting.as_array())?.as_slice() else {
                            return Err(Error::Malformed);
                        };
                        font = Some(pdf(resolve(self.doc, face)?.as_dict())?);
                    }
                }
                ("q", _) => saved_fonts.push(font),
                ("Q", _) => font = saved_fonts.pop().ok_or(Error::Malformed)?,
                ("Tj", [value]) => self.show(font, value)?,
                ("TJ", [items]) => {
                    for item in pdf(items.as_array())? {
                        match item {
                            Object::String(..) => self.show(font, item)?,
                            Object::Integer(_) | Object::Real(_) => {
                                if pdf(item.as_float())? <= -250.0
                                    && !self.text.ends_with(char::is_whitespace)
                                {
                                    self.text.push(' ');
                                }
                            }
                            _ => return Err(Error::Malformed),
                        }
                    }
                }
                ("'", [value]) | ("\"", [_, _, value]) => {
                    self.line();
                    self.show(font, value)?;
                }
                ("T*" | "ET", _) => self.line(),
                ("Td" | "TD", [_, y]) if pdf(y.as_float())? != 0.0 => self.line(),
                ("Do", [name]) => {
                    let resources = resources.ok_or(Error::Malformed)?;
                    let objects = dict(self.doc, resources, b"XObject")?;
                    let stream = pdf(get(self.doc, objects, pdf(name.as_name())?)?.as_stream())?;
                    match pdf(get(self.doc, &stream.dict, b"Subtype")?.as_name())? {
                        b"Form" => {
                            let data = self.streams.read(stream)?;
                            let local = optional(self.doc, &stream.dict, b"Resources")?
                                .map(|obj| pdf(obj.as_dict()))
                                .transpose()?
                                .or(Some(resources));
                            self.line();
                            if self.appearance_complete.is_some()
                                && optional(self.doc, &stream.dict, b"Ref")?.is_some()
                            {
                                self.appearance_complete = Some(false);
                            }
                            self.content(&data, local, font, depth + 1)?;
                            self.line();
                        }
                        b"Image" => {} // Binary image data is outside text inspection.
                        _ if self.appearance_complete.is_some() => self.incomplete_appearance(),
                        _ => {}
                    }
                }
                // Pattern streams can draw text, but are not part of this content parser.
                ("scn" | "SCN", [.., Object::Name(_)]) if self.appearance_complete.is_some() => {
                    self.incomplete_appearance();
                }
                // An inline image without an operand means lopdf could only guess where
                // its data ended, so operations after it are not reliably extracted.
                ("BI", []) | ("Tf" | "Tj" | "TJ" | "'" | "\"" | "Do" | "gs", _) => {
                    return Err(Error::Malformed);
                }
                _ => {}
            }
            if self.text.len() > self.max {
                return Err(Error::Limit);
            }
        }
        Ok(())
    }

    fn line(&mut self) {
        if !self.text.is_empty() && !self.text.ends_with('\n') {
            self.text.push('\n');
        }
    }

    fn incomplete_appearance(&mut self) {
        self.appearance_complete = Some(false);
        self.line();
    }

    fn show(&mut self, font: Option<&'a Dictionary>, value: &Object) -> Result<()> {
        let start = self.text.len();
        match self.show_text(font, value) {
            Err(Error::NoText) if self.appearance_complete.is_some() => {
                self.text.truncate(start);
                self.incomplete_appearance();
                Ok(())
            }
            result => result,
        }
    }

    fn show_text(&mut self, font: Option<&'a Dictionary>, value: &Object) -> Result<()> {
        let bytes = pdf(value.as_str())?;
        if bytes.is_empty() {
            return Ok(());
        }
        let font = font.ok_or(Error::Malformed)?;
        if self.appearance_complete.is_some()
            && optional(self.doc, font, b"Subtype")?
                .map(|value| pdf(value.as_name()))
                .transpose()?
                == Some(b"Type3")
        {
            // Type 3 glyph programs can draw more text than their character mapping.
            return Err(Error::NoText);
        }
        let encoding = match self.encodings.entry(font) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let encoding = if let Some(cmap) = optional(self.doc, font, b"ToUnicode")? {
                    let stream = pdf(cmap.as_stream())?;
                    self.streams.check(stream)?;
                    if stream.dict.has(b"Filter")
                        && pdf(stream.filters())?.contains(&b"Crypt".as_slice())
                    {
                        return Err(Error::Encrypted);
                    }
                    // Lopdf normally prefers /Encoding to /ToUnicode for simple fonts.
                    // Project only the reference into a font dictionary; the Unicode map
                    // returned by lopdf owns its data (unlike the other Encoding variants).
                    let reference = pdf(font.get(b"ToUnicode").and_then(Object::as_reference))?;
                    let unicode_font = dictionary! { "Type" => "Font", "ToUnicode" => reference };
                    match pdf(unicode_font.get_font_encoding_with_limit(self.doc, MAX_STREAM_BYTES))?
                    {
                        Encoding::UnicodeMapEncoding(map) => Encoding::UnicodeMapEncoding(map),
                        _ => return Err(Error::NoText),
                    }
                } else {
                    if let Some(Object::Stream(stream)) = optional(self.doc, font, b"Encoding")? {
                        self.streams.check(stream)?;
                        if stream.dict.has(b"Filter")
                            && pdf(stream.filters())?.contains(&b"Crypt".as_slice())
                        {
                            return Err(Error::Encrypted);
                        }
                    }
                    pdf(font.get_font_encoding_with_limit(self.doc, MAX_STREAM_BYTES))?
                };
                if font.get(b"Subtype").and_then(Object::as_name).ok() == Some(b"Type0")
                    && !matches!(
                        encoding,
                        Encoding::UnicodeMapEncoding(_) | Encoding::SimpleEncoding(_)
                    )
                {
                    return Err(Error::NoText);
                }
                entry.insert(encoding)
            }
        };
        let before = self.text.len();
        pdf(encoding.write_to_string(bytes, &mut self.text))?;
        if self.text.len() > self.max {
            return Err(Error::Limit);
        }
        let decoded = &self.text[before..];
        if decoded.is_empty() || decoded.contains(char::REPLACEMENT_CHARACTER) {
            return Err(Error::NoText);
        }
        Ok(())
    }
}
