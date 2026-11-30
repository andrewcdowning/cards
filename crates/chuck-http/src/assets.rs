//! The page and the files it loads. Served without signing in, like the page itself: they hold no data, and the API calls the
//! scripts make are authenticated one by one.
//!
//! The page is `index.html`, one stylesheet and a set of ES modules under `/assets/`. `index.html` loads only `app.js`
//! (`<script type="module">`); every other module is reached through `import`, so the browser works out the load order
//! and each file lists what it needs. Values that change at run time live in `S` (helpers.js), because a module cannot
//! assign to something it imports. Each file starts with a line saying what it holds. To add a module, put it in
//! `static/`, list it below and import it from the module that uses it; the tests below fail if a file is unreachable,
//! an import names a file that is not served, or an import names something the file does not export.

pub struct Asset {
    pub name: &'static str,
    pub content_type: &'static str,
    pub body: &'static str,
}

const CSS: &str = "text/css; charset=utf-8";
const JS: &str = "text/javascript; charset=utf-8";

pub const INDEX: &str = include_str!("../static/index.html");

/// The service worker that shows push notifications. Served at `/sw.js`, outside `/assets/`, because a service worker can
/// only control the paths at and below its own, and this one must cover the whole site. It is not an ES module and
/// nothing imports it; the page registers it.
pub const SERVICE_WORKER: &str = include_str!("../static/sw.js");

pub const ASSETS: &[Asset] = &[
    Asset { name: "app.css", content_type: CSS, body: include_str!("../static/app.css") },
    Asset { name: "helpers.js", content_type: JS, body: include_str!("../static/helpers.js") },
    Asset { name: "media.js", content_type: JS, body: include_str!("../static/media.js") },
    Asset { name: "audio.js", content_type: JS, body: include_str!("../static/audio.js") },
    Asset { name: "files.js", content_type: JS, body: include_str!("../static/files.js") },
    Asset { name: "links.js", content_type: JS, body: include_str!("../static/links.js") },
    Asset { name: "html.js", content_type: JS, body: include_str!("../static/html.js") },
    Asset { name: "composer.js", content_type: JS, body: include_str!("../static/composer.js") },
    Asset { name: "cards.js", content_type: JS, body: include_str!("../static/cards.js") },
    Asset { name: "suggestions.js", content_type: JS, body: include_str!("../static/suggestions.js") },
    Asset { name: "settings.js", content_type: JS, body: include_str!("../static/settings.js") },
    Asset { name: "moving.js", content_type: JS, body: include_str!("../static/moving.js") },
    Asset { name: "feed.js", content_type: JS, body: include_str!("../static/feed.js") },
    Asset { name: "reminders.js", content_type: JS, body: include_str!("../static/reminders.js") },
    Asset { name: "push.js", content_type: JS, body: include_str!("../static/push.js") },
    Asset { name: "app.js", content_type: JS, body: include_str!("../static/app.js") },
];

/// The page's Content-Security-Policy: scripts only from this server (plus the one inline line that sets the theme before
/// the first paint, allowed by its hash), nothing loaded from anywhere else, no plugins, and the page cannot be framed.
/// A second line of defence behind html.js: even if note HTML got past the allowlist, an inline script or event handler in
/// it would not run, and nothing it named on another site would load.
pub fn page_csp() -> &'static str {
    static CSP: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CSP.get_or_init(|| {
        use base64::Engine;
        use sha2::Digest;
        let start = INDEX.find("<script>").expect("the theme script") + "<script>".len();
        let end = start + INDEX[start..].find("</script>").expect("its end");
        let hash = base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(INDEX[start..end].as_bytes()));
        format!(
            "default-src 'self'; script-src 'self' 'sha256-{hash}'; style-src 'self' 'unsafe-inline'; img-src 'self' blob: data:; \
             media-src 'self' blob:; connect-src 'self'; frame-src 'self'; worker-src 'self'; object-src 'none'; base-uri 'none'; \
             form-action 'self'; frame-ancestors 'none'"
        )
    })
}

pub fn find(name: &str) -> Option<&'static Asset> {
    ASSETS.iter().find(|a| a.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `/assets/...` files named in index.html, in order.
    fn referenced() -> Vec<String> {
        INDEX.split("/assets/").skip(1).map(|r| r.split('"').next().unwrap().to_string()).collect()
    }

    /// Each `import { a, b } from "./x.js";` in a module: (names, file).
    fn imports(body: &str) -> Vec<(Vec<String>, String)> {
        body.lines()
            .filter(|l| l.starts_with("import "))
            .map(|l| {
                let names = l.split('{').nth(1).and_then(|r| r.split('}').next()).unwrap_or("");
                let file = l.split("from \"./").nth(1).and_then(|r| r.split('"').next()).unwrap_or_else(|| panic!("odd import: {l}"));
                (names.split(',').map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).collect(), file.to_string())
            })
            .collect()
    }

    fn exports(body: &str, name: &str) -> bool {
        ["function", "async function", "const", "let", "class"].iter().any(|k| {
            body.lines().any(|l| {
                l.strip_prefix("export ").and_then(|r| r.strip_prefix(k)).map_or(false, |r| {
                    let r = r.trim_start();
                    r.starts_with(name) && !r[name.len()..].starts_with(|c: char| c.is_alphanumeric() || c == '_' || c == '$')
                })
            })
        })
    }

    #[test]
    fn the_page_loads_the_stylesheet_and_one_module_and_every_file_is_reachable() {
        assert_eq!(referenced(), vec!["app.css", "app.js"]);
        assert!(INDEX.contains("<script type=\"module\" src=\"/assets/app.js\"></script>"));
        // walk the imports from app.js
        let mut seen: Vec<&str> = Vec::new();
        let mut todo = vec!["app.js"];
        while let Some(f) = todo.pop() {
            if seen.contains(&f) {
                continue;
            }
            seen.push(f);
            let a = find(f).unwrap_or_else(|| panic!("{f} is imported but not served"));
            for (_, dep) in imports(a.body) {
                todo.push(ASSETS.iter().find(|x| x.name == dep).unwrap_or_else(|| panic!("{f} imports {dep}, which is not served")).name);
            }
        }
        let mut have: Vec<&str> = ASSETS.iter().filter(|a| a.name.ends_with(".js")).map(|a| a.name).collect();
        seen.sort();
        have.sort();
        assert_eq!(seen, have, "a served script is not reachable from app.js");
    }

    #[test]
    fn every_import_names_something_the_file_exports() {
        for a in ASSETS.iter().filter(|a| a.name.ends_with(".js")) {
            for (names, dep) in imports(a.body) {
                let target = find(&dep).unwrap_or_else(|| panic!("{} imports {dep}, which is not served", a.name));
                for n in names {
                    assert!(exports(target.body, &n), "{} imports {n} from {dep}, which does not export it", a.name);
                }
            }
        }
    }

    #[test]
    fn modules_do_not_assign_to_what_they_import() {
        // `import { x }` then `x = ...` throws at run time; shared values that change belong in S.
        for a in ASSETS.iter().filter(|a| a.name.ends_with(".js")) {
            for (names, _) in imports(a.body) {
                for n in names {
                    for pat in [format!("\n{n} = "), format!(" {n} = "), format!("({n} = ")] {
                        assert!(!a.body.contains(&pat), "{} assigns to the import {n}", a.name);
                    }
                }
            }
        }
    }

    #[test]
    fn the_service_worker_is_served_from_the_root_and_is_not_an_asset() {
        assert!(find("sw.js").is_none(), "it must be served at /sw.js, not /assets/sw.js");
        assert!(SERVICE_WORKER.starts_with("// "));
        assert!(SERVICE_WORKER.contains("addEventListener(\"push\"") && SERVICE_WORKER.contains("showNotification"));
        assert!(!SERVICE_WORKER.contains("import "), "a classic worker cannot import modules");
        assert!(ASSETS.iter().any(|a| a.body.contains("register(\"/sw.js\")")), "something registers it");
    }

    #[test]
    fn the_page_policy_allows_the_theme_script_and_nothing_from_elsewhere() {
        let csp = page_csp();
        assert!(csp.contains("script-src 'self' 'sha256-") && !csp.contains("unsafe-inline';  script") && !csp.contains("script-src 'self' 'unsafe"));
        assert!(csp.contains("object-src 'none'") && csp.contains("frame-ancestors 'none'") && csp.contains("base-uri 'none'"));
        assert!(!csp.contains("http"), "nothing from another site");
        assert!(!csp.contains("  "), "one line: {csp}");
    }

    #[test]
    fn the_page_keeps_only_the_theme_script_inline() {
        assert_eq!(INDEX.matches("<script>").count(), 1, "everything else belongs in a file");
        assert!(INDEX.find("<script>").unwrap() < INDEX.find("app.css").unwrap(), "the theme is set before the stylesheet paints");
        assert!(!INDEX.contains("<style>"));
    }

    #[test]
    fn files_are_not_empty_and_say_what_they_hold() {
        for a in ASSETS {
            assert!(a.body.len() > 100, "{} is nearly empty", a.name);
            if a.name.ends_with(".js") {
                assert!(a.body.starts_with("// "), "{} should start with a line saying what it holds", a.name);
            }
        }
    }

    #[test]
    fn nothing_but_known_names_is_served() {
        assert!(find("app.css").is_some());
        for bad in ["", "..", "../Cargo.toml", "app.js/", "index.html", "APP.JS", "app.js?x"] {
            assert!(find(bad).is_none(), "{bad}");
        }
    }
}
