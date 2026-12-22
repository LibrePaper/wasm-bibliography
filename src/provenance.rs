//! A page with its citations set, and the source range each piece of its text
//! came from, for a host that edits the source through the page. All offsets
//! are UTF-8 bytes.

use crate::{bib, citations};
use serde_json::{json, Value};
use std::{cell::RefCell, collections::BTreeMap};
use wasm_helpers::{diagnostic::RenderedDocument, provenance::align_punctuation};
use wasm_markdown::markdown;

thread_local! {
    static LIBRARY: RefCell<Option<(u64, citations::PreparedLibrary)>> = const { RefCell::new(None) };
}

fn emission(event: citations::Emission, main: &str, source: &str, starts: &[usize]) -> Value {
    let mut row = json!({"html":event.html,"text":event.text,"origin":event.origin});
    let pos = event.pos;
    if pos.start.line == 0 || pos.start.line != pos.end.line || pos.start.column == 0 {
        return row;
    }
    let Some(&base) = starts.get(pos.start.line - 1) else {
        return row;
    };
    // Comrak reports one-based byte columns with an inclusive end.
    let (lo, hi) = (base + pos.start.column - 1, base + pos.end.column);
    if let Some(raw) = source.get(lo..hi).filter(|raw| !raw.contains('\n')) {
        row["file"] = json!(main);
        if event.origin == "inline-code" {
            if raw.strip_prefix('`').and_then(|s| s.strip_suffix('`')) == Some(event.text.as_str())
            {
                row["range"] = json!([lo + 1, hi - 1]);
            }
        } else {
            row["range"] = json!([lo, hi]);
            row["origin"] = json!(if raw == event.text {
                "literal"
            } else {
                "transformed"
            });
        }
    }
    row
}

fn split_punctuation(
    event: &citations::Emission,
    main: &str,
    source: &str,
    starts: &[usize],
    page_html: &str,
) -> Option<Vec<Value>> {
    if event.origin != "literal" || event.text.is_empty() {
        return None;
    }
    let pos = event.pos;
    if pos.start.line == 0 || pos.start.line != pos.end.line || pos.start.column == 0 {
        return None;
    }
    let base = *starts.get(pos.start.line - 1)?;
    let lo = base.checked_add(pos.start.column - 1)?;
    let hi = base.checked_add(pos.end.column)?;
    let raw = source
        .get(lo..hi)?
        .strip_suffix('\r')
        .unwrap_or(source.get(lo..hi)?);
    let pieces = align_punctuation(raw, &event.text)?;
    let rendered = page_html.get(event.html[0]..event.html[1])?;
    let mut output = Vec::with_capacity(pieces.len());
    let mut html_at = event.html[0];
    let mut reconstructed_html = String::new();
    for piece in pieces {
        let text = &event.text[piece.text];
        let mut html_piece = String::new();
        comrak::html::escape(&mut html_piece, text).ok()?;
        reconstructed_html.push_str(&html_piece);
        let html_end = html_at + html_piece.len();
        output.push(json!({
            "html": [html_at, html_end], "text": text, "file": main,
            "range": [lo + piece.raw.start, lo + piece.raw.end],
            "origin": if piece.transformed { "transformed" } else { "literal" }
        }));
        html_at = html_end;
    }
    (html_at == event.html[1] && reconstructed_html == rendered).then_some(output)
}

fn run(request: &Value) -> Result<Value, &'static str> {
    let main = request["main"].as_str().ok_or("missing main")?;
    let texts = request["texts"].as_object().ok_or("missing texts")?;
    let get = |path: &str| texts.get(path)?.as_str();
    let source = get(main).ok_or("missing main source")?;
    let title = request["title"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| markdown::title_of(source));
    let text_map: BTreeMap<String, String> = texts
        .iter()
        .filter_map(|(path, text)| text.as_str().map(|text| (path.clone(), text.to_owned())))
        .collect();
    let key = bib::cache_key(main, "markdown", source, &text_map);
    let (compiled, events) = LIBRARY.with(|slot| {
        let mut cache = slot.borrow_mut();
        if cache.as_ref().is_none_or(|(previous, _)| *previous != key) {
            let library = bib::library(main, "markdown", source, &text_map);
            *cache = Some((key, citations::prepare(&library)));
        }
        let prepared = &cache.as_ref().unwrap().1;
        citations::observe_prepared(main, source, &title, prepared, &markdown::no_assets)
    });
    let Some(RenderedDocument::Html(html)) = compiled.output else {
        return Err("no page");
    };
    let mut emissions = Vec::new();
    if !events.is_empty() {
        let starts: Vec<_> = std::iter::once(0)
            .chain(source.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        for event in events {
            if let Some(parts) = split_punctuation(&event, main, source, &starts, &html) {
                emissions.extend(parts);
            } else {
                emissions.push(emission(event, main, source, &starts));
            }
        }
    }
    Ok(json!({"html":html,"emissions":emissions}))
}

/// Answers one request as JSON. A request it cannot serve is an `error`.
pub fn answer(request: &str) -> String {
    serde_json::from_str(request)
        .map_err(|_| "invalid JSON".to_owned())
        .and_then(|request| run(&request).map_err(|error| error.to_string()))
        .unwrap_or_else(|error| json!({ "error": error }))
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every literal piece names source bytes equal to its text, at the place in
    /// the page where that text stands, and the page is the ordinary one.
    fn literals(main: &str, texts: Value, ordinary: &str) -> Vec<String> {
        let request = json!({ "main": main, "texts": texts, "capture": true });
        let reply: Value = serde_json::from_str(&answer(&request.to_string())).unwrap();
        let html = reply["html"].as_str().unwrap();
        assert_eq!(html, ordinary);
        let at = |value: &Value, i: usize| value[i].as_u64().unwrap() as usize;
        let mut found = Vec::new();
        for piece in reply["emissions"].as_array().unwrap() {
            if piece["origin"] != "literal" {
                continue;
            }
            let (text, range) = (piece["text"].as_str().unwrap(), &piece["range"]);
            let source = texts[piece["file"].as_str().unwrap()].as_str().unwrap();
            assert_eq!(&source[at(range, 0)..at(range, 1)], text);
            let shown = &html[at(&piece["html"], 0)..at(&piece["html"], 1)];
            assert_eq!(shown, crate::page::escape(text));
            found.push(text.to_owned());
        }
        found
    }

    #[test]
    fn prose_around_a_citation_names_its_bytes() {
        let source = "Before it [@rivers] and after.\n";
        let texts = json!({
            "a.md": source,
            "refs.bib": "@book{rivers, title={Rivers}, author={Ann Lee}, year={2001}}\n"
        });
        let map: BTreeMap<String, String> = texts
            .as_object()
            .unwrap()
            .iter()
            .map(|(path, text)| (path.clone(), text.as_str().unwrap().to_owned()))
            .collect();
        let prepared = citations::prepare(&bib::library("a.md", "markdown", source, &map));
        let title = markdown::title_of(source);
        let compiled =
            citations::compile_prepared("a.md", source, &title, &prepared, &markdown::no_assets);
        let Some(RenderedDocument::Html(page)) = compiled.output else {
            panic!("no page");
        };
        let found = literals("a.md", texts, &page);
        assert!(
            found.iter().any(|piece| piece.starts_with("Before it")),
            "{found:?}"
        );
        assert!(
            found.iter().any(|piece| piece.ends_with("and after.")),
            "{found:?}"
        );
    }

    #[test]
    fn a_request_it_cannot_read_is_an_error() {
        assert!(answer("{").contains("error"));
        assert!(answer("{\"main\": \"a\", \"texts\": {}}").contains("error"));
    }
}
