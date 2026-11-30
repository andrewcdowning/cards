//! Click-through tests: starts the real server on a scratch database and drives the page in headless Chrome with the
//! scripts in `e2e/`. Needs Node, Chrome and `npm install` in `e2e/`. When any of them is missing the test says so and
//! passes, unless CHUCK_REQUIRE_BROWSER=1 is set (use that in CI so a missing browser cannot hide a broken page).

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn chrome_exists() -> bool {
    if let Ok(p) = std::env::var("CHROME") {
        return Path::new(&p).exists();
    }
    ["/Applications/Google Chrome.app/Contents/MacOS/Google Chrome", "/usr/bin/google-chrome", "/usr/bin/google-chrome-stable", "/usr/bin/chromium", "/usr/bin/chromium-browser"]
        .iter()
        .any(|p| Path::new(p).exists())
}

fn skip(why: &str) {
    if std::env::var("CHUCK_REQUIRE_BROWSER").as_deref() == Ok("1") {
        panic!("browser tests are required but cannot run: {why}");
    }
    eprintln!("skipping the browser tests: {why} (set CHUCK_REQUIRE_BROWSER=1 to make this an error)");
}

#[test]
fn page_click_through() {
    let e2e = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("e2e");
    if Command::new("node").arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| !s.success()).unwrap_or(true) {
        return skip("node is not installed");
    }
    if !e2e.join("node_modules/puppeteer-core").exists() {
        return skip("run `npm install` in e2e/ first");
    }
    if !chrome_exists() {
        return skip("no Chrome found (set CHROME to its path)");
    }

    let dir = std::env::temp_dir().join(format!("chuck-browser-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let addr = format!("127.0.0.1:{port}");
    let server = Server(
        Command::new(env!("CARGO_BIN_EXE_chuck"))
            .env("CHUCK_DB", dir.join("c.db"))
            .env("CHUCK_MEDIA_DIR", dir.join("media"))
            .env("CHUCK_ADDR", &addr)
            .env("CHUCK_SWEEP_MINUTES", "0")
            // the link preview test fetches from a fake site on this machine
            .env("CHUCK_LINK_PREVIEWS_ALLOW_LOCAL", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start the server"),
    );
    let start = Instant::now();
    while std::net::TcpStream::connect(&addr).is_err() {
        assert!(start.elapsed() < Duration::from_secs(20), "the server did not start");
        std::thread::sleep(Duration::from_millis(100));
    }

    let out = Command::new("node")
        .args(["--test", "--test-reporter=spec", "page.test.mjs"])
        .current_dir(&e2e)
        .env("CHUCK_URL", format!("http://{addr}"))
        .output()
        .expect("run node");
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "the page tests failed:\n{text}");
    eprintln!("{text}");
}
