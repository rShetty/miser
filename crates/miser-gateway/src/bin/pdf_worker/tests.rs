use std::io::Write;

use lopdf::{Dictionary, Document, Object, ObjectId, Stream, dictionary, text_string};
use serde_json::json;

use super::{Error, MAX_INPUT_BYTES, extract, read_input};

fn fixture(
    contents: &[Option<ObjectId>],
    mut doc: Document,
) -> (Document, ObjectId, Vec<ObjectId>) {
    let tree = doc.new_object_id();
    let font = doc.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica", "Encoding" => "WinAnsiEncoding",
    });
    let pages: Vec<_> = contents
        .iter()
        .map(|contents| {
            let mut page = dictionary! { "Type" => "Page", "Parent" => tree };
            if let Some(contents) = contents {
                page.set("Contents", *contents);
            }
            doc.add_object(page)
        })
        .collect();
    doc.objects.insert(
        tree,
        dictionary! {
            "Type" => "Pages", "Count" => pages.len() as i64,
            "Kids" => pages.iter().copied().map(Object::Reference).collect::<Vec<_>>(),
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => font } },
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        }
        .into(),
    );
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => tree });
    doc.trailer.set("Root", catalog);
    (doc, catalog, pages)
}

fn save(mut doc: Document) -> Vec<u8> {
    let mut pdf = Vec::new();
    doc.save_to(&mut pdf).unwrap();
    pdf
}

fn text_pdf(text: &[u8]) -> (Document, ObjectId, Vec<ObjectId>) {
    let mut doc = Document::with_version("1.7");
    let stream = doc.add_object(Stream::new(Dictionary::new(), text.to_vec()));
    fixture(&[Some(stream)], doc)
}

#[test]
fn extracts_clean_and_hidden_page_text() {
    let (doc, _, _) = text_pdf(
        b"BT /F1 12 Tf 72 720 Td (Illustration) Tj T* 3 Tr [(sample) 0 (@example.test)] TJ ET",
    );
    let extraction = extract::extract(&save(doc), false).unwrap();
    assert_eq!(
        serde_json::to_value(extraction).unwrap(),
        json!({
            "page_count": 1,
            "text_complete": true,
            "fields": [
                {"kind":"page", "page":0, "index":0, "text":"Illustration\nsample@example.test\n"}
            ],
        })
    );
}

#[test]
fn extracts_flate_compressed_page_text() {
    let mut compressed = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    compressed
        .write_all(b"BT /F1 12 Tf (compressed@example.test) Tj ET")
        .unwrap();
    let mut doc = Document::with_version("1.7");
    let contents = doc.add_object(Stream::new(
        dictionary! { "Filter" => "FlateDecode" },
        compressed.finish().unwrap(),
    ));
    let extraction = extract::extract(&save(fixture(&[Some(contents)], doc).0), false).unwrap();
    assert_eq!(
        serde_json::to_value(extraction.fields).unwrap()[0]["text"],
        "compressed@example.test\n"
    );
}
#[test]
fn extracts_annotations_info_xmp_and_attachment_names_not_bodies() {
    let (mut doc, catalog, pages) = text_pdf(b"BT /F1 12 Tf (Page) Tj ET");
    let info = doc.add_object(dictionary! { "Title" => text_string("Résumé"), "Author" => text_string("author@example.test") });
    doc.trailer.set("Info", info);
    let body = doc.add_object(Stream::new(
        dictionary! { "Type" => "EmbeddedFile" },
        b"body@example.test".to_vec(),
    ));
    let spec = doc.add_object(dictionary! {
        "Type" => "Filespec", "F" => text_string("attached@example.test.txt"),
        "EF" => dictionary! { "F" => body },
        "RF" => dictionary! { "F" => vec![text_string("related@example.test.txt"), body.into()] },
    });
    let metadata = doc.add_object(Stream::new(
        dictionary! { "Type" => "Metadata", "Subtype" => "XML" },
        b"<metadata author='xml&#64;example.test'><title>XML title</title></metadata>".to_vec(),
    ));
    let leaf = doc.add_object(
        dictionary! { "Names" => vec![text_string("tree@example.test.txt"), spec.into()] },
    );
    let root = doc.get_dictionary_mut(catalog).unwrap();
    root.set(
        "Names",
        dictionary! { "EmbeddedFiles" => dictionary! { "Kids" => vec![leaf.into()] } },
    );
    root.set("Metadata", metadata);
    doc.get_dictionary_mut(pages[0]).unwrap().set(
        "Annots",
        vec![dictionary! {
        "Type" => "Annot", "Subtype" => "FileAttachment", "FS" => spec,
        "Contents" => text_string("note@example.test"), "T" => text_string("annotation title"),
        "Rect" => vec![0.into(), 0.into(), 100.into(), 100.into()],
    }.into()],
    );

    let fields = serde_json::to_value(extract::extract(&save(doc), false).unwrap().fields).unwrap();
    let fields = fields.as_array().unwrap();
    for (kind, page, expected) in [
        ("annotation", Some(0), "note@example.test"),
        ("annotation", Some(0), "annotation title"),
        ("metadata", None, "Résumé"),
        ("metadata", None, "author@example.test"),
        ("metadata", None, "xml@example.test"),
        ("embedded_name", Some(0), "attached@example.test.txt"),
        ("embedded_name", Some(0), "related@example.test.txt"),
        ("embedded_name", None, "tree@example.test.txt"),
        ("embedded_name", None, "attached@example.test.txt"),
    ] {
        assert!(fields.iter().any(|field| field["kind"] == kind
            && field["page"] == json!(page)
            && field["text"] == expected));
    }
    assert!(!fields.iter().any(|field| {
        field["text"]
            .as_str()
            .is_some_and(|text| text.contains("body@example.test"))
    }));
}

#[test]
fn extracts_text_drawn_through_form_xobjects() {
    let (mut doc, _, pages) = text_pdf(b"q /Fm Do Q");
    let form = doc.add_object(Stream::new(dictionary! {
        "Type" => "XObject", "Subtype" => "Form", "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
    }, b"BT /F1 12 Tf (form@example.test) Tj ET".to_vec()));
    let parent = doc
        .get_dictionary(pages[0])
        .unwrap()
        .get(b"Parent")
        .unwrap()
        .as_reference()
        .unwrap();
    doc.get_dictionary_mut(parent)
        .unwrap()
        .get_mut(b"Resources")
        .unwrap()
        .as_dict_mut()
        .unwrap()
        .set("XObject", dictionary! { "Fm" => form });
    let fields = serde_json::to_value(extract::extract(&save(doc), false).unwrap().fields).unwrap();
    assert_eq!(fields[0]["text"], "form@example.test\n");
}

#[test]
fn extracts_form_outline_structure_and_appearance_text() {
    let (mut doc, catalog, pages) = text_pdf(b"BT /F1 12 Tf (Page) Tj ET");
    let parent = doc.new_object_id();
    let values = vec![
        text_string("selected@example.test"),
        text_string("Other option"),
    ];
    let choice = doc.add_object(dictionary! {
        "FT" => "Ch", "T" => text_string("Options"), "Parent" => parent,
        "Ff" => 1_i64 << 21, "V" => values.clone(), "Opt" => values,
    });
    doc.objects.insert(
        parent,
        dictionary! {
            "T" => text_string("Group"), "Kids" => vec![Object::Reference(choice)],
        }
        .into(),
    );
    let widget = doc.add_object(dictionary! {
        "Type" => "Annot", "Subtype" => "Widget", "FT" => "Tx",
        "T" => text_string("Label"), "V" => text_string("widget@example.test"),
    });
    doc.get_dictionary_mut(catalog).unwrap().set(
        "AcroForm",
        dictionary! { "Fields" => vec![Object::Reference(parent), Object::Reference(widget)] },
    );
    let nested = doc.add_object(dictionary! { "Title" => text_string("nested@example.test") });
    let second = doc.add_object(dictionary! { "Title" => text_string("second@example.test") });
    let first = doc.add_object(dictionary! {
        "Title" => text_string("First bookmark"), "First" => nested, "Last" => nested, "Next" => second,
    });
    doc.get_dictionary_mut(catalog).unwrap().set(
        "Outlines",
        dictionary! { "First" => first, "Last" => second },
    );
    let leaf = doc.add_object(dictionary! {
        "Type" => "StructElem", "S" => "Figure", "Alt" => text_string("alt@example.test"),
        "ActualText" => text_string("actual@example.test"), "K" => 0,
    });
    doc.get_dictionary_mut(catalog).unwrap().set(
        "StructTreeRoot",
        dictionary! { "K" => vec![Object::Reference(leaf)] },
    );
    let normal = doc.add_object(Stream::new(
        dictionary! { "Type" => "XObject", "Subtype" => "Form" },
        b"BT /F1 12 Tf (Ordinary label) Tj ET".to_vec(),
    ));
    let other_state = doc.add_object(Stream::new(
        dictionary! { "Type" => "XObject", "Subtype" => "Form" },
        b"BT /F1 12 Tf (appearance@example.test) Tj ET".to_vec(),
    ));
    doc.get_dictionary_mut(pages[0]).unwrap().set("Annots", vec![widget.into(), dictionary! {
        "Type" => "Annot", "Subtype" => "Stamp", "AS" => "Resting",
        "AP" => dictionary! { "N" => dictionary! { "Resting" => normal, "Alternate" => other_state } },
    }.into()]);

    let extraction = serde_json::to_value(extract::extract(&save(doc), false).unwrap()).unwrap();
    assert_eq!(extraction["text_complete"], true);
    for (text, kind, page) in [
        ("widget@example.test", "annotation", json!(0)),
        ("selected@example.test", "metadata", json!(null)),
        ("nested@example.test", "metadata", json!(null)),
        ("second@example.test", "metadata", json!(null)),
        ("alt@example.test", "metadata", json!(null)),
        ("actual@example.test", "metadata", json!(null)),
        ("appearance@example.test\n", "annotation", json!(0)),
    ] {
        assert_eq!(
            extraction["fields"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|field| {
                    field["text"] == text && field["kind"] == kind && field["page"] == page
                })
                .count(),
            1,
            "{text}"
        );
    }
}

#[test]
fn unsupported_appearance_leaves_searchable_page_incomplete() {
    let (mut doc, _, pages) = text_pdf(b"BT /F1 12 Tf (Page) Tj ET");
    let form = doc.add_object(Stream::new(dictionary! {
        "Subtype" => "Form", "Resources" => dictionary! { "Font" => dictionary! {
            "F1" => dictionary! { "Type" => "Font", "Subtype" => "Type1", "Encoding" => "WinAnsiEncoding" },
            "F2" => dictionary! { "Type" => "Font", "Subtype" => "Type0", "Encoding" => "Identity-H" },
        } },
    }, b"BT /F1 12 Tf (Before) Tj /F2 12 Tf <0001> Tj /F1 12 Tf (After) Tj ET".to_vec()));
    doc.get_dictionary_mut(pages[0]).unwrap().set(
        "Annots",
        vec![
            dictionary! {
                "Type" => "Annot", "Subtype" => "Stamp", "AP" => dictionary! { "N" => form },
            }
            .into(),
        ],
    );
    let input = save(doc);
    assert_eq!(extract::extract(&input, false).unwrap_err(), Error::NoText);
    assert_eq!(
        serde_json::to_value(extract::extract(&input, true).unwrap()).unwrap(),
        json!({
            "page_count": 1,
            "text_complete": false,
            "fields": [
                {"kind":"annotation", "page":0, "index":0, "text":"Before\nAfter\n"},
                {"kind":"page", "page":0, "index":0, "text":"Page\n"},
            ],
        }),
    );
}

#[test]
fn structural_walk_rejects_cycles_and_depth_limits_even_with_ocr() {
    let (mut doc, catalog, _) = text_pdf(b"BT /F1 12 Tf (Page) Tj ET");
    let bookmark = doc.new_object_id();
    doc.objects.insert(
        bookmark,
        dictionary! {
            "Title" => text_string("Bookmark"), "Next" => bookmark,
        }
        .into(),
    );
    doc.get_dictionary_mut(catalog)
        .unwrap()
        .set("Outlines", dictionary! { "First" => bookmark });
    assert_eq!(
        extract::extract(&save(doc), true).unwrap_err(),
        Error::Malformed
    );

    let (mut doc, catalog, _) = text_pdf(b"BT /F1 12 Tf (Page) Tj ET");
    let mut kid = Object::Integer(0);
    for _ in 0..64 {
        kid = doc
            .add_object(dictionary! { "Type" => "StructElem", "S" => "Div", "K" => kid })
            .into();
    }
    doc.get_dictionary_mut(catalog)
        .unwrap()
        .set("StructTreeRoot", dictionary! { "K" => kid });
    assert_eq!(
        extract::extract(&save(doc), true).unwrap_err(),
        Error::Limit
    );
}

#[test]
fn rejects_malformed_encrypted_and_unverified_pages() {
    assert_eq!(
        extract::extract(b"%PDF-1.7\n%%EOF\n", false).unwrap_err(),
        Error::Malformed
    );
    let (mut doc, _, _) = text_pdf(b"BT /F1 12 Tf (Page) Tj ET");
    doc.trailer.set("Encrypt", Object::Null);
    let encrypted = save(doc);
    assert_eq!(
        extract::extract(&encrypted, false).unwrap_err(),
        Error::Encrypted
    );
    let marker = encrypted
        .windows(b"/Encrypt".len())
        .position(|window| window == b"/Encrypt")
        .unwrap();
    let mut escaped = encrypted;
    escaped.splice(
        marker..marker + b"/Encrypt".len(),
        b"/Encr#79pt".iter().copied(),
    );
    assert_eq!(
        extract::extract(&escaped, false).unwrap_err(),
        Error::Encrypted
    );

    let complete = save(text_pdf(b"BT /F1 12 Tf (Ordinary test page) Tj ET").0);
    for end in [8, complete.len() / 2, complete.len() - 16] {
        assert_eq!(
            extract::extract(&complete[..end], false).unwrap_err(),
            Error::Malformed
        );
    }

    let mut doc = Document::with_version("1.7");
    let stream = doc.add_object(Stream::new(
        Dictionary::new(),
        b"BT /F1 12 Tf (Page) Tj ET".to_vec(),
    ));
    let (mut doc, _, _) = fixture(&[None, Some(stream)], doc);
    let info = doc.add_object(dictionary! { "Title" => text_string("report@example.test") });
    doc.trailer.set("Info", info);
    let input = save(doc);
    assert_eq!(extract::extract(&input, false).unwrap_err(), Error::NoText);
    assert_eq!(
        serde_json::to_value(extract::extract(&input, true).unwrap()).unwrap(),
        json!({
            "page_count": 2,
            "text_complete": false,
            "fields": [
                {"kind":"metadata", "page":null, "index":0, "text":"report@example.test"},
                {"kind":"page", "page":1, "index":0, "text":"Page\n"},
            ],
        })
    );
}

#[test]
fn allow_empty_pages_does_not_allow_missing_pages_or_unsupported_text_decoding() {
    let doc = Document::with_version("1.7");
    assert_eq!(
        extract::extract(&save(fixture(&[], doc).0), true).unwrap_err(),
        Error::NoText
    );

    let (mut doc, _, _) = text_pdf(b"BT /F1 12 Tf <0001> Tj ET");
    let font = doc
        .objects
        .values_mut()
        .filter_map(|object| object.as_dict_mut().ok())
        .find(|dict| dict.has_type(b"Font"))
        .unwrap();
    // The one-byte WinAnsi encoding from the fixture cannot decode a composite font.
    font.set("Subtype", "Type0");
    assert_eq!(
        extract::extract(&save(doc), true).unwrap_err(),
        Error::NoText
    );
}

#[test]
fn rejects_input_page_and_extracted_text_limits() {
    assert_eq!(
        read_input(&vec![0; MAX_INPUT_BYTES][..]).unwrap().len(),
        MAX_INPUT_BYTES
    );
    assert_eq!(
        read_input(&vec![0; MAX_INPUT_BYTES + 1][..]).unwrap_err(),
        Error::Limit
    );
    let doc = Document::with_version("1.7");
    assert_eq!(
        extract::extract(&save(fixture(&[None; 33], doc).0), false).unwrap_err(),
        Error::Limit
    );

    // A little over 256 KiB of ordinary text operations, without decompression.
    let mut content = b"BT /F1 12 Tf ".to_vec();
    for _ in 0..2_600 {
        content.extend_from_slice(b"(abcdefghijklmnopqrstuvwxyz ABCDEFGHIJKLMNOPQRSTUVWXYZ abcdefghijklmnopqrstuvwxyz ABCDEFGHIJKLMNOPQRSTUVWXYZ) Tj\n");
    }
    content.extend_from_slice(b"ET\n");
    assert_eq!(
        extract::extract(&save(text_pdf(&content).0), false).unwrap_err(),
        Error::Limit
    );
}
