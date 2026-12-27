use std::collections::{HashMap, HashSet};

use lopdf::{Dictionary, Document, Encoding, Object, Stream, decode_text_string};

use super::{
    Error, Fields, Kind, MAX_TREE_DEPTH, Page, PageText, Result, StreamBudget, annotations, get,
    optional, pdf, resolve,
};

pub(super) fn extract<'a>(
    doc: &'a Document,
    catalog: &'a Dictionary,
    pages: &[Page<'a>],
    streams: &mut StreamBudget<'a>,
    encodings: &mut HashMap<*const Dictionary, Encoding<'a>>,
    fields: &mut Fields,
    remaining: usize,
) -> Result<bool> {
    let mut scan = Scan {
        doc,
        fields,
        remaining,
        field_types: HashMap::new(),
    };
    let mut complete = true;
    for (number, page) in pages.iter().enumerate() {
        for value in annotations(doc, page.dict)? {
            let annotation = pdf(resolve(doc, value)?.as_dict())?;
            if optional(doc, annotation, b"Subtype")?
                .map(|value| pdf(value.as_name()))
                .transpose()?
                == Some(b"Widget")
            {
                scan.widget(annotation, Some(number), 0)?;
            }
            if let Some(ap) = optional(doc, annotation, b"AP")? {
                let ap = pdf(ap.as_dict())?;
                // Inspect all three appearances and every state, not just the state
                // currently selected by the annotation.
                let normal = get(doc, ap, b"N")?;
                complete &= scan.appearance(normal, number, page, streams, encodings)?;
                for key in [b"R", b"D"] {
                    if let Some(value) = optional(doc, ap, key)? {
                        complete &= scan.appearance(value, number, page, streams, encodings)?;
                    }
                }
            }
        }
    }
    if let Some(form) = optional(doc, catalog, b"AcroForm")? {
        let form = pdf(form.as_dict())?;
        if optional(doc, form, b"XFA")?.is_some() {
            // The raster can omit XFA data, so OCR cannot certify its coverage.
            return Err(Error::NoText);
        }
        let mut seen = HashSet::new();
        for field in pdf(get(doc, form, b"Fields")?.as_array())? {
            scan.form(pdf(resolve(doc, field)?.as_dict())?, false, 0, &mut seen)?;
        }
    }
    if let Some(outlines) = optional(doc, catalog, b"Outlines")? {
        scan.outlines(pdf(outlines.as_dict())?, 0, &mut HashSet::new())?;
    }
    if let Some(root) = optional(doc, catalog, b"StructTreeRoot")? {
        let root = pdf(root.as_dict())?;
        if let Some(node) = optional(doc, root, b"K")? {
            scan.structure(node, 0, &mut HashSet::new())?;
        }
    }
    Ok(complete)
}

struct Scan<'a, 'out> {
    doc: &'a Document,
    fields: &'out mut Fields,
    remaining: usize,
    // None denotes a widget/parent whose type is being resolved; it detects cycles.
    field_types: HashMap<*const Dictionary, Option<bool>>,
}

impl<'a> Scan<'a, '_> {
    fn visit(&mut self, depth: usize) -> Result<()> {
        if depth == MAX_TREE_DEPTH {
            return Err(Error::Limit);
        }
        self.remaining = self.remaining.checked_sub(1).ok_or(Error::Limit)?;
        Ok(())
    }

    fn signature(&self, node: &Dictionary) -> Result<Option<bool>> {
        optional(self.doc, node, b"FT")?
            .map(|value| Ok(pdf(value.as_name())? == b"Sig"))
            .transpose()
    }

    fn widget(&mut self, node: &'a Dictionary, page: Option<usize>, depth: usize) -> Result<bool> {
        if let Some(signature) = self.field_types.get(&(node as *const Dictionary)) {
            return signature.ok_or(Error::Malformed);
        }
        self.visit(depth)?;
        self.field_types.insert(node, None);
        let inherited = if let Some(parent) = optional(self.doc, node, b"Parent")? {
            self.widget(pdf(parent.as_dict())?, None, depth + 1)?
        } else {
            false
        };
        let signature = self.signature(node)?.unwrap_or(inherited);
        self.form_value(node, page, signature)?;
        self.field_types.insert(node, Some(signature));
        Ok(signature)
    }

    fn form(
        &mut self,
        node: &'a Dictionary,
        inherited: bool,
        depth: usize,
        seen: &mut HashSet<*const Dictionary>,
    ) -> Result<()> {
        self.visit(depth)?;
        if !seen.insert(node) {
            return Err(Error::Malformed);
        }
        let signature = self.signature(node)?.unwrap_or(inherited);
        if !self.field_types.contains_key(&(node as *const Dictionary)) {
            self.form_value(node, None, signature)?;
        }
        if let Some(kids) = optional(self.doc, node, b"Kids")? {
            for kid in pdf(kids.as_array())? {
                self.form(
                    pdf(resolve(self.doc, kid)?.as_dict())?,
                    signature,
                    depth + 1,
                    seen,
                )?;
            }
        }
        Ok(())
    }

    fn form_value(
        &mut self,
        node: &'a Dictionary,
        page: Option<usize>,
        signature: bool,
    ) -> Result<()> {
        let Some(value) = optional(self.doc, node, b"V")? else {
            return Ok(());
        };
        match value {
            // A signature dictionary contains a binary signature, not a text value.
            Object::Dictionary(_) if signature => Ok(()),
            Object::Array(values) => {
                for value in values {
                    self.visit(0)?;
                    self.form_text(resolve(self.doc, value)?, page)?;
                }
                Ok(())
            }
            _ => self.form_text(value, page),
        }
    }

    fn form_text(&mut self, value: &Object, page: Option<usize>) -> Result<()> {
        let text = match value {
            Object::Name(bytes) => std::str::from_utf8(bytes)
                .map_err(|_| Error::NoText)?
                .to_owned(),
            _ => pdf(decode_text_string(value))?,
        };
        let kind = if page.is_some() {
            Kind::Annotation
        } else {
            Kind::Metadata
        };
        self.fields.push(kind, page, text)
    }

    fn outlines(
        &mut self,
        parent: &'a Dictionary,
        depth: usize,
        seen: &mut HashSet<*const Dictionary>,
    ) -> Result<()> {
        let mut next = optional(self.doc, parent, b"First")?;
        let mut last = None;
        while let Some(value) = next {
            self.visit(depth)?;
            let node = pdf(value.as_dict())?;
            if !seen.insert(node) {
                return Err(Error::Malformed);
            }
            let title = pdf(decode_text_string(get(self.doc, node, b"Title")?))?;
            self.fields.push(Kind::Metadata, None, title)?;
            self.outlines(node, depth + 1, seen)?;
            last = Some(node as *const Dictionary);
            next = optional(self.doc, node, b"Next")?;
        }
        if let Some(value) = optional(self.doc, parent, b"Last")? {
            let expected = pdf(value.as_dict())? as *const Dictionary;
            if last != Some(expected) {
                return Err(Error::Malformed);
            }
        }
        Ok(())
    }

    fn structure(
        &mut self,
        value: &'a Object,
        depth: usize,
        seen: &mut HashSet<*const Object>,
    ) -> Result<()> {
        self.visit(depth)?;
        match value {
            Object::Dictionary(node) => {
                if !seen.insert(value) {
                    return Err(Error::Malformed);
                }
                for key in [b"Alt".as_slice(), b"ActualText"] {
                    if let Some(value) = optional(self.doc, node, key)? {
                        self.fields
                            .push(Kind::Metadata, None, pdf(decode_text_string(value))?)?;
                    }
                }
                if let Some(kids) = optional(self.doc, node, b"K")? {
                    self.structure(kids, depth + 1, seen)?;
                }
            }
            Object::Array(kids) => {
                if !seen.insert(value) {
                    return Err(Error::Malformed);
                }
                for kid in kids {
                    self.structure(resolve(self.doc, kid)?, depth + 1, seen)?;
                }
            }
            Object::Integer(_) => {} // A marked-content identifier, not text.
            _ => return Err(Error::Malformed),
        }
        Ok(())
    }

    fn appearance(
        &mut self,
        value: &'a Object,
        number: usize,
        page: &Page<'a>,
        streams: &mut StreamBudget<'a>,
        encodings: &mut HashMap<*const Dictionary, Encoding<'a>>,
    ) -> Result<bool> {
        match value {
            Object::Stream(stream) => {
                self.appearance_stream(stream, number, page, streams, encodings)
            }
            Object::Dictionary(states) if !states.is_empty() => {
                let mut complete = true;
                for (_, state) in states.iter() {
                    let stream = pdf(resolve(self.doc, state)?.as_stream())?;
                    complete &= self.appearance_stream(stream, number, page, streams, encodings)?;
                }
                Ok(complete)
            }
            _ => Err(Error::Malformed),
        }
    }

    fn appearance_stream(
        &mut self,
        stream: &'a Stream,
        number: usize,
        page: &Page<'a>,
        streams: &mut StreamBudget<'a>,
        encodings: &mut HashMap<*const Dictionary, Encoding<'a>>,
    ) -> Result<bool> {
        self.visit(0)?;
        let mut text = PageText {
            doc: self.doc,
            streams,
            encodings,
            text: String::new(),
            max: self.fields.remaining,
            appearance_complete: None,
        };
        let complete = text.appearance(stream, page.resources)?;
        self.fields
            .push(Kind::Annotation, Some(number), text.text)?;
        Ok(complete)
    }
}
