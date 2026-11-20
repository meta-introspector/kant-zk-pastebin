//! `door` — a page in an 80x20 ASCII frame, from a shell.
//!
//! The route `/door` on the pastebin and this binary are the same renderer
//! behind two front doors: the arguments are the query string
//! (`url=/tiles from=20 cols=100`), so a door you liked in `curl` can be
//! repeated here with the URL's query pasted as arguments. `--page` draws text
//! you already have, with no socket involved — which is also how the wasm
//! runtime (`scripts/door-wasm.mjs`) is fed, so the two local doors agree.
//!
//! `--tui` is the same door as a full-screen client: the frame sized to the
//! terminal, the page scrolled a line or a page at a time, and the page's own
//! links followed with `l` and a digit. Nothing about it is a second renderer —
//! it composes with `door-core` exactly as the one-shot door does.

use std::env;
use std::io::Read;
use std::process::ExitCode;

use door_core::{Renderer, Spec};

/// Where a relative `url=` points when nothing says otherwise: the pastebin the
/// door was born on.
const DEFAULT_ORIGIN: &str = "http://127.0.0.1:8090";

const USAGE: &str = "\
door — a page in an ASCII frame

  door url=/tiles                     fetch /tiles and draw it
  door url=/tiles from=20             the same page, starting at line 20
  door url=/tiles cols=100 rows=30    a bigger window
  door --page notes.md url=notes.md   draw a file, no network
  door --page - < notes.md            ... or stdin
  door --tui url=/tiles                full screen: scroll, links, reload

arguments (also accepted with two dashes, as --url /tiles)
  url=/path | URL          the page; a path resolves against the origin
  cols=N rows=N            window size, or door=100x30; default 80x20
  from=N                   first line shown, counting from 1
  skip=N                   lines to drop before the window (from= is skip+1)
  renderer=source|browser  source reads the page's HTML over a socket (the
                           default); browser asks Obscura
  origin=URL               base for relative paths; default $DOOR_ORIGIN,
                           then 127.0.0.1:8090 (the local pastebin)

options
  --page FILE              draw this page instead of fetching one; `-` is stdin
  --type TYPE              content type of --page (default: HTML if the body
                           looks like HTML, else plain text)
  --html                   print the HTML fragment rather than the frame
  --tui                    full screen, sized to the terminal; keys:
                           q quit, j/k line, space/b page, g/G top/end,
                           l then 1-9 follow that link, r reload
  --version                print the version
  --help                   this
";

mod tui;

struct Args {
    pairs: Vec<(String, String)>,
    page: Option<Vec<u8>>,
    content_type: Option<String>,
    html: bool,
    tui: bool,
}

impl Args {
    fn parse(argv: Vec<String>) -> Result<Option<Args>, String> {
        let mut args = Args {
            pairs: Vec::new(),
            page: None,
            content_type: None,
            html: false,
            tui: false,
        };
        let mut rest = argv.into_iter();
        while let Some(arg) = rest.next() {
            let (flag, inline) = match arg.split_once('=') {
                Some((flag, value)) if flag.starts_with('-') => (flag.to_string(), Some(value.to_string())),
                _ => (arg.clone(), None),
            };
            let mut value = |name: &str| -> Result<String, String> {
                match inline.clone() {
                    Some(v) => Ok(v),
                    None => rest
                        .next()
                        .ok_or_else(|| format!("{name} needs a value")),
                }
            };
            match flag.as_str() {
                "--help" | "-h" => return Ok(None),
                "--version" | "-V" => {
                    println!("door {}", env!("CARGO_PKG_VERSION"));
                    return Ok(None);
                }
                "--html" => args.html = true,
                "--tui" | "--full" => args.tui = true,
                "--page" => {
                    let path = value("--page")?;
                    let mut buf = Vec::new();
                    if path == "-" {
                        std::io::stdin()
                            .read_to_end(&mut buf)
                            .map_err(|e| format!("reading stdin: {e}"))?;
                    } else {
                        buf = std::fs::read(&path).map_err(|e| format!("reading {path}: {e}"))?;
                    }
                    if args.pairs.iter().all(|(k, _)| k != "url") {
                        args.pairs.push(("url".to_string(), path));
                    }
                    args.page = Some(buf);
                }
                "--type" => args.content_type = Some(value("--type")?),
                "--url" | "--target" | "--origin" | "--cols" | "--rows" | "--from"
                | "--skip" | "--renderer" | "--door" => {
                    let v = value(&flag)?;
                    args.pairs.push((flag.trim_start_matches("--").to_string(), v));
                }
                other if other.starts_with('-') && other != "-" => {
                    return Err(format!("unknown option {other} (try --help)"));
                }
                other => {
                    // `url=/tiles`, `from=20` — the query string, pasted.
                    match other.split_once('=') {
                        Some((key, v)) => args.pairs.push((key.to_string(), v.to_string())),
                        None => args.pairs.push(("url".to_string(), other.to_string())),
                    }
                }
            }
        }
        Ok(Some(args))
    }

    /// The door spec these arguments name. Same construction as `/door`: the
    /// origin comes from `origin=`, then `$DOOR_ORIGIN`, then the built-in one,
    /// and the source renderer is the default because it needs no browser.
    fn spec(&self) -> Spec {
        let named = self
            .pairs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("origin"))
            .map(|(_, v)| v.clone());
        let origin = named.unwrap_or_else(|| {
            env::var("DOOR_ORIGIN").unwrap_or_else(|_| DEFAULT_ORIGIN.to_string())
        });
        let mut spec = Spec::from_query(&self.pairs, &origin, None);
        if !self.pairs.iter().any(|(k, _)| k.eq_ignore_ascii_case("renderer")) {
            spec.renderer = Renderer::Source;
        }
        spec
    }

    fn content_type(&self) -> String {
        if let Some(ref t) = self.content_type {
            return t.clone();
        }
        let looks_html = self
            .page
            .as_ref()
            .map(|body| {
                let head = String::from_utf8_lossy(&body[..body.len().min(512)]).to_string();
                let head = head.trim_start().to_ascii_lowercase();
                head.starts_with("<!doctype html") || head.starts_with("<html") || head.contains("<body")
            })
            .unwrap_or(false);
        if looks_html {
            "text/html".to_string()
        } else {
            "text/plain".to_string()
        }
    }
}

fn main() -> ExitCode {
    let argv: Vec<String> = env::args().skip(1).collect();
    let args = match Args::parse(argv) {
        Ok(Some(args)) => args,
        Ok(None) => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("door: {e}");
            return ExitCode::FAILURE;
        }
    };

    let spec = args.spec();
    if args.tui {
        if args.page.is_some() {
            eprintln!("door: --tui fetches its own page; --page is for one-shot doors");
            return ExitCode::FAILURE;
        }
        return match tui::run(spec) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("door: {e}");
                ExitCode::FAILURE
            }
        };
    }
    let door = match args.page {
        Some(ref body) => {
            let text = door_core::page_text(&args.content_type(), body);
            door_core::compose(&spec, spec.url(), &text, 0)
        }
        None => door_core::render(&spec),
    };

    if args.html {
        println!("{}", door.html());
    } else {
        println!("{}", door.text());
    }
    // An error is still a door — a sentence in a frame — but a script can tell
    // it from a page by the exit status.
    if door.error.is_some() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str]) -> Args {
        Args::parse(words.iter().map(|s| s.to_string()).collect())
            .expect("parses")
            .expect("not a help flag")
    }

    #[test]
    fn the_query_string_is_the_argument_list() {
        let spec = args(&["url=/tiles", "from=20", "cols=100", "rows=30"]).spec();
        assert_eq!(spec.target, "/tiles");
        assert_eq!(spec.skip, 19);
        assert_eq!((spec.cols, spec.rows), (100, 30));
        assert_eq!(spec.renderer, Renderer::Source);
    }

    #[test]
    fn a_bare_word_is_the_page_and_dashes_are_optional() {
        let spec = args(&["/tiles", "--cols=100"]).spec();
        assert_eq!(spec.target, "/tiles");
        assert_eq!(spec.cols, 100);
        let spec = args(&["--url", "/paste/abc", "--from", "3"]).spec();
        assert_eq!(spec.target, "/paste/abc");
        assert_eq!(spec.skip, 2);
    }

    #[test]
    fn the_page_named_by_page_is_the_url_unless_one_was_given() {
        let dir = std::env::temp_dir().join(format!("door-cli-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("page.md");
        std::fs::write(&path, "# hi\n").expect("write");
        let path = path.to_string_lossy().to_string();

        let named = args(&["url=/tiles", "--page", &path]);
        assert_eq!(named.spec().target, "/tiles");
        assert_eq!(named.page.as_deref(), Some(&b"# hi\n"[..]));

        let sole = args(&["--page", &path]);
        assert_eq!(sole.spec().target, path);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_page_of_html_is_named_html_and_plain_text_is_not() {
        let mut a = args(&[]);
        a.page = Some(b"<!doctype html><h1>hi</h1>".to_vec());
        assert_eq!(a.content_type(), "text/html");
        let mut b = args(&["--type", "text/plain"]);
        b.page = Some(b"<h1>hi</h1>".to_vec());
        assert_eq!(b.content_type(), "text/plain");
        let mut c = args(&[]);
        c.page = Some(b"# hi\n".to_vec());
        assert_eq!(c.content_type(), "text/plain");
    }
}
