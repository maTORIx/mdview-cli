use std::collections::HashSet;

use comrak::nodes::NodeValue;
use comrak::{parse_document, Arena, Options};
use lol_html::html_content::ContentType;
use lol_html::{element, RewriteStrSettings};

/// Extract URLs referenced from a markdown source: image src, link href,
/// HTML attributes embedded in raw HTML blocks.
///
/// Only URLs whose interpretation is "local relative path" are returned;
/// fragments, mailto:, http(s):, and other schemes are filtered out.
pub fn extract(src: &str) -> Vec<String> {
    let mut out = HashSet::<String>::new();
    let arena = Arena::new();
    let mut opts = Options::default();
    opts.extension.table = true;
    opts.extension.strikethrough = true;
    opts.extension.tasklist = true;
    opts.extension.autolink = true;
    opts.parse.relaxed_autolinks = false;
    opts.render.unsafe_ = true;
    let root = parse_document(&arena, src, &opts);

    // Walk the AST.
    let mut html_chunks = String::new();
    walk(root, &mut out, &mut html_chunks);
    if !html_chunks.is_empty() {
        extract_from_html(&html_chunks, &mut out);
    }

    out.into_iter().collect()
}

fn walk<'a>(
    node: &'a comrak::arena_tree::Node<'a, std::cell::RefCell<comrak::nodes::Ast>>,
    out: &mut HashSet<String>,
    html_chunks: &mut String,
) {
    let value = node.data.borrow().value.clone();
    match value {
        NodeValue::Image(link) | NodeValue::Link(link) => {
            if let Some(p) = filter_local(&link.url) {
                out.insert(p);
            }
        }
        NodeValue::HtmlBlock(b) => {
            html_chunks.push_str(&b.literal);
            html_chunks.push('\n');
        }
        NodeValue::HtmlInline(s) => {
            html_chunks.push_str(&s);
            html_chunks.push('\n');
        }
        _ => {}
    }
    for c in node.children() {
        walk(c, out, html_chunks);
    }
}

fn extract_from_html(html: &str, out: &mut HashSet<String>) {
    // We don't care about the rewritten output, only the side-effect of
    // capturing src/href attributes.
    let mut captured: Vec<String> = Vec::new();
    let attrs = ["src", "href", "poster", "data-src"];
    let mut handlers = Vec::new();
    for a in attrs {
        let attr = a.to_string();
        handlers.push(element!("*", move |el| {
            if let Some(v) = el.get_attribute(&attr) {
                if let Some(p) = filter_local(&v) {
                    // SAFETY: we mutate via the unsafe collector below, so use
                    // a closure-captured Vec instead.
                    PUSHED.with(|c| c.borrow_mut().push(p));
                }
            }
            Ok(())
        }));
    }
    let _ = lol_html::rewrite_str(
        html,
        RewriteStrSettings {
            element_content_handlers: handlers,
            ..Default::default()
        },
    );
    PUSHED.with(|c| {
        let mut v = c.borrow_mut();
        for p in v.drain(..) {
            out.insert(p);
        }
        captured.extend(v.drain(..));
    });
    let _ = ContentType::Html;
}

thread_local! {
    static PUSHED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn filter_local(s: &str) -> Option<String> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if s.starts_with('#') {
        return None;
    }
    if s.starts_with("//") {
        return None;
    }
    // Any scheme-looking prefix (http:, mailto:, data:, javascript:, etc.) is skipped.
    if has_scheme(s) {
        return None;
    }
    Some(s.to_owned())
}

fn has_scheme(s: &str) -> bool {
    // RFC3986 scheme = ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )
    let mut chars = s.chars();
    let first = match chars.next() {
        Some(c) => c,
        None => return false,
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    for c in chars {
        if c == ':' {
            return true;
        }
        if !(c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.') {
            return false;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pulls_image_and_link() {
        let src = "# Hi\n\n![a](./img/a.png) [b](../b.md) [ext](https://x) <img src=\"./c.png\">";
        let mut refs = extract(src);
        refs.sort();
        assert!(refs.contains(&"./img/a.png".to_string()));
        assert!(refs.contains(&"../b.md".to_string()));
        assert!(refs.contains(&"./c.png".to_string()));
        assert!(!refs.iter().any(|r| r.starts_with("http")));
    }
}
