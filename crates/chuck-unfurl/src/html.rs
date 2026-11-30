//! Reading a page's preview from its HTML: Open Graph (`og:`) and Twitter card tags, falling back to `<title>` and the
//! description meta tag. A small scanner, not an HTML parser: it reads `<meta>`, `<link>` and `<title>` tags and ignores
//! everything else, which is all a preview needs and keeps untrusted markup away from anything clever.

/// What a page says about itself.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Meta {
    pub title: Option<String>,
    pub description: Option<String>,
    pub site: Option<String>,
    /// As written in the page (may be relative).
    pub image: Option<String>,
}

/// Only the start of a page is read: previews are in the `<head>`, though some sites (YouTube) put them 850 KB in.
const SCAN_LIMIT: usize = 1024 * 1024;

pub fn parse(html: &str) -> Meta {
    let html = &html[..floor_char(html, SCAN_LIMIT)];
    let lower = html.to_ascii_lowercase();
    let mut found: Vec<(String, String)> = Vec::new(); // (key, value) from meta tags, in order
    let mut title_tag: Option<String> = None;
    let mut i = 0;
    while let Some(off) = lower[i..].find('<') {
        let start = i + off;
        let rest = &lower[start + 1..];
        if rest.starts_with("/head") || rest.starts_with("body") {
            break;
        }
        if rest.starts_with("!--") {
            i = lower[start..].find("-->").map_or(lower.len(), |e| start + e + 3);
            continue;
        }
        let Some(end) = tag_end(&lower, start) else { break };
        let tag = &html[start + 1..end];
        let name: String = tag.chars().take_while(|c| c.is_ascii_alphanumeric()).collect::<String>().to_ascii_lowercase();
        match name.as_str() {
            "meta" => {
                let attrs = attributes(&tag[4..]);
                let key = attr(&attrs, "property").or_else(|| attr(&attrs, "name")).or_else(|| attr(&attrs, "itemprop"));
                if let (Some(k), Some(v)) = (key, attr(&attrs, "content")) {
                    found.push((k.to_ascii_lowercase(), decode_entities(&v)));
                }
            }
            "title" if title_tag.is_none() => {
                if let Some(close) = lower[end..].find("</title") {
                    title_tag = Some(decode_entities(&html[end + 1..end + close]));
                }
            }
            "script" | "style" | "noscript" | "template" => {
                // skip their contents, which may contain anything
                let close = format!("</{name}");
                i = lower[end..].find(&close).map_or(lower.len(), |e| end + e);
                continue;
            }
            _ => {}
        }
        i = end + 1;
    }
    let get = |keys: &[&str]| keys.iter().find_map(|k| found.iter().find(|(fk, v)| fk == k && !v.trim().is_empty()).map(|(_, v)| v.trim().to_string()));
    Meta {
        title: get(&["og:title", "twitter:title"]).or(title_tag.map(|t| t.trim().to_string()).filter(|t| !t.is_empty())),
        description: get(&["og:description", "twitter:description", "description"]),
        site: get(&["og:site_name", "application-name"]),
        image: get(&["og:image:secure_url", "og:image", "og:image:url", "twitter:image", "twitter:image:src", "image"]),
    }
}

/// Where the tag that starts at `start` ends: the first `>` that is not inside a quoted attribute value.
fn tag_end(s: &str, start: usize) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (i, &c) in s.as_bytes()[start..].iter().enumerate() {
        match (quote, c) {
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, b'"' | b'\'') => quote = Some(c),
            (None, b'>') => return Some(start + i),
            _ => {}
        }
    }
    None
}

fn floor_char(s: &str, max: usize) -> usize {
    if s.len() <= max {
        return s.len();
    }
    let mut i = max;
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// `name="value"`, `name='value'` and `name=value` pairs in a tag.
fn attributes(s: &str) -> Vec<(String, String)> {
    let b: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && (b[i].is_whitespace() || b[i] == '/') {
            i += 1;
        }
        let ns = i;
        while i < b.len() && !b[i].is_whitespace() && b[i] != '=' && b[i] != '/' {
            i += 1;
        }
        let name: String = b[ns..i].iter().collect::<String>().to_ascii_lowercase();
        while i < b.len() && b[i].is_whitespace() {
            i += 1;
        }
        if i < b.len() && b[i] == '=' {
            i += 1;
            while i < b.len() && b[i].is_whitespace() {
                i += 1;
            }
            let value: String = if i < b.len() && (b[i] == '"' || b[i] == '\'') {
                let q = b[i];
                i += 1;
                let vs = i;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                let v = b[vs..i].iter().collect();
                i += 1;
                v
            } else {
                let vs = i;
                while i < b.len() && !b[i].is_whitespace() {
                    i += 1;
                }
                b[vs..i].iter().collect()
            };
            if !name.is_empty() {
                out.push((name, value));
            }
        } else if !name.is_empty() {
            out.push((name, String::new()));
        } else {
            i += 1;
        }
    }
    out
}

fn attr(attrs: &[(String, String)], name: &str) -> Option<String> {
    attrs.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
}

/// The character references a preview is likely to contain: the named basics and numeric ones.
pub fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let end = rest[1..].find(';').map(|e| e + 1).filter(|e| *e <= 10);
        let decoded = end.and_then(|e| {
            let name = &rest[1..e];
            let c = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" | "#39" => Some('\''),
                "nbsp" => Some(' '),
                "ndash" => Some('–'),
                "mdash" => Some('—'),
                "hellip" => Some('…'),
                "rsquo" => Some('’'),
                "lsquo" => Some('‘'),
                "rdquo" => Some('”'),
                "ldquo" => Some('“'),
                n if n.starts_with("#x") || n.starts_with("#X") => u32::from_str_radix(&n[2..], 16).ok().and_then(char::from_u32),
                n if n.starts_with('#') => n[1..].parse().ok().and_then(char::from_u32),
                _ => None,
            };
            c.map(|c| (c, e))
        });
        match decoded {
            Some((c, e)) => {
                out.push(c);
                rest = &rest[e + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_graph_wins_over_the_plain_tags() {
        let page = r#"<!doctype html><html><head>
            <title>Plain title</title>
            <meta name="description" content="Plain description">
            <meta property="og:title" content="Rust &amp; WebAssembly">
            <meta property='og:description' content='Fast &#8212; and &quot;safe&quot;'>
            <meta property="og:site_name" content="Example">
            <meta property="og:image" content="/img/card.png">
            </head><body><meta property="og:title" content="not in the head"></body></html>"#;
        let m = parse(page);
        assert_eq!(m.title.as_deref(), Some("Rust & WebAssembly"));
        assert_eq!(m.description.as_deref(), Some("Fast — and \"safe\""));
        assert_eq!(m.site.as_deref(), Some("Example"));
        assert_eq!(m.image.as_deref(), Some("/img/card.png"));
    }

    #[test]
    fn falls_back_to_title_description_and_twitter_tags() {
        let m = parse("<head><TITLE> Hello\n world </TITLE><meta content=\"About this\" name=description><meta name=twitter:image content=https://x.com/a.jpg></head>");
        assert_eq!(m.title.as_deref(), Some("Hello\n world"));
        assert_eq!(m.description.as_deref(), Some("About this"));
        assert_eq!(m.image.as_deref(), Some("https://x.com/a.jpg"));
        assert_eq!(m.site, None);
    }

    #[test]
    fn scripts_comments_and_odd_markup_do_not_confuse_it() {
        let m = parse(r#"<head><!-- <meta property="og:title" content="in a comment"> -->
            <script>var s = '<meta property="og:title" content="in a script">';</script>
            <meta property="og:title" content="real">
            <meta property="og:image" content="">
            <meta property="og:image" content="https://cdn/x.png">
            <meta broken <meta property="og:description" content="after broken"></head>"#);
        assert_eq!(m.title.as_deref(), Some("real"));
        assert_eq!(m.image.as_deref(), Some("https://cdn/x.png"), "an empty value is skipped");
        assert_eq!(m.description.as_deref(), Some("after broken"), "a broken tag does not hide the next one");
        assert_eq!(parse(""), Meta::default());
        assert_eq!(parse("<"), Meta::default());
        assert_eq!(parse("<head><title>never closed"), Meta::default());
    }

    #[test]
    fn a_greater_than_sign_inside_a_value() {
        let m = parse(r#"<head><meta property="og:title" content="a > b"><meta property="og:description" content='x>y'></head>"#);
        assert_eq!((m.title.as_deref(), m.description.as_deref()), (Some("a > b"), Some("x>y")));
    }

    #[test]
    fn entities() {
        assert_eq!(decode_entities("a &amp; b &lt;c&gt; &#x27;d&#39; &unknown; & e"), "a & b <c> 'd' &unknown; & e");
        assert_eq!(decode_entities("&#128512;"), "😀");
        assert_eq!(decode_entities("&#xD800;"), "&#xD800;", "not a character");
    }
}
