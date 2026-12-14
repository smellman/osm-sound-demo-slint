//! Answers the style's glyph and sprite requests from data compiled into the
//! binary.
//!
//! The bundled style still names tile.openstreetmap.jp for its glyphs and
//! sprite, and the files under `style/fonts` and `style/sprites` are copies of
//! what that server serves (from osmfj/tileserver-gl-site). Keeping the URLs
//! means nothing here has to be right for the map to draw: a request this
//! module has no file for — a font range, or a style loaded from
//! `MAPLIBRE_STYLE_URL` — goes out to the network as it always did.

use std::sync::Arc;

use mln_rs::mln_engine::storage::Response;
use mln_rs::{Context, ResourceRequest};

/// Every bundled file, keyed by its path under `style/` and sorted by it.
/// Written by `build.rs`.
static FILES: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/bundled_files.rs"));

/// Where the style's URLs point, and the directory under `style/` that holds
/// the copies.
const ROUTES: [(&str, &str); 2] = [
    ("https://tile.openstreetmap.jp/fonts/", "fonts/"),
    (
        "https://tile.openstreetmap.jp/styles/maptiler-toner-ja/",
        "sprites/",
    ),
];

/// The bundled copy of `url`, if there is one.
pub fn lookup(url: &str) -> Option<&'static [u8]> {
    // A query string or fragment is not part of the file name.
    let url = url.split(['?', '#']).next().unwrap_or(url);
    let key = ROUTES.iter().find_map(|(prefix, dir)| {
        url.strip_prefix(prefix)
            .map(|rest| format!("{dir}{}", percent_decode(rest)))
    })?;
    FILES
        .binary_search_by(|(path, _)| (*path).cmp(key.as_str()))
        .ok()
        .map(|index| FILES[index].1)
}

/// Installs a provider that answers bundled files and passes everything else
/// to the map's own networking. Before the style load sends the first request.
pub fn install(context: &Context) {
    context.set_resource_provider(|request: ResourceRequest| {
        // The map cancels requests for tiles it has moved past all the time,
        // and answering one is refused; nothing is lost.
        if request.is_cancelled() {
            return;
        }
        let answered = match lookup(&request.resource().url) {
            Some(bytes) => request.respond(Response {
                data: Some(Arc::new(bytes.to_vec())),
                ..Default::default()
            }),
            None => request.pass_through(),
        };
        // Refused for a request cancelled since the check above.
        if let Err(error) = answered
            && !request_was_cancelled(&error)
        {
            eprintln!("answering a map request failed: {error}");
        }
    });
}

/// Whether answering failed only because the map had cancelled the request.
fn request_was_cancelled(error: &mln_rs::Error) -> bool {
    error.kind == mln_rs::ErrorKind::InvalidState
}

/// Decodes `%XX` escapes. A font stack with a space in its name arrives as
/// `%20`; the bundled ones have none, but a stack that did would still match.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(byte) = text
                .get(i + 1..i + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_is_sorted_for_binary_search() {
        assert!(FILES.windows(2).all(|pair| pair[0].0 < pair[1].0));
    }

    #[test]
    fn glyphs_and_sprites_resolve_to_bundled_files() {
        for url in [
            "https://tile.openstreetmap.jp/fonts/migu1c-regular/0-255.pbf",
            "https://tile.openstreetmap.jp/fonts/migu2m-regular/12288-12543.pbf",
            "https://tile.openstreetmap.jp/styles/maptiler-toner-ja/sprite.json",
            "https://tile.openstreetmap.jp/styles/maptiler-toner-ja/sprite@2x.png",
        ] {
            assert!(lookup(url).is_some_and(|bytes| !bytes.is_empty()), "{url}");
        }
    }

    #[test]
    fn anything_else_goes_to_the_network() {
        for url in [
            "https://tile.openstreetmap.jp/fonts/Noto%20Sans%20Regular/0-255.pbf",
            "https://tile.openstreetmap.jp/data/takeshima.json",
            "https://tile.openstreetmap.jp/static/planet.pmtiles",
            "https://example.com/fonts/migu1c-regular/0-255.pbf",
        ] {
            assert!(lookup(url).is_none(), "{url}");
        }
    }

    #[test]
    fn escapes_and_queries_do_not_hide_a_file() {
        assert!(lookup("https://tile.openstreetmap.jp/fonts/migu1c%2Dregular/0-255.pbf").is_some());
        assert!(
            lookup("https://tile.openstreetmap.jp/styles/maptiler-toner-ja/sprite.png?v=1")
                .is_some()
        );
    }
}
